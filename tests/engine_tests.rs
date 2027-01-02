//! 同步引擎集成测试。临时目录自建（不引 tempfile），mtime 用 std::fs::set_times 设置。
//! 用 #[path] 直接引入引擎源码，不依赖 crate 名 / lib.rs 是否存在。

#[path = "../src/backup.rs"]
#[allow(dead_code)]
mod backup;

#[path = "../src/engine.rs"]
#[allow(dead_code)] // 引擎以私有模块引入时，未用到的 pub 变体会误报
mod engine;

use engine::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::SystemTime;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// 唯一临时目录，Drop 时清理。
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "ffs-rs-test-{tag}-{}-{n}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    /// 在根下建 left/right 两个同步目录，返回 (left, right)。
    fn pair(&self) -> (PathBuf, PathBuf) {
        let left = self.0.join("left");
        let right = self.0.join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        (left, right)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(root: &Path, rel: &str, content: &str) -> PathBuf {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, content).unwrap();
    p
}

fn set_mtime(path: &Path, unix_secs: i64) {
    fs::set_times(
        path,
        std::fs::FileTimes::new()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(unix_secs as u64)),
    )
    .unwrap();
}

fn read(root: &Path, rel: &str) -> String {
    fs::read_to_string(root.join(rel)).unwrap()
}

fn find<'a>(diffs: &'a [DiffEntry], rel: &str) -> Option<&'a DiffEntry> {
    diffs.iter().find(|d| d.rel_path == Path::new(rel))
}

fn kind_of(diffs: &[DiffEntry], rel: &str) -> DiffKind {
    find(diffs, rel)
        .unwrap_or_else(|| panic!("缺少条目 {rel}，现有: {diffs:?}"))
        .kind
}

fn run(
    left: &Path,
    right: &Path,
    mode: SyncMode,
    conflict: ConflictPolicy,
    delete: &DeletePolicy,
) -> SyncReport {
    let diffs = compare(left, right, &CompareOptions::default()).unwrap();
    let plan = plan(&diffs, mode, conflict);
    let cancel = AtomicBool::new(false);
    execute(&plan, left, right, delete, &cancel, |_| {})
}

// ---------------------------------------------------------------------------
// 比较分类
// ---------------------------------------------------------------------------

#[test]
fn compare_classification() {
    let tmp = TempDir::new("classify");
    let (left, right) = tmp.pair();

    write(&left, "only_left.txt", "L");
    write(&right, "only_right.txt", "R");
    let a = write(&left, "same.txt", "same");
    let b = write(&right, "same.txt", "same");
    set_mtime(&a, 1_700_000_000);
    set_mtime(&b, 1_700_000_001); // 容差 2 秒内
    let a = write(&left, "left_newer.txt", "new!");
    let b = write(&right, "left_newer.txt", "old");
    set_mtime(&a, 1_700_000_100);
    set_mtime(&b, 1_700_000_000);
    let a = write(&left, "right_newer.txt", "old");
    let b = write(&right, "right_newer.txt", "new!");
    set_mtime(&a, 1_700_000_000);
    set_mtime(&b, 1_700_000_100);
    // 同时间、不同大小 => Conflict
    let a = write(&left, "conflict.txt", "12345");
    let b = write(&right, "conflict.txt", "12");
    set_mtime(&a, 1_700_000_000);
    set_mtime(&b, 1_700_000_000);
    // 类型不一致
    write(&left, "mismatch", "file");
    fs::create_dir_all(right.join("mismatch")).unwrap();
    // 嵌套目录
    write(&left, "sub/deep.txt", "deep");

    let diffs = compare(&left, &right, &CompareOptions::default()).unwrap();
    assert_eq!(kind_of(&diffs, "only_left.txt"), DiffKind::OnlyLeft);
    assert_eq!(kind_of(&diffs, "only_right.txt"), DiffKind::OnlyRight);
    assert_eq!(kind_of(&diffs, "same.txt"), DiffKind::Same);
    assert_eq!(kind_of(&diffs, "left_newer.txt"), DiffKind::LeftNewer);
    assert_eq!(kind_of(&diffs, "right_newer.txt"), DiffKind::RightNewer);
    assert_eq!(kind_of(&diffs, "conflict.txt"), DiffKind::Conflict);
    assert_eq!(kind_of(&diffs, "mismatch"), DiffKind::TypeMismatch);
    assert_eq!(kind_of(&diffs, "sub"), DiffKind::OnlyLeft);
    assert!(find(&diffs, "sub").unwrap().is_dir);
    assert_eq!(kind_of(&diffs, "sub/deep.txt"), DiffKind::OnlyLeft);
    // 字段完整性
    let e = find(&diffs, "only_left.txt").unwrap();
    assert_eq!(e.left_size, Some(1));
    assert_eq!(e.right_size, None);
    assert!(e.left_mtime.is_some() && e.right_mtime.is_none());
}

#[test]
fn compare_missing_root_errors() {
    let tmp = TempDir::new("missing");
    let (left, _) = tmp.pair();
    assert!(compare(&left, &tmp.path().join("nope"), &CompareOptions::default()).is_err());
}

// ---------------------------------------------------------------------------
// 过滤通配
// ---------------------------------------------------------------------------

#[test]
fn glob_matching() {
    assert!(match_pattern("*.tmp", "a.tmp", false));
    assert!(match_pattern("*.tmp", "x/y/a.tmp", false));
    assert!(!match_pattern("*.tmp", "a.txt", false));
    assert!(match_pattern("node_modules/", "node_modules", true));
    assert!(!match_pattern("node_modules/", "node_modules", false));
    assert!(match_pattern("**/cache/**", "a/cache/b/c.txt", false));
    assert!(match_pattern("**/*.log", "a.log", false));
    assert!(match_pattern("**/*.log", "x/a.log", false));
    assert!(match_pattern("src/*.rs", "src/main.rs", false));
    assert!(!match_pattern("src/*.rs", "src/sub/main.rs", false));
    assert!(!match_pattern("src/*.rs", "other/src/main.rs", false));
    assert!(match_pattern("build/**", "build", true));
    assert!(match_pattern("build/**", "build/out.bin", false));
    assert!(match_pattern("?.txt", "a.txt", false));
    assert!(!match_pattern("?.txt", "ab.txt", false));
    assert!(match_pattern("**", "any/thing.txt", false));
}

#[test]
fn exclude_and_include_filters() {
    let tmp = TempDir::new("filter");
    let (left, right) = tmp.pair();
    write(&left, "keep.txt", "k");
    write(&left, "skip.tmp", "t");
    write(&left, "node_modules/pkg/index.js", "js");
    write(&left, "src/main.rs", "rs");
    write(&left, "src/readme.md", "md");

    let opts = CompareOptions {
        exclude: vec!["*.tmp".into(), "node_modules/".into()],
        ..Default::default()
    };
    let diffs = compare(&left, &right, &opts).unwrap();
    assert!(find(&diffs, "keep.txt").is_some());
    assert!(find(&diffs, "skip.tmp").is_none());
    assert!(find(&diffs, "node_modules").is_none());
    assert!(find(&diffs, "node_modules/pkg/index.js").is_none());

    let opts = CompareOptions {
        include: vec!["*.rs".into()],
        ..Default::default()
    };
    let diffs = compare(&left, &right, &opts).unwrap();
    assert!(find(&diffs, "src/main.rs").is_some());
    assert!(find(&diffs, "src").is_some(), "命中文件的祖先目录应保留");
    assert!(find(&diffs, "keep.txt").is_none());
    assert!(find(&diffs, "src/readme.md").is_none());
    assert!(
        find(&diffs, "node_modules").is_none(),
        "无命中后代的目录应剪掉"
    );
}

// ---------------------------------------------------------------------------
// 哈希比较
// ---------------------------------------------------------------------------

#[test]
fn hash_comparison() {
    let tmp = TempDir::new("hash");
    let (left, right) = tmp.pair();
    // 内容相同、时间差很大：哈希模式判 Same，普通模式判 LeftNewer
    let a = write(&left, "same_content.txt", "hello world");
    let b = write(&right, "same_content.txt", "hello world");
    set_mtime(&a, 1_700_001_000);
    set_mtime(&b, 1_700_000_000);
    // 同大小、同时间、内容不同：哈希模式判 Conflict，普通模式误判 Same
    let a = write(&left, "diff_content.txt", "AAAA");
    let b = write(&right, "diff_content.txt", "BBBB");
    set_mtime(&a, 1_700_000_000);
    set_mtime(&b, 1_700_000_000);

    let plain = compare(&left, &right, &CompareOptions::default()).unwrap();
    assert_eq!(kind_of(&plain, "same_content.txt"), DiffKind::LeftNewer);
    assert_eq!(kind_of(&plain, "diff_content.txt"), DiffKind::Same);

    let hashed = compare(
        &left,
        &right,
        &CompareOptions {
            use_hash: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(kind_of(&hashed, "same_content.txt"), DiffKind::Same);
    assert_eq!(kind_of(&hashed, "diff_content.txt"), DiffKind::Conflict);

    // hash_file 本身：相同内容相同哈希，不同内容不同哈希
    assert_eq!(
        hash_file(&left.join("same_content.txt")).unwrap(),
        hash_file(&right.join("same_content.txt")).unwrap()
    );
    assert_ne!(
        hash_file(&left.join("diff_content.txt")).unwrap(),
        hash_file(&right.join("diff_content.txt")).unwrap()
    );
}

// ---------------------------------------------------------------------------
// 三种模式执行
// ---------------------------------------------------------------------------

fn setup_both_sides(left: &Path, right: &Path) {
    write(left, "only_left.txt", "L");
    write(right, "only_right.txt", "R");
    let a = write(left, "left_newer.txt", "left-new");
    let b = write(right, "left_newer.txt", "old");
    set_mtime(&a, 1_700_000_100);
    set_mtime(&b, 1_700_000_000);
    let a = write(left, "right_newer.txt", "old");
    let b = write(right, "right_newer.txt", "right-new");
    set_mtime(&a, 1_700_000_000);
    set_mtime(&b, 1_700_000_100);
}

#[test]
fn two_way_sync() {
    let tmp = TempDir::new("twoway");
    let (left, right) = tmp.pair();
    setup_both_sides(&left, &right);
    let report = run(
        &left,
        &right,
        SyncMode::TwoWay,
        ConflictPolicy::ReportOnly,
        &DeletePolicy::Permanent,
    );
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(report.copied, 4);
    assert_eq!(report.deleted, 0);
    assert_eq!(read(&right, "only_left.txt"), "L");
    assert_eq!(read(&left, "only_right.txt"), "R");
    assert_eq!(read(&right, "left_newer.txt"), "left-new");
    assert_eq!(read(&left, "right_newer.txt"), "right-new");
    // 同步后再次比较应全部 Same
    let diffs = compare(&left, &right, &CompareOptions::default()).unwrap();
    assert!(diffs.iter().all(|d| d.kind == DiffKind::Same), "{diffs:?}");
}

#[test]
fn mirror_sync_deletes_extra_and_overwrites_right_newer() {
    let tmp = TempDir::new("mirror");
    let (left, right) = tmp.pair();
    setup_both_sides(&left, &right);
    write(&right, "extra_dir/inner.txt", "x");
    let backup = tmp.path().join("backup");
    let report = run(
        &left,
        &right,
        SyncMode::Mirror,
        ConflictPolicy::ReportOnly,
        &DeletePolicy::Backup(backup.clone()),
    );
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(read(&right, "only_left.txt"), "L");
    assert_eq!(read(&right, "left_newer.txt"), "left-new");
    assert_eq!(
        read(&right, "right_newer.txt"),
        "old",
        "镜像以左为准覆盖右新"
    );
    assert!(!right.join("only_right.txt").exists(), "右侧多余文件应删除");
    assert!(!right.join("extra_dir").exists(), "右侧多余目录应删除");
    assert!(report.deleted >= 3);
    // 左侧不被镜像改动
    assert!(!left.join("only_right.txt").exists());
    assert_eq!(read(&left, "right_newer.txt"), "old");
}

#[test]
fn update_sync_keeps_extra_and_right_newer() {
    let tmp = TempDir::new("update");
    let (left, right) = tmp.pair();
    setup_both_sides(&left, &right);
    let report = run(
        &left,
        &right,
        SyncMode::Update,
        ConflictPolicy::ReportOnly,
        &DeletePolicy::Permanent,
    );
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(report.copied, 2, "只复制 only_left 与 left_newer");
    assert_eq!(report.deleted, 0);
    assert_eq!(read(&right, "only_left.txt"), "L");
    assert_eq!(read(&right, "left_newer.txt"), "left-new");
    assert_eq!(read(&right, "only_right.txt"), "R", "不删右侧多余");
    assert_eq!(read(&right, "right_newer.txt"), "right-new", "右新不覆盖");
    assert!(!left.join("only_right.txt").exists(), "更新模式不回复制");
}

#[test]
fn nested_dirs_created_and_mtime_preserved() {
    let tmp = TempDir::new("nested");
    let (left, right) = tmp.pair();
    let a = write(&left, "a/b/c.txt", "deep-content");
    set_mtime(&a, 1_600_000_000);
    let report = run(
        &left,
        &right,
        SyncMode::TwoWay,
        ConflictPolicy::Skip,
        &DeletePolicy::Permanent,
    );
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(report.created_dirs, 2);
    assert_eq!(report.bytes_copied, "deep-content".len() as u64);
    let md = fs::metadata(right.join("a/b/c.txt")).unwrap();
    let secs = md
        .modified()
        .unwrap()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert_eq!(secs, 1_600_000_000, "复制应保留 mtime");
    // 不留临时文件
    let names: Vec<_> = fs::read_dir(right.join("a/b"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["c.txt".to_string()]);
}

// ---------------------------------------------------------------------------
// 冲突策略
// ---------------------------------------------------------------------------

#[test]
fn conflict_policies() {
    // 同时间不同内容 => Conflict（哈希模式）
    for (policy, expect_left, expect_right, expect_conflicts, expect_skipped) in [
        (ConflictPolicy::ReportOnly, "AAAA", "BBBB", 1, 0),
        (ConflictPolicy::Skip, "AAAA", "BBBB", 0, 1),
        // 时间完全相同，KeepNewer 也无法判断 => 报告冲突
        (ConflictPolicy::KeepNewer, "AAAA", "BBBB", 1, 0),
    ] {
        let tmp = TempDir::new("conflict");
        let (left, right) = tmp.pair();
        let a = write(&left, "f.txt", "AAAA");
        let b = write(&right, "f.txt", "BBBB");
        set_mtime(&a, 1_700_000_000);
        set_mtime(&b, 1_700_000_000);
        let opts = CompareOptions {
            use_hash: true,
            ..Default::default()
        };
        let diffs = compare(&left, &right, &opts).unwrap();
        let plan = plan(&diffs, SyncMode::TwoWay, policy);
        let report = execute(
            &plan,
            &left,
            &right,
            &DeletePolicy::Permanent,
            &AtomicBool::new(false),
            |_| {},
        );
        assert_eq!(read(&left, "f.txt"), expect_left, "{policy:?}");
        assert_eq!(read(&right, "f.txt"), expect_right, "{policy:?}");
        assert_eq!(report.conflicts, expect_conflicts, "{policy:?}");
        assert_eq!(report.skipped, expect_skipped, "{policy:?}");
        assert_eq!(report.copied, 0, "{policy:?}");
    }
}

#[test]
fn conflict_keep_newer_picks_later_mtime_within_tolerance() {
    // 时间差 1 秒（容差内）但大小不同 => Conflict；KeepNewer 应选左（晚 1 秒）。
    let tmp = TempDir::new("keepnewer");
    let (left, right) = tmp.pair();
    let a = write(&left, "f.txt", "left-content");
    let b = write(&right, "f.txt", "right");
    set_mtime(&a, 1_700_000_001);
    set_mtime(&b, 1_700_000_000);
    let diffs = compare(&left, &right, &CompareOptions::default()).unwrap();
    assert_eq!(kind_of(&diffs, "f.txt"), DiffKind::Conflict);
    let plan = plan(&diffs, SyncMode::TwoWay, ConflictPolicy::KeepNewer);
    let report = execute(
        &plan,
        &left,
        &right,
        &DeletePolicy::Permanent,
        &AtomicBool::new(false),
        |_| {},
    );
    assert_eq!(report.copied, 1);
    assert_eq!(read(&right, "f.txt"), "left-content");
}

// ---------------------------------------------------------------------------
// 备份删除 / 永久删除
// ---------------------------------------------------------------------------

#[test]
fn backup_delete_preserves_content_with_relative_path() {
    let tmp = TempDir::new("backup");
    let (left, right) = tmp.pair();
    write(&left, "keep.txt", "k");
    write(&right, "keep.txt", "k");
    write(&right, "gone/sub.txt", "precious");
    let backup = tmp.path().join("backup");
    let report = run(
        &left,
        &right,
        SyncMode::Mirror,
        ConflictPolicy::Skip,
        &DeletePolicy::Backup(backup.clone()),
    );
    assert!(report.failures.is_empty(), "{report:?}");
    assert!(!right.join("gone").exists());
    // 备份结构: <backup>/<时间戳>/right/gone/sub.txt
    let stamps: Vec<_> = fs::read_dir(&backup).unwrap().collect();
    assert_eq!(stamps.len(), 1, "整批删除共用一个时间戳目录");
    let stamp_dir = stamps[0].as_ref().unwrap().path();
    let backed = stamp_dir.join("right/gone/sub.txt");
    assert_eq!(fs::read_to_string(&backed).unwrap(), "precious");
}

#[test]
fn permanent_delete() {
    let tmp = TempDir::new("permanent");
    let (left, right) = tmp.pair();
    write(&right, "extra.txt", "x");
    let report = run(
        &left,
        &right,
        SyncMode::Mirror,
        ConflictPolicy::Skip,
        &DeletePolicy::Permanent,
    );
    assert_eq!(report.deleted, 1);
    assert!(!right.join("extra.txt").exists());
}

// ---------------------------------------------------------------------------
// 取消 / 失败报告 / 进度
// ---------------------------------------------------------------------------

#[test]
fn cancel_before_start_and_midway() {
    let tmp = TempDir::new("cancel");
    let (left, right) = tmp.pair();
    for i in 0..5 {
        write(&left, &format!("f{i}.txt"), "data");
    }
    let diffs = compare(&left, &right, &CompareOptions::default()).unwrap();
    let plan = plan(&diffs, SyncMode::TwoWay, ConflictPolicy::Skip);
    assert_eq!(plan.len(), 5);

    // 预先取消：什么都不做
    let cancel = AtomicBool::new(true);
    let report = execute(
        &plan,
        &left,
        &right,
        &DeletePolicy::Permanent,
        &cancel,
        |_| {},
    );
    assert!(report.cancelled);
    assert_eq!(report.copied, 0);
    assert!(!right.join("f0.txt").exists());

    // 中途取消：进度回调里在第 2 项后置位
    let cancel = AtomicBool::new(false);
    let report = execute(
        &plan,
        &left,
        &right,
        &DeletePolicy::Permanent,
        &cancel,
        |p| {
            if p.done >= 2 {
                cancel.store(true, Ordering::Relaxed);
            }
        },
    );
    assert!(report.cancelled);
    assert!(report.copied >= 1 && report.copied < 5, "{report:?}");
}

#[test]
fn failure_is_reported_and_others_continue() {
    let tmp = TempDir::new("failure");
    let (left, right) = tmp.pair();
    write(&left, "good.txt", "good");
    write(&left, "vanish.txt", "bye");
    let diffs = compare(&left, &right, &CompareOptions::default()).unwrap();
    let plan = plan(&diffs, SyncMode::TwoWay, ConflictPolicy::Skip);
    // 计划生成后源文件消失
    fs::remove_file(left.join("vanish.txt")).unwrap();
    let report = execute(
        &plan,
        &left,
        &right,
        &DeletePolicy::Permanent,
        &AtomicBool::new(false),
        |_| {},
    );
    assert_eq!(report.copied, 1, "其余项应继续执行");
    assert_eq!(read(&right, "good.txt"), "good");
    assert_eq!(report.failures.len(), 1);
    assert_eq!(report.failures[0].0, PathBuf::from("vanish.txt"));
    assert!(!report.failures[0].1.is_empty());
}

#[test]
fn progress_reports_done_and_total() {
    let tmp = TempDir::new("progress");
    let (left, right) = tmp.pair();
    write(&left, "a.txt", "a");
    write(&left, "b.txt", "b");
    let diffs = compare(&left, &right, &CompareOptions::default()).unwrap();
    let plan = plan(&diffs, SyncMode::TwoWay, ConflictPolicy::Skip);
    let mut seen: Vec<(usize, usize)> = Vec::new();
    let report = execute(
        &plan,
        &left,
        &right,
        &DeletePolicy::Permanent,
        &AtomicBool::new(false),
        |p| seen.push((p.done, p.total)),
    );
    assert_eq!(report.copied, 2);
    assert_eq!(seen.last(), Some(&(2, 2)), "最后一次回调 done 应等于 total");
    assert!(seen.iter().all(|&(_, total)| total == 2));
}

#[test]
fn path_traversal_plan_is_rejected() {
    let tmp = TempDir::new("traversal");
    let (left, right) = tmp.pair();
    write(&left, "evil.txt", "evil");
    let plan = vec![PlannedAction {
        rel_path: PathBuf::from("../evil.txt"),
        action: Action::CopyLeftToRight,
        is_dir: false,
        size: 4,
    }];
    let report = execute(
        &plan,
        &left,
        &right,
        &DeletePolicy::Permanent,
        &AtomicBool::new(false),
        |_| {},
    );
    assert_eq!(report.copied, 0);
    assert_eq!(report.failures.len(), 1);
    assert!(!tmp.path().join("evil.txt").exists(), "不能写到根目录之外");
}

// ---------------------------------------------------------------------------
// 大小写冲突 / 符号链接（Unix）
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn case_conflict_detected_and_not_synced() {
    let tmp = TempDir::new("case");
    let (left, right) = tmp.pair();
    write(&left, "Foo.txt", "upper");
    write(&left, "foo.txt", "lower");
    write(&left, "normal.txt", "n");
    let diffs = compare(&left, &right, &CompareOptions::default()).unwrap();
    assert_eq!(kind_of(&diffs, "Foo.txt"), DiffKind::CaseConflict);
    assert_eq!(kind_of(&diffs, "foo.txt"), DiffKind::CaseConflict);
    assert_eq!(kind_of(&diffs, "normal.txt"), DiffKind::OnlyLeft);
    let report = run(
        &left,
        &right,
        SyncMode::TwoWay,
        ConflictPolicy::KeepNewer,
        &DeletePolicy::Permanent,
    );
    assert_eq!(report.conflicts, 2);
    assert_eq!(read(&right, "normal.txt"), "n");
    assert!(!right.join("Foo.txt").exists() && !right.join("foo.txt").exists());
}

#[cfg(unix)]
#[test]
fn symlinks_not_followed_or_copied() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new("symlink");
    let (left, right) = tmp.pair();
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    write(&outside, "secret.txt", "secret");
    symlink(&outside, left.join("link_dir")).unwrap();
    symlink(outside.join("secret.txt"), left.join("link_file")).unwrap();
    write(&left, "real.txt", "real");

    let diffs = compare(&left, &right, &CompareOptions::default()).unwrap();
    assert_eq!(kind_of(&diffs, "link_dir"), DiffKind::OnlyLeft);
    assert_eq!(
        find(&diffs, "link_dir").unwrap().left_kind,
        Some(EntryKind::Symlink)
    );
    assert!(
        find(&diffs, "link_dir/secret.txt").is_none(),
        "不能穿越符号链接目录"
    );

    let report = run(
        &left,
        &right,
        SyncMode::TwoWay,
        ConflictPolicy::Skip,
        &DeletePolicy::Permanent,
    );
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(read(&right, "real.txt"), "real");
    assert!(!right.join("link_dir").exists(), "符号链接不复制");
    assert!(!right.join("link_file").exists());
    assert_eq!(read(&outside, "secret.txt"), "secret", "链接目标不受影响");
}

#[cfg(unix)]
#[test]
fn mirror_delete_symlink_itself_not_target() {
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new("dellink");
    let (left, right) = tmp.pair();
    let outside_file = write(tmp.path(), "outside.txt", "keep-me");
    symlink(&outside_file, right.join("stale_link")).unwrap();
    let backup = tmp.path().join("backup");
    let report = run(
        &left,
        &right,
        SyncMode::Mirror,
        ConflictPolicy::Skip,
        &DeletePolicy::Backup(backup),
    );
    assert!(report.failures.is_empty(), "{report:?}");
    assert!(fs::symlink_metadata(right.join("stale_link")).is_err());
    assert_eq!(fs::read_to_string(&outside_file).unwrap(), "keep-me");
}

#[test]
fn versioned_backup_prunes_old_versions() {
    use crate::backup::list_versions;

    let tmp = TempDir::new("versioned-backup");
    let (left, right) = tmp.pair();
    let backup = tmp.path().join("backup");

    // 预先造 3 个旧版本目录 + 一个非版本目录
    for name in ["20260101-000000Z", "20260102-000000Z", "20260103-000000Z"] {
        let d = backup.join(name);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("old.txt"), "old").unwrap();
    }
    let notes = backup.join("user-notes");
    fs::create_dir_all(&notes).unwrap();
    fs::write(notes.join("keep.txt"), "keep").unwrap();

    // 镜像同步产生一个额外文件，右侧多余文件删除并进入新版本备份
    write(&right, "extra.txt", "extra");
    let report = run(
        &left,
        &right,
        SyncMode::Mirror,
        ConflictPolicy::Skip,
        &DeletePolicy::VersionedBackup {
            base: backup.clone(),
            retention_days: None,
            max_versions: Some(2),
        },
    );
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(report.deleted, 1);
    let versions = list_versions(&backup).unwrap();
    assert_eq!(versions.len(), 2, "仅保留最新 2 份");
    assert_eq!(report.pruned_versions, 2);
    assert!(notes.join("keep.txt").is_file(), "非备份目录不受影响");
}
