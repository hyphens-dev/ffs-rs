//! 文件同步引擎：比较（compare）→ 计划（plan）→ 执行（execute）。
//!
//! 独立实现，不依赖 GUI。界面层典型用法：
//! ```ignore
//! let diffs = engine::compare(&left, &right, &options)?;
//! let plan = engine::plan(&diffs, SyncMode::TwoWay, ConflictPolicy::ReportOnly);
//! let report = engine::execute(&plan, &left, &right, &delete_policy, &cancel, |p| { /* 更新进度条 */ });
//! ```
//!
//! 约定与安全边界：
//! - 不跟随符号链接：链接只作为条目记录，执行时不复制、不穿越其指向的目录。
//! - 删除默认应走 [`DeletePolicy::Backup`]（备份目录请放在同步根目录之外，
//!   否则备份本身会被下一次比较扫到）；[`DeletePolicy::Permanent`] 需界面显式选择。
//! - 复制先写同目录临时文件再重命名，避免中断留下半成品；临时文件带
//!   `.ffs-rs-tmp-` 标记，比较时自动忽略。
//! - 执行前校验相对路径不含 `..`、祖先目录不是符号链接，防止穿越出根目录。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::fs::FileTimes;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 同步模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    /// 双向：两侧互补，新文件覆盖旧文件。
    TwoWay,
    /// 镜像：以左侧为准，右侧多余文件删除，右侧较新也用左侧覆盖。
    Mirror,
    /// 更新：左 → 右复制新增/更新，不删除右侧多余文件，右侧较新时跳过。
    Update,
}

/// 两侧内容冲突（无法仅凭时间判断新旧）时的处理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictPolicy {
    /// 保留修改时间较新的一侧；时间完全相同时仍报告为冲突、不执行。
    KeepNewer,
    /// 跳过冲突项。
    Skip,
    /// 只报告冲突，不执行（界面可让用户逐项决定后重新生成计划）。
    ReportOnly,
}

/// 删除策略。
#[allow(dead_code)] // 引擎为通用 API，部分变体当前界面未开放（如 Windows 回收站）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeletePolicy {
    /// 移到备份目录：`<备份根>/<时间戳UTC>/left|right/<相对路径>`，不覆盖已有备份。
    Backup(PathBuf),
    /// 版本化备份删除：同 Backup，但整批执行后按保留天数/份数清理旧版本。
    VersionedBackup {
        base: PathBuf,
        retention_days: Option<u64>,
        max_versions: Option<usize>,
    },
    /// 移到系统回收站。Linux（XDG Trash）/ macOS（~/.Trash）已实现；
    /// Windows 未实现，执行时逐项报错，建议改用 Backup。
    RecycleBin,
    /// 直接永久删除。默认不要用，仅在用户显式选择时使用。
    Permanent,
}

/// 比较选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareOptions {
    /// 是否计算内容哈希。开启后：哈希相同判 Same（即使时间不同）；
    /// 哈希不同且时间在容差内判 Conflict，时间差超容差按新旧判。
    pub use_hash: bool,
    /// 包含通配，空表示全部包含。目录始终遍历，最终只保留命中的文件
    /// 及其祖先目录条目。
    pub include: Vec<String>,
    /// 排除通配，命中目录时整棵子树剪掉。
    pub exclude: Vec<String>,
    /// 修改时间容差（秒）。默认 2，兼容 FAT 等粗粒度文件系统。
    pub time_tolerance_secs: u64,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self {
            use_hash: false,
            include: Vec::new(),
            exclude: Vec::new(),
            time_tolerance_secs: 2,
        }
    }
}

/// 条目类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    /// FIFO、设备、socket 等特殊文件，不参与同步。
    Other,
}

/// 差异分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    OnlyLeft,
    OnlyRight,
    LeftNewer,
    RightNewer,
    /// 两侧都改过/无法判断新旧（如同时间不同内容）。
    Conflict,
    Same,
    /// 一侧是文件、另一侧是目录（或符号链接与普通条目相对）。
    TypeMismatch,
    /// 同目录下存在仅大小写不同的名字，在大小写不敏感文件系统上会互相覆盖。
    CaseConflict,
}

/// 一条差异记录。`rel_path` 相对同步根目录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEntry {
    pub rel_path: PathBuf,
    pub kind: DiffKind,
    pub left_size: Option<u64>,
    pub right_size: Option<u64>,
    pub left_mtime: Option<SystemTime>,
    pub right_mtime: Option<SystemTime>,
    pub is_dir: bool,
    pub left_kind: Option<EntryKind>,
    pub right_kind: Option<EntryKind>,
    /// 补充说明，如符号链接、大小写冲突的对象。
    pub note: Option<String>,
}

/// 计划中的单个动作。
#[allow(dead_code)] // DeleteLeft 供双向镜像等通用计划使用，当前界面仅镜像删除右侧
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    CopyLeftToRight,
    CopyRightToLeft,
    DeleteLeft,
    DeleteRight,
    CreateDirLeft,
    CreateDirRight,
    Skip { reason: String },
    Conflict { reason: String },
}

/// 一条计划。`size` 为待复制字节数（删除/建目录为 0），供界面估算总量。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedAction {
    pub rel_path: PathBuf,
    pub action: Action,
    pub is_dir: bool,
    pub size: u64,
}

impl PlannedAction {
    /// 中文动作描述，供进度与日志显示。
    pub fn describe(&self) -> String {
        let p = self.rel_path.display();
        match &self.action {
            Action::CopyLeftToRight => format!("复制 左→右 {p}"),
            Action::CopyRightToLeft => format!("复制 右→左 {p}"),
            Action::DeleteLeft => format!("删除左侧 {p}"),
            Action::DeleteRight => format!("删除右侧 {p}"),
            Action::CreateDirLeft => format!("创建左侧目录 {p}"),
            Action::CreateDirRight => format!("创建右侧目录 {p}"),
            Action::Skip { reason } => format!("跳过 {p}（{reason}）"),
            Action::Conflict { reason } => format!("冲突 {p}（{reason}）"),
        }
    }
}

/// 执行进度。execute 在每项执行前回调一次（`done` 为已完成数），
/// 全部结束后（包括取消时）再回调一次，`done` 为实际完成数、`current` 为空。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
    pub current: PathBuf,
    pub action_desc: String,
}

/// 执行结果汇总。单项失败只记录在 `failures`，不中断其余项。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub copied: usize,
    pub deleted: usize,
    pub created_dirs: usize,
    pub skipped: usize,
    pub conflicts: usize,
    /// (相对路径, 错误说明)
    pub failures: Vec<(PathBuf, String)>,
    pub cancelled: bool,
    pub bytes_copied: u64,
    /// 版本化备份策略自动清理的旧版本数。
    pub pruned_versions: usize,
}

// ---------------------------------------------------------------------------
// 比较
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct Meta {
    pub(crate) kind: EntryKind,
    pub(crate) size: Option<u64>,
    pub(crate) mtime: Option<SystemTime>,
}

/// 递归比较左右两个目录，返回按相对路径排序的差异列表（含 Same 项，
/// 界面可自行过滤）。根目录不存在/不是目录时返回 Err；
/// 子目录读取失败也返回 Err（带路径说明）。
///
/// 通配语法（自实现简单 glob）：
/// - `*.tmp`：不含 `/` 的模式匹配任意层级的同名文件/目录名，`*`/`?` 不跨 `/`。
/// - `node_modules/`：以 `/` 结尾表示目录，命中后整棵子树排除。
/// - `src/*.log`：含 `/` 的模式从根目录起匹配整条相对路径。
/// - `**/*.tmp`、`build/**`、`**/cache/**`：`**` 匹配零或多层目录；
///   `build/**` 同时命中 `build` 目录本身。
pub fn compare(left: &Path, right: &Path, options: &CompareOptions) -> io::Result<Vec<DiffEntry>> {
    check_root(left, "左侧")?;
    check_root(right, "右侧")?;
    let left_map = collect_side(left, options)?;
    let right_map = collect_side(right, options)?;

    let mut keys: Vec<&PathBuf> = left_map.keys().chain(right_map.keys()).collect();
    keys.sort();
    keys.dedup();

    let mut diffs = Vec::with_capacity(keys.len());
    for rel in keys {
        let l = left_map.get(rel);
        let r = right_map.get(rel);
        diffs.push(classify(left, right, rel, l, r, options)?);
    }

    mark_case_conflicts(&mut diffs);
    prune_included_dirs(&mut diffs, options);
    Ok(diffs)
}

fn check_root(root: &Path, side: &str) -> io::Result<()> {
    // 根目录本身允许是指向目录的符号链接（用户在界面里选的），只校验最终是目录。
    let md = fs::metadata(root)
        .map_err(|e| io::Error::new(e.kind(), format!("{side}根目录 {}: {e}", root.display())))?;
    if !md.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{side}根目录不是目录: {}", root.display()),
        ));
    }
    Ok(())
}

/// 遍历一侧，收集 rel_path -> Meta。不跟随符号链接。
pub(crate) fn collect_side(
    root: &Path,
    options: &CompareOptions,
) -> io::Result<BTreeMap<PathBuf, Meta>> {
    let mut map = BTreeMap::new();
    let mut stack: Vec<PathBuf> = vec![PathBuf::new()];
    while let Some(rel_dir) = stack.pop() {
        let abs_dir = root.join(&rel_dir);
        let rd = fs::read_dir(&abs_dir).map_err(|e| {
            io::Error::new(e.kind(), format!("读取目录 {}: {e}", abs_dir.display()))
        })?;
        let mut entries: Vec<_> = rd.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            // 自己复制时留下的临时文件不参与同步。
            if name.to_string_lossy().contains(".ffs-rs-tmp-") {
                continue;
            }
            let rel = rel_dir.join(&name);
            let md = fs::symlink_metadata(entry.path())?;
            let kind = if md.file_type().is_symlink() {
                EntryKind::Symlink
            } else if md.is_dir() {
                EntryKind::Dir
            } else if md.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            };
            let is_dir = kind == EntryKind::Dir;
            if is_excluded(&rel, is_dir, options) {
                continue; // 目录命中排除则不入栈，整棵剪掉
            }
            if is_dir {
                stack.push(rel.clone());
            } else if !options.include.is_empty() && !is_included(&rel, false, options) {
                continue; // 文件不命中包含模式则不记录；目录先记录、后剪枝
            }
            map.insert(
                rel,
                Meta {
                    kind,
                    size: if kind == EntryKind::File {
                        Some(md.len())
                    } else {
                        None
                    },
                    mtime: md.modified().ok(),
                },
            );
        }
    }
    Ok(map)
}

pub(crate) fn classify(
    left: &Path,
    right: &Path,
    rel: &Path,
    l: Option<&Meta>,
    r: Option<&Meta>,
    options: &CompareOptions,
) -> io::Result<DiffEntry> {
    let mut entry = DiffEntry {
        rel_path: rel.to_path_buf(),
        kind: DiffKind::Same,
        left_size: l.and_then(|m| m.size),
        right_size: r.and_then(|m| m.size),
        left_mtime: l.and_then(|m| m.mtime),
        right_mtime: r.and_then(|m| m.mtime),
        is_dir: matches!(l.map(|m| m.kind), Some(EntryKind::Dir))
            || matches!(r.map(|m| m.kind), Some(EntryKind::Dir)),
        left_kind: l.map(|m| m.kind),
        right_kind: r.map(|m| m.kind),
        note: None,
    };

    let (l, r) = match (l, r) {
        (Some(l), None) => {
            entry.kind = DiffKind::OnlyLeft;
            if l.kind == EntryKind::Symlink {
                entry.note = Some("符号链接，不复制".into());
            }
            return Ok(entry);
        }
        (None, Some(r)) => {
            entry.kind = DiffKind::OnlyRight;
            if r.kind == EntryKind::Symlink {
                entry.note = Some("符号链接，不复制".into());
            }
            return Ok(entry);
        }
        (Some(l), Some(r)) => (l, r),
        (None, None) => unreachable!("keys 来自两侧并集"),
    };

    if l.kind != r.kind {
        entry.kind = DiffKind::TypeMismatch;
        entry.note = Some(format!("类型不同：左 {:?}，右 {:?}", l.kind, r.kind));
        return Ok(entry);
    }

    match l.kind {
        EntryKind::Dir => entry.kind = DiffKind::Same, // 目录只比存在性，不比时间
        EntryKind::Symlink => {
            let lt = fs::read_link(left.join(rel)).ok();
            let rt = fs::read_link(right.join(rel)).ok();
            entry.kind = if lt.is_some() && lt == rt {
                DiffKind::Same
            } else {
                DiffKind::Conflict
            };
            entry.note = Some("符号链接，不复制".into());
        }
        EntryKind::Other => {
            entry.kind = DiffKind::Conflict;
            entry.note = Some("特殊文件，不参与同步".into());
        }
        EntryKind::File => {
            entry.kind = classify_files(left, right, rel, l, r, options)?;
        }
    }
    Ok(entry)
}

fn classify_files(
    left: &Path,
    right: &Path,
    rel: &Path,
    l: &Meta,
    r: &Meta,
    options: &CompareOptions,
) -> io::Result<DiffKind> {
    let tol = Duration::from_secs(options.time_tolerance_secs);
    let time_cmp = compare_mtime(l.mtime, r.mtime, tol); // Some(true)=左新, Some(false)=右新, None=容差内

    if options.use_hash {
        // 大小不同则哈希必然不同，省一次读文件。
        let same_content =
            l.size == r.size && hash_file(&left.join(rel))? == hash_file(&right.join(rel))?;
        if same_content {
            return Ok(DiffKind::Same); // 内容相同，即使时间不同
        }
        return Ok(match time_cmp {
            Some(true) => DiffKind::LeftNewer,
            Some(false) => DiffKind::RightNewer,
            None => DiffKind::Conflict, // 同时间（容差内）但内容不同
        });
    }

    if l.size == r.size && time_cmp.is_none() {
        return Ok(DiffKind::Same);
    }
    Ok(match time_cmp {
        Some(true) => DiffKind::LeftNewer,
        Some(false) => DiffKind::RightNewer,
        // 大小不同但时间在容差内：无法判断谁新。
        None => DiffKind::Conflict,
    })
}

/// 返回 Some(true)=左较新，Some(false)=右较新，None=差在容差内或时间缺失。
pub(crate) fn compare_mtime(
    l: Option<SystemTime>,
    r: Option<SystemTime>,
    tol: Duration,
) -> Option<bool> {
    let (l, r) = (l?, r?);
    if let Ok(d) = l.duration_since(r) {
        if d > tol {
            return Some(true);
        }
    }
    if let Ok(d) = r.duration_since(l) {
        if d > tol {
            return Some(false);
        }
    }
    None
}

/// 同目录仅大小写不同的名字（两侧并集上判断）标记为 CaseConflict。
pub(crate) fn mark_case_conflicts(diffs: &mut [DiffEntry]) {
    let mut groups: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for d in diffs.iter() {
        groups
            .entry(rel_to_slash(&d.rel_path).to_lowercase())
            .or_default()
            .push(d.rel_path.clone());
    }
    let conflicted: HashSet<PathBuf> = groups
        .into_values()
        .filter(|paths| paths.len() > 1)
        .flatten()
        .collect();
    if conflicted.is_empty() {
        return;
    }
    for d in diffs.iter_mut() {
        if conflicted.contains(&d.rel_path) {
            d.kind = DiffKind::CaseConflict;
            d.note = Some("同目录存在仅大小写不同的名字".into());
        }
    }
}

/// 有包含模式时，剪掉既不命中、又没有命中后代的目录条目。
pub(crate) fn prune_included_dirs(diffs: &mut Vec<DiffEntry>, options: &CompareOptions) {
    if options.include.is_empty() {
        return;
    }
    let kept_files: Vec<PathBuf> = diffs
        .iter()
        .filter(|d| !d.is_dir)
        .map(|d| d.rel_path.clone())
        .collect();
    diffs.retain(|d| {
        !d.is_dir
            || matches!(d.kind, DiffKind::TypeMismatch | DiffKind::CaseConflict)
            || is_included(&d.rel_path, true, options)
            || kept_files.iter().any(|f| f.starts_with(&d.rel_path))
    });
}

// ---------------------------------------------------------------------------
// 通配匹配（简单 glob 自实现）
// ---------------------------------------------------------------------------

fn rel_to_slash(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

pub(crate) fn is_excluded(rel: &Path, is_dir: bool, options: &CompareOptions) -> bool {
    let s = rel_to_slash(rel);
    options.exclude.iter().any(|p| match_pattern(p, &s, is_dir))
}

pub(crate) fn is_included(rel: &Path, is_dir: bool, options: &CompareOptions) -> bool {
    let s = rel_to_slash(rel);
    options.include.iter().any(|p| match_pattern(p, &s, is_dir))
}

/// 单个通配模式是否命中相对路径（`/` 分隔）。语义见 [`compare`] 文档。
pub fn match_pattern(pattern: &str, rel_slash_path: &str, is_dir: bool) -> bool {
    let mut pat = pattern.replace('\\', "/");
    while let Some(rest) = pat.strip_prefix("./") {
        pat = rest.to_string();
    }
    let pat = pat.trim_start_matches('/').to_string();
    if pat.is_empty() {
        return false;
    }
    let dir_only = pat.ends_with('/');
    let pat = pat.trim_end_matches('/').to_string();
    if pat.is_empty() {
        return false;
    }
    // `build/**` 同时命中 build 本身，便于排除时整棵剪掉。
    if let Some(base) = pat.strip_suffix("/**") {
        if match_pattern(base, rel_slash_path, is_dir) {
            return true;
        }
    }
    if !pat.contains('/') {
        if dir_only && !is_dir {
            return false;
        }
        let base = rel_slash_path.rsplit('/').next().unwrap_or(rel_slash_path);
        return segment_match(&pat, base);
    }
    let pat_segs: Vec<&str> = pat.split('/').collect();
    let path_segs: Vec<&str> = rel_slash_path.split('/').collect();
    if path_match(&pat_segs, &path_segs) {
        return !dir_only || is_dir;
    }
    // 目录模式命中祖先目录时，其下文件也算命中（如排除 `a/b/`）。
    if dir_only {
        for i in 1..path_segs.len() {
            if path_match(&pat_segs, &path_segs[..i]) {
                return true;
            }
        }
    }
    false
}

/// 路径分段匹配，`**` 匹配零或多段，其余段内 `*`/`?` 不跨段。
fn path_match(pat: &[&str], path: &[&str]) -> bool {
    if pat.is_empty() {
        return path.is_empty();
    }
    if pat[0] == "**" {
        // ** 吃掉 0..=n 段
        return (0..=path.len()).any(|i| path_match(&pat[1..], &path[i..]));
    }
    if path.is_empty() {
        return false;
    }
    segment_match(pat[0], path[0]) && path_match(&pat[1..], &path[1..])
}

/// 单段通配：`*` 任意长，`?` 单个字符（按 Unicode 字符计）。
fn segment_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    // 经典双指针贪心回溯
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

// ---------------------------------------------------------------------------
// 内容哈希（自实现快速非加密哈希，不引依赖）
// ---------------------------------------------------------------------------

/// 流式内容哈希（FNV-1a 变体，按 8 字节分块混合，splitmix64 收尾）。
/// 非加密哈希，仅用于判断内容是否相同，理论上存在碰撞可能。
pub(crate) struct ContentHasher {
    hash: u64,
    len: u64,
}

impl ContentHasher {
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    pub(crate) fn new() -> Self {
        Self {
            hash: 0xcbf2_9ce4_8422_2325,
            len: 0,
        }
    }

    #[allow(clippy::chunks_exact_to_as_chunks)]
    pub(crate) fn update(&mut self, data: &[u8]) {
        self.len += data.len() as u64;
        let mut chunks = data.chunks_exact(8);
        for c in &mut chunks {
            self.hash ^= u64::from_le_bytes(c.try_into().expect("8 字节"));
            self.hash = self.hash.wrapping_mul(Self::PRIME).rotate_left(13);
        }
        for &b in chunks.remainder() {
            self.hash ^= b as u64;
            self.hash = self.hash.wrapping_mul(Self::PRIME);
        }
    }

    pub(crate) fn finish(self) -> u64 {
        let mut z = self.hash ^ self.len.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

#[allow(clippy::chunks_exact_to_as_chunks)] // as_chunks 尚未稳定，保持 stable 兼容
pub fn hash_file(path: &Path) -> io::Result<u64> {
    let mut file = fs::File::open(path)
        .map_err(|e| io::Error::new(e.kind(), format!("打开 {}: {e}", path.display())))?;
    let mut hasher = ContentHasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finish())
}

// ---------------------------------------------------------------------------
// 计划
// ---------------------------------------------------------------------------

/// 按同步模式与冲突策略把差异转成计划。Same 项不产生动作。
/// 计划已排序：先建目录（浅到深），再复制，再删除（深到浅，保证删目录时已空），
/// 最后是跳过/冲突报告项。
///
/// 各模式语义：
/// - TwoWay：仅左→复制到右，仅右→复制到左，新者覆盖旧者，冲突按策略。
/// - Mirror：以左为准。仅左/左新/右新/冲突都用左覆盖右，仅右→删除右
///   （冲突策略在此模式不生效）。
/// - Update：仅左/左新→复制到右；右新、仅右→跳过不删；冲突按策略，
///   但 KeepNewer 只在左侧确实较新时复制。
///
/// TypeMismatch、CaseConflict 始终生成 Conflict 动作（不自动处理）；
/// 符号链接与特殊文件不复制（Skip），但镜像模式下右侧多余的链接会被删除
/// （只删链接本身，不跟随目标）。
pub fn plan(diffs: &[DiffEntry], mode: SyncMode, conflict: ConflictPolicy) -> Vec<PlannedAction> {
    let mut out = Vec::new();
    for d in diffs {
        if let Some(action) = plan_one(d, mode, conflict) {
            let size = match action {
                Action::CopyLeftToRight => d.left_size.unwrap_or(0),
                Action::CopyRightToLeft => d.right_size.unwrap_or(0),
                _ => 0,
            };
            out.push(PlannedAction {
                rel_path: d.rel_path.clone(),
                action,
                is_dir: d.is_dir,
                size,
            });
        }
    }
    out.sort_by(|a, b| {
        let (ra, rb) = (action_rank(&a.action), action_rank(&b.action));
        if ra != rb {
            return ra.cmp(&rb);
        }
        let (da, db) = (depth(&a.rel_path), depth(&b.rel_path));
        // 删除深的先删，其余浅的先做
        let ord = if ra == 2 { db.cmp(&da) } else { da.cmp(&db) };
        ord.then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    out
}

fn action_rank(action: &Action) -> u8 {
    match action {
        Action::CreateDirLeft | Action::CreateDirRight => 0,
        Action::CopyLeftToRight | Action::CopyRightToLeft => 1,
        Action::DeleteLeft | Action::DeleteRight => 2,
        Action::Skip { .. } | Action::Conflict { .. } => 3,
    }
}

fn depth(rel: &Path) -> usize {
    rel.components().count()
}

fn is_link_or_other(d: &DiffEntry) -> bool {
    matches!(
        d.left_kind,
        Some(EntryKind::Symlink) | Some(EntryKind::Other)
    ) || matches!(
        d.right_kind,
        Some(EntryKind::Symlink) | Some(EntryKind::Other)
    )
}

fn plan_one(d: &DiffEntry, mode: SyncMode, conflict: ConflictPolicy) -> Option<Action> {
    use DiffKind::*;
    if d.kind == Same {
        return None;
    }
    if d.kind == TypeMismatch || d.kind == CaseConflict {
        return Some(Action::Conflict {
            reason: d
                .note
                .clone()
                .unwrap_or_else(|| "类型或大小写冲突，需手动处理".into()),
        });
    }
    if is_link_or_other(d) {
        // 不复制链接本身；但镜像模式下右侧多余的链接应删除（只删链接，不跟随目标）。
        if d.kind == OnlyRight && mode == SyncMode::Mirror {
            return Some(Action::DeleteRight);
        }
        return Some(Action::Skip {
            reason: "符号链接/特殊文件不复制".into(),
        });
    }

    if d.is_dir {
        return Some(match (d.kind, mode) {
            (OnlyLeft, _) => Action::CreateDirRight,
            (OnlyRight, SyncMode::TwoWay) => Action::CreateDirLeft,
            (OnlyRight, SyncMode::Mirror) => Action::DeleteRight,
            (OnlyRight, SyncMode::Update) => Action::Skip {
                reason: "更新模式不删除右侧目录".into(),
            },
            _ => Action::Skip {
                reason: "目录无可执行动作".into(),
            },
        });
    }

    Some(match (d.kind, mode) {
        (OnlyLeft, _) => Action::CopyLeftToRight,
        (OnlyRight, SyncMode::TwoWay) => Action::CopyRightToLeft,
        (OnlyRight, SyncMode::Mirror) => Action::DeleteRight,
        (OnlyRight, SyncMode::Update) => Action::Skip {
            reason: "更新模式保留右侧多余文件".into(),
        },
        (LeftNewer, _) => Action::CopyLeftToRight,
        (RightNewer, SyncMode::TwoWay) => Action::CopyRightToLeft,
        (RightNewer, SyncMode::Mirror) => Action::CopyLeftToRight, // 镜像以左为准
        (RightNewer, SyncMode::Update) => Action::Skip {
            reason: "右侧较新，更新模式不覆盖".into(),
        },
        (Conflict, SyncMode::Mirror) => Action::CopyLeftToRight, // 镜像以左为准
        (Conflict, _) => conflict_action(d, mode, conflict),
        (Same | TypeMismatch | CaseConflict, _) => unreachable!("已在上方处理"),
    })
}

fn conflict_action(d: &DiffEntry, mode: SyncMode, policy: ConflictPolicy) -> Action {
    match policy {
        ConflictPolicy::Skip => Action::Skip {
            reason: "冲突，按策略跳过".into(),
        },
        ConflictPolicy::ReportOnly => Action::Conflict {
            reason: "两侧内容冲突，需手动决定".into(),
        },
        ConflictPolicy::KeepNewer => match (d.left_mtime, d.right_mtime) {
            (Some(l), Some(r)) if l > r => Action::CopyLeftToRight,
            (Some(l), Some(r)) if r > l => {
                if mode == SyncMode::Update {
                    Action::Skip {
                        reason: "冲突且右侧较新，更新模式不覆盖".into(),
                    }
                } else {
                    Action::CopyRightToLeft
                }
            }
            _ => Action::Conflict {
                reason: "冲突且修改时间相同，无法判断新旧".into(),
            },
        },
    }
}

// ---------------------------------------------------------------------------
// 执行
// ---------------------------------------------------------------------------

/// 执行计划。逐项执行，单项失败记录后继续；`cancel` 置位后在下一项开始前
/// （以及大文件复制中途）停止，`report.cancelled = true`。
/// 复制保留源文件修改时间与权限；删除按 `delete_policy` 处理。
pub fn execute(
    plan: &[PlannedAction],
    left: &Path,
    right: &Path,
    delete_policy: &DeletePolicy,
    cancel: &AtomicBool,
    mut progress: impl FnMut(Progress),
) -> SyncReport {
    let mut report = SyncReport::default();
    let total = plan.len();
    let mut done = 0usize;
    // 备份时间戳子目录在第一次删除时才创建，整批共用一个。
    let mut backup_root: Option<PathBuf> = None;

    for item in plan {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        progress(Progress {
            done,
            total,
            current: item.rel_path.clone(),
            action_desc: item.describe(),
        });
        match execute_one(
            item,
            left,
            right,
            delete_policy,
            cancel,
            &mut backup_root,
            &mut report,
        ) {
            Ok(()) => {}
            Err(ExecError::Cancelled) => {
                report.cancelled = true;
                break;
            }
            Err(ExecError::Failed(msg)) => {
                report.failures.push((item.rel_path.clone(), msg));
            }
        }
        done += 1;
    }

    if let DeletePolicy::VersionedBackup {
        base,
        retention_days,
        max_versions,
    } = delete_policy
    {
        match crate::backup::prune_versions(base, *retention_days, *max_versions, false) {
            Ok(pruned) => {
                report.pruned_versions = pruned.removed.len();
                for (name, err) in pruned.errors {
                    report
                        .failures
                        .push((PathBuf::from(name), format!("清理旧备份失败: {err}")));
                }
            }
            Err(e) => report
                .failures
                .push((base.clone(), format!("清理旧备份失败: {e}"))),
        }
    }

    progress(Progress {
        done,
        total,
        current: PathBuf::new(),
        action_desc: if report.cancelled {
            "已取消".into()
        } else {
            "完成".into()
        },
    });
    report
}

pub(crate) enum ExecError {
    Cancelled,
    Failed(String),
}

impl From<io::Error> for ExecError {
    fn from(e: io::Error) -> Self {
        ExecError::Failed(e.to_string())
    }
}

fn failed<T>(msg: impl Into<String>) -> Result<T, ExecError> {
    Err(ExecError::Failed(msg.into()))
}

fn execute_one(
    item: &PlannedAction,
    left: &Path,
    right: &Path,
    delete_policy: &DeletePolicy,
    cancel: &AtomicBool,
    backup_root: &mut Option<PathBuf>,
    report: &mut SyncReport,
) -> Result<(), ExecError> {
    validate_rel(&item.rel_path)?;
    match &item.action {
        Action::Skip { .. } => report.skipped += 1,
        Action::Conflict { .. } => report.conflicts += 1,
        Action::CopyLeftToRight => {
            let n = copy_file(left, right, &item.rel_path, cancel)?;
            report.copied += 1;
            report.bytes_copied += n;
        }
        Action::CopyRightToLeft => {
            let n = copy_file(right, left, &item.rel_path, cancel)?;
            report.copied += 1;
            report.bytes_copied += n;
        }
        Action::CreateDirLeft => create_dir(left, item, report)?,
        Action::CreateDirRight => create_dir(right, item, report)?,
        Action::DeleteLeft => {
            delete_path(left, item, "left", delete_policy, backup_root)?;
            report.deleted += 1;
        }
        Action::DeleteRight => {
            delete_path(right, item, "right", delete_policy, backup_root)?;
            report.deleted += 1;
        }
    }
    Ok(())
}

/// 相对路径只能由普通分量组成，拒绝 `..`、绝对路径、盘符等穿越写法。
fn validate_rel(rel: &Path) -> Result<(), ExecError> {
    if rel.as_os_str().is_empty() || !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return failed(format!("非法相对路径，拒绝执行: {}", rel.display()));
    }
    Ok(())
}

/// 祖先目录（不含最后一级）中若有符号链接则拒绝，避免穿越到根目录之外。
fn check_ancestors(root: &Path, rel: &Path) -> Result<(), ExecError> {
    let mut cur = root.to_path_buf();
    let comps: Vec<_> = rel.components().collect();
    for comp in &comps[..comps.len().saturating_sub(1)] {
        cur.push(comp.as_os_str());
        match fs::symlink_metadata(&cur) {
            Ok(md) if md.file_type().is_symlink() => {
                return failed(format!("路径含符号链接，拒绝穿越: {}", cur.display()));
            }
            Ok(md) if !md.is_dir() => {
                return failed(format!("路径分量不是目录: {}", cur.display()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()), // 后续会建目录
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn create_dir(root: &Path, item: &PlannedAction, report: &mut SyncReport) -> Result<(), ExecError> {
    check_ancestors(root, &item.rel_path)?;
    let dest = root.join(&item.rel_path);
    match fs::symlink_metadata(&dest) {
        Ok(md) if md.is_dir() && !md.file_type().is_symlink() => {
            report.skipped += 1; // 已存在
            Ok(())
        }
        Ok(_) => failed(format!("目标已存在且不是目录: {}", dest.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(&dest)?;
            check_ancestors(root, &item.rel_path)?; // 建完再验一次，防竞态换链
            report.created_dirs += 1;
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

pub(crate) static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 复制单个文件：临时文件 + 重命名，保留 mtime 与权限。返回复制字节数。
fn copy_file(
    src_root: &Path,
    dst_root: &Path,
    rel: &Path,
    cancel: &AtomicBool,
) -> Result<u64, ExecError> {
    check_ancestors(src_root, rel)?;
    check_ancestors(dst_root, rel)?;
    let src = src_root.join(rel);
    let dst = dst_root.join(rel);

    let src_md = fs::symlink_metadata(&src)
        .map_err(|e| ExecError::Failed(format!("源文件不可用 {}: {e}", src.display())))?;
    if src_md.file_type().is_symlink() {
        return failed(format!("源是符号链接，拒绝复制: {}", src.display()));
    }
    if !src_md.is_file() {
        return failed(format!("源不是普通文件: {}", src.display()));
    }
    if let Ok(dst_md) = fs::symlink_metadata(&dst) {
        if dst_md.is_dir() && !dst_md.file_type().is_symlink() {
            return failed(format!("目标是目录，无法覆盖: {}", dst.display()));
        }
        // 源与目标是同一个文件（如左右选了同一目录）时拒绝自覆盖。
        if let (Ok(a), Ok(b)) = (fs::canonicalize(&src), fs::canonicalize(&dst)) {
            if a == b {
                return failed(format!("源与目标是同一文件: {}", src.display()));
            }
        }
    }

    let dst_dir = dst.parent().expect("rel 非空，目标必有父目录");
    fs::create_dir_all(dst_dir)?;
    check_ancestors(dst_root, rel)?;

    let file_name = rel
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp_name = format!(
        ".{file_name}.ffs-rs-tmp-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = dst_dir.join(tmp_name);

    let result = copy_to_temp(&src, &tmp, &src_md, cancel);
    let bytes = match result {
        Ok(n) => n,
        Err(e) => {
            remove_file_force(&tmp);
            return Err(e);
        }
    };

    // 落位：Unix 上 rename 原子替换；Windows 上 rename 不能覆盖已有文件，
    // 需先删目标（目标若是符号链接，删的是链接本身，不跟随）。
    #[cfg(windows)]
    if fs::symlink_metadata(&dst).is_ok() {
        if let Err(e) = remove_file_force_result(&dst) {
            remove_file_force(&tmp);
            return Err(e.into());
        }
    }
    if let Err(e) = fs::rename(&tmp, &dst) {
        remove_file_force(&tmp);
        return Err(ExecError::Failed(format!(
            "重命名到目标失败 {}: {e}",
            dst.display()
        )));
    }
    Ok(bytes)
}

fn copy_to_temp(
    src: &Path,
    tmp: &Path,
    src_md: &fs::Metadata,
    cancel: &AtomicBool,
) -> Result<u64, ExecError> {
    let mut input = fs::File::open(src)?;
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp)?;
    let mut buf = [0u8; 256 * 1024];
    let mut total: u64 = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(ExecError::Cancelled);
        }
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n])?;
        total += n as u64;
    }
    output.sync_all()?;
    drop(output);
    // 先设时间再设权限：只读权限设上后，Windows 上改时间可能失败。
    if let Ok(mtime) = src_md.modified() {
        fs::set_times(tmp, FileTimes::new().set_modified(mtime))?;
    }
    fs::set_permissions(tmp, src_md.permissions())?;
    Ok(total)
}

/// 删除文件，处理只读文件（Windows 上只读文件删不掉，先清只读位）。
fn remove_file_force_result(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) => {
            if let Ok(md) = fs::symlink_metadata(path) {
                let mut perm = md.permissions();
                if perm.readonly() {
                    #[allow(clippy::permissions_set_readonly_false)]
                    perm.set_readonly(false);
                    let _ = fs::set_permissions(path, perm);
                    return fs::remove_file(path);
                }
            }
            Err(e)
        }
    }
}

fn remove_file_force(path: &Path) {
    let _ = remove_file_force_result(path);
}

// ---------------------------------------------------------------------------
// 删除（备份 / 回收站 / 永久）
// ---------------------------------------------------------------------------

pub(crate) fn delete_path(
    root: &Path,
    item: &PlannedAction,
    side: &str,
    policy: &DeletePolicy,
    backup_root: &mut Option<PathBuf>,
) -> Result<(), ExecError> {
    check_ancestors(root, &item.rel_path)?;
    let target = root.join(&item.rel_path);
    let md = fs::symlink_metadata(&target)
        .map_err(|e| ExecError::Failed(format!("待删除目标不可用 {}: {e}", target.display())))?;
    let actual_is_dir = md.is_dir() && !md.file_type().is_symlink();
    if actual_is_dir != item.is_dir {
        return failed(format!(
            "目标类型已变化（计划 is_dir={}），拒绝删除: {}",
            item.is_dir,
            target.display()
        ));
    }
    if actual_is_dir {
        // 只删空目录：内容应已由更深的删除项先处理；非空说明有文件被过滤
        // 或删除失败，整目录搬走会掩盖问题，故报错保留。
        let mut rd = fs::read_dir(&target)?;
        if rd.next().is_some() {
            return failed(format!("目录非空，拒绝删除: {}", target.display()));
        }
    }

    match policy {
        DeletePolicy::Permanent => {
            if actual_is_dir {
                fs::remove_dir(&target)?;
            } else {
                remove_file_force_result(&target)?;
            }
            Ok(())
        }
        DeletePolicy::Backup(base) | DeletePolicy::VersionedBackup { base, .. } => {
            if backup_root.is_none() {
                *backup_root = Some(make_backup_root(base)?);
            }
            let dest = backup_root
                .as_ref()
                .expect("刚初始化")
                .join(side)
                .join(&item.rel_path);
            let dest = unique_path(dest);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            move_path(&target, &dest, actual_is_dir)?;
            Ok(())
        }
        DeletePolicy::RecycleBin => recycle(&target, actual_is_dir).map_err(ExecError::from),
    }
}

/// `<base>/<YYYYMMDD-HHMMSSZ>`，同秒重跑自动加 `-1`、`-2` 后缀。
pub(crate) fn make_backup_root(base: &Path) -> io::Result<PathBuf> {
    let stamp = utc_stamp(SystemTime::now());
    let mut candidate = base.join(&stamp);
    let mut n = 1;
    while candidate.exists() {
        candidate = base.join(format!("{stamp}-{n}"));
        n += 1;
    }
    fs::create_dir_all(&candidate)?;
    Ok(candidate)
}

/// 目标已存在时加 `.1`、`.2` 后缀，绝不覆盖已有备份。
pub(crate) fn unique_path(path: PathBuf) -> PathBuf {
    if !path.exists() && fs::symlink_metadata(&path).is_err() {
        return path;
    }
    for n in 1.. {
        let candidate = PathBuf::from(format!("{}.{n}", path.display()));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    unreachable!()
}

/// 移动文件/空目录/符号链接；跨文件系统 rename 失败时退化为复制+删除。
fn move_path(src: &Path, dst: &Path, is_dir: bool) -> io::Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let md = fs::symlink_metadata(src)?;
    if md.file_type().is_symlink() {
        #[cfg(unix)]
        {
            let target = fs::read_link(src)?;
            std::os::unix::fs::symlink(&target, dst)?;
            return fs::remove_file(src);
        }
        #[cfg(not(unix))]
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("跨卷移动符号链接不支持: {}", src.display()),
            ));
        }
    }
    if is_dir {
        fs::create_dir_all(dst)?;
        return fs::remove_dir(src);
    }
    fs::copy(src, dst)?;
    if let Ok(mtime) = md.modified() {
        let _ = fs::set_times(dst, FileTimes::new().set_modified(mtime));
    }
    remove_file_force_result(src)
}

/// 移到回收站：Linux 走 XDG Trash 规范，macOS 移到 ~/.Trash，
/// 其余平台（含 Windows）返回 Unsupported，由界面提示改用备份删除。
fn recycle(target: &Path, is_dir: bool) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let data_home = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "找不到 HOME，无法定位回收站")
            })?;
        let trash = data_home.join("Trash");
        let files_dir = trash.join("files");
        let info_dir = trash.join("info");
        fs::create_dir_all(&files_dir)?;
        fs::create_dir_all(&info_dir)?;
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unnamed".into());
        let dest = unique_path(files_dir.join(&name));
        let info_name = format!(
            "{}.trashinfo",
            dest.file_name().unwrap_or_default().to_string_lossy()
        );
        let abs = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
        let info = format!(
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            percent_encode_path(&abs),
            utc_stamp_iso(SystemTime::now())
        );
        fs::write(info_dir.join(info_name), info)?;
        move_path(target, &dest, is_dir)
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "找不到 HOME，无法定位回收站")
        })?;
        let trash = home.join(".Trash");
        fs::create_dir_all(&trash)?;
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unnamed".into());
        let dest = unique_path(trash.join(name));
        move_path(target, &dest, is_dir)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (target, is_dir);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "当前平台未实现回收站删除，请改用备份删除",
        ))
    }
}

/// XDG Trash 要求 Path 百分号编码（保留 `/` 与非保留字符）。
#[cfg(target_os = "linux")]
fn percent_encode_path(path: &Path) -> String {
    let mut out = String::new();
    for &b in path.to_string_lossy().as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 时间戳格式化（无 chrono 依赖，UTC）
// ---------------------------------------------------------------------------

fn utc_parts(t: SystemTime) -> (i64, u32, u32, u32, u32, u32) {
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let day_secs = secs.rem_euclid(86_400);
    // Howard Hinnant 的 civil-from-days 算法
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (
        y,
        m,
        d,
        (day_secs / 3600) as u32,
        (day_secs % 3600 / 60) as u32,
        (day_secs % 60) as u32,
    )
}

pub(crate) fn utc_stamp(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = utc_parts(t);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}Z")
}

#[cfg(target_os = "linux")]
fn utc_stamp_iso(t: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = utc_parts(t);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}")
}
