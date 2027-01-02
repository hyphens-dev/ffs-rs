//! 配置持久化：多组目录对（配置档）+ 全局界面偏好。
//!
//! 配置文件位置：
//! - Windows：`%APPDATA%\ffs-rs\config.json`
//! - Linux / macOS：`$XDG_CONFIG_HOME/ffs-rs/config.json`（未设置时为 `~/.config/ffs-rs/config.json`）
//!
//! 设计要点：
//! - v1（单组目录对，扁平 JSON）自动迁移为只含一个配置档的 v2，不丢用户设置；
//! - v2 保存多个配置档、当前激活项、实时监视与备份保留策略；
//! - 只保存路径与设置，绝不保存密码或认证信息；
//! - JSON 字段带 `#[serde(default)]`，新增字段不会破坏旧配置；未知字段自动忽略；
//! - 写入走同目录临时文件 + `sync_all` + 重命名，避免中断产生半截配置；
//! - 文件损坏或超过 [`MAX_CONFIG_BYTES`] 时回退默认值，绝不阻塞启动。

use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// 配置文件最大允许体积（防止异常文件拖慢启动）。
pub const MAX_CONFIG_BYTES: u64 = 128 * 1024;
/// 配置档数量上限。
pub const MAX_PROFILES: usize = 64;
/// 监视间隔允许范围（秒）。
pub const MIN_WATCH_INTERVAL_SECS: u64 = 1;
pub const MAX_WATCH_INTERVAL_SECS: u64 = 3600;

/// 主题偏好。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePref {
    #[default]
    Light,
    Dark,
}

/// 单组目录对配置（配置档）。所有字段都有默认值，允许 JSON 只包含部分字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub left: String,
    pub right: String,
    /// `"twoway"` | `"mirror"` | `"update"`；非法值在加载时回退默认模式。
    pub mode: String,
    /// `"keepnewer"` | `"skip"` | `"reportonly"`；非法值在加载时回退默认策略。
    pub conflict: String,
    pub use_hash: bool,
    pub backup_on: bool,
    pub backup_dir: String,
    pub include: String,
    pub exclude: String,
    /// 是否开启实时监视。
    pub watch_enabled: bool,
    /// 快照轮询间隔（秒），1..=3600。
    pub watch_interval_secs: u64,
    /// 监视到变化时是否自动同步（仅对无删除、无冲突的安全计划生效）。
    pub auto_sync: bool,
    /// 版本化备份：超过该天数的备份版本自动清理（None = 不限）。
    pub backup_retention_days: Option<u64>,
    /// 版本化备份：最多保留的备份版本数（None = 不限）。
    pub backup_max_versions: Option<usize>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "默认配置".into(),
            left: String::new(),
            right: String::new(),
            mode: "twoway".into(),
            conflict: "keepnewer".into(),
            use_hash: false,
            backup_on: true,
            backup_dir: String::new(),
            include: String::new(),
            exclude: "*.tmp".into(),
            watch_enabled: false,
            watch_interval_secs: 5,
            auto_sync: false,
            backup_retention_days: None,
            backup_max_versions: None,
        }
    }
}

impl Profile {
    /// 创建一个带新 ID 的配置档（复制自 `base` 或默认值）。
    pub fn create(name: impl Into<String>, base: Option<&Profile>) -> Self {
        let mut p = base.cloned().unwrap_or_default();
        p.id = new_id();
        p.name = name.into();
        p
    }

    /// 规范化枚举字段与范围，避免损坏的配置导致界面异常。
    pub fn normalize(&mut self) {
        if self.id.is_empty() {
            self.id = new_id();
        }
        if self.name.trim().is_empty() {
            self.name = "未命名配置".into();
        } else {
            self.name = self.name.trim().to_string();
        }
        if !matches!(self.mode.as_str(), "twoway" | "mirror" | "update") {
            self.mode = "twoway".into();
        }
        if !matches!(self.conflict.as_str(), "keepnewer" | "skip" | "reportonly") {
            self.conflict = "keepnewer".into();
        }
        self.watch_interval_secs = self
            .watch_interval_secs
            .clamp(MIN_WATCH_INTERVAL_SECS, MAX_WATCH_INTERVAL_SECS);
        // 不合法或为 0 的保留策略视作「不限制」。
        if self.backup_retention_days == Some(0) {
            self.backup_retention_days = None;
        }
        if self.backup_max_versions == Some(0) {
            self.backup_max_versions = None;
        }
    }
}

/// v2 配置文件根结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfilesConfig {
    pub version: u32,
    pub active_id: String,
    pub profiles: Vec<Profile>,
    pub theme: ThemePref,
    pub log_open: bool,
    pub settings_open: bool,
}

impl Default for ProfilesConfig {
    fn default() -> Self {
        let mut cfg = Self {
            version: 2,
            active_id: String::new(),
            profiles: vec![Profile::default()],
            theme: ThemePref::Light,
            log_open: true,
            settings_open: false,
        };
        cfg.normalize();
        cfg
    }
}

impl ProfilesConfig {
    /// 当前激活的配置档（保证存在）。
    pub fn active(&self) -> &Profile {
        self.profiles
            .iter()
            .find(|p| p.id == self.active_id)
            .unwrap_or(&self.profiles[0])
    }

    pub fn active_mut(&mut self) -> &mut Profile {
        let idx = self
            .profiles
            .iter()
            .position(|p| p.id == self.active_id)
            .unwrap_or(0);
        &mut self.profiles[idx]
    }

    pub fn select(&mut self, id: &str) -> bool {
        if self.profiles.iter().any(|p| p.id == id) {
            self.active_id = id.to_string();
            true
        } else {
            false
        }
    }

    /// 新增配置档并激活；达到上限时返回 Err。
    pub fn add(&mut self, mut profile: Profile) -> Result<&Profile, String> {
        if self.profiles.len() >= MAX_PROFILES {
            return Err(format!("配置档数量已达上限 {MAX_PROFILES}"));
        }
        if self.profiles.iter().any(|p| p.name == profile.name) {
            return Err(format!("已存在同名配置档「{}」", profile.name));
        }
        profile.normalize();
        if self.profiles.iter().any(|p| p.id == profile.id) {
            return Err("配置档 ID 冲突".into());
        }
        self.active_id = profile.id.clone();
        self.profiles.push(profile);
        Ok(self.profiles.last().unwrap())
    }

    /// 删除指定配置档；至少保留一个，删除当前激活项后切到第一个。
    pub fn remove(&mut self, id: &str) -> Result<(), String> {
        if self.profiles.len() <= 1 {
            return Err("至少保留一个配置档".into());
        }
        let Some(idx) = self.profiles.iter().position(|p| p.id == id) else {
            return Err("找不到该配置档".into());
        };
        self.profiles.remove(idx);
        if self.active_id == id {
            self.active_id = self.profiles[0].id.clone();
        }
        Ok(())
    }

    /// 重命名配置档，重名时拒绝。
    pub fn rename(&mut self, id: &str, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("配置档名称不能为空".into());
        }
        if self.profiles.iter().any(|p| p.id != id && p.name == name) {
            return Err(format!("已存在同名配置档「{name}」"));
        }
        let Some(p) = self.profiles.iter_mut().find(|p| p.id == id) else {
            return Err("找不到该配置档".into());
        };
        p.name = name.to_string();
        Ok(())
    }

    /// 加载后规范化，确保任何情况下都可用。
    pub fn normalize(&mut self) {
        if self.profiles.is_empty() {
            self.profiles.push(Profile::default());
        }
        for p in &mut self.profiles {
            p.normalize();
        }
        self.profiles.truncate(MAX_PROFILES);
        let mut seen_ids = std::collections::HashSet::new();
        let mut used_names = std::collections::HashSet::new();
        for p in &mut self.profiles {
            let base_id = p.id.clone();
            let mut n = 1;
            while !seen_ids.insert(p.id.clone()) {
                p.id = format!("{base_id}-{n}");
                n += 1;
            }
            let base_name = p.name.clone();
            let mut n = 1;
            while !used_names.insert(p.name.clone()) {
                p.name = format!("{base_name} ({n})");
                n += 1;
            }
        }
        if !self.profiles.iter().any(|p| p.id == self.active_id) {
            self.active_id = self.profiles[0].id.clone();
        }
    }
}

/// v1 扁平配置（自动迁移到 v2）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct LegacyConfig {
    left: String,
    right: String,
    mode: String,
    conflict: String,
    use_hash: bool,
    backup_on: bool,
    backup_dir: String,
    include: String,
    exclude: String,
    theme: ThemePref,
    log_open: bool,
    settings_open: bool,
}

impl Default for LegacyConfig {
    fn default() -> Self {
        let p = Profile::default();
        Self {
            left: p.left,
            right: p.right,
            mode: p.mode,
            conflict: p.conflict,
            use_hash: p.use_hash,
            backup_on: p.backup_on,
            backup_dir: p.backup_dir,
            include: p.include,
            exclude: p.exclude,
            theme: ThemePref::Light,
            log_open: true,
            settings_open: false,
        }
    }
}

impl From<LegacyConfig> for ProfilesConfig {
    fn from(old: LegacyConfig) -> Self {
        let mut profile = Profile {
            left: old.left,
            right: old.right,
            mode: old.mode,
            conflict: old.conflict,
            use_hash: old.use_hash,
            backup_on: old.backup_on,
            backup_dir: old.backup_dir,
            include: old.include,
            exclude: old.exclude,
            ..Profile::default()
        };
        profile.normalize();
        Self {
            version: 2,
            active_id: profile.id.clone(),
            profiles: vec![profile],
            theme: old.theme,
            log_open: old.log_open,
            settings_open: old.settings_open,
        }
    }
}

/// 生成短随机 ID（不依赖额外 crate，碰撞时由 normalize 兜底）。
fn new_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("p-{:x}-{:x}", nanos as u64, n)
}

/// 配置文件目录；无法定位 HOME/APPDATA 时返回 `None`（退化为不持久化）。
pub fn config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(|v| PathBuf::from(v).join("ffs-rs"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".config"))
            })
            .map(|p| p.join("ffs-rs"))
    }
}

/// 配置文件完整路径。
pub fn config_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("config.json"))
}

/// 从磁盘读取配置。`Ok(None)` 表示首次启动（文件不存在）。
/// 文件过大、JSON 损坏或字段类型不合法时返回 `Err(说明)`，由调用方记入日志并回退默认。
pub fn load() -> Result<Option<ProfilesConfig>, String> {
    let Some(path) = config_path() else {
        return Ok(None);
    };
    load_from(&path)
}

/// 从指定路径读取（便于单测与 CLI 注入临时文件）。
pub fn load_from(path: &Path) -> Result<Option<ProfilesConfig>, String> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("读取配置失败 {}: {e}", path.display())),
    };
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(format!(
            "配置文件过大（{} > {} 字节），已忽略",
            meta.len(),
            MAX_CONFIG_BYTES
        ));
    }
    let mut text = String::new();
    File::open(path)
        .and_then(|mut f| f.read_to_string(&mut text))
        .map_err(|e| format!("读取配置失败 {}: {e}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("配置文件格式错误 {}（将使用默认设置）: {e}", path.display()))?;
    // v2 含 "profiles" 数组；旧版 v1 为扁平的单组配置。
    let mut cfg: ProfilesConfig = if value.get("profiles").is_some() {
        serde_json::from_value(value)
            .map_err(|e| format!("配置文件格式错误 {}（将使用默认设置）: {e}", path.display()))?
    } else {
        let old: LegacyConfig = serde_json::from_value(value)
            .map_err(|e| format!("配置文件格式错误 {}（将使用默认设置）: {e}", path.display()))?;
        old.into()
    };
    cfg.normalize();
    Ok(Some(cfg))
}

/// 原子保存配置，返回写入路径。
pub fn save(config: &ProfilesConfig) -> io::Result<PathBuf> {
    let path = config_path().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "无法确定配置目录（HOME/APPDATA 未设置）",
        )
    })?;
    save_to(&path, config)?;
    Ok(path)
}

/// 写入指定路径（便于单测与 CLI 注入临时文件）。
pub fn save_to(path: &Path, config: &ProfilesConfig) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(config)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let tmp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    // Windows 的 rename 不能覆盖已存在文件；Unix 可直接原子替换。
    #[cfg(windows)]
    if path.exists() {
        fs::remove_file(path)?;
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ffs-rs-config-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn roundtrip_and_partial_config() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("config.json");
        let mut cfg = ProfilesConfig::default();
        cfg.active_mut().left = "/tmp/l".into();
        cfg.active_mut().right = "/tmp/r".into();
        cfg.active_mut().mode = "mirror".into();
        cfg.active_mut().conflict = "skip".into();
        cfg.active_mut().use_hash = true;
        cfg.active_mut().backup_on = false;
        cfg.active_mut().backup_dir = "/tmp/bak".into();
        cfg.active_mut().include = "*.rs".into();
        cfg.active_mut().exclude = "*.tmp, node_modules/".into();
        cfg.active_mut().watch_enabled = true;
        cfg.active_mut().watch_interval_secs = 12;
        cfg.active_mut().auto_sync = true;
        cfg.active_mut().backup_retention_days = Some(30);
        cfg.active_mut().backup_max_versions = Some(10);
        cfg.theme = ThemePref::Dark;
        cfg.log_open = false;
        cfg.settings_open = true;

        save_to(&path, &cfg).unwrap();
        assert_eq!(load_from(&path).unwrap(), Some(cfg));

        // 只写部分字段，其余取默认值
        fs::write(&path, r#"{"mode":"update","theme":"dark"}"#).unwrap();
        let partial = load_from(&path).unwrap().unwrap();
        assert_eq!(partial.active().mode, "update");
        assert_eq!(partial.theme, ThemePref::Dark);
        assert_eq!(partial.active().exclude, "*.tmp");
        assert!(partial.active().backup_on);
        assert_eq!(partial.active().conflict, "keepnewer");
        assert!(!partial.active().watch_enabled);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_v1_config_migrates() {
        let dir = temp_dir("legacy");
        let path = dir.join("config.json");
        fs::write(
            &path,
            r#"{"left":"/old/l","right":"/old/r","mode":"update","theme":"dark","exclude":"*.log"}"#,
        )
        .unwrap();
        let cfg = load_from(&path).unwrap().unwrap();
        assert_eq!(cfg.profiles.len(), 1);
        assert_eq!(cfg.version, 2);
        assert_eq!(cfg.active().left, "/old/l");
        assert_eq!(cfg.active().right, "/old/r");
        assert_eq!(cfg.active().mode, "update");
        assert_eq!(cfg.active().exclude, "*.log");
        assert_eq!(cfg.theme, ThemePref::Dark);
        // 再保存后应以 v2 形式读回
        save_to(&path, &cfg).unwrap();
        assert_eq!(load_from(&path).unwrap(), Some(cfg));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multiple_profiles_add_switch_rename_remove() {
        let mut cfg = ProfilesConfig::default();
        let first_id = cfg.active().id.clone();
        let base = cfg.active().clone();
        let second = Profile::create("备份任务", Some(&base));
        let second_id = second.id.clone();
        cfg.add(second).unwrap();
        assert_eq!(cfg.active().id, second_id);
        assert_eq!(cfg.active().name, "备份任务");
        assert_eq!(cfg.active().left, base.left);
        assert!(cfg.select(&first_id));
        assert_eq!(cfg.active().id, first_id);
        assert!(!cfg.select("missing"));
        assert!(cfg.add(Profile::create("默认配置", None)).is_err());
        cfg.rename(&second_id, "站点镜像").unwrap();
        assert_eq!(
            cfg.profiles
                .iter()
                .find(|p| p.id == second_id)
                .unwrap()
                .name,
            "站点镜像"
        );
        assert!(cfg.rename(&second_id, "默认配置").is_err());
        assert!(cfg.remove(&second_id).is_ok());
        assert_eq!(cfg.profiles.len(), 1);
        assert!(cfg.remove(&first_id).is_err());
    }

    #[test]
    fn missing_and_corrupt_config_fallback() {
        let dir = temp_dir("corrupt");
        let path = dir.join("config.json");
        assert_eq!(load_from(&path).unwrap(), None);
        fs::write(&path, "{not valid json").unwrap();
        assert!(load_from(&path).is_err());
        fs::write(&path, "x".repeat(MAX_CONFIG_BYTES as usize + 1)).unwrap();
        assert!(load_from(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_repairs_invalid_fields() {
        let mut cfg = ProfilesConfig {
            active_id: "nope".into(),
            profiles: vec![Profile {
                id: String::new(),
                name: " ".into(),
                mode: "bogus".into(),
                conflict: "bogus".into(),
                watch_interval_secs: 0,
                backup_retention_days: Some(0),
                backup_max_versions: Some(0),
                ..Profile::default()
            }],
            ..ProfilesConfig::default()
        };
        cfg.normalize();
        assert_eq!(cfg.active().mode, "twoway");
        assert_eq!(cfg.active().conflict, "keepnewer");
        assert_eq!(cfg.active().watch_interval_secs, MIN_WATCH_INTERVAL_SECS);
        assert_eq!(cfg.active().backup_retention_days, None);
        assert_eq!(cfg.active().backup_max_versions, None);
        assert_eq!(cfg.active_id, cfg.profiles[0].id);
    }
}
