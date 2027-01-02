//! 会话配置持久化（自动保存 / 自动恢复）。
//!
//! 配置文件位置：
//! - Windows：`%APPDATA%\ffs-rs\config.json`
//! - Linux / macOS：`$XDG_CONFIG_HOME/ffs-rs/config.json`（未设置时为 `~/.config/ffs-rs/config.json`）
//!
//! 设计要点：
//! - 只保存界面设置与最近使用的目录对，不保存比较结果，也不保存任何认证信息；
//! - JSON 字段带 `#[serde(default)]`，新增字段不会破坏旧配置；未知字段自动忽略；
//! - 写入走同目录临时文件 + `sync_all` + 重命名，避免中断产生半截配置；
//! - 文件损坏或超过 [`MAX_CONFIG_BYTES`] 时回退默认值，绝不阻塞启动。

use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// 配置文件最大允许体积（防止异常文件拖慢启动）。
pub const MAX_CONFIG_BYTES: u64 = 64 * 1024;

/// 主题偏好。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePref {
    #[default]
    Light,
    Dark,
}

/// 会话配置。所有字段都有默认值，允许配置文件只包含部分字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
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
    pub theme: ThemePref,
    pub log_open: bool,
    pub settings_open: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            left: String::new(),
            right: String::new(),
            mode: "twoway".into(),
            conflict: "keepnewer".into(),
            use_hash: false,
            backup_on: true,
            backup_dir: String::new(),
            include: String::new(),
            exclude: "*.tmp".into(),
            theme: ThemePref::Light,
            log_open: true,
            settings_open: false,
        }
    }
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
pub fn load() -> Result<Option<AppConfig>, String> {
    let Some(path) = config_path() else {
        return Ok(None);
    };
    load_from(&path)
}

/// 从指定路径读取（便于单测注入临时文件）。
pub fn load_from(path: &Path) -> Result<Option<AppConfig>, String> {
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
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| format!("配置文件格式错误 {}（将使用默认设置）: {e}", path.display()))
}

/// 原子保存配置，返回写入路径。
pub fn save(config: &AppConfig) -> io::Result<PathBuf> {
    let path = config_path().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "无法确定配置目录（HOME/APPDATA 未设置）",
        )
    })?;
    save_to(&path, config)?;
    Ok(path)
}

/// 写入指定路径（便于单测注入临时文件）。
pub fn save_to(path: &Path, config: &AppConfig) -> io::Result<()> {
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
        let cfg = AppConfig {
            left: "/tmp/l".into(),
            right: "/tmp/r".into(),
            mode: "mirror".into(),
            conflict: "skip".into(),
            use_hash: true,
            backup_on: false,
            backup_dir: "/tmp/bak".into(),
            include: "*.rs".into(),
            exclude: "*.tmp, node_modules/".into(),
            theme: ThemePref::Dark,
            log_open: false,
            settings_open: true,
        };
        save_to(&path, &cfg).unwrap();
        assert_eq!(load_from(&path).unwrap(), Some(cfg));

        // 只写部分字段，其余字段应取默认值
        fs::write(&path, r#"{"mode":"update","theme":"dark"}"#).unwrap();
        let partial = load_from(&path).unwrap().unwrap();
        assert_eq!(partial.mode, "update");
        assert_eq!(partial.theme, ThemePref::Dark);
        assert_eq!(partial.exclude, "*.tmp");
        assert!(partial.backup_on);
        assert_eq!(partial.conflict, "keepnewer");

        let _ = fs::remove_dir_all(&dir);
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
}
