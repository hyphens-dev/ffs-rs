//! 实时目录监视：跨平台快照轮询 + 变化防抖。
//!
//! 不依赖平台特定通知 API（inotify/FSEvents/ReadDirectoryChangesW），
//! 复用 `engine::compare` 保证监视口径与手动比较完全一致；
//! 支持暂停（同步期间避免自己触发自己）、停止与配置热重启。

use crate::engine::{self, CompareOptions, DiffEntry};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// 监视事件。
#[derive(Debug)]
pub enum WatchEvent {
    /// 目录树发生变化，附带最新差异列表。
    Changed {
        diffs: Vec<DiffEntry>,
        left: PathBuf,
        right: PathBuf,
    },
    /// 比较出错（同一错误只报告一次，恢复后再出错会重新报告）。
    Error(String),
}

/// 监视配置快照。
#[derive(Debug, Clone)]
pub struct WatchConfig {
    pub left: PathBuf,
    pub right: PathBuf,
    pub options: CompareOptions,
    pub interval: Duration,
}

/// 后台快照监视器。Drop 时自动停止线程。
pub struct FsWatcher {
    stop: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FsWatcher {
    /// 启动一个监视器；调用方从 `receiver()` 接收事件。
    pub fn start(config: WatchConfig) -> (Self, Receiver<WatchEvent>) {
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let pause = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread_pause = pause.clone();
        let thread_tx = tx.clone();
        let handle = thread::Builder::new()
            .name("ffs-rs-watch".into())
            .spawn(move || {
                let mut baseline: Option<Vec<u8>> = None;
                let mut last_error: Option<String> = None;
                let step = Duration::from_millis(200);
                let mut since_check = config.interval;
                while !thread_stop.load(Ordering::Relaxed) {
                    thread::sleep(step);
                    if thread_pause.load(Ordering::Relaxed) {
                        // 暂停期间清空基线，恢复后强制重新建立基线而不误报变化。
                        baseline = None;
                        since_check = config.interval;
                        continue;
                    }
                    since_check += step;
                    if since_check < config.interval {
                        continue;
                    }
                    since_check = Duration::ZERO;
                    match engine::compare(&config.left, &config.right, &config.options) {
                        Ok(diffs) => {
                            last_error = None;
                            let sig = signature(&diffs);
                            match &baseline {
                                Some(prev) if prev == &sig => {}
                                Some(_) => {
                                    let _ = thread_tx.send(WatchEvent::Changed {
                                        diffs,
                                        left: config.left.clone(),
                                        right: config.right.clone(),
                                    });
                                }
                                None => {}
                            }
                            baseline = Some(sig);
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            if last_error.as_deref() != Some(&msg) {
                                let _ = thread_tx.send(WatchEvent::Error(msg.clone()));
                                last_error = Some(msg);
                            }
                            baseline = None;
                        }
                    }
                }
            });
        (
            Self {
                stop,
                pause,
                handle: handle.ok(),
            },
            rx,
        )
    }

    pub fn pause(&self) {
        self.pause.store(true, Ordering::Relaxed);
    }

    pub fn resume(&self) {
        self.pause.store(false, Ordering::Relaxed);
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for FsWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 由差异列表计算稳定签名（路径、类型、大小、修改时间）；
/// 只包含会触发同步决策的字段，避免仅备份目录元数据变化造成误报。
fn signature(diffs: &[DiffEntry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(diffs.len() * 24);
    for d in diffs {
        out.extend_from_slice(d.rel_path.to_string_lossy().as_bytes());
        out.push(0);
        out.push(d.kind as u8);
        out.push(d.is_dir as u8);
        out.extend_from_slice(&d.left_size.unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&d.right_size.unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&time_key(d.left_mtime).to_le_bytes());
        out.extend_from_slice(&time_key(d.right_mtime).to_le_bytes());
    }
    out
}

fn time_key(t: Option<std::time::SystemTime>) -> u64 {
    t.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() ^ d.subsec_nanos() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ffs-rs-watch-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn detects_local_change_and_ignores_pause() {
        let dir = temp_dir("change");
        let left = dir.join("l");
        let right = dir.join("r");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        let (mut watcher, rx) = FsWatcher::start(WatchConfig {
            left: left.clone(),
            right: right.clone(),
            options: CompareOptions::default(),
            interval: Duration::from_millis(250),
        });
        // 建立基线
        thread::sleep(Duration::from_millis(500));
        assert!(rx.try_recv().is_err(), "无变化不应上报");
        fs::write(left.join("a.txt"), "hello").unwrap();
        let event = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(event, WatchEvent::Changed { .. }));
        watcher.pause();
        fs::write(left.join("b.txt"), "world").unwrap();
        thread::sleep(Duration::from_millis(500));
        watcher.resume();
        // 不重复上报旧变化，下一次变更应触发
        thread::sleep(Duration::from_millis(400));
        fs::write(left.join("c.txt"), "again").unwrap();
        let event = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        match event {
            WatchEvent::Changed { diffs, .. } => {
                assert!(diffs
                    .iter()
                    .any(|d| d.rel_path.to_string_lossy() == "c.txt"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        watcher.stop();
        let _ = fs::remove_dir_all(&dir);
    }
}
