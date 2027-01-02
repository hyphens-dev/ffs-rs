//! 版本化删除备份：按日期/份数保留多份，并可安全清理旧版本。
//!
//! 引擎每次删除都会把目标移入 `<备份根>/<YYYYMMDD-HHMMSSZ[-N]>/<left|right>/<相对路径>`，
//! 同秒重跑自动加 `-1`、`-2` 后缀，绝不覆盖已有备份。本模块负责：
//! - 枚举备份版本（按时间倒序）；
//! - 按「保留天数」与「最多份数」清理旧版本；
//! - 严格校验版本目录名格式，只删除本程序生成的备份目录，绝不误删用户目录或跟随符号链接。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 一个备份版本目录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupVersion {
    pub name: String,
    pub path: PathBuf,
    /// 版本创建时间（UTC）。
    pub time: SystemTime,
    /// 备份的文件/目录条目数。
    pub entries: usize,
    /// 备份总字节数。
    pub bytes: u64,
}

/// 清理结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub removed: Vec<String>,
    pub kept: usize,
    pub freed_bytes: u64,
    /// (版本目录名, 错误说明)；单项失败不中断其余清理。
    pub errors: Vec<(String, String)>,
}

impl PruneReport {
    pub fn summary(&self) -> String {
        format!(
            "已清理 {} 个旧备份版本，保留 {} 个，释放 {}；失败 {} 项",
            self.removed.len(),
            self.kept,
            fmt_bytes(self.freed_bytes),
            self.errors.len()
        )
    }
}

/// 简洁字节数格式化。
pub fn fmt_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// 解析版本目录名 `YYYYMMDD-HHMMSSZ` 或 `YYYYMMDD-HHMMSSZ-N`，返回创建时间。
/// 任何不符合格式或日期范围的名字都返回 `None`。
pub fn parse_version_name(name: &str) -> Option<SystemTime> {
    let stem = name.rsplit_once('-').filter(|(_, suffix)| {
        !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) && suffix.len() <= 4
    });
    let base = match stem {
        Some((b, n)) if b.len() == 16 && b.ends_with('Z') && n.parse::<u32>().unwrap_or(0) > 0 => b,
        Some(_) => return None,
        None => name,
    };
    if base.len() != 16 || !base.ends_with('Z') {
        return None;
    }
    let b = base.as_bytes();
    if b[8] != b'-'
        || !b[0..8].iter().all(|c| c.is_ascii_digit())
        || !b[9..15].iter().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let num = |s: &str| s.parse::<i64>().ok();
    let year = num(&base[0..4])?;
    let month = num(&base[4..6])?;
    let day = num(&base[6..8])?;
    let hour = num(&base[9..11])?;
    let min = num(&base[11..13])?;
    let sec = num(&base[13..15])?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || min > 59
        || sec > 59
        || !(1970..=9999).contains(&year)
    {
        return None;
    }
    // Howard Hinnant 的 days_from_civil 算法
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3600 + min * 60 + sec;
    if secs < 0 {
        return None;
    }
    Some(UNIX_EPOCH + Duration::from_secs(secs as u64))
}

/// 枚举备份根目录下的有效版本，按创建时间从新到旧排序。
/// 无法读取的目录条目会被跳过，不会导致整个列表失败。
pub fn list_versions(base: &Path) -> io::Result<Vec<BackupVersion>> {
    let rd = match fs::read_dir(base) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut versions = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(time) = parse_version_name(&name) else {
            continue;
        };
        let md = match fs::symlink_metadata(entry.path()) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => m,
            _ => continue,
        };
        let _ = md;
        let (entries, bytes) = count_tree(&entry.path());
        versions.push(BackupVersion {
            name,
            path: entry.path(),
            time,
            entries,
            bytes,
        });
    }
    versions.sort_by(|a, b| b.time.cmp(&a.time).then_with(|| b.name.cmp(&a.name)));
    Ok(versions)
}

fn count_tree(dir: &Path) -> (usize, u64) {
    let mut entries = 0usize;
    let mut bytes = 0u64;
    let Ok(rd) = fs::read_dir(dir) else {
        return (entries, bytes);
    };
    for entry in rd.flatten() {
        entries += 1;
        let Ok(md) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if md.is_file() {
            bytes += md.len();
        } else if md.is_dir() {
            let (n, b) = count_tree(&entry.path());
            entries += n;
            bytes += b;
        }
    }
    (entries, bytes)
}

/// 按保留天数与最多份数清理旧版本。
/// 两个条件同时生效：先按天数淘汰，再对剩余版本限制份数（始终保留最新的）。
/// `dry_run = true` 时只统计不删除。
pub fn prune_versions(
    base: &Path,
    max_days: Option<u64>,
    max_versions: Option<usize>,
    dry_run: bool,
) -> io::Result<PruneReport> {
    let versions = list_versions(base)?;
    let now = SystemTime::now();
    let mut report = PruneReport {
        kept: versions.len(),
        ..PruneReport::default()
    };
    if max_days.is_none() && max_versions.is_none() {
        return Ok(report);
    }
    let cutoff = max_days.map(|d| now.checked_sub(Duration::from_secs(d.saturating_mul(86_400))));
    let mut to_remove = Vec::new();
    let mut survivors = Vec::new();
    for v in versions {
        let too_old = cutoff.flatten().map(|c| v.time < c).unwrap_or(false);
        if too_old {
            to_remove.push(v);
        } else {
            survivors.push(v);
        }
    }
    if let Some(limit) = max_versions {
        // survivors 已从新到旧排序；limit 大于剩余数量时无需清理
        if survivors.len() > limit {
            for v in survivors.drain(limit..) {
                to_remove.push(v);
            }
        }
    }
    report.kept = survivors.len();
    for v in to_remove {
        report.freed_bytes += v.bytes;
        if dry_run {
            report.removed.push(v.name);
            continue;
        }
        // 二次确认：删除前校验仍为合法版本目录，防止竞态替换。
        if parse_version_name(&v.name).is_none()
            || fs::symlink_metadata(&v.path)
                .map(|m| !m.is_dir() || m.file_type().is_symlink())
                .unwrap_or(true)
        {
            report
                .errors
                .push((v.name, "版本目录已变化，跳过清理".into()));
            continue;
        }
        match fs::remove_dir_all(&v.path) {
            Ok(()) => report.removed.push(v.name),
            Err(e) => report.errors.push((v.name, e.to_string())),
        }
    }
    report.removed.sort();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ffs-rs-backup-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_version_names() {
        let t = parse_version_name("20260102-153000Z").unwrap();
        assert_eq!(t.duration_since(UNIX_EPOCH).unwrap().as_secs(), 1767367800);
        assert!(parse_version_name("20260102-153000Z-1").is_some());
        assert!(parse_version_name("20260102-153000Z-12").is_some());
        assert!(parse_version_name("20261302-153000Z").is_none());
        assert!(parse_version_name("20260102-253000Z").is_none());
        assert!(parse_version_name("my-important-folder").is_none());
        assert!(parse_version_name("20260102-153000Z-0").is_none());
        assert!(parse_version_name("20260102-153000Z-ab").is_none());
    }

    #[test]
    fn list_and_prune_keep_newest_and_ignore_foreign_dirs() {
        let dir = temp_dir("prune");
        let names = [
            "20260101-000000Z",
            "20260102-000000Z",
            "20260103-000000Z",
            "20260104-000000Z",
        ];
        for name in names {
            let p = dir.join(name).join("right").join("data.txt");
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "hello").unwrap();
        }
        // 非备份目录绝不能被清理
        fs::create_dir_all(dir.join("my-notes")).unwrap();
        fs::write(dir.join("my-notes").join("a.txt"), "important").unwrap();

        let versions = list_versions(&dir).unwrap();
        assert_eq!(versions.len(), 4);
        assert_eq!(versions[0].name, "20260104-000000Z");
        assert_eq!(versions[0].entries, 2);
        assert_eq!(versions[0].bytes, 5);

        // dry-run 只统计不删除
        let preview = prune_versions(&dir, None, Some(2), true).unwrap();
        assert_eq!(preview.removed.len(), 2);
        assert_eq!(preview.kept, 2);
        assert_eq!(list_versions(&dir).unwrap().len(), 4);

        // 实际清理：最多保留 2 份
        let report = prune_versions(&dir, None, Some(2), false).unwrap();
        assert_eq!(report.removed, vec!["20260101-000000Z", "20260102-000000Z"]);
        assert_eq!(report.kept, 2);
        assert!(report.freed_bytes >= 10);
        assert!(dir.join("20260103-000000Z").is_dir());
        assert!(dir.join("20260104-000000Z").is_dir());
        assert!(dir.join("my-notes").join("a.txt").is_file());

        // max_versions 大于现有版本数时不应 panic，也不清理任何版本
        let report = prune_versions(&dir, None, Some(99), false).unwrap();
        assert!(report.removed.is_empty());
        assert_eq!(report.kept, 2);

        // 按天数清理：保留极短窗口（1 天）将淘汰剩余全部旧版本
        let report = prune_versions(&dir, Some(1), None, false).unwrap();
        assert_eq!(report.kept, 0);
        assert_eq!(report.removed.len(), 2);
        assert!(dir.join("my-notes").join("a.txt").is_file());

        let _ = fs::remove_dir_all(&dir);
    }
}
