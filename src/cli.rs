//! 批处理命令行模式（无 GUI）：适合定时任务、CI 与脚本化同步。
//!
//! 子命令：
//! - `sync`：比较 → 预览/执行同步（支持 `--dry-run`、`--json`、`--yes`）
//! - `compare`：仅比较并输出差异
//! - `backup`：枚举/清理版本化备份
//! - `profiles`：管理多组配置档
//! - `remote`：SFTP 远程目录连通性与目录列举（见 `remote` 模块）
//!
//! 退出码：0 成功；1 运行/同步失败；2 参数或配置错误；3 `--dry-run` 有待执行变更。

use crate::backup::{self, fmt_bytes};
use crate::config::{self, Profile, ProfilesConfig};
use crate::engine::{
    self, Action, CompareOptions, ConflictPolicy, DeletePolicy, DiffEntry, DiffKind, SyncMode,
    SyncReport,
};
use serde_json::{json, Value};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILURE: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_DRY_RUN_CHANGES: i32 = 3;

pub fn top_help() -> String {
    format!(
        "ffs-rs {} — 文件夹比较与同步工具（独立实现）\n\n\
         用法:\n  \
           ffs-rs [选项]                     启动图形界面\n  \
           ffs-rs <子命令> [参数]             批处理模式（无界面）\n\n\
         选项:\n  \
           -h, --help               显示帮助\n  \
           -V, --version            显示版本号\n  \
           --screenshots <目录>     CI 专用离屏演示截图模式（仅 Windows 支持）\n\n\
         子命令:\n  \
           sync       比较并按计划同步（支持 --dry-run / --json / --yes）\n  \
           compare    仅比较并输出差异列表\n  \
           backup     查看或按保留策略清理版本化备份\n  \
           profiles   管理多组目录对配置档\n  \
           remote     SFTP 远程目录测试与列举\n\n\
         运行 `ffs-rs <子命令> --help` 查看具体参数。\n\
         不带参数启动图形界面；上次使用的目录与设置会自动保存并在下次启动恢复。",
        env!("CARGO_PKG_VERSION")
    )
}

pub(crate) fn sub_help(cmd: &str) -> &'static str {
    match cmd {
        "sync" => {
            "\
用法: ffs-rs sync --left <目录> --right <目录> [选项]\n\n\
目录来源：可显式指定 --left/--right，或通过 --profile <名称> 读取已保存配置档；\n\
命令行参数会覆盖配置档中的对应字段。任一侧支持 sftp://user@host/path。\n\n\
选项:\n  \
    --left <目录>            左侧目录（本地路径或 sftp://...）\n  \
    --right <目录>           右侧目录（本地路径或 sftp://...）\n  \
    --profile <名称>         使用已保存的配置档\n  \
    --config <路径>          指定配置文件（默认使用用户配置目录）\n  \
    --mode <模式>            twoway | mirror | update\n  \
    --conflict <策略>        keepnewer | skip | reportonly\n  \
    --include <通配>         包含规则（逗号分隔，可重复；覆盖配置档）\n  \
    --exclude <通配>         排除规则（逗号分隔，可重复；覆盖配置档）\n  \
    --hash                   启用内容哈希校验\n  \
    --backup <目录>          删除移入该备份目录（默认右目录旁 .ffs-backup）\n  \
    --recycle                删除移入系统回收站（Windows 不支持）\n  \
    --permanent              永久删除（必须配合 --yes）\n  \
    --days <天数>            版本化备份保留天数\n  \
    --max-versions <份数>    版本化备份最多保留份数\n  \
    --dry-run                只输出计划，不改动任何文件\n  \
    --yes                    确认执行含删除的同步（二次确认）\n  \
    --json                   输出 JSON 报告\n  \
    -h, --help               显示本帮助"
        }
        "compare" => {
            "\
用法: ffs-rs compare --left <目录> --right <目录> [选项]\n\n\
仅比较并输出差异，不修改文件。支持 --profile、--config、--mode、--conflict、\n\
--include、--exclude、--hash、--json；详见 `ffs-rs sync --help`。"
        }
        "backup" => {
            "\
用法:\n  \
    ffs-rs backup list  [--backup <目录> | --right <目录> | --profile <名称>] [--json]\n  \
    ffs-rs backup prune [--backup <目录> | --right <目录> | --profile <名称>]\n  \
                        [--days <天数>] [--max-versions <份数>] [--dry-run] [--json]\n\n\
仅处理严格匹配 YYYYMMDD-HHMMSSZ[-N] 的备份版本目录，绝不删除其他目录。"
        }
        "profiles" => {
            "\
用法:\n  \
    ffs-rs profiles list [--config <路径>] [--json]\n  \
    ffs-rs profiles show [名称]\n  \
    ffs-rs profiles add <名称> --left <目录> --right <目录> [--mode <模式>]\n  \
    ffs-rs profiles remove <名称>\n  \
    ffs-rs profiles use <名称>"
        }
        "remote" => {
            "\
用法:\n  \
    ffs-rs remote test  <sftp://user@host[:port]/path>\n  \
    ffs-rs remote list  <sftp://user@host[:port]/path> [--json]\n\n\
认证优先级：URL 中密码 > FFS_SFTP_PASSWORD 环境变量 > SSH agent > ~/.ssh/id_ed25519 / id_rsa。\n\
密码不会被写入配置文件。"
        }
        _ => "",
    }
}

pub fn is_subcommand(arg: &str) -> bool {
    matches!(arg, "sync" | "compare" | "backup" | "profiles" | "remote")
}

/// 运行批处理子命令，返回进程退出码。
pub fn run(args: Vec<String>) -> i32 {
    let Some(cmd) = args.first().cloned() else {
        return usage("缺少子命令", &top_help());
    };
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{}", sub_help(&cmd));
        return EXIT_OK;
    }
    match cmd.as_str() {
        "sync" => match SyncCommand::parse(&args[1..]) {
            Ok(c) => c.run(),
            Err(e) => usage(&e, sub_help("sync")),
        },
        "compare" => match SyncCommand::parse(&args[1..]) {
            Ok(mut c) => {
                c.flags.dry_run = true;
                c.run_compare_only()
            }
            Err(e) => usage(&e, sub_help("compare")),
        },
        "backup" => run_backup(&args[1..]),
        "profiles" => run_profiles(&args[1..]),
        "remote" => crate::remote::run_cli(&args[1..]),
        _ => usage(&format!("未知子命令: {cmd}"), &top_help()),
    }
}

fn usage(err: &str, help: &str) -> i32 {
    eprintln!("错误: {err}\n\n{help}");
    EXIT_USAGE
}

pub(crate) fn fail(err: &str) -> i32 {
    eprintln!("错误: {err}");
    EXIT_FAILURE
}

fn out(text: &str) {
    let _ = writeln!(io::stdout(), "{text}");
}

fn print_json(value: &Value) {
    out(&serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()));
}

#[derive(Debug)]
struct Flags {
    left: Option<String>,
    right: Option<String>,
    profile: Option<String>,
    config: Option<PathBuf>,
    mode: Option<SyncMode>,
    conflict: Option<ConflictPolicy>,
    include: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
    use_hash: bool,
    backup: Option<String>,
    recycle: bool,
    permanent: bool,
    retention_days: Option<u64>,
    max_versions: Option<usize>,
    dry_run: bool,
    json: bool,
    yes: bool,
}

impl Flags {
    fn empty() -> Self {
        Self {
            left: None,
            right: None,
            profile: None,
            config: None,
            mode: None,
            conflict: None,
            include: None,
            exclude: None,
            use_hash: false,
            backup: None,
            recycle: false,
            permanent: false,
            retention_days: None,
            max_versions: None,
            dry_run: false,
            json: false,
            yes: false,
        }
    }

    /// 解析公共选项；`unknown` 为 true 时保留未识别参数（供 profiles 等子命令自行处理）。
    fn parse<I: Iterator<Item = String>>(
        args: I,
        strict: bool,
    ) -> Result<(Self, Vec<String>), String> {
        let mut f = Self::empty();
        let mut rest = Vec::new();
        let mut it = args;
        while let Some(arg) = it.next() {
            let (key, inline) = match arg.split_once('=') {
                Some((k, v)) if k.starts_with("--") => (k.to_string(), Some(v.to_string())),
                _ => (arg.clone(), None),
            };
            let need = |inline: Option<String>,
                        it: &mut dyn Iterator<Item = String>,
                        name: &str|
             -> Result<String, String> {
                inline
                    .or_else(|| it.next())
                    .ok_or_else(|| format!("{name} 缺少参数"))
            };
            match key.as_str() {
                "--left" => f.left = Some(need(inline, &mut it, "--left")?),
                "--right" => f.right = Some(need(inline, &mut it, "--right")?),
                "--profile" => f.profile = Some(need(inline, &mut it, "--profile")?),
                "--config" => f.config = Some(PathBuf::from(need(inline, &mut it, "--config")?)),
                "--mode" => f.mode = Some(parse_mode(&need(inline, &mut it, "--mode")?)?),
                "--conflict" => {
                    f.conflict = Some(parse_conflict(&need(inline, &mut it, "--conflict")?)?)
                }
                "--include" => {
                    let v = need(inline, &mut it, "--include")?;
                    let list = f.include.get_or_insert_with(Vec::new);
                    list.extend(crate::parse_patterns(&v));
                }
                "--exclude" => {
                    let v = need(inline, &mut it, "--exclude")?;
                    let list = f.exclude.get_or_insert_with(Vec::new);
                    list.extend(crate::parse_patterns(&v));
                }
                "--hash" => f.use_hash = true,
                "--backup" => f.backup = Some(need(inline, &mut it, "--backup")?),
                "--recycle" => f.recycle = true,
                "--permanent" => f.permanent = true,
                "--days" => {
                    let v = need(inline, &mut it, "--days")?;
                    f.retention_days = Some(
                        v.parse::<u64>()
                            .map_err(|_| format!("--days 必须是正整数: {v}"))?,
                    );
                }
                "--max-versions" => {
                    let v = need(inline, &mut it, "--max-versions")?;
                    f.max_versions = Some(
                        v.parse::<usize>()
                            .map_err(|_| format!("--max-versions 必须是正整数: {v}"))?,
                    );
                }
                "--dry-run" => f.dry_run = true,
                "--json" => f.json = true,
                "--yes" => f.yes = true,
                _ if strict => return Err(format!("未知参数: {arg}")),
                _ => rest.push(arg),
            }
        }
        Ok((f, rest))
    }
}

fn parse_mode(s: &str) -> Result<SyncMode, String> {
    match s {
        "twoway" => Ok(SyncMode::TwoWay),
        "mirror" => Ok(SyncMode::Mirror),
        "update" => Ok(SyncMode::Update),
        _ => Err(format!("未知同步模式: {s}（可用 twoway/mirror/update）")),
    }
}

fn parse_conflict(s: &str) -> Result<ConflictPolicy, String> {
    match s {
        "keepnewer" => Ok(ConflictPolicy::KeepNewer),
        "skip" => Ok(ConflictPolicy::Skip),
        "reportonly" => Ok(ConflictPolicy::ReportOnly),
        _ => Err(format!(
            "未知冲突策略: {s}（可用 keepnewer/skip/reportonly）"
        )),
    }
}

fn mode_str(m: SyncMode) -> &'static str {
    match m {
        SyncMode::TwoWay => "twoway",
        SyncMode::Mirror => "mirror",
        SyncMode::Update => "update",
    }
}

fn action_str(a: &Action) -> &'static str {
    match a {
        Action::CopyLeftToRight => "copy_left_to_right",
        Action::CopyRightToLeft => "copy_right_to_left",
        Action::DeleteLeft => "delete_left",
        Action::DeleteRight => "delete_right",
        Action::CreateDirLeft => "create_dir_left",
        Action::CreateDirRight => "create_dir_right",
        Action::Skip { .. } => "skip",
        Action::Conflict { .. } => "conflict",
    }
}

fn diff_kind_str(k: DiffKind) -> &'static str {
    match k {
        DiffKind::OnlyLeft => "only_left",
        DiffKind::OnlyRight => "only_right",
        DiffKind::LeftNewer => "left_newer",
        DiffKind::RightNewer => "right_newer",
        DiffKind::Conflict => "conflict",
        DiffKind::Same => "same",
        DiffKind::TypeMismatch => "type_mismatch",
        DiffKind::CaseConflict => "case_conflict",
    }
}

fn load_config(path: Option<&Path>) -> Result<Option<ProfilesConfig>, String> {
    match path {
        Some(p) => config::load_from(p),
        None => config::load(),
    }
}

fn save_config(path: Option<&Path>, cfg: &ProfilesConfig) -> Result<(), String> {
    match path {
        Some(p) => config::save_to(p, cfg).map_err(|e| e.to_string()),
        None => config::save(cfg).map(|_| ()).map_err(|e| e.to_string()),
    }
}

fn select_profile(cfg: &ProfilesConfig, name: Option<&str>) -> Result<Profile, String> {
    match name {
        Some(name) => cfg
            .profiles
            .iter()
            .find(|p| p.name == name || p.id == name)
            .cloned()
            .ok_or_else(|| format!("找不到配置档「{name}」")),
        None => Ok(cfg.active().clone()),
    }
}

/// 默认备份目录：右目录旁的 `.ffs-backup`（与界面一致）。
fn default_backup(right: &str) -> PathBuf {
    crate::default_backup_path(Path::new(right))
}

#[derive(Debug)]
struct SyncCommand {
    flags: Flags,
    profile: Profile,
    left: String,
    right: String,
    options: CompareOptions,
    mode: SyncMode,
    conflict: ConflictPolicy,
}

impl SyncCommand {
    fn parse(args: &[String]) -> Result<Self, String> {
        let (flags, rest) = Flags::parse(args.iter().cloned(), true)?;
        if !rest.is_empty() {
            return Err(format!("未知参数: {}", rest.join(" ")));
        }
        let cfg = load_config(flags.config.as_deref())?.unwrap_or_default();
        let mut profile = select_profile(&cfg, flags.profile.as_deref())?;
        if let Some(l) = &flags.left {
            profile.left = l.clone();
        }
        if let Some(r) = &flags.right {
            profile.right = r.clone();
        }
        if profile.left.trim().is_empty() || profile.right.trim().is_empty() {
            return Err("必须提供 --left 与 --right（或通过 --profile 指定已配置目录对）".into());
        }
        let mode = flags.mode.unwrap_or(match profile.mode.as_str() {
            "mirror" => SyncMode::Mirror,
            "update" => SyncMode::Update,
            _ => SyncMode::TwoWay,
        });
        let conflict = flags.conflict.unwrap_or(match profile.conflict.as_str() {
            "skip" => ConflictPolicy::Skip,
            "reportonly" => ConflictPolicy::ReportOnly,
            _ => ConflictPolicy::KeepNewer,
        });
        let options = CompareOptions {
            use_hash: flags.use_hash || profile.use_hash,
            include: flags
                .include
                .clone()
                .unwrap_or_else(|| crate::parse_patterns(&profile.include)),
            exclude: flags
                .exclude
                .clone()
                .unwrap_or_else(|| crate::parse_patterns(&profile.exclude)),
            time_tolerance_secs: crate::TIME_TOLERANCE_SECS,
        };
        let left = profile.left.trim().to_string();
        let right = profile.right.trim().to_string();
        Ok(Self {
            flags,
            profile,
            left,
            right,
            options,
            mode,
            conflict,
        })
    }

    fn run_compare_only(&self) -> i32 {
        let diffs = match self.compare() {
            Ok(d) => d,
            Err(e) => return fail(&e),
        };
        if self.flags.json {
            print_json(&json!({
                "left": self.left,
                "right": self.right,
                "mode": mode_str(self.mode),
                "conflict": conflict_str(self.conflict),
                "diffs": diffs.iter().map(|d| json!({
                    "path": d.rel_path.to_string_lossy(),
                    "kind": diff_kind_str(d.kind),
                    "is_dir": d.is_dir,
                    "left_size": d.left_size,
                    "right_size": d.right_size,
                })).collect::<Vec<_>>(),
            }));
        } else {
            for d in &diffs {
                if d.kind != DiffKind::Same {
                    out(&format!(
                        "{:<10} {}",
                        diff_kind_str(d.kind),
                        d.rel_path.display()
                    ));
                }
            }
            out(&format!("共 {} 项（含相同项）", diffs.len()));
        }
        EXIT_OK
    }

    fn compare(&self) -> Result<Vec<DiffEntry>, String> {
        let l_remote = crate::remote::parse_location(&self.left);
        let r_remote = crate::remote::parse_location(&self.right);
        match (l_remote, r_remote) {
            (None, None) => {
                engine::compare(Path::new(&self.left), Path::new(&self.right), &self.options)
                    .map_err(|e| e.to_string())
            }
            _ => crate::remote::compare(&self.left, &self.right, &self.options),
        }
    }

    fn run(&self) -> i32 {
        let diffs = match self.compare() {
            Ok(d) => d,
            Err(e) => return fail(&e),
        };
        let plan = engine::plan(&diffs, self.mode, self.conflict);
        let delete_count = crate::count_deletes(&plan);
        let changes = plan.iter().filter(|a| !is_noop(&a.action)).count();

        if self.flags.dry_run {
            if self.flags.json {
                print_json(&json!({
                    "dry_run": true,
                    "left": self.left,
                    "right": self.right,
                    "mode": mode_str(self.mode),
                    "conflict": conflict_str(self.conflict),
                    "delete_count": delete_count,
                    "actions": plan.iter().map(|a| json!({
                        "path": a.rel_path.to_string_lossy(),
                        "action": action_str(&a.action),
                        "size": a.size,
                        "describe": a.describe(),
                    })).collect::<Vec<_>>(),
                }));
            } else {
                out(&format!(
                    "预览（{}模式，{} 项变更，其中删除/移入备份 {} 项）：",
                    mode_str(self.mode),
                    changes,
                    delete_count
                ));
                for a in &plan {
                    out(&format!("  {}", a.describe()));
                }
            }
            return if changes > 0 {
                EXIT_DRY_RUN_CHANGES
            } else {
                EXIT_OK
            };
        }

        // 安全边界：含删除、永久删除、回收站删除均需 --yes。
        if delete_count > 0 && !self.flags.yes {
            return usage(
                &format!(
                    "计划包含 {delete_count} 项删除，需显式加 --yes 确认（或先用 --dry-run 预览）"
                ),
                sub_help("sync"),
            );
        }
        if self.flags.permanent && !self.flags.yes {
            return usage("--permanent 必须配合 --yes 使用", sub_help("sync"));
        }
        let policy_count = [
            self.flags.recycle,
            self.flags.permanent,
            self.flags.backup.is_some(),
        ]
        .iter()
        .filter(|&&b| b)
        .count();
        if policy_count > 1 {
            return usage(
                "--backup / --recycle / --permanent 只能指定一个",
                sub_help("sync"),
            );
        }

        let delete_policy = if self.flags.permanent {
            DeletePolicy::Permanent
        } else if self.flags.recycle {
            DeletePolicy::RecycleBin
        } else {
            let base = self
                .flags
                .backup
                .as_deref()
                .or(if self.profile.backup_dir.is_empty() {
                    None
                } else {
                    Some(self.profile.backup_dir.as_str())
                })
                .map(PathBuf::from)
                .unwrap_or_else(|| default_backup(&self.right));
            if self.flags.retention_days.is_some() || self.flags.max_versions.is_some() {
                DeletePolicy::VersionedBackup {
                    base,
                    retention_days: self.flags.retention_days,
                    max_versions: self.flags.max_versions,
                }
            } else if let (Some(d), Some(m)) = (
                self.profile.backup_retention_days,
                self.profile.backup_max_versions,
            ) {
                DeletePolicy::VersionedBackup {
                    base,
                    retention_days: Some(d),
                    max_versions: Some(m),
                }
            } else {
                DeletePolicy::Backup(base)
            }
        };

        let cancel = AtomicBool::new(false);
        let report = match (
            crate::remote::parse_location(&self.left),
            crate::remote::parse_location(&self.right),
        ) {
            (None, None) => engine::execute(
                &plan,
                Path::new(&self.left),
                Path::new(&self.right),
                &delete_policy,
                &cancel,
                |_| {},
            ),
            _ => crate::remote::execute(
                &self.left,
                &self.right,
                &plan,
                &delete_policy,
                &cancel,
                |_| {},
            ),
        };
        Self::print_report(&report, self.flags.json);
        if report.cancelled || !report.failures.is_empty() {
            EXIT_FAILURE
        } else {
            EXIT_OK
        }
    }

    fn print_report(report: &SyncReport, json: bool) {
        if json {
            print_json(&json!({
                "copied": report.copied,
                "deleted": report.deleted,
                "created_dirs": report.created_dirs,
                "skipped": report.skipped,
                "conflicts": report.conflicts,
                "bytes_copied": report.bytes_copied,
                "pruned_versions": report.pruned_versions,
                "cancelled": report.cancelled,
                "failures": report.failures.iter().map(|(p, e)| json!({
                    "path": p.to_string_lossy(), "error": e
                })).collect::<Vec<_>>(),
            }));
        } else {
            out(&format!(
                "同步{}：复制 {}（{}），删除 {}，新建目录 {}，跳过 {}，冲突 {}，清理旧备份 {}",
                if report.cancelled {
                    "已取消"
                } else {
                    "完成"
                },
                report.copied,
                fmt_bytes(report.bytes_copied),
                report.deleted,
                report.created_dirs,
                report.skipped,
                report.conflicts,
                report.pruned_versions,
            ));
            for (p, e) in &report.failures {
                eprintln!("失败: {} — {e}", p.display());
            }
        }
    }
}

fn is_noop(a: &Action) -> bool {
    matches!(a, Action::Skip { .. } | Action::Conflict { .. })
}

fn conflict_str(c: ConflictPolicy) -> &'static str {
    match c {
        ConflictPolicy::KeepNewer => "keepnewer",
        ConflictPolicy::Skip => "skip",
        ConflictPolicy::ReportOnly => "reportonly",
    }
}

fn run_backup(args: &[String]) -> i32 {
    let Some(action) = args.first().map(|s| s.as_str()) else {
        return usage("backup 需要子动作 list 或 prune", sub_help("backup"));
    };
    let (flags, rest) = match Flags::parse(args[1..].iter().cloned(), false) {
        Ok(v) => v,
        Err(e) => return usage(&e, sub_help("backup")),
    };
    if !rest.is_empty() {
        return usage(&format!("未知参数: {}", rest.join(" ")), sub_help("backup"));
    }
    let base = match backup_base(&flags) {
        Ok(b) => b,
        Err(e) => return usage(&e, sub_help("backup")),
    };
    match action {
        "list" => match backup::list_versions(&base) {
            Ok(versions) => {
                if flags.json {
                    print_json(&json!({
                        "base": base.to_string_lossy(),
                        "versions": versions.iter().map(|v| json!({
                            "name": v.name,
                            "entries": v.entries,
                            "bytes": v.bytes,
                        })).collect::<Vec<_>>(),
                    }));
                } else {
                    out(&format!(
                        "备份目录：{}（{} 个版本）",
                        base.display(),
                        versions.len()
                    ));
                    for v in versions {
                        out(&format!(
                            "  {}  {}  {} 条目",
                            v.name,
                            fmt_bytes(v.bytes),
                            v.entries
                        ));
                    }
                }
                EXIT_OK
            }
            Err(e) => fail(&format!("读取备份目录失败: {e}")),
        },
        "prune" => {
            if flags.retention_days.is_none() && flags.max_versions.is_none() {
                return usage("prune 需要 --days 或 --max-versions", sub_help("backup"));
            }
            match backup::prune_versions(
                &base,
                flags.retention_days,
                flags.max_versions,
                flags.dry_run,
            ) {
                Ok(report) => {
                    if flags.json {
                        print_json(&json!({
                            "base": base.to_string_lossy(),
                            "dry_run": flags.dry_run,
                            "removed": report.removed,
                            "kept": report.kept,
                            "freed_bytes": report.freed_bytes,
                            "errors": report.errors,
                        }));
                    } else {
                        out(&format!(
                            "{}{}",
                            if flags.dry_run { "预览：" } else { "" },
                            report.summary()
                        ));
                        for (name, err) in &report.errors {
                            eprintln!("失败: {name} — {err}");
                        }
                    }
                    if report.errors.is_empty() {
                        EXIT_OK
                    } else {
                        EXIT_FAILURE
                    }
                }
                Err(e) => fail(&format!("清理备份失败: {e}")),
            }
        }
        _ => usage(&format!("未知 backup 动作: {action}"), sub_help("backup")),
    }
}

fn backup_base(flags: &Flags) -> Result<PathBuf, String> {
    if let Some(b) = &flags.backup {
        return Ok(PathBuf::from(b));
    }
    let cfg = load_config(flags.config.as_deref())?.unwrap_or_default();
    let profile = select_profile(&cfg, flags.profile.as_deref())?;
    if !profile.backup_dir.is_empty() {
        return Ok(PathBuf::from(&profile.backup_dir));
    }
    if !profile.right.is_empty() {
        return Ok(default_backup(&profile.right));
    }
    Err("无法确定备份目录，请指定 --backup / --right / --profile".into())
}

fn run_profiles(args: &[String]) -> i32 {
    let Some(action) = args.first().map(|s| s.as_str()) else {
        return usage(
            "profiles 需要子动作 list/show/add/remove/use",
            sub_help("profiles"),
        );
    };
    let (flags, rest) = match Flags::parse(args[1..].iter().cloned(), false) {
        Ok(v) => v,
        Err(e) => return usage(&e, sub_help("profiles")),
    };
    let mut cfg = match load_config(flags.config.as_deref()) {
        Ok(Some(c)) => c,
        Ok(None) => ProfilesConfig::default(),
        Err(e) => return fail(&e),
    };
    match action {
        "list" => {
            if flags.json {
                print_json(&json!({
                    "active_id": cfg.active_id,
                    "profiles": cfg.profiles.iter().map(|p| json!({
                        "id": p.id, "name": p.name, "left": p.left, "right": p.right,
                        "mode": p.mode, "active": p.id == cfg.active_id,
                    })).collect::<Vec<_>>(),
                }));
            } else {
                for p in &cfg.profiles {
                    out(&format!(
                        "{} [{}] {} → {}（{}）",
                        if p.id == cfg.active_id { "*" } else { " " },
                        p.name,
                        p.left,
                        p.right,
                        p.mode
                    ));
                }
            }
            EXIT_OK
        }
        "show" => {
            let name = rest.first().map(|s| s.as_str());
            match select_profile(&cfg, name) {
                Ok(p) => {
                    print_json(&json!({
                        "id": p.id, "name": p.name, "left": p.left, "right": p.right,
                        "mode": p.mode, "conflict": p.conflict, "use_hash": p.use_hash,
                        "backup_on": p.backup_on, "backup_dir": p.backup_dir,
                        "include": p.include, "exclude": p.exclude,
                        "watch_enabled": p.watch_enabled,
                        "watch_interval_secs": p.watch_interval_secs,
                        "auto_sync": p.auto_sync,
                        "backup_retention_days": p.backup_retention_days,
                        "backup_max_versions": p.backup_max_versions,
                    }));
                    EXIT_OK
                }
                Err(e) => usage(&e, sub_help("profiles")),
            }
        }
        "add" => {
            let Some(name) = rest.first() else {
                return usage("profiles add 需要名称参数", sub_help("profiles"));
            };
            let mut p = Profile::create(name, None);
            p.left = crate::remote::strip_credentials(&flags.left.clone().unwrap_or_default());
            p.right = crate::remote::strip_credentials(&flags.right.clone().unwrap_or_default());
            if let Some(m) = flags.mode {
                p.mode = mode_str(m).into();
            }
            if let Some(c) = flags.conflict {
                p.conflict = conflict_str(c).into();
            }
            if let Some(inc) = flags.include {
                p.include = inc.join(", ");
            }
            if let Some(exc) = flags.exclude {
                p.exclude = exc.join(", ");
            }
            p.use_hash = flags.use_hash;
            match cfg.add(p) {
                Ok(_) => match save_config(flags.config.as_deref(), &cfg) {
                    Ok(()) => {
                        out(&format!("已新增并激活配置档「{name}」"));
                        EXIT_OK
                    }
                    Err(e) => fail(&e),
                },
                Err(e) => usage(&e, sub_help("profiles")),
            }
        }
        "remove" => {
            let Some(name) = rest.first() else {
                return usage("profiles remove 需要名称或 ID", sub_help("profiles"));
            };
            let id = cfg
                .profiles
                .iter()
                .find(|p| p.name == *name || p.id == *name)
                .map(|p| p.id.clone());
            let Some(id) = id else {
                return usage(&format!("找不到配置档「{name}」"), sub_help("profiles"));
            };
            if let Err(e) = cfg.remove(&id) {
                return usage(&e, sub_help("profiles"));
            }
            match save_config(flags.config.as_deref(), &cfg) {
                Ok(()) => {
                    out(&format!("已删除配置档「{name}」"));
                    EXIT_OK
                }
                Err(e) => fail(&e),
            }
        }
        "use" => {
            let Some(name) = rest.first() else {
                return usage("profiles use 需要名称或 ID", sub_help("profiles"));
            };
            let id = cfg
                .profiles
                .iter()
                .find(|p| p.name == *name || p.id == *name)
                .map(|p| p.id.clone());
            let Some(id) = id else {
                return usage(&format!("找不到配置档「{name}」"), sub_help("profiles"));
            };
            cfg.select(&id);
            match save_config(flags.config.as_deref(), &cfg) {
                Ok(()) => {
                    out(&format!("已激活配置档「{name}」"));
                    EXIT_OK
                }
                Err(e) => fail(&e),
            }
        }
        _ => usage(
            &format!("未知 profiles 动作: {action}"),
            sub_help("profiles"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(args: &[&str]) -> Vec<String> {
        args.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn flags_parse_common_options() {
        let (f, rest) = Flags::parse(
            s(&[
                "--left=/a",
                "--right",
                "/b",
                "--mode=mirror",
                "--conflict",
                "skip",
                "--exclude",
                "*.tmp, node_modules/",
                "--hash",
                "--dry-run",
                "--json",
                "--yes",
                "--days=30",
                "--max-versions",
                "5",
            ])
            .into_iter(),
            true,
        )
        .unwrap();
        assert!(rest.is_empty());
        assert_eq!(f.left.as_deref(), Some("/a"));
        assert_eq!(f.right.as_deref(), Some("/b"));
        assert_eq!(f.mode, Some(SyncMode::Mirror));
        assert_eq!(f.conflict, Some(ConflictPolicy::Skip));
        assert_eq!(
            f.exclude,
            Some(vec!["*.tmp".into(), "node_modules/".into()])
        );
        assert!(f.use_hash && f.dry_run && f.json && f.yes);
        assert_eq!(f.retention_days, Some(30));
        assert_eq!(f.max_versions, Some(5));
    }

    #[test]
    fn sync_requires_both_dirs_and_rejects_unknown_flags() {
        let err = SyncCommand::parse(&s(&["--left", "/a"])).unwrap_err();
        assert!(err.contains("--left 与 --right"));
        assert!(SyncCommand::parse(&s(&["--wat"])).is_err());
        assert!(Flags::parse(s(&["--mode", "bogus"]).into_iter(), true).is_err());
    }
}
