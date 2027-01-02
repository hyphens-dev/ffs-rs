// Release 构建是 GUI 程序：没有这一行，Windows 双击时会多出一个黑色控制台
// 窗口，关掉它还会杀掉应用。Debug 构建保留控制台方便开发。崩溃信息走
// %TEMP% 日志 + 原生弹窗，所以不丢诊断信息（同 groove-rs）。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![recursion_limit = "256"]

//! ffs-rs 界面层（独立实现，与 FreeFileSync 官方无关）。
//!
//! 结构：本文件只管 GPUI 界面与状态，同步逻辑全在 `engine` 模块。
//! 比较/同步在后台线程跑，结果经 mpsc channel 回传，UI 用 cx.spawn +
//! smol Timer 每 100ms 轮询 channel，界面不冻结；取消用 Arc<AtomicBool>。
//!
//! 引擎 API 已与 src/engine.rs 核对：
//! - `CompareOptions` 四字段 pub，include 传空 Vec 表示不限制包含范围。
//! - `DiffEntry` 除相对路径/分类/两侧大小与时间/is_dir 外，还有
//!   left_kind/right_kind/note；`DiffKind` 另有 CaseConflict（大小写冲突）。
//! - `plan` 是纯函数，可在 UI 线程调用多次（预览统计动作数与删除数，
//!   真正同步前再 plan 一次并把动作清单移入后台线程）。
//! - `PlannedAction.action` 公开，删除数量按 DeleteLeft/DeleteRight 精确统计。
//! - `DeletePolicy` 虽有 RecycleBin/Permanent，本界面按要求只构造
//!   `Backup(PathBuf)`（引擎的回收站 Windows 未实现）；「删除进备份」开关
//!   关闭时不提供裸删，含删除的同步会被拒绝并说明原因。
//! - 界面内部用自己的枚举镜像 SyncMode/ConflictPolicy，转换时按值传入。

mod engine;

use engine::{
    plan, Action, CompareOptions, ConflictPolicy, DeletePolicy, DiffEntry, DiffKind, EntryKind,
    PlannedAction, SyncMode, SyncReport,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::radio::Radio;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable, StyledExt, Theme, ThemeMode, TitleBar};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use smol::Timer;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

gpui_kit::actions!(ffs, [QuitApp]);

/// 差异列表最多渲染的行数；超出只显示总数提示，避免大目录卡死界面。
const MAX_ROWS: usize = 500;
/// 日志区最多保留的行数。
const MAX_LOG_LINES: usize = 1000;
/// 时间容差（秒）：兼容 FAT 等粗粒度文件系统，与引擎默认口径一致。
const TIME_TOLERANCE_SECS: u64 = 2;

// ---------- 配色（浅色，同步工具常用的清爽风格） ----------

fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}
fn col_bg() -> Hsla {
    c(0xf2f4f7)
}
fn col_panel() -> Hsla {
    c(0xffffff)
}
fn col_border() -> Hsla {
    c(0xd8dee6)
}
fn col_text() -> Hsla {
    c(0x1c2733)
}
fn col_secondary() -> Hsla {
    c(0x5b6b7c)
}
fn col_dim() -> Hsla {
    c(0x8a97a5)
}
fn col_accent() -> Hsla {
    c(0x0e7c5b)
}
fn col_danger() -> Hsla {
    c(0xc0392b)
}
fn col_warn() -> Hsla {
    c(0xb7791f)
}
fn col_row_alt() -> Hsla {
    c(0xf7f9fb)
}
fn col_row_conflict() -> Hsla {
    c(0xfdf0ec)
}
fn col_banner() -> Hsla {
    c(0xfdecea)
}

// ---------- 界面内部枚举（镜像引擎枚举，避免要求引擎实现 Clone/Copy） ----------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModeUi {
    TwoWay,
    Mirror,
    Update,
}

impl ModeUi {
    fn to_engine(self) -> SyncMode {
        match self {
            ModeUi::TwoWay => SyncMode::TwoWay,
            ModeUi::Mirror => SyncMode::Mirror,
            ModeUi::Update => SyncMode::Update,
        }
    }
    fn label(self) -> &'static str {
        match self {
            ModeUi::TwoWay => "双向",
            ModeUi::Mirror => "镜像",
            ModeUi::Update => "更新",
        }
    }
    fn desc(self) -> &'static str {
        match self {
            ModeUi::TwoWay => "双向：两侧互相补齐、保留较新版本，不删除任何文件。",
            ModeUi::Mirror => {
                "镜像：以左侧为准同步到右侧，右侧多余文件将被删除（默认移入备份目录）。"
            }
            ModeUi::Update => "更新：只把左侧新增/较新的文件复制到右侧，不删除、不回写左侧。",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConflictUi {
    KeepNewer,
    Skip,
    ReportOnly,
}

impl ConflictUi {
    fn to_engine(self) -> ConflictPolicy {
        match self {
            ConflictUi::KeepNewer => ConflictPolicy::KeepNewer,
            ConflictUi::Skip => ConflictPolicy::Skip,
            ConflictUi::ReportOnly => ConflictPolicy::ReportOnly,
        }
    }
    fn label(self) -> &'static str {
        match self {
            ConflictUi::KeepNewer => "保留较新",
            ConflictUi::Skip => "跳过",
            ConflictUi::ReportOnly => "仅报告",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Busy {
    Idle,
    Comparing,
    Syncing,
}

/// 后台线程回传给 UI 的消息。
enum Msg {
    /// 文件夹选择器结果（None = 用户取消或无可用选择器）。
    Picked { side: Side, path: Option<PathBuf> },
    /// 比较完成：附带比较时的左右路径快照，防止结果与已改的输入错配。
    CompareDone {
        left: PathBuf,
        right: PathBuf,
        result: Result<Vec<DiffEntry>, String>,
    },
    /// 同步进度（引擎 Progress 的字段拷贝）。
    Progress {
        done: usize,
        total: usize,
        current: PathBuf,
        desc: String,
    },
    /// 同步完成报告。
    SyncDone(SyncReport),
}

// ---------- 入口 ----------

/// 原生文件夹选择：Windows/macOS 用 rfd；Linux 调 zenity/kdialog，
/// 都不可用时返回 None，界面提示手动输入路径（不做假按钮）。
#[cfg(not(target_os = "linux"))]
fn pick_folder_native(side: Side, current: &str) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new().set_title(match side {
        Side::Left => "选择左侧目录",
        Side::Right => "选择右侧目录",
    });
    let start = PathBuf::from(current);
    if start.is_dir() {
        dialog = dialog.set_directory(&start);
    }
    dialog.pick_folder()
}

#[cfg(target_os = "linux")]
fn pick_folder_native(side: Side, current: &str) -> Option<PathBuf> {
    let title = match side {
        Side::Left => "选择左侧目录",
        Side::Right => "选择右侧目录",
    };
    let start = if PathBuf::from(current).is_dir() {
        current
    } else {
        ""
    };
    for (prog, args) in [
        (
            "zenity",
            vec![
                "--file-selection",
                "--directory",
                "--title",
                title,
                "--filename",
                start,
            ],
        ),
        (
            "kdialog",
            vec!["--getexistingdirectory", start, "--title", title],
        ),
    ] {
        if let Ok(out) = std::process::Command::new(prog).args(&args).output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return Some(PathBuf::from(s));
                }
            }
            return None; // 工具存在但用户取消，不再试下一个
        }
    }
    None
}

fn main() {
    install_crash_handler();
    let screenshot_dir = parse_screenshot_args(std::env::args().skip(1));
    if let Some(dir) = &screenshot_dir {
        let _ = std::fs::create_dir_all(dir);
    }

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            // 注册内嵌兜底字体：系统字体枚举为空/异常时首帧布局不至于 panic。
            // 字体由 build.rs 从 assets/*.b64 解码到 OUT_DIR。
            let _ = cx.text_system().add_fonts(vec![
                std::borrow::Cow::Borrowed(include_bytes!(concat!(
                    env!("OUT_DIR"),
                    "/DejaVuSans.ttf"
                )) as &'static [u8]),
                std::borrow::Cow::Borrowed(include_bytes!(concat!(
                    env!("OUT_DIR"),
                    "/DejaVuSans-Bold.ttf"
                )) as &'static [u8]),
            ]);
            Theme::change(ThemeMode::Light, None, cx);
            cx.bind_keys([KeyBinding::new("alt-f4", QuitApp, None)]);
            cx.on_action(|_: &QuitApp, cx: &mut App| cx.quit());

            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(None, size(px(1240.), px(860.)), cx)),
                window_min_size: Some(size(px(960.), px(640.))),
                ..TitleBar::window_options()
            };
            if let Err(e) = gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title("ffs-rs");
                cx.new(|cx| SyncApp::new(window, cx, screenshot_dir.clone()))
            }) {
                eprintln!("打开主窗口失败: {e:#}");
                show_native_error_dialog("ffs-rs 启动失败", &format!("打开主窗口失败: {e:#}"));
            }
        });
}

/// 解析 `--screenshots <dir>`（也支持 `--screenshots=<dir>`），CI 截图模式用。
fn parse_screenshot_args<I: Iterator<Item = String>>(args: I) -> Option<PathBuf> {
    let mut it = args;
    while let Some(arg) = it.next() {
        if arg == "--screenshots" || arg == "--screenshot" {
            return it.next().map(PathBuf::from);
        }
        if let Some(rest) = arg.strip_prefix("--screenshots=") {
            return Some(PathBuf::from(rest));
        }
    }
    None
}

/// 崩溃日志路径（系统临时目录，Windows/Linux 通用）。
fn crash_log_path() -> PathBuf {
    std::env::temp_dir().join("ffs-rs-crash.log")
}

/// panic 时写日志文件，Windows 上再弹原生消息框，避免双击启动时闪退无痕。
fn install_crash_handler() {
    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".into());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic>".into()
        };
        let msg = format!(
            "panic at {location}\n{payload}\n{}",
            std::backtrace::Backtrace::force_capture()
        );
        use std::io::Write as _;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(crash_log_path())
        {
            let _ = writeln!(f, "{msg}");
        }
        eprintln!("{msg}");
        show_native_error_dialog(
            "ffs-rs 崩溃",
            &format!("{msg}\n日志: {}", crash_log_path().display()),
        );
    }));
}

/// CI 中弹原生模态框会让任务一直挂到超时，因此仅交互式环境弹窗；
/// 崩溃信息始终先写入 stderr 与 %TEMP%\ffs-rs-crash.log。
fn show_native_error_dialog(title: &str, text: &str) {
    if std::env::var_os("CI").is_none() {
        native_error_dialog(title, text);
    }
}

#[cfg(windows)]
fn native_error_dialog(title: &str, text: &str) {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(
            hwnd: *mut core::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            utype: u32,
        ) -> i32;
    }
    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
    let t = wide(text);
    let cap = wide(title);
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            t.as_ptr(),
            cap.as_ptr(),
            0x10, /* MB_ICONERROR */
        );
    }
}

#[cfg(not(windows))]
fn native_error_dialog(_title: &str, _text: &str) {}

// ---------- 格式化与差异解读 ----------

/// 字节数格式化：B / KB / MB / GB / TB，保留一位小数（整数 B 不带小数）。
fn fmt_size(size: Option<u64>) -> String {
    let Some(n) = size else { return "—".into() };
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// 修改时间格式化为本地时间 `YYYY-MM-DD HH:MM:SS`，缺失显示 —。
fn fmt_time(t: Option<SystemTime>) -> String {
    match t {
        Some(t) => chrono::DateTime::<chrono::Local>::from(t)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
        None => "—".into(),
    }
}

/// 差异状态中文标签。
fn kind_label(kind: &DiffKind) -> &'static str {
    match kind {
        DiffKind::OnlyLeft => "仅左侧",
        DiffKind::OnlyRight => "仅右侧",
        DiffKind::LeftNewer => "左侧较新",
        DiffKind::RightNewer => "右侧较新",
        DiffKind::Conflict => "冲突",
        DiffKind::Same => "相同",
        DiffKind::TypeMismatch => "类型不一致",
        DiffKind::CaseConflict => "大小写冲突",
    }
}

/// 按当前模式解读一条差异的同步方向：返回 (方向符号, 符号颜色)。
/// → 左到右，← 右到左，= 无动作，✕ 删除右侧，⚠ 冲突/需注意，— 跳过。
fn direction(mode: ModeUi, kind: &DiffKind) -> (&'static str, Hsla) {
    match kind {
        DiffKind::OnlyLeft => ("→", col_accent()),
        DiffKind::OnlyRight => match mode {
            ModeUi::TwoWay => ("←", col_accent()),
            ModeUi::Mirror => ("✕", col_danger()),
            ModeUi::Update => ("—", col_dim()),
        },
        DiffKind::LeftNewer => ("→", col_accent()),
        DiffKind::RightNewer => match mode {
            ModeUi::TwoWay => ("←", col_accent()),
            // 镜像以左侧为准：右侧较新也会被左侧覆盖。
            ModeUi::Mirror => ("→", col_warn()),
            // 更新不回写、也不覆盖右侧较新文件。
            ModeUi::Update => ("—", col_dim()),
        },
        DiffKind::Conflict | DiffKind::TypeMismatch | DiffKind::CaseConflict => ("⚠", col_danger()),
        DiffKind::Same => ("=", col_dim()),
    }
}

/// 精确统计计划中的删除动作数（镜像删除确认、备份开关拦截都以此为准）。
fn count_deletes(plan: &[PlannedAction]) -> usize {
    plan.iter()
        .filter(|a| matches!(a.action, Action::DeleteLeft | Action::DeleteRight))
        .count()
}

/// 备份目录默认值：右目录旁（同级）的 `.ffs-backup`；右目录无父目录时退回其内部。
fn default_backup_path(right: &Path) -> PathBuf {
    match right.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(".ffs-backup"),
        _ => right.join(".ffs-backup"),
    }
}

/// 校验左右目录：非空、存在、是目录、不是同一目录、互不嵌套。
/// 嵌套（右在左内或左在右内）会让同步自我递归，必须拦下。
fn validate_dirs(left: &Path, right: &Path) -> Result<(), String> {
    for (name, p) in [("左侧", left), ("右侧", right)] {
        if p.as_os_str().is_empty() {
            return Err(format!("请先填写{name}目录路径"));
        }
        if !p.exists() {
            return Err(format!("{name}目录不存在: {}", p.display()));
        }
        if !p.is_dir() {
            return Err(format!("{name}路径不是目录: {}", p.display()));
        }
    }
    // canonicalize 失败时退回原路径比较，至少拦住字面相同的输入。
    let l = left.canonicalize().unwrap_or_else(|_| left.to_path_buf());
    let r = right.canonicalize().unwrap_or_else(|_| right.to_path_buf());
    if l == r {
        return Err("左右目录相同，无需同步".into());
    }
    if r.starts_with(&l) || l.starts_with(&r) {
        return Err("左右目录互为父子目录，同步会自我递归，已阻止".into());
    }
    Ok(())
}

/// 解析逗号/分号分隔的过滤规则输入，去空白、去空项。
fn parse_patterns(text: &str) -> Vec<String> {
    text.split([',', ';', '，', '；'])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 截图模式演示差异：覆盖全部状态，路径为虚构，不读磁盘。
fn demo_diffs() -> Vec<DiffEntry> {
    fn t(secs: u64) -> Option<SystemTime> {
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
    }
    // 2026-12-20 前后（UTC 秒），仅为截图好看。
    let base = 1_767_225_600u64;
    let mk = |rel: &str,
              kind: DiffKind,
              ls: Option<u64>,
              rs: Option<u64>,
              lt: Option<SystemTime>,
              rt: Option<SystemTime>,
              is_dir: bool| {
        // 两侧条目类型与差异分类保持自洽；类型不一致演示为左文件、右目录。
        let (left_kind, right_kind) = match kind {
            DiffKind::OnlyLeft => (
                Some(if is_dir {
                    EntryKind::Dir
                } else {
                    EntryKind::File
                }),
                None,
            ),
            DiffKind::OnlyRight => (
                None,
                Some(if is_dir {
                    EntryKind::Dir
                } else {
                    EntryKind::File
                }),
            ),
            DiffKind::TypeMismatch => (Some(EntryKind::File), Some(EntryKind::Dir)),
            _ => (Some(EntryKind::File), Some(EntryKind::File)),
        };
        DiffEntry {
            rel_path: PathBuf::from(rel),
            kind,
            left_size: ls,
            right_size: rs,
            left_mtime: lt,
            right_mtime: rt,
            is_dir,
            left_kind,
            right_kind,
            note: None,
        }
    };
    vec![
        mk(
            "文档/季度报告.docx",
            DiffKind::LeftNewer,
            Some(248_320),
            Some(231_004),
            t(base + 86_400),
            t(base),
            false,
        ),
        mk(
            "文档/会议纪要.md",
            DiffKind::Same,
            Some(8_192),
            Some(8_192),
            t(base),
            t(base),
            false,
        ),
        mk(
            "照片/2026-12/IMG_2041.jpg",
            DiffKind::OnlyLeft,
            Some(4_812_544),
            None,
            t(base + 172_800),
            None,
            false,
        ),
        mk(
            "照片/2026-11/IMG_1980.jpg",
            DiffKind::RightNewer,
            Some(3_904_128),
            Some(3_904_128),
            t(base),
            t(base + 259_200),
            false,
        ),
        mk(
            "旧备份/2024归档.zip",
            DiffKind::OnlyRight,
            None,
            Some(128_974_848),
            None,
            t(base - 7_776_000),
            false,
        ),
        mk(
            "旧备份/说明.txt",
            DiffKind::OnlyRight,
            None,
            Some(1_024),
            None,
            t(base - 7_776_000),
            false,
        ),
        mk(
            "代码/main.rs",
            DiffKind::Conflict,
            Some(42_610),
            Some(41_208),
            t(base + 3_600),
            t(base + 7_200),
            false,
        ),
        mk(
            "代码/Cargo.toml",
            DiffKind::Same,
            Some(512),
            Some(512),
            t(base),
            t(base),
            false,
        ),
        mk(
            "音乐/示例歌曲.flac",
            DiffKind::OnlyLeft,
            Some(31_457_280),
            None,
            t(base + 43_200),
            None,
            false,
        ),
        mk(
            "新建文件夹",
            DiffKind::OnlyLeft,
            None,
            None,
            t(base + 86_400),
            None,
            true,
        ),
        mk(
            "临时文件.tmp",
            DiffKind::TypeMismatch,
            Some(0),
            None,
            t(base),
            t(base),
            false,
        ),
        mk(
            "表格/台账.xlsx",
            DiffKind::LeftNewer,
            Some(96_256),
            Some(88_064),
            t(base + 129_600),
            t(base + 3_600),
            false,
        ),
    ]
}

// ---------- 应用状态 ----------

struct SyncApp {
    left_input: Entity<InputState>,
    right_input: Entity<InputState>,
    exclude_input: Entity<InputState>,
    backup_input: Entity<InputState>,
    mode: ModeUi,
    conflict: ConflictUi,
    use_hash: bool,
    /// 删除时移入备份目录。关闭时含删除的同步会被拒绝（只构造 Backup 变体）。
    backup_on: bool,
    diffs: Vec<DiffEntry>,
    /// 上次比较的左右路径快照；None 表示还没比较过。
    compared: Option<(PathBuf, PathBuf)>,
    /// 比较后改过路径/过滤/哈希，差异已过期，必须重新比较才能同步。
    stale: bool,
    /// 当前模式+冲突策略下的计划动作数（预览统计，None = 尚无差异）。
    plan_len: Option<usize>,
    /// 当前计划中的删除动作数（见 count_deletes，精确值）。
    delete_count: usize,
    busy: Busy,
    /// 同步取消标志，每次同步新建一个。
    cancel: Arc<AtomicBool>,
    tx: Sender<Msg>,
    rx: Option<Receiver<Msg>>,
    progress_done: usize,
    progress_total: usize,
    progress_text: String,
    /// 含删除同步的二次确认状态：第一次点同步置 true 并显示横幅，
    /// 第二次点击才真正执行；改任何相关设置都会清掉。
    confirm_pending: bool,
    log: Vec<String>,
    log_scroll: ScrollHandle,
    diff_scroll: ScrollHandle,
    /// 选择器回填的路径：poll 轮询里没有 Window，set_value 需要 Window，
    /// 先存这里，render 时（有 Window）再写入输入框。
    pending_left: Option<String>,
    pending_right: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl SyncApp {
    fn new(window: &mut Window, cx: &mut Context<Self>, screenshot_dir: Option<PathBuf>) -> Self {
        let screenshot_mode = screenshot_dir.is_some();
        let left_input = cx.new(|cx| {
            let s = InputState::new(window, cx).placeholder("左侧目录路径，如 D:\\资料");
            if screenshot_mode {
                s.default_value("D:\\演示\\左侧目录")
            } else {
                s
            }
        });
        let right_input = cx.new(|cx| {
            let s = InputState::new(window, cx).placeholder("右侧目录路径，如 E:\\备份\\资料");
            if screenshot_mode {
                s.default_value("E:\\演示\\右侧目录")
            } else {
                s
            }
        });
        let exclude_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("排除规则，逗号分隔")
                .default_value("*.tmp")
        });
        let backup_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("留空 = 右目录旁的 .ffs-backup"));

        // 路径/排除规则一改，旧差异立即过期；备份路径只影响删除去向，
        // 不使差异过期，但要清掉二次确认（删除去向变了必须重新确认）。
        let mut subscriptions = Vec::new();
        for state in [&left_input, &right_input, &exclude_input] {
            subscriptions.push(cx.subscribe_in(
                state,
                window,
                |this, _, ev: &InputEvent, _, cx| {
                    if matches!(ev, InputEvent::Change) && this.compared.is_some() {
                        this.stale = true;
                        this.confirm_pending = false;
                        cx.notify();
                    }
                },
            ));
        }
        subscriptions.push(cx.subscribe_in(
            &backup_input,
            window,
            |this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.confirm_pending = false;
                    cx.notify();
                }
            },
        ));

        let (tx, rx) = std::sync::mpsc::channel::<Msg>();

        // 轮询后台消息：100ms 一次，只在有消息时重绘。
        cx.spawn(async move |this, cx| loop {
            Timer::after(Duration::from_millis(100)).await;
            let alive = this
                .update(cx, |this, cx| {
                    if this.poll_messages() {
                        cx.notify();
                    }
                })
                .is_ok();
            if !alive {
                break;
            }
        })
        .detach();

        // 截图模式：等首帧渲染稳定后离屏截主界面一张，然后退出。
        // 失败只打日志，绝不挂住 CI。
        if let Some(out_dir) = screenshot_dir {
            cx.spawn_in(window, async move |this, cx| {
                Timer::after(Duration::from_millis(900)).await;
                let path = out_dir.join("main.png");
                let result = this.update_in(cx, |_this, window, _cx| {
                    window
                        .render_to_image()
                        .map_err(|e| format!("{e:?}"))
                        .and_then(|img| img.save(&path).map_err(|e| format!("{e:?}")))
                });
                match result {
                    Ok(Ok(())) => eprintln!("screenshot ok: 主界面 -> {path:?}"),
                    Ok(Err(e)) => eprintln!("screenshot FAILED: 主界面: {e}"),
                    Err(e) => eprintln!("screenshot FAILED: entity gone: {e:?}"),
                }
                let _ = this.update_in(cx, |_this, _window, cx| cx.quit());
            })
            .detach();
        }

        let mut app = Self {
            left_input,
            right_input,
            exclude_input,
            backup_input,
            // 截图用镜像模式，能同时展示删除方向与确认口径；正常启动默认双向（最安全）。
            mode: if screenshot_mode {
                ModeUi::Mirror
            } else {
                ModeUi::TwoWay
            },
            conflict: ConflictUi::KeepNewer,
            use_hash: false,
            backup_on: true,
            diffs: if screenshot_mode {
                demo_diffs()
            } else {
                Vec::new()
            },
            compared: if screenshot_mode {
                Some((
                    PathBuf::from("D:\\演示\\左侧目录"),
                    PathBuf::from("E:\\演示\\右侧目录"),
                ))
            } else {
                None
            },
            stale: false,
            plan_len: None,
            delete_count: 0,
            busy: Busy::Idle,
            cancel: Arc::new(AtomicBool::new(false)),
            tx,
            rx: Some(rx),
            progress_done: 0,
            progress_total: 0,
            progress_text: String::new(),
            confirm_pending: false,
            log: Vec::new(),
            log_scroll: ScrollHandle::new(),
            diff_scroll: ScrollHandle::new(),
            pending_left: None,
            pending_right: None,
            _subscriptions: subscriptions,
        };
        if screenshot_mode {
            app.refresh_plan_stats();
            app.push_log("演示数据：已填充差异列表（截图模式，不读取真实目录）");
            app.push_log("比较完成：共 12 项，计划动作见上方统计");
        } else {
            app.push_log("就绪：选择左右目录后点「比较」，预览差异再同步。");
        }
        app
    }

    // ----- 日志与统计 -----

    fn push_log(&mut self, line: impl Into<String>) {
        self.log.push(line.into());
        if self.log.len() > MAX_LOG_LINES {
            let excess = self.log.len() - MAX_LOG_LINES;
            self.log.drain(..excess);
        }
        if !self.log.is_empty() {
            self.log_scroll.scroll_to_item(self.log.len() - 1);
        }
    }

    /// 按当前模式+冲突策略重算计划动作数与删除数（plan 为纯函数，UI 线程可调）。
    fn refresh_plan_stats(&mut self) {
        if self.compared.is_none() {
            self.plan_len = None;
            self.delete_count = 0;
            return;
        }
        let plan = plan(
            &self.diffs,
            self.mode.to_engine(),
            self.conflict.to_engine(),
        );
        self.plan_len = Some(plan.len());
        self.delete_count = count_deletes(&plan);
        if self.busy == Busy::Idle {
            // 空闲时进度条分母跟随当前计划；同步中由引擎 Progress 驱动，不动。
            self.progress_total = plan.len();
            self.progress_done = 0;
        }
    }

    fn input_text(&self, state: &Entity<InputState>, cx: &App) -> String {
        state.read(cx).value().trim().to_string()
    }

    /// 实际使用的备份目录：输入框非空用输入值，否则右目录旁 .ffs-backup。
    fn resolved_backup_path(&self, right: &Path, cx: &App) -> PathBuf {
        let text = self.input_text(&self.backup_input, cx);
        if text.is_empty() {
            default_backup_path(right)
        } else {
            PathBuf::from(text)
        }
    }

    // ----- 后台消息处理 -----

    /// 排空 channel 并处理；返回是否有状态变化需要重绘。
    fn poll_messages(&mut self) -> bool {
        let Some(rx) = self.rx.take() else {
            return false;
        };
        let mut msgs = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            msgs.push(msg);
        }
        self.rx = Some(rx);
        if msgs.is_empty() {
            return false;
        }
        for msg in msgs {
            self.handle_msg(msg);
        }
        true
    }

    fn handle_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Picked { side, path } => match path {
                Some(p) => {
                    let text = p.display().to_string();
                    match side {
                        Side::Left => self.pending_left = Some(text),
                        Side::Right => self.pending_right = Some(text),
                    }
                    if self.compared.is_some() {
                        self.stale = true;
                    }
                    self.confirm_pending = false;
                }
                None => self.push_log("未选择目录（已取消，或当前环境无可用文件夹选择器，可直接在输入框手动填写路径）"),
            },
            Msg::CompareDone { left, right, result } => {
                self.busy = Busy::Idle;
                match result {
                    Ok(diffs) => {
                        let total = diffs.len();
                        let same = diffs.iter().filter(|d| matches!(d.kind, DiffKind::Same)).count();
                        let conflicts = diffs
                            .iter()
                            .filter(|d| {
                                matches!(
                                    d.kind,
                                    DiffKind::Conflict
                                        | DiffKind::TypeMismatch
                                        | DiffKind::CaseConflict
                                )
                            })
                            .count();
                        self.diffs = diffs;
                        self.compared = Some((left, right));
                        self.stale = false;
                        self.confirm_pending = false;
                        self.progress_done = 0;
                        self.progress_total = 0;
                        self.progress_text.clear();
                        self.refresh_plan_stats();
                        self.push_log(format!(
                            "比较完成：共 {total} 项（相同 {same}，冲突/类型不一致 {conflicts}），{}模式计划动作 {} 项{}",
                            self.mode.label(),
                            self.plan_len.unwrap_or(0),
                            if self.delete_count > 0 {
                                format!("，将删除/移入备份 {} 项", self.delete_count)
                            } else {
                                String::new()
                            }
                        ));
                    }
                    Err(e) => self.push_log(format!("比较失败: {e}")),
                }
            }
            Msg::Progress { done, total, current, desc } => {
                self.progress_done = done;
                if total > 0 {
                    self.progress_total = total;
                }
                self.progress_text = if current.as_os_str().is_empty() || desc.is_empty() {
                    if desc.is_empty() {
                        current.display().to_string()
                    } else {
                        desc
                    }
                } else {
                    format!("{desc} {}", current.display())
                };
            }
            Msg::SyncDone(report) => {
                self.busy = Busy::Idle;
                self.progress_text.clear();
                if self.progress_total > 0 && !report.cancelled {
                    self.progress_done = self.progress_total;
                }
                self.push_log(format!(
                    "同步{}：复制 {}，删除 {}，新建目录 {}，跳过 {}，冲突 {}，传输 {}",
                    if report.cancelled { "已取消" } else { "完成" },
                    report.copied,
                    report.deleted,
                    report.created_dirs,
                    report.skipped,
                    report.conflicts,
                    fmt_size(Some(report.bytes_copied)),
                ));
                for (path, err) in &report.failures {
                    self.push_log(format!("失败: {} — {err}", path.display()));
                }
                if !report.failures.is_empty() {
                    self.push_log(format!("共 {} 项失败，详见上方逐项记录", report.failures.len()));
                }
                // 同步后差异已变化，旧预览作废，强制重新比较再同步。
                self.stale = true;
                self.confirm_pending = false;
                self.push_log("提示：目录内容已变化，如需再次同步请先重新比较。");
            }
        }
    }

    // ----- 用户动作 -----

    /// 浏览按钮：后台线程弹原生文件夹选择器，结果经 channel 回填。
    /// 无选择器平台直接在日志里说明手动输入，绝不做假按钮。
    fn browse(&mut self, side: Side, cx: &mut Context<Self>) {
        if self.busy != Busy::Idle {
            return;
        }
        #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
        {
            let current = match side {
                Side::Left => self.input_text(&self.left_input, cx),
                Side::Right => self.input_text(&self.right_input, cx),
            };
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let path = pick_folder_native(side, &current);
                let _ = tx.send(Msg::Picked { side, path });
            });
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = side;
            self.push_log("当前平台无原生文件夹选择器，请直接在输入框手动填写目录路径。");
            cx.notify();
        }
    }

    /// 交换左右目录（镜像/更新方向反了时一键互换），旧差异随之过期。
    fn swap_dirs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy != Busy::Idle {
            return;
        }
        let left = self.left_input.read(cx).value().to_string();
        let right = self.right_input.read(cx).value().to_string();
        self.left_input
            .update(cx, |s, cx| s.set_value(right, window, cx));
        self.right_input
            .update(cx, |s, cx| s.set_value(left, window, cx));
        if self.compared.is_some() {
            self.stale = true;
        }
        self.confirm_pending = false;
        cx.notify();
    }

    fn set_mode(&mut self, mode: ModeUi, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.confirm_pending = false;
        self.refresh_plan_stats();
        cx.notify();
    }

    fn set_conflict(&mut self, conflict: ConflictUi, cx: &mut Context<Self>) {
        if self.conflict == conflict {
            return;
        }
        self.conflict = conflict;
        self.confirm_pending = false;
        self.refresh_plan_stats();
        cx.notify();
    }

    /// 比较：校验后后台线程跑 engine::compare，界面不冻结。
    fn start_compare(&mut self, cx: &mut Context<Self>) {
        if self.busy != Busy::Idle {
            return;
        }
        let left = PathBuf::from(self.input_text(&self.left_input, cx));
        let right = PathBuf::from(self.input_text(&self.right_input, cx));
        if let Err(e) = validate_dirs(&left, &right) {
            self.push_log(format!("无法比较: {e}"));
            cx.notify();
            return;
        }
        let options = CompareOptions {
            use_hash: self.use_hash,
            // 界面只提供排除规则；include 空表示不限制（引擎口径假设，见文件头）。
            include: Vec::new(),
            exclude: parse_patterns(&self.input_text(&self.exclude_input, cx)),
            time_tolerance_secs: TIME_TOLERANCE_SECS,
        };
        self.busy = Busy::Comparing;
        self.confirm_pending = false;
        self.progress_done = 0;
        self.progress_total = 0;
        self.progress_text = "正在比较…".into();
        self.push_log(format!(
            "开始比较：{}  ↔  {}{}",
            left.display(),
            right.display(),
            if self.use_hash {
                "（哈希校验）"
            } else {
                ""
            }
        ));
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = engine::compare(&left, &right, &options).map_err(|e| e.to_string());
            let _ = tx.send(Msg::CompareDone {
                left,
                right,
                result,
            });
        });
        cx.notify();
    }

    /// 同步：含删除时先走二次确认；备份开关关闭且含删除时直接拒绝。
    fn start_sync(&mut self, cx: &mut Context<Self>) {
        if self.busy != Busy::Idle {
            return;
        }
        let Some((left, right)) = self.compared.clone() else {
            self.push_log("请先点「比较」预览差异，再同步。");
            cx.notify();
            return;
        };
        if self.stale {
            self.push_log("设置或目录已变更，差异已过期，请重新比较后再同步。");
            cx.notify();
            return;
        }
        if self.plan_len.unwrap_or(0) == 0 {
            self.push_log("当前模式下没有需要执行的动作，无需同步。");
            cx.notify();
            return;
        }
        if self.delete_count > 0 && !self.backup_on {
            self.push_log(format!(
                "已阻止同步：将删除 {} 项，但「删除进备份目录」已关闭。本界面不提供裸删/回收站，请打开备份开关后再同步。",
                self.delete_count
            ));
            cx.notify();
            return;
        }
        if self.delete_count > 0 && !self.confirm_pending {
            // 第一次点击只进入确认状态，横幅+按钮文案同时提示删除数量。
            self.confirm_pending = true;
            self.push_log(format!(
                "⚠ {}模式将删除/移入备份 {} 项（备份目录: {}）。确认无误后再次点击「确认同步」执行。",
                self.mode.label(),
                self.delete_count,
                self.resolved_backup_path(&right, cx).display()
            ));
            cx.notify();
            return;
        }
        self.confirm_pending = false;

        let plan = plan(
            &self.diffs,
            self.mode.to_engine(),
            self.conflict.to_engine(),
        );
        if plan.is_empty() {
            self.push_log("计划动作为空，无需同步。");
            cx.notify();
            return;
        }
        let backup_path = self.resolved_backup_path(&right, cx);
        // 备份目录若落在左右目录内部，下次比较会把备份也算进去，先提醒。
        for (name, root) in [("左侧", &left), ("右侧", &right)] {
            if backup_path.starts_with(root) {
                self.push_log(format!(
                    "提醒：备份目录位于{name}目录内部（{}），后续比较可能包含备份文件，建议改到目录外。",
                    backup_path.display()
                ));
            }
        }
        let delete_policy = DeletePolicy::Backup(backup_path.clone());
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        self.busy = Busy::Syncing;
        self.progress_done = 0;
        self.progress_total = plan.len();
        self.progress_text = "正在同步…".into();
        self.push_log(format!(
            "开始同步（{}模式，共 {} 项动作，删除移入备份: {}）",
            self.mode.label(),
            plan.len(),
            backup_path.display()
        ));
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let progress_tx = tx.clone();
            let report = engine::execute(&plan, &left, &right, &delete_policy, &cancel, move |p| {
                let _ = progress_tx.send(Msg::Progress {
                    done: p.done,
                    total: p.total,
                    current: p.current,
                    desc: p.action_desc,
                });
            });
            let _ = tx.send(Msg::SyncDone(report));
        });
        cx.notify();
    }

    fn cancel_sync(&mut self, cx: &mut Context<Self>) {
        if self.busy == Busy::Syncing {
            self.cancel.store(true, Ordering::SeqCst);
            self.push_log("已请求取消，当前文件处理完后停止…");
            cx.notify();
        }
    }

    fn status_text(&self) -> String {
        match self.busy {
            Busy::Comparing => "比较中…".into(),
            Busy::Syncing => format!("同步中 {}/{}", self.progress_done, self.progress_total),
            Busy::Idle => {
                if self.compared.is_none() {
                    "尚未比较".into()
                } else if self.stale {
                    "差异已过期，请重新比较".into()
                } else {
                    format!(
                        "共 {} 项差异 · 计划 {} 项{}",
                        self.diffs.len(),
                        self.plan_len.unwrap_or(0),
                        if self.delete_count > 0 {
                            format!(" · 将删除 {} 项", self.delete_count)
                        } else {
                            String::new()
                        }
                    )
                }
            }
        }
    }
}

// ---------- 界面渲染 ----------

impl SyncApp {
    /// 一行目录选择：标签 + 路径输入框 + 浏览按钮。
    fn path_row(
        &self,
        label: &'static str,
        input: Entity<InputState>,
        side: Side,
        browse_id: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let busy = self.busy != Busy::Idle;
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .w(px(64.))
                    .flex_shrink_0()
                    .text_sm()
                    .font_semibold()
                    .child(label),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&input).w_full().h(px(34.)).disabled(busy)),
            )
            .child(
                Button::new(browse_id)
                    .label("浏览…")
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, _, cx| this.browse(side, cx))),
            )
    }

    /// 模式/冲突/过滤/哈希/备份选项区（两行）。
    fn options_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy != Busy::Idle;
        let mode_radio = |id: &'static str, mode: ModeUi, cx: &mut Context<Self>| {
            Radio::new(id)
                .label(mode.label())
                .checked(self.mode == mode)
                .disabled(busy)
                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                    if *checked {
                        this.set_mode(mode, cx);
                    }
                }))
        };
        let conflict_radio = |id: &'static str, conflict: ConflictUi, cx: &mut Context<Self>| {
            Radio::new(id)
                .label(conflict.label())
                .checked(self.conflict == conflict)
                .disabled(busy)
                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                    if *checked {
                        this.set_conflict(conflict, cx);
                    }
                }))
        };

        div()
            .v_flex()
            .gap_2()
            .p_3()
            .rounded(px(8.))
            .bg(col_panel())
            .border_1()
            .border_color(col_border())
            // 第一行：模式 + 说明 | 冲突策略
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .flex_wrap()
                    .child(div().text_sm().font_semibold().child("同步模式"))
                    .child(mode_radio("mode-twoway", ModeUi::TwoWay, cx))
                    .child(mode_radio("mode-mirror", ModeUi::Mirror, cx))
                    .child(mode_radio("mode-update", ModeUi::Update, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(220.))
                            .text_xs()
                            .text_color(col_secondary())
                            .child(self.mode.desc()),
                    )
                    .child(div().text_sm().font_semibold().child("冲突策略"))
                    .child(conflict_radio("conflict-newer", ConflictUi::KeepNewer, cx))
                    .child(conflict_radio("conflict-skip", ConflictUi::Skip, cx))
                    .child(conflict_radio("conflict-report", ConflictUi::ReportOnly, cx)),
            )
            // 第二行：排除规则 + 哈希开关 + 备份开关与路径
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .flex_wrap()
                    .child(div().text_sm().font_semibold().child("排除"))
                    .child(
                        div().w(px(200.)).child(
                            Input::new(&self.exclude_input).w_full().h(px(32.)).disabled(busy),
                        ),
                    )
                    .child(
                        Switch::new("hash-switch")
                            .label("哈希校验")
                            .checked(self.use_hash)
                            .disabled(busy)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.use_hash = *checked;
                                if this.compared.is_some() {
                                    this.stale = true;
                                }
                                this.confirm_pending = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        Switch::new("backup-switch")
                            .label("删除进备份目录")
                            .checked(self.backup_on)
                            .disabled(busy)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.backup_on = *checked;
                                this.confirm_pending = false;
                                if !this.backup_on && this.delete_count > 0 {
                                    this.push_log("提醒：备份已关闭，含删除的同步将被阻止（本界面不提供裸删）。");
                                }
                                cx.notify();
                            })),
                    )
                    .child(div().text_sm().child("备份目录"))
                    .child(
                        div().flex_1().min_w(px(200.)).child(
                            Input::new(&self.backup_input)
                                .w_full()
                                .h(px(32.))
                                .disabled(busy || !self.backup_on),
                        ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(col_dim())
                            .child(format!("时间容差 {TIME_TOLERANCE_SECS} 秒")),
                    ),
            )
    }

    /// 差异列表：表头 + 限量行（前 MAX_ROWS 行）+ 总数提示。
    fn diff_panel(&self, _cx: &mut Context<Self>) -> impl IntoElement {
        let total = self.diffs.len();
        let shown = total.min(MAX_ROWS);
        let mode = self.mode;

        let header_cell = |w: f32, text: &'static str| {
            div()
                .w(px(w))
                .flex_shrink_0()
                .text_xs()
                .font_semibold()
                .text_color(col_secondary())
                .child(text)
        };

        let rows: Vec<_> = self
            .diffs
            .iter()
            .take(MAX_ROWS)
            .enumerate()
            .map(|(i, d)| {
                let (arrow, arrow_color) = direction(mode, &d.kind);
                let conflict = matches!(
                    d.kind,
                    DiffKind::Conflict | DiffKind::TypeMismatch | DiffKind::CaseConflict
                );
                let same = matches!(d.kind, DiffKind::Same);
                let rel = {
                    let mut s = d.rel_path.display().to_string();
                    if d.is_dir && !s.ends_with('/') && !s.ends_with('\\') {
                        s.push('/');
                    }
                    s
                };
                let cell = |w: f32, text: String| {
                    div()
                        .w(px(w))
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(if same { col_dim() } else { col_secondary() })
                        .truncate()
                        .child(text)
                };
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .h(px(26.))
                    .flex_shrink_0()
                    .bg(if conflict {
                        col_row_conflict()
                    } else if i % 2 == 1 {
                        col_row_alt()
                    } else {
                        col_panel()
                    })
                    .child(
                        div()
                            .w(px(40.))
                            .flex_shrink_0()
                            .text_sm()
                            .font_semibold()
                            .text_color(arrow_color)
                            .child(arrow),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(if same { col_dim() } else { col_text() })
                            .truncate()
                            .child(rel),
                    )
                    .child(cell(96., fmt_size(d.left_size)))
                    .child(cell(148., fmt_time(d.left_mtime)))
                    .child(cell(96., fmt_size(d.right_size)))
                    .child(cell(148., fmt_time(d.right_mtime)))
                    .child(
                        div()
                            .w(px(88.))
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(if conflict {
                                col_danger()
                            } else if same {
                                col_dim()
                            } else {
                                col_secondary()
                            })
                            .child(kind_label(&d.kind)),
                    )
            })
            .collect();

        div()
            .flex_1()
            .min_h(px(0.))
            .v_flex()
            .rounded(px(8.))
            .bg(col_panel())
            .border_1()
            .border_color(col_border())
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .h(px(30.))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(col_border())
                    .child(header_cell(40., "方向"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .font_semibold()
                            .text_color(col_secondary())
                            .child("相对路径"),
                    )
                    .child(header_cell(96., "左大小"))
                    .child(header_cell(148., "左修改时间"))
                    .child(header_cell(96., "右大小"))
                    .child(header_cell(148., "右修改时间"))
                    .child(header_cell(88., "状态")),
            )
            .when(total == 0, |this| {
                this.child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_sm()
                        .text_color(col_dim())
                        .child(if self.compared.is_none() {
                            "选择左右目录后点「比较」，差异将显示在这里"
                        } else {
                            "没有差异，两侧已一致"
                        }),
                )
            })
            .when(total > 0, |this| {
                this.child(
                    div()
                        .id("diff-scroll")
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_y_scroll()
                        .track_scroll(&self.diff_scroll)
                        .v_flex()
                        .children(rows),
                )
            })
            .child(
                div()
                    .px_3()
                    .py_1()
                    .flex_shrink_0()
                    .border_t_1()
                    .border_color(col_border())
                    .text_xs()
                    .text_color(col_dim())
                    .child(if total > shown {
                        format!("共 {total} 项，仅显示前 {shown} 行（同步仍按全部差异执行）")
                    } else {
                        format!("共 {total} 项")
                    }),
            )
    }

    /// 日志区：滚动文本，失败逐项显示；可清空。
    fn log_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .h(px(132.))
            .flex_shrink_0()
            .v_flex()
            .rounded(px(8.))
            .bg(col_panel())
            .border_1()
            .border_color(col_border())
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .px_3()
                    .h(px(28.))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(col_border())
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(col_secondary())
                            .child("日志"),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("clear-log")
                            .label("清空")
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.log.clear();
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("log-scroll")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .track_scroll(&self.log_scroll)
                    .v_flex()
                    .px_3()
                    .py_1()
                    .children(self.log.iter().map(|line| {
                        let color = if line.starts_with("失败") || line.starts_with("⚠") {
                            col_danger()
                        } else {
                            col_secondary()
                        };
                        div().text_xs().text_color(color).child(line.clone())
                    })),
            )
    }
}

impl Render for SyncApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 选择器回填的路径在这里写入输入框（set_value 需要 Window）。
        if let Some(text) = self.pending_left.take() {
            self.left_input
                .update(cx, |s, cx| s.set_value(text, window, cx));
        }
        if let Some(text) = self.pending_right.take() {
            self.right_input
                .update(cx, |s, cx| s.set_value(text, window, cx));
        }

        let busy = self.busy != Busy::Idle;
        let syncing = self.busy == Busy::Syncing;
        let can_sync =
            !busy && self.compared.is_some() && !self.stale && self.plan_len.unwrap_or(0) > 0;
        let pct = if self.progress_total > 0 {
            (self.progress_done as f32 / self.progress_total as f32 * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let sync_label = if self.confirm_pending {
            format!("确认同步（将删除 {} 项）", self.delete_count)
        } else {
            "同步".to_string()
        };

        div()
            .size_full()
            .v_flex()
            .gap_3()
            .p_4()
            .bg(col_bg())
            .text_color(col_text())
            .font_family(".SystemUIFont")
            // 标题行：名称 + 独立实现注记 + 状态
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .flex_shrink_0()
                    .child(div().text_xl().font_bold().child("ffs-rs"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(col_dim())
                            .child("独立实现，与 FreeFileSync 官方无关"),
                    )
                    .child(div().flex_1())
                    .child(div().text_sm().text_color(col_secondary()).child(self.status_text())),
            )
            // 左右目录 + 交换
            .child(
                div()
                    .v_flex()
                    .gap_2()
                    .flex_shrink_0()
                    .p_3()
                    .rounded(px(8.))
                    .bg(col_panel())
                    .border_1()
                    .border_color(col_border())
                    .child(self.path_row("左侧目录", self.left_input.clone(), Side::Left, "browse-left", cx))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().w(px(64.)).flex_shrink_0())
                            .child(
                                Button::new("swap-dirs")
                                    .label("⇅ 交换左右")
                                    .ghost()
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.swap_dirs(window, cx)
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(col_dim())
                                    .child("镜像/更新以左侧为准；双向两侧互补"),
                            ),
                    )
                    .child(self.path_row("右侧目录", self.right_input.clone(), Side::Right, "browse-right", cx)),
            )
            .child(self.options_panel(cx))
            // 二次确认横幅（仅含删除且已点过一次同步时出现）
            .when(self.confirm_pending, |this| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .flex_shrink_0()
                        .px_3()
                        .py_2()
                        .rounded(px(8.))
                        .bg(col_banner())
                        .border_1()
                        .border_color(col_danger())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_sm()
                                .text_color(col_danger())
                                .child(format!(
                                    "⚠ {}模式将删除/移入备份 {} 项。确认无误后再次点击「确认同步」执行，或点取消确认。",
                                    self.mode.label(),
                                    self.delete_count
                                )),
                        )
                        .child(
                            Button::new("cancel-confirm")
                                .label("取消确认")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm_pending = false;
                                    this.push_log("已取消删除确认，未执行同步。");
                                    cx.notify();
                                })),
                        ),
                )
            })
            // 操作行：比较 / 同步 / 取消 + 进度条 + 当前文件
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .flex_shrink_0()
                    .child(
                        Button::new("compare")
                            .label(if self.busy == Busy::Comparing { "比较中…" } else { "比较" })
                            .primary()
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.start_compare(cx))),
                    )
                    .child(
                        if self.confirm_pending {
                            Button::new("sync").label(sync_label).danger()
                        } else {
                            Button::new("sync").label(sync_label).primary()
                        }
                        .disabled(!can_sync)
                        .on_click(cx.listener(|this, _, _, cx| this.start_sync(cx))),
                    )
                    .child(
                        Button::new("cancel-sync")
                            .label("取消")
                            .disabled(!syncing)
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_sync(cx))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(120.))
                            .child(Progress::new("sync-progress").value(pct).w_full()),
                    )
                    .child(
                        div()
                            .w(px(320.))
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(col_secondary())
                            .truncate()
                            .child(if self.progress_total > 0 {
                                format!(
                                    "{}/{}  {}",
                                    self.progress_done, self.progress_total, self.progress_text
                                )
                            } else {
                                self.progress_text.clone()
                            }),
                    ),
            )
            .child(self.diff_panel(cx))
            .child(self.log_panel(cx))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        count_deletes, default_backup_path, demo_diffs, fmt_size, parse_patterns,
        parse_screenshot_args,
    };
    use crate::engine::{plan, ConflictPolicy, SyncMode};
    use std::path::{Path, PathBuf};

    #[test]
    fn parse_screenshot_arg() {
        let args = vec!["--screenshots".to_string(), "shots".to_string()];
        assert_eq!(
            parse_screenshot_args(args.into_iter()),
            Some(PathBuf::from("shots"))
        );
        let args = vec!["--screenshots=out".to_string()];
        assert_eq!(
            parse_screenshot_args(args.into_iter()),
            Some(PathBuf::from("out"))
        );
        assert_eq!(
            parse_screenshot_args(vec!["/music".to_string()].into_iter()),
            None
        );
    }

    #[test]
    fn fmt_size_units() {
        assert_eq!(fmt_size(None), "—");
        assert_eq!(fmt_size(Some(512)), "512 B");
        assert_eq!(fmt_size(Some(2048)), "2.0 KB");
        assert_eq!(fmt_size(Some(5 * 1024 * 1024)), "5.0 MB");
    }

    #[test]
    fn backup_path_is_sibling() {
        assert_eq!(
            default_backup_path(Path::new("/data/right")),
            PathBuf::from("/data/.ffs-backup")
        );
        assert_eq!(
            default_backup_path(Path::new("right")),
            PathBuf::from("right/.ffs-backup")
        );
    }

    #[test]
    fn patterns_split_and_trim() {
        assert_eq!(
            parse_patterns("*.tmp, node_modules/ ;*.log"),
            vec!["*.tmp", "node_modules/", "*.log"]
        );
        assert!(parse_patterns("  ").is_empty());
    }

    #[test]
    fn demo_diffs_and_delete_count() {
        let diffs = demo_diffs();
        assert_eq!(diffs.len(), 12);
        // 镜像：仅右 2 项生成 DeleteRight；类型不一致是冲突动作、不自动删除。
        let mirror = plan(&diffs, SyncMode::Mirror, ConflictPolicy::KeepNewer);
        assert_eq!(count_deletes(&mirror), 2);
        // 双向/更新不删除。
        for mode in [SyncMode::TwoWay, SyncMode::Update] {
            let plan = plan(&diffs, mode, ConflictPolicy::KeepNewer);
            assert_eq!(count_deletes(&plan), 0);
        }
    }
}
