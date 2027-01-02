//! SFTP 远程目录支持（纯 Rust，基于 russh + russh-sftp）。
//!
//! 路径格式：`sftp://[user[:password]@]host[:port]/path`
//! - 密码不写入配置文件；优先级：URL 内密码 > `FFS_SFTP_PASSWORD` > 私钥认证。
//! - 主机密钥默认按 `~/.ssh/known_hosts` 严格校验；设置 `FFS_SFTP_ACCEPT_NEW_HOST=1`
//!   才允许把首次见到的主机密钥写入 known_hosts（TOFU）。密钥变更始终拒绝。
//! - 私钥路径：`FFS_SFTP_KEY`（否则依次尝试 `~/.ssh/id_ed25519`、`~/.ssh/id_rsa`），
//!   加密私钥口令取 `FFS_SFTP_KEY_PASSPHRASE`。
//!
//! 比较与计划复用 `engine` 的口径：远程文件树被收集为同样的 `Meta` 映射，
//! 交给 `engine::classify` / `engine::plan` 判定；执行阶段按 `PlannedAction`
//! 逐项通过 SFTP 传输。删除仍遵守 `DeletePolicy`，远程删除走备份时会先把
//! 文件下载到本地备份目录再删除远端，绝不裸删。

use crate::backup::{self, fmt_bytes};
use crate::cli::{EXIT_OK, EXIT_USAGE};
use crate::engine::{
    self, Action, CompareOptions, ContentHasher, DeletePolicy, DiffEntry, DiffKind, EntryKind,
    ExecError, Meta, PlannedAction, Progress, SyncReport,
};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::FileAttributes;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::runtime::Runtime;

const DEFAULT_PORT: u16 = 22;
const CHUNK: usize = 64 * 1024;

/// 解析后的 SFTP 位置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteLocation {
    pub user: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub password: Option<String>,
}

impl RemoteLocation {
    /// 规范化远程根路径（空路径视作 `.`）。
    pub fn root(&self) -> &str {
        if self.path.is_empty() {
            "."
        } else {
            self.path.trim_end_matches('/')
        }
    }

    /// 拼接相对路径，拒绝 `..` 与绝对路径分量穿越。
    pub fn join_rel(&self, rel: &Path) -> Result<String, String> {
        let mut out = String::from(self.root());
        for c in rel.components() {
            match c {
                Component::Normal(s) => {
                    out.push('/');
                    out.push_str(&s.to_string_lossy());
                }
                _ => return Err(format!("非法远程相对路径: {}", rel.display())),
            }
        }
        Ok(out)
    }
}

/// 去掉 `sftp://` URL 中可能内嵌的密码，避免被写入配置文件或日志。
pub fn strip_credentials(input: &str) -> String {
    let Some(loc) = parse_location(input) else {
        return input.to_string();
    };
    if loc.password.is_none() {
        return input.to_string();
    }
    let path = if loc.path.is_empty() {
        String::new()
    } else {
        loc.path.clone()
    };
    format!("sftp://{}@{}:{}{}", loc.user, loc.host, loc.port, path)
}

/// 判断输入是否为受支持的 `sftp://` 位置。
pub fn is_remote(s: &str) -> bool {
    parse_location(s).is_some()
}

pub fn parse_location(input: &str) -> Option<RemoteLocation> {
    let rest = input.trim().strip_prefix("sftp://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return None;
    }
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };
    if hostport.is_empty() {
        return None;
    }
    let (user, password) = match userinfo {
        Some(u) => {
            let (user, pass) = match u.split_once(':') {
                Some((a, b)) => (a, Some(percent_decode(b))),
                None => (u, None),
            };
            (user.to_string(), pass)
        }
        None => (
            std::env::var("USER")
                .or_else(|_| std::env::var("USERNAME"))
                .unwrap_or_else(|_| "root".into()),
            None,
        ),
    };
    let (host, port) = if let Some(h) = hostport.strip_prefix('[') {
        let (addr, p) = h.split_once("]:")?;
        (addr.to_string(), p.parse::<u16>().ok()?)
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().ok()?),
            None => (hostport.to_string(), DEFAULT_PORT),
        }
    };
    if host.is_empty() {
        return None;
    }
    Some(RemoteLocation {
        user,
        host,
        port,
        path: path.to_string(),
        password,
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct SftpHandler {
    host: String,
    port: u16,
    allow_new_host: bool,
}

impl russh::client::Handler for SftpHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = match server_public_key {
            russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } => key,
            // known_hosts 记录的是普通主机公钥，不接受主机证书（除非用户另行扩展）。
            russh::keys::PublicKeyOrCertificate::Certificate(_) => {
                return Err(russh::Error::UnknownKey)
            }
        };
        match russh::keys::check_known_hosts(&self.host, self.port, key) {
            Ok(true) => Ok(true),
            Ok(false) => {
                if self.allow_new_host {
                    eprintln!(
                        "提示：已将 {}:{} 的主机密钥写入 ~/.ssh/known_hosts",
                        self.host, self.port
                    );
                    russh::keys::known_hosts::learn_known_hosts(&self.host, self.port, key)
                        .map_err(|_e| russh::Error::UnknownKey)?;
                    Ok(true)
                } else {
                    eprintln!(
                        "拒绝连接：{}:{} 不在 ~/.ssh/known_hosts 中。请先通过 ssh 确认主机指纹，或设置 FFS_SFTP_ACCEPT_NEW_HOST=1 首次信任。",
                        self.host, self.port
                    );
                    Err(russh::Error::UnknownKey)
                }
            }
            Err(e) => {
                eprintln!("拒绝连接：主机密钥校验失败（{e}）");
                Err(russh::Error::UnknownKey)
            }
        }
    }
}

/// 同步封装的 SFTP 客户端（内部使用独立 tokio 运行时，可在普通线程调用）。
pub struct SftpClient {
    rt: Runtime,
    sftp: SftpSession,
    _ssh: russh::client::Handle<SftpHandler>,
    loc: RemoteLocation,
}

impl SftpClient {
    pub fn connect(loc: &RemoteLocation) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("创建异步运行时失败: {e}"))?;
        let allow_new_host = std::env::var("FFS_SFTP_ACCEPT_NEW_HOST")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let handler = SftpHandler {
            host: loc.host.clone(),
            port: loc.port,
            allow_new_host,
        };
        let addr = (loc.host.as_str(), loc.port);
        let mut ssh = rt
            .block_on(russh::client::connect(
                Arc::new(russh::client::Config::default()),
                addr,
                handler,
            ))
            .map_err(|e| format!("SSH 连接 {}:{} 失败: {e}", loc.host, loc.port))?;
        let password = loc
            .password
            .clone()
            .or_else(|| std::env::var("FFS_SFTP_PASSWORD").ok());
        let authed = if let Some(pass) = password {
            rt.block_on(ssh.authenticate_password(&loc.user, pass))
                .map_err(|e| format!("SFTP 密码认证失败: {e}"))?
                .success()
        } else {
            authenticate_key(&mut ssh, &loc.user, &rt)?
        };
        if !authed {
            return Err(format!("SFTP 认证被拒绝（用户 {}）", loc.user));
        }
        let channel = rt
            .block_on(ssh.channel_open_session())
            .map_err(|e| format!("打开 SSH 会话失败: {e}"))?;
        rt.block_on(channel.request_subsystem(true, "sftp"))
            .map_err(|e| format!("启动 SFTP 子系统失败: {e}"))?;
        let sftp = rt
            .block_on(SftpSession::new(channel.into_stream()))
            .map_err(|e| format!("初始化 SFTP 会话失败: {e}"))?;
        Ok(Self {
            rt,
            sftp,
            _ssh: ssh,
            loc: loc.clone(),
        })
    }

    pub fn check_root(&self) -> Result<(), String> {
        let root = self.loc.root().to_string();
        let attrs = self
            .rt
            .block_on(self.sftp.metadata(root.as_str()))
            .map_err(|e| format!("读取远程目录 {root} 失败: {e}"))?;
        if !attrs.is_dir() {
            return Err(format!("远程路径不是目录: {root}"));
        }
        Ok(())
    }

    pub fn metadata(&self, rel: &Path) -> Result<FileAttributes, String> {
        let path = self.loc.join_rel(rel)?;
        self.rt
            .block_on(self.sftp.metadata(path.as_str()))
            .map_err(|e| format!("读取远程元数据 {path} 失败: {e}"))
    }

    /// 递归收集远程文件树，口径与 `engine::collect_side` 一致（不跟随符号链接）。
    pub fn collect_tree(
        &self,
        options: &CompareOptions,
    ) -> Result<BTreeMap<PathBuf, Meta>, String> {
        let mut map = BTreeMap::new();
        let mut stack: Vec<String> = vec![self.loc.root().to_string()];
        while let Some(dir) = stack.pop() {
            let mut entries = self
                .rt
                .block_on(self.sftp.read_dir(dir.as_str()))
                .map_err(|e| format!("读取远程目录 {dir} 失败: {e}"))?;
            let mut items: Vec<(String, FileAttributes)> = Vec::new();
            for e in &mut entries {
                items.push((e.file_name().to_string(), e.metadata()));
            }
            items.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, attrs) in items {
                if name.contains(".ffs-rs-tmp-") {
                    continue;
                }
                let child = format!("{}/{}", dir.trim_end_matches('/'), name);
                let rel = strip_root(self.loc.root(), &child);
                let rel_path = PathBuf::from(&rel);
                let kind = if attrs.is_symlink() {
                    EntryKind::Symlink
                } else if attrs.is_dir() {
                    EntryKind::Dir
                } else if attrs.file_type().is_file() {
                    EntryKind::File
                } else {
                    EntryKind::Other
                };
                let is_dir = kind == EntryKind::Dir;
                if engine::is_excluded(&rel_path, is_dir, options) {
                    continue;
                }
                if is_dir {
                    stack.push(child);
                } else if !options.include.is_empty()
                    && !engine::is_included(&rel_path, false, options)
                {
                    continue;
                }
                map.insert(
                    rel_path,
                    Meta {
                        kind,
                        size: if kind == EntryKind::File {
                            attrs.size
                        } else {
                            None
                        },
                        mtime: attrs
                            .mtime
                            .map(|s| UNIX_EPOCH + Duration::from_secs(s as u64)),
                    },
                );
            }
        }
        Ok(map)
    }

    pub fn read_file(&self, rel: &Path) -> Result<Vec<u8>, String> {
        let path = self.loc.join_rel(rel)?;
        self.rt
            .block_on(self.sftp.read(path.as_str()))
            .map_err(|e| format!("读取远程文件 {path} 失败: {e}"))
    }

    pub fn write_file(
        &self,
        rel: &Path,
        data: &[u8],
        mtime: Option<SystemTime>,
    ) -> Result<(), String> {
        let path = self.loc.join_rel(rel)?;
        if let Some(parent) = rel.parent() {
            if !parent.as_os_str().is_empty() {
                self.create_dir_rel(parent)?;
            }
        }
        let tmp = format!("{}.ffs-rs-tmp-{}", path, std::process::id());
        self.rt
            .block_on(self.sftp.write(tmp.as_str(), data))
            .map_err(|e| format!("写入远程临时文件 {tmp} 失败: {e}"))?;
        if let Some(t) = mtime {
            let secs = t
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as u32)
                .unwrap_or(0);
            let attrs = FileAttributes {
                mtime: Some(secs),
                ..Default::default()
            };
            let _ = self
                .rt
                .block_on(self.sftp.set_metadata(tmp.as_str(), attrs));
        }
        // posix_rename 支持覆盖；不支持时退化为删除目标再重命名。
        let replaced = self
            .rt
            .block_on(self.sftp.posix_rename(tmp.as_str(), path.as_str()))
            .unwrap_or(false);
        if !replaced {
            let _ = self.rt.block_on(self.sftp.remove_file(path.as_str()));
            self.rt
                .block_on(self.sftp.rename(tmp.as_str(), path.as_str()))
                .map_err(|e| {
                    let _ = self.rt.block_on(self.sftp.remove_file(tmp.as_str()));
                    format!("远程文件落位 {path} 失败: {e}")
                })?;
        }
        Ok(())
    }

    pub fn create_dir_rel(&self, rel: &Path) -> Result<(), String> {
        let mut cur = String::new();
        for c in rel.components() {
            match c {
                Component::Normal(s) => {
                    cur.push('/');
                    cur.push_str(&s.to_string_lossy());
                    let full = format!("{}{}", self.loc.root(), cur);
                    if let Err(e) = self.rt.block_on(self.sftp.create_dir(full.as_str())) {
                        let exists = self
                            .rt
                            .block_on(self.sftp.metadata(full.as_str()))
                            .map(|a| a.is_dir())
                            .unwrap_or(false);
                        if !exists {
                            return Err(format!("创建远程目录 {full} 失败: {e}"));
                        }
                    }
                }
                _ => return Err(format!("非法远程目录路径: {}", rel.display())),
            }
        }
        Ok(())
    }

    pub fn remove_file(&self, rel: &Path) -> Result<(), String> {
        let path = self.loc.join_rel(rel)?;
        self.rt
            .block_on(self.sftp.remove_file(path.as_str()))
            .map_err(|e| format!("删除远程文件 {path} 失败: {e}"))
    }

    pub fn remove_dir(&self, rel: &Path) -> Result<(), String> {
        let path = self.loc.join_rel(rel)?;
        self.rt
            .block_on(self.sftp.remove_dir(path.as_str()))
            .map_err(|e| format!("删除远程目录 {path} 失败: {e}"))
    }

    pub fn remote_hash(&self, rel: &Path) -> Result<u64, String> {
        let bytes = self.read_file(rel)?;
        let mut h = ContentHasher::new();
        h.update(&bytes);
        Ok(h.finish())
    }
}

fn authenticate_key(
    ssh: &mut russh::client::Handle<SftpHandler>,
    user: &str,
    rt: &Runtime,
) -> Result<bool, String> {
    let key_path = std::env::var("FFS_SFTP_KEY")
        .map(PathBuf::from)
        .ok()
        .filter(|p| p.is_file())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(".ssh").join("id_ed25519"))
                .filter(|p| p.is_file())
        })
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(".ssh").join("id_rsa"))
                .filter(|p| p.is_file())
        });
    let Some(path) = key_path else {
        return Err(
            "未找到 SSH 私钥，且未提供密码（可设 FFS_SFTP_KEY 或 FFS_SFTP_PASSWORD）".into(),
        );
    };
    let passphrase = std::env::var("FFS_SFTP_KEY_PASSPHRASE").ok();
    let key = russh::keys::load_secret_key(&path, passphrase.as_deref())
        .map_err(|e| format!("加载私钥 {} 失败: {e}", path.display()))?;
    let rsa_hash = rt
        .block_on(ssh.best_supported_rsa_hash())
        .map_err(|e| format!("查询服务器 RSA 算法失败: {e}"))?
        .flatten();
    let with_alg = russh::keys::PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash);
    let result = rt
        .block_on(ssh.authenticate_publickey(user, with_alg))
        .map_err(|e| format!("公钥认证失败: {e}"))?;
    Ok(result.success())
}

fn strip_root(root: &str, full: &str) -> String {
    let prefix = root.trim_end_matches('/');
    if prefix == "." || prefix.is_empty() {
        return full.trim_start_matches('/').to_string();
    }
    match full.strip_prefix(prefix) {
        Some(rest) => rest.trim_start_matches('/').to_string(),
        None => full.trim_start_matches('/').to_string(),
    }
}

fn connect_one(loc: &RemoteLocation) -> Result<SftpClient, String> {
    let client = SftpClient::connect(loc)?;
    client.check_root()?;
    Ok(client)
}

/// 本地/远程混合比较，产出与 `engine::compare` 完全同构的差异列表。
pub fn compare(
    left_str: &str,
    right_str: &str,
    options: &CompareOptions,
) -> Result<Vec<DiffEntry>, String> {
    let l_remote = parse_location(left_str);
    let r_remote = parse_location(right_str);
    if l_remote.is_none() && r_remote.is_none() {
        return engine::compare(Path::new(left_str), Path::new(right_str), options)
            .map_err(|e| e.to_string());
    }
    let left = Path::new(left_str);
    let right = Path::new(right_str);
    let lc = l_remote.as_ref().map(connect_one).transpose()?;
    let rc = r_remote.as_ref().map(connect_one).transpose()?;
    let left_map = match lc.as_ref() {
        Some(c) => c.collect_tree(options)?,
        None => engine::collect_side(left, options).map_err(|e| e.to_string())?,
    };
    let right_map = match rc.as_ref() {
        Some(c) => c.collect_tree(options)?,
        None => engine::collect_side(right, options).map_err(|e| e.to_string())?,
    };
    let mut keys: Vec<&PathBuf> = left_map.keys().chain(right_map.keys()).collect();
    keys.sort();
    keys.dedup();

    // 哈希判定在远程侧需经 SFTP 读取，因此先按非哈希口径分类，再对命中项重判。
    let base_options = CompareOptions {
        use_hash: false,
        ..options.clone()
    };
    let mut diffs = Vec::with_capacity(keys.len());
    for rel in keys {
        let l = left_map.get(rel);
        let r = right_map.get(rel);
        let mut entry =
            engine::classify(left, right, rel, l, r, &base_options).map_err(|e| e.to_string())?;
        if options.use_hash
            && matches!(
                entry.kind,
                DiffKind::LeftNewer | DiffKind::RightNewer | DiffKind::Conflict | DiffKind::Same
            )
        {
            if let (Some(lm), Some(rm)) = (l, r) {
                if lm.kind == EntryKind::File && rm.kind == EntryKind::File {
                    let lh = match lc.as_ref() {
                        Some(c) => c.remote_hash(rel)?,
                        None => engine::hash_file(&left.join(rel)).map_err(|e| e.to_string())?,
                    };
                    let rh = match rc.as_ref() {
                        Some(c) => c.remote_hash(rel)?,
                        None => engine::hash_file(&right.join(rel)).map_err(|e| e.to_string())?,
                    };
                    let time_cmp = engine::compare_mtime(
                        lm.mtime,
                        rm.mtime,
                        Duration::from_secs(options.time_tolerance_secs),
                    );
                    entry.kind = if lh == rh {
                        DiffKind::Same
                    } else {
                        match time_cmp {
                            Some(true) => DiffKind::LeftNewer,
                            Some(false) => DiffKind::RightNewer,
                            None => DiffKind::Conflict,
                        }
                    };
                }
            }
        }
        diffs.push(entry);
    }
    engine::mark_case_conflicts(&mut diffs);
    engine::prune_included_dirs(&mut diffs, options);
    Ok(diffs)
}

/// 执行含远程一侧的计划。两侧均本地时直接委托引擎。
#[allow(clippy::too_many_arguments)]
pub fn execute(
    left_str: &str,
    right_str: &str,
    plan: &[PlannedAction],
    delete_policy: &DeletePolicy,
    cancel: &AtomicBool,
    mut progress: impl FnMut(Progress),
) -> SyncReport {
    let l_remote = parse_location(left_str);
    let r_remote = parse_location(right_str);
    if l_remote.is_none() && r_remote.is_none() {
        return engine::execute(
            plan,
            Path::new(left_str),
            Path::new(right_str),
            delete_policy,
            cancel,
            progress,
        );
    }
    let mut report = SyncReport::default();
    let total = plan.len();
    let mut done = 0usize;
    let mut backup_root: Option<PathBuf> = None;
    let lc = match l_remote.as_ref().map(connect_one).transpose() {
        Ok(c) => c,
        Err(e) => {
            report.failures.push((PathBuf::new(), e));
            return report;
        }
    };
    let rc = match r_remote.as_ref().map(connect_one).transpose() {
        Ok(c) => c,
        Err(e) => {
            report.failures.push((PathBuf::new(), e));
            return report;
        }
    };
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
        match execute_remote_one(
            item,
            Path::new(left_str),
            Path::new(right_str),
            lc.as_ref(),
            rc.as_ref(),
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
        match backup::prune_versions(base, *retention_days, *max_versions, false) {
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
            "已取消"
        } else {
            "完成"
        }
        .to_string(),
    });
    report
}

#[allow(clippy::too_many_arguments)]
fn execute_remote_one(
    item: &PlannedAction,
    left: &Path,
    right: &Path,
    lc: Option<&SftpClient>,
    rc: Option<&SftpClient>,
    policy: &DeletePolicy,
    cancel: &AtomicBool,
    backup_root: &mut Option<PathBuf>,
    report: &mut SyncReport,
) -> Result<(), ExecError> {
    match &item.action {
        Action::Skip { .. } => {
            report.skipped += 1;
            return Ok(());
        }
        Action::Conflict { .. } => {
            report.conflicts += 1;
            return Ok(());
        }
        _ => {}
    }
    let rel = &item.rel_path;
    match &item.action {
        Action::CopyLeftToRight => {
            if let Some(c) = rc {
                let src = left.join(rel);
                let data = read_local_chunked(&src, cancel)?;
                let mtime = fs::metadata(&src).ok().and_then(|m| m.modified().ok());
                c.write_file(rel, &data, mtime).map_err(ExecError::Failed)?;
            } else {
                let c = lc.ok_or_else(|| ExecError::Failed("缺少左侧连接".into()))?;
                let data = c.read_file(rel).map_err(ExecError::Failed)?;
                let mtime = c
                    .metadata(rel)
                    .ok()
                    .and_then(|a| a.mtime)
                    .map(|s| UNIX_EPOCH + Duration::from_secs(s as u64));
                write_local_atomic(&right.join(rel), &data, mtime, cancel)?;
            }
            report.copied += 1;
            report.bytes_copied += item.size;
        }
        Action::CopyRightToLeft => {
            if let Some(c) = rc {
                let data = c.read_file(rel).map_err(ExecError::Failed)?;
                let mtime = c
                    .metadata(rel)
                    .ok()
                    .and_then(|a| a.mtime)
                    .map(|s| UNIX_EPOCH + Duration::from_secs(s as u64));
                write_local_atomic(&left.join(rel), &data, mtime, cancel)?;
            } else {
                let c = lc.ok_or_else(|| ExecError::Failed("缺少左侧连接".into()))?;
                let src = right.join(rel);
                let data = read_local_chunked(&src, cancel)?;
                let mtime = fs::metadata(&src).ok().and_then(|m| m.modified().ok());
                c.write_file(rel, &data, mtime).map_err(ExecError::Failed)?;
            }
            report.copied += 1;
            report.bytes_copied += item.size;
        }
        Action::CreateDirLeft => {
            if let Some(c) = lc {
                c.create_dir_rel(rel).map_err(ExecError::Failed)?;
            } else {
                fs::create_dir_all(left.join(rel))?;
            }
            report.created_dirs += 1;
        }
        Action::CreateDirRight => {
            if let Some(c) = rc {
                c.create_dir_rel(rel).map_err(ExecError::Failed)?;
            } else {
                fs::create_dir_all(right.join(rel))?;
            }
            report.created_dirs += 1;
        }
        Action::DeleteLeft | Action::DeleteRight => {
            let is_left = matches!(item.action, Action::DeleteLeft);
            let c = if is_left { lc } else { rc };
            let side = if is_left { "left" } else { "right" };
            if let Some(client) = c {
                delete_remote_path(client, rel, side, item.is_dir, policy, backup_root)?;
            } else {
                engine::delete_path(
                    if is_left { left } else { right },
                    item,
                    side,
                    policy,
                    backup_root,
                )?;
            }
            report.deleted += 1;
        }
        Action::Skip { .. } | Action::Conflict { .. } => unreachable!(),
    }
    Ok(())
}

fn read_local_chunked(path: &Path, cancel: &AtomicBool) -> Result<Vec<u8>, ExecError> {
    let mut f = fs::File::open(path)
        .map_err(|e| ExecError::Failed(format!("读取本地文件 {}: {e}", path.display())))?;
    let mut out = Vec::new();
    let mut buf = [0u8; CHUNK];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(ExecError::Cancelled);
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

fn write_local_atomic(
    dst: &Path,
    data: &[u8],
    mtime: Option<SystemTime>,
    cancel: &AtomicBool,
) -> Result<(), ExecError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ExecError::Cancelled);
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dst.with_extension(format!(
        "ffs-rs-tmp-{}-{}",
        std::process::id(),
        engine::TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    if let Some(t) = mtime {
        let _ = fs::set_times(&tmp, fs::FileTimes::new().set_modified(t));
    }
    #[cfg(windows)]
    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    if let Err(e) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(ExecError::Failed(format!("本地文件落位失败: {e}")));
    }
    Ok(())
}

fn delete_remote_path(
    client: &SftpClient,
    rel: &Path,
    side: &str,
    is_dir: bool,
    policy: &DeletePolicy,
    backup_root: &mut Option<PathBuf>,
) -> Result<(), ExecError> {
    match policy {
        DeletePolicy::RecycleBin => Err(ExecError::Failed(
            "SFTP 远程删除不支持系统回收站，请改用 --backup 备份删除".into(),
        )),
        DeletePolicy::Permanent => {
            if is_dir {
                client.remove_dir(rel).map_err(ExecError::Failed)
            } else {
                client.remove_file(rel).map_err(ExecError::Failed)
            }
        }
        DeletePolicy::Backup(base) | DeletePolicy::VersionedBackup { base, .. } => {
            if backup_root.is_none() {
                *backup_root = Some(engine::make_backup_root(base)?);
            }
            let dest =
                engine::unique_path(backup_root.as_ref().expect("刚初始化").join(side).join(rel));
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            if is_dir {
                fs::write(dest.with_extension("ffs-dir"), b"")?;
                client.remove_dir(rel).map_err(ExecError::Failed)
            } else {
                let data = client.read_file(rel).map_err(ExecError::Failed)?;
                fs::write(&dest, &data)?;
                client.remove_file(rel).map_err(ExecError::Failed)
            }
        }
    }
}

/// 批处理 `remote` 子命令。
pub fn run_cli(args: &[String]) -> i32 {
    let Some(action) = args.first().map(|s| s.as_str()) else {
        eprintln!(
            "错误: remote 需要子动作 test 或 list\n\n{}",
            crate::cli::sub_help("remote")
        );
        return EXIT_USAGE;
    };
    let json = args.iter().any(|a| a == "--json");
    let Some(url) = args.get(1).filter(|a| !a.starts_with('-')) else {
        eprintln!(
            "错误: remote {action} 需要 sftp:// 地址\n\n{}",
            crate::cli::sub_help("remote")
        );
        return EXIT_USAGE;
    };
    let Some(loc) = parse_location(url) else {
        eprintln!("错误: 不是有效的 sftp:// 位置: {url}");
        return EXIT_USAGE;
    };
    let client = match SftpClient::connect(&loc).and_then(|c| c.check_root().map(|_| c)) {
        Ok(c) => c,
        Err(e) => return crate::cli::fail(&e),
    };
    match action {
        "test" => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true, "user": loc.user, "host": loc.host,
                        "port": loc.port, "path": loc.root(),
                    }))
                    .unwrap_or_default()
                );
            } else {
                println!(
                    "连接成功：sftp://{}@{}:{}{}",
                    loc.user,
                    loc.host,
                    loc.port,
                    loc.root()
                );
            }
            EXIT_OK
        }
        "list" => match client.collect_tree(&CompareOptions::default()) {
            Ok(tree) => {
                if json {
                    let entries: Vec<_> = tree
                        .iter()
                        .map(|(p, m)| {
                            json!({
                                "path": p.to_string_lossy(),
                                "kind": format!("{:?}", m.kind),
                                "size": m.size,
                            })
                        })
                        .collect();
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!(entries)).unwrap_or_default()
                    );
                } else {
                    println!("远程目录 {}（{} 项）：", loc.root(), tree.len());
                    for (p, m) in &tree {
                        println!(
                            "  {:<6} {:<10} {}",
                            format!("{:?}", m.kind),
                            m.size.map(fmt_bytes).unwrap_or_default(),
                            p.display()
                        );
                    }
                }
                EXIT_OK
            }
            Err(e) => crate::cli::fail(&e),
        },
        _ => {
            eprintln!(
                "错误: 未知 remote 动作: {action}\n\n{}",
                crate::cli::sub_help("remote")
            );
            EXIT_USAGE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sftp_locations() {
        assert_eq!(
            strip_credentials("sftp://alice:p%40ss@192.168.1.10:2222/data/backup/"),
            "sftp://alice@192.168.1.10:2222/data/backup/"
        );
        assert_eq!(strip_credentials("/local/path"), "/local/path");
        let l = parse_location("sftp://alice:p%40ss@192.168.1.10:2222/data/backup/").unwrap();
        assert_eq!(l.user, "alice");
        assert_eq!(l.password.as_deref(), Some("p@ss"));
        assert_eq!(l.host, "192.168.1.10");
        assert_eq!(l.port, 2222);
        assert_eq!(l.root(), "/data/backup");
        assert_eq!(
            l.join_rel(Path::new("sub/a.txt")).unwrap(),
            "/data/backup/sub/a.txt"
        );
        assert!(l.join_rel(Path::new("../escape")).is_err());
        assert!(l.join_rel(Path::new("/abs")).is_err());

        let simple = parse_location("sftp://example.com/files").unwrap();
        assert_eq!(simple.port, 22);
        assert!(!simple.user.is_empty());
        assert_eq!(simple.root(), "/files");
        assert!(parse_location("sftp:///").is_none());
        assert!(parse_location("C:\\data").is_none());
        assert!(parse_location("sftp://host:bad/path").is_none());
    }

    #[test]
    fn strip_root_handles_relative_and_absolute() {
        assert_eq!(
            strip_root("/data/backup", "/data/backup/sub/a.txt"),
            "sub/a.txt"
        );
        assert_eq!(strip_root(".", "sub/a.txt"), "sub/a.txt");
        assert_eq!(strip_root(".", "/sub/a.txt"), "sub/a.txt");
    }

    #[test]
    fn content_hasher_matches_engine_hash_file() {
        let dir = std::env::temp_dir().join(format!("ffs-remote-hash-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("sample.bin");
        let data: Vec<u8> = (0..100_000).map(|i| (i % 251) as u8).collect();
        fs::write(&path, &data).unwrap();
        let mut h = ContentHasher::new();
        h.update(&data);
        assert_eq!(h.finish(), engine::hash_file(&path).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }
}
