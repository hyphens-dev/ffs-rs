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
//! - `CompareOptions` 四字段 pub；界面开放 include/exclude 两套通配规则，
//!   include 为空表示不限制包含范围。
//! - `DiffEntry` 除相对路径/分类/两侧大小与时间/is_dir 外，还有
//!   left_kind/right_kind/note；`DiffKind` 另有 CaseConflict（大小写冲突）。
//! - `plan` 是纯函数，可在 UI 线程调用多次（预览统计动作数与删除数，
//!   真正同步前再 plan 一次并把动作清单移入后台线程）。
//! - `PlannedAction.action` 公开，删除数量按 DeleteLeft/DeleteRight 精确统计。
//! - `DeletePolicy` 虽有 RecycleBin/Permanent，本界面按要求只构造
//!   `Backup(PathBuf)`（引擎的回收站 Windows 未实现）；「删除进备份」开关
//!   关闭时不提供裸删，含删除的同步会被拒绝并说明原因。
//! - 界面内部用自己的枚举镜像 SyncMode/ConflictPolicy，转换时按值传入。

mod backup;
mod cli;
mod config;
mod engine;
mod remote;
mod watch;

use config::{Profile, ProfilesConfig, ThemePref};
use engine::{
    plan, Action, CompareOptions, ConflictPolicy, DeletePolicy, DiffEntry, DiffKind, EntryKind,
    PlannedAction, SyncMode, SyncReport,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::radio::Radio;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, Disableable, StyledExt, Theme, ThemeMode, TitleBar};
use gpui_kit::prelude::{FluentBuilder as _, InteractiveElement as _};
use gpui_kit::*;
use smol::Timer;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

gpui_kit::actions!(
    ffs,
    [
        QuitApp,
        CompareHotkey,
        SyncHotkey,
        ToggleTheme,
        FocusFilter,
        SwapDirsHotkey,
    ]
);

/// 差异列表最多渲染的行数；超出只显示总数提示，避免大目录卡死界面。
const MAX_ROWS: usize = 500;
/// 日志区最多保留的行数。
const MAX_LOG_LINES: usize = 1000;
/// 时间容差（秒）：兼容 FAT 等粗粒度文件系统，与引擎默认口径一致。
const TIME_TOLERANCE_SECS: u64 = 2;

// ---------- 配色：Argus 语义色板（浅色 / 深色） ----------
// 取自 Ray-lea/Argus resources/theme.json 的设计 token：
// 透明层叠的控件面、强调色淡底 + 行首竖条的选中语义、珊瑚红破坏性操作。

fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}

#[derive(Clone, Copy)]
struct Palette {
    accent: Hsla,
    on_accent: Hsla,
    on_danger: Hsla,
    ink: Hsla,
    muted: Hsla,
    faint: Hsla,
    bg: Hsla,
    surface: Hsla,
    surface_strong: Hsla,
    row_alt: Hsla,
    stroke: Hsla,
    stroke_strong: Hsla,
    selected: Hsla,
    danger: Hsla,
    danger_tint: Hsla,
    ok: Hsla,
    warn: Hsla,
    info: Hsla,
}

impl Palette {
    fn light() -> Self {
        let surface = c(0xffffff);
        let accent = c(0x0067c0);
        let danger = c(0xc42b1c);
        let warn = c(0xc27a00);
        Self {
            accent,
            on_accent: c(0xffffff),
            on_danger: c(0xffffff),
            ink: c(0x1b1c22),
            muted: c(0x5b5f6d),
            faint: c(0x8e92a0),
            bg: c(0xf3f3f3),
            surface,
            surface_strong: c(0xfafbfc),
            row_alt: c(0xf7f8fa),
            stroke: Hsla {
                a: 0.09,
                ..c(0x000000)
            },
            stroke_strong: Hsla {
                a: 0.16,
                ..c(0x000000)
            },
            // Argus SELECTED_TINT = 0.15：强调色淡底叠在卡片底色上
            selected: surface.blend(Hsla { a: 0.15, ..accent }),
            danger,
            danger_tint: surface.blend(Hsla { a: 0.10, ..danger }),
            ok: c(0x2f9e44),
            warn,
            info: c(0x0a8bbd),
        }
    }

    fn dark() -> Self {
        let surface = c(0x282a2f);
        let accent = c(0x4cc2ff);
        let danger = c(0xff6a5c);
        let warn = c(0xf4b446);
        Self {
            accent,
            on_accent: c(0x00213b),
            on_danger: c(0x2a0400),
            ink: c(0xf1f2f6),
            muted: c(0xa9adbb),
            faint: c(0x6f7384),
            bg: c(0x202020),
            surface,
            surface_strong: c(0x2d2f35),
            row_alt: c(0x2c2e34),
            stroke: Hsla {
                a: 0.09,
                ..c(0xffffff)
            },
            stroke_strong: Hsla {
                a: 0.16,
                ..c(0xffffff)
            },
            selected: surface.blend(Hsla { a: 0.15, ..accent }),
            danger,
            danger_tint: surface.blend(Hsla { a: 0.12, ..danger }),
            ok: c(0x6fdc8c),
            warn,
            info: c(0x46cff4),
        }
    }
}

fn palette(cx: &App) -> Palette {
    if cx.theme().mode == ThemeMode::Dark {
        Palette::dark()
    } else {
        Palette::light()
    }
}

/// 将 Argus 语义色板同步到 gpui-kit 组件 token，使按钮、输入框焦点等
/// 系统控件与自绘表面使用同一套强调色 / 破坏色（浅色 `#0067c0`，深色 `#4cc2ff`）。
fn apply_argus_tokens(cx: &mut App) {
    let p = palette(cx);
    let lighten = Hsla {
        a: 0.12,
        ..c(0xffffff)
    };
    let darken = Hsla {
        a: 0.12,
        ..c(0x000000)
    };
    let t = &mut Theme::global_mut(cx).tokens;
    t.accent = p.accent.into();
    t.accent_foreground = p.on_accent.into();
    t.primary = p.accent.into();
    t.primary_hover = p.accent.blend(lighten).into();
    t.primary_active = p.accent.blend(darken).into();
    t.primary_foreground = p.on_accent.into();
    t.button_primary = p.accent.into();
    t.button_primary_hover = p.accent.blend(lighten).into();
    t.button_primary_active = p.accent.blend(darken).into();
    t.button_primary_foreground = p.on_accent.into();
    t.danger = p.danger.into();
    t.danger_foreground = p.on_danger.into();
    t.button_danger = p.danger.into();
    t.button_danger_foreground = p.on_danger.into();
}

// ---------- 界面内部枚举（镜像引擎枚举，避免要求引擎实现 Clone/Copy） ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    fn to_config(self) -> &'static str {
        match self {
            ModeUi::TwoWay => "twoway",
            ModeUi::Mirror => "mirror",
            ModeUi::Update => "update",
        }
    }
    fn from_config(s: &str) -> Self {
        match s {
            "mirror" => Self::Mirror,
            "update" => Self::Update,
            _ => Self::TwoWay,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    fn to_config(self) -> &'static str {
        match self {
            ConflictUi::KeepNewer => "keepnewer",
            ConflictUi::Skip => "skip",
            ConflictUi::ReportOnly => "reportonly",
        }
    }
    fn from_config(s: &str) -> Self {
        match s {
            "skip" => Self::Skip,
            "reportonly" => Self::ReportOnly,
            _ => Self::KeepNewer,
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
    /// 实时监视检测到目录变化。
    WatchChanged {
        diffs: Vec<DiffEntry>,
        left: PathBuf,
        right: PathBuf,
    },
    /// 实时监视比较出错。
    WatchError(String),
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

/// 命令行退出时的输出与状态码。
#[derive(Debug, Clone, PartialEq, Eq)]
struct CliExit {
    text: String,
    code: i32,
}

fn help_text() -> String {
    cli::top_help()
}

/// 解析命令行参数。正常启动返回 `Ok(截图目录)`；帮助/版本/非法参数返回 `Err(输出与状态码)`。
fn parse_cli<I: Iterator<Item = String>>(mut args: I) -> Result<Option<PathBuf>, CliExit> {
    let Some(arg) = args.next() else {
        return Ok(None);
    };
    match arg.as_str() {
        "-h" | "--help" => Err(CliExit {
            text: help_text(),
            code: 0,
        }),
        "-V" | "--version" => Err(CliExit {
            text: format!("ffs-rs {}", env!("CARGO_PKG_VERSION")),
            code: 0,
        }),
        "--screenshots" | "--screenshot" => {
            let Some(dir) = args.next() else {
                return Err(CliExit {
                    text: format!("{arg} 需要目录参数\n\n{}", help_text()),
                    code: 2,
                });
            };
            if dir.is_empty() {
                return Err(CliExit {
                    text: format!("{arg} 的目录参数不能为空"),
                    code: 2,
                });
            }
            Ok(Some(PathBuf::from(dir)))
        }
        _ => {
            if let Some(rest) = arg
                .strip_prefix("--screenshots=")
                .or_else(|| arg.strip_prefix("--screenshot="))
            {
                if rest.is_empty() {
                    return Err(CliExit {
                        text: "截图目录参数不能为空".into(),
                        code: 2,
                    });
                }
                return Ok(Some(PathBuf::from(rest)));
            }
            Err(CliExit {
                text: format!("未知参数: {arg}\n\n{}", help_text()),
                code: 2,
            })
        }
    }
}

/// 读取启动配置；截图模式始终使用默认配置，避免受用户本地设置影响。
fn startup_config(screenshot_mode: bool) -> (ProfilesConfig, Option<String>) {
    if screenshot_mode {
        return (ProfilesConfig::default(), None);
    }
    match config::load() {
        Ok(Some(cfg)) => (cfg, None),
        Ok(None) => (ProfilesConfig::default(), None),
        Err(e) => (ProfilesConfig::default(), Some(e)),
    }
}

fn main() {
    install_crash_handler();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = args.first() {
        if cli::is_subcommand(first) {
            std::process::exit(cli::run(args));
        }
    }
    let screenshot_dir = match parse_cli(args.into_iter()) {
        Ok(dir) => dir,
        Err(exit) => {
            if exit.code == 0 {
                println!("{}", exit.text);
            } else {
                eprintln!("{}", exit.text);
            }
            std::process::exit(exit.code);
        }
    };
    if let Some(dir) = &screenshot_dir {
        let _ = std::fs::create_dir_all(dir);
    }
    let (cfg, config_warning) = startup_config(screenshot_dir.is_some());
    let start_theme = match cfg.theme {
        ThemePref::Dark => ThemeMode::Dark,
        ThemePref::Light => ThemeMode::Light,
    };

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
            Theme::change(start_theme, None, cx);
            apply_argus_tokens(cx);
            cx.bind_keys([
                KeyBinding::new("alt-f4", QuitApp, None),
                KeyBinding::new("f5", CompareHotkey, None),
                KeyBinding::new("f6", SyncHotkey, None),
                KeyBinding::new("ctrl-f", FocusFilter, None),
                KeyBinding::new("ctrl-d", ToggleTheme, None),
                KeyBinding::new("ctrl-shift-s", SwapDirsHotkey, None),
            ]);
            cx.on_action(|_: &QuitApp, cx: &mut App| cx.quit());

            let options = WindowOptions {
                window_bounds: Some(WindowBounds::centered(None, size(px(1240.), px(860.)), cx)),
                window_min_size: Some(size(px(960.), px(640.))),
                ..TitleBar::window_options()
            };
            let cfg = cfg.clone();
            let config_warning = config_warning.clone();
            if let Err(e) = gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title("ffs-rs");
                cx.new(|cx| {
                    SyncApp::new(
                        window,
                        cx,
                        screenshot_dir.clone(),
                        cfg.clone(),
                        config_warning.clone(),
                    )
                })
            }) {
                eprintln!("打开主窗口失败: {e:#}");
                show_native_error_dialog("ffs-rs 启动失败", &format!("打开主窗口失败: {e:#}"));
            }
        });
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
fn direction(mode: ModeUi, kind: &DiffKind, p: Palette) -> (&'static str, Hsla) {
    match kind {
        DiffKind::OnlyLeft => ("→", p.accent),
        DiffKind::OnlyRight => match mode {
            ModeUi::TwoWay => ("←", p.accent),
            ModeUi::Mirror => ("✕", p.danger),
            ModeUi::Update => ("—", p.faint),
        },
        DiffKind::LeftNewer => ("→", p.accent),
        DiffKind::RightNewer => match mode {
            ModeUi::TwoWay => ("←", p.accent),
            // 镜像以左侧为准：右侧较新也会被左侧覆盖。
            ModeUi::Mirror => ("→", p.warn),
            // 更新不回写、也不覆盖右侧较新文件。
            ModeUi::Update => ("—", p.faint),
        },
        DiffKind::Conflict | DiffKind::TypeMismatch | DiffKind::CaseConflict => ("⚠", p.danger),
        DiffKind::Same => ("=", p.faint),
    }
}

/// 侧栏「概览」中的差异类别筛选（对标 FreeFileSync 的类别显示开关）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CategoryFilter {
    All,
    OnlyLeft,
    OnlyRight,
    LeftNewer,
    RightNewer,
    Problem,
    Same,
}

impl CategoryFilter {
    fn matches(self, kind: &DiffKind) -> bool {
        match self {
            CategoryFilter::All => true,
            CategoryFilter::OnlyLeft => matches!(kind, DiffKind::OnlyLeft),
            CategoryFilter::OnlyRight => matches!(kind, DiffKind::OnlyRight),
            CategoryFilter::LeftNewer => matches!(kind, DiffKind::LeftNewer),
            CategoryFilter::RightNewer => matches!(kind, DiffKind::RightNewer),
            CategoryFilter::Problem => matches!(
                kind,
                DiffKind::Conflict | DiffKind::TypeMismatch | DiffKind::CaseConflict
            ),
            CategoryFilter::Same => matches!(kind, DiffKind::Same),
        }
    }

    fn label(self) -> &'static str {
        match self {
            CategoryFilter::All => "全部",
            CategoryFilter::OnlyLeft => "仅左侧",
            CategoryFilter::OnlyRight => "仅右侧",
            CategoryFilter::LeftNewer => "左侧较新",
            CategoryFilter::RightNewer => "右侧较新",
            CategoryFilter::Problem => "冲突/异常",
            CategoryFilter::Same => "相同",
        }
    }

    fn dot(self, p: Palette) -> Hsla {
        match self {
            CategoryFilter::All => p.accent,
            CategoryFilter::OnlyLeft => p.info,
            CategoryFilter::OnlyRight => p.warn,
            CategoryFilter::LeftNewer => p.accent,
            CategoryFilter::RightNewer => p.ok,
            CategoryFilter::Problem => p.danger,
            CategoryFilter::Same => p.faint,
        }
    }
}

const CATEGORIES: [CategoryFilter; 7] = [
    CategoryFilter::All,
    CategoryFilter::OnlyLeft,
    CategoryFilter::OnlyRight,
    CategoryFilter::LeftNewer,
    CategoryFilter::RightNewer,
    CategoryFilter::Problem,
    CategoryFilter::Same,
];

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
/// 路径校验：本地目录沿用引擎口径；`sftp://` 位置只校验格式与是否相同。
fn validate_paths(left: &str, right: &str) -> Result<(), String> {
    let l_remote = remote::parse_location(left);
    let r_remote = remote::parse_location(right);
    if l_remote.is_some() || r_remote.is_some() {
        if left.trim().is_empty() {
            return Err("请先填写左侧目录路径".into());
        }
        if right.trim().is_empty() {
            return Err("请先填写右侧目录路径".into());
        }
        if let (Some(l), Some(r)) = (&l_remote, &r_remote) {
            if l == r {
                return Err("左右远程目录相同，无需同步".into());
            }
        }
        return Ok(());
    }
    validate_dirs(Path::new(left), Path::new(right))
}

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
fn parse_opt_u64(text: &str) -> Option<u64> {
    let n = text.trim().parse::<u64>().ok()?;
    (n > 0).then_some(n)
}

fn parse_watch_interval(text: &str) -> u64 {
    text.trim().parse::<u64>().ok().unwrap_or(5).clamp(
        config::MIN_WATCH_INTERVAL_SECS,
        config::MAX_WATCH_INTERVAL_SECS,
    )
}

fn parse_opt_usize(text: &str) -> Option<usize> {
    let n = text.trim().parse::<usize>().ok()?;
    (n > 0).then_some(n)
}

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
    include_input: Entity<InputState>,
    exclude_input: Entity<InputState>,
    backup_input: Entity<InputState>,
    retention_days_input: Entity<InputState>,
    retention_versions_input: Entity<InputState>,
    /// CI 演示截图模式：不读写用户会话配置。
    screenshot_mode: bool,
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
    /// 侧栏类别筛选（对应原软件概览面板的类别显示开关）。
    category_filter: CategoryFilter,
    /// 选中的原始差异索引（Argus 选中语义：强调色淡底 + 行首竖条）。
    selected_diff: Option<usize>,
    /// 同步设置卡片是否展开（Argus 卡片可折叠交互）。
    settings_open: bool,
    /// 底部日志面板是否展开。
    log_open: bool,
    /// 选择器回填的路径：poll 轮询里没有 Window，set_value 需要 Window，
    /// 先存这里，render 时（有 Window）再写入输入框。
    pending_left: Option<String>,
    pending_right: Option<String>,
    /// 全部配置档与当前激活项。
    profiles: ProfilesConfig,
    /// 配置档内联重命名输入与状态。
    rename_input: Entity<InputState>,
    renaming: bool,
    /// 实时监视开关、间隔与自动同步策略。
    watch_enabled: bool,
    watch_interval_secs: u64,
    auto_sync: bool,
    watch_interval_input: Entity<InputState>,
    watcher: Option<watch::FsWatcher>,
    _subscriptions: Vec<Subscription>,
}

impl SyncApp {
    fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        screenshot_dir: Option<PathBuf>,
        cfg: ProfilesConfig,
        config_warning: Option<String>,
    ) -> Self {
        let screenshot_mode = screenshot_dir.is_some();
        let cfg_p = cfg.active().clone();
        let left_input = cx.new(|cx| {
            let s = InputState::new(window, cx).placeholder("左侧目录路径，如 D:\\资料");
            let value = if screenshot_mode {
                "D:\\演示\\左侧目录"
            } else {
                &cfg_p.left
            };
            if value.is_empty() {
                s
            } else {
                s.default_value(value)
            }
        });
        let right_input = cx.new(|cx| {
            let s = InputState::new(window, cx).placeholder("右侧目录路径，如 E:\\备份\\资料");
            let value = if screenshot_mode {
                "E:\\演示\\右侧目录"
            } else {
                &cfg_p.right
            };
            if value.is_empty() {
                s
            } else {
                s.default_value(value)
            }
        });
        let include_input = cx.new(|cx| {
            let s = InputState::new(window, cx).placeholder("包含规则，留空 = 全部，如 *.rs");
            if cfg_p.include.is_empty() {
                s
            } else {
                s.default_value(cfg_p.include.clone())
            }
        });
        let exclude_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("排除规则，逗号分隔")
                .default_value(if screenshot_mode {
                    "*.tmp"
                } else {
                    &cfg_p.exclude
                })
        });
        let rename_input = cx.new(|cx| InputState::new(window, cx).placeholder("配置档名称"));
        let watch_interval_input = cx.new(|cx| {
            let s = InputState::new(window, cx).placeholder("5");
            let v = if screenshot_mode {
                5
            } else {
                cfg_p.watch_interval_secs
            };
            s.default_value(v.to_string())
        });
        let backup_input = cx.new(|cx| {
            let s = InputState::new(window, cx).placeholder("留空 = 右目录旁的 .ffs-backup");
            if cfg_p.backup_dir.is_empty() {
                s
            } else {
                s.default_value(cfg_p.backup_dir.clone())
            }
        });
        let retention_days_input = cx.new(|cx| {
            let s = InputState::new(window, cx).placeholder("不限");
            match cfg_p.backup_retention_days {
                Some(d) => s.default_value(d.to_string()),
                None => s,
            }
        });
        let retention_versions_input = cx.new(|cx| {
            let s = InputState::new(window, cx).placeholder("不限");
            match cfg_p.backup_max_versions {
                Some(n) => s.default_value(n.to_string()),
                None => s,
            }
        });

        // 路径/包含/排除规则一改，旧差异立即过期；备份路径只影响删除去向，
        // 不使差异过期，但要清掉二次确认（删除去向变了必须重新确认）。
        let mut subscriptions = Vec::new();
        for state in [&left_input, &right_input, &include_input, &exclude_input] {
            subscriptions.push(cx.subscribe_in(
                state,
                window,
                |this, _, ev: &InputEvent, _, cx| {
                    if matches!(ev, InputEvent::Change) {
                        if this.compared.is_some() {
                            this.stale = true;
                            this.confirm_pending = false;
                        }
                        this.save_config(cx);
                        this.restart_watcher(cx);
                        cx.notify();
                    }
                },
            ));
        }
        subscriptions.push(cx.subscribe_in(
            &watch_interval_input,
            window,
            |this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.watch_interval_secs =
                        parse_watch_interval(&this.input_text(&this.watch_interval_input, cx));
                    this.save_config(cx);
                    this.restart_watcher(cx);
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &backup_input,
            window,
            |this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.confirm_pending = false;
                    this.save_config(cx);
                    cx.notify();
                }
            },
        ));
        for state in [&retention_days_input, &retention_versions_input] {
            subscriptions.push(cx.subscribe_in(
                state,
                window,
                |this, _, ev: &InputEvent, _, cx| {
                    if matches!(ev, InputEvent::Change) {
                        this.save_config(cx);
                        cx.notify();
                    }
                },
            ));
        }

        let (tx, rx) = std::sync::mpsc::channel::<Msg>();

        // 轮询后台消息：100ms 一次，只在有消息时重绘。
        cx.spawn(async move |this, cx| loop {
            Timer::after(Duration::from_millis(100)).await;
            let alive = this
                .update(cx, |this, cx| {
                    if this.poll_messages(cx) {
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
            include_input,
            exclude_input,
            backup_input,
            retention_days_input,
            retention_versions_input,
            screenshot_mode,
            // 截图用镜像模式，能同时展示删除方向与确认口径；正常启动默认双向（最安全）。
            mode: if screenshot_mode {
                ModeUi::Mirror
            } else {
                ModeUi::from_config(&cfg_p.mode)
            },
            conflict: if screenshot_mode {
                ConflictUi::KeepNewer
            } else {
                ConflictUi::from_config(&cfg_p.conflict)
            },
            use_hash: !screenshot_mode && cfg_p.use_hash,
            backup_on: screenshot_mode || cfg_p.backup_on,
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
            category_filter: CategoryFilter::All,
            selected_diff: None,
            settings_open: !screenshot_mode && cfg.settings_open,
            log_open: screenshot_mode || cfg.log_open,
            pending_left: None,
            pending_right: None,
            profiles: cfg,
            rename_input,
            renaming: false,
            watch_enabled: !screenshot_mode && cfg_p.watch_enabled,
            watch_interval_secs: cfg_p.watch_interval_secs,
            auto_sync: !screenshot_mode && cfg_p.auto_sync,
            watch_interval_input,
            watcher: None,
            _subscriptions: subscriptions,
        };
        if screenshot_mode {
            app.refresh_plan_stats();
            app.push_log("演示数据：已填充差异列表（截图模式，不读取真实目录）");
            app.push_log("比较完成：共 12 项，计划动作见上方统计");
        } else {
            if let Some(warning) = config_warning {
                app.push_log(format!("配置读取异常：{warning}"));
            } else if !cfg_p.left.is_empty() || !cfg_p.right.is_empty() {
                app.push_log("已恢复上次会话配置（目录与同步设置自动保存）。");
            }
            app.push_log("就绪：选择左右目录后点「比较」，预览差异再同步。");
        }
        app.restart_watcher(cx);
        app
    }

    // ----- 会话配置 -----

    /// 收集当前界面设置并原子落盘；失败只记日志，不影响同步流程。
    fn save_config(&mut self, cx: &App) {
        if self.screenshot_mode {
            return;
        }
        let left = self.input_text(&self.left_input, cx);
        let right = self.input_text(&self.right_input, cx);
        let backup_dir = self.input_text(&self.backup_input, cx);
        let include = self.input_text(&self.include_input, cx);
        let exclude = self.input_text(&self.exclude_input, cx);
        let retention_days = parse_opt_u64(&self.input_text(&self.retention_days_input, cx));
        let retention_versions =
            parse_opt_usize(&self.input_text(&self.retention_versions_input, cx));
        {
            let p = self.profiles.active_mut();
            p.backup_retention_days = retention_days;
            p.backup_max_versions = retention_versions;
            p.watch_enabled = self.watch_enabled;
            p.watch_interval_secs = self.watch_interval_secs;
            p.auto_sync = self.auto_sync;
            p.left = remote::strip_credentials(&left);
            p.right = remote::strip_credentials(&right);
            p.mode = self.mode.to_config().into();
            p.conflict = self.conflict.to_config().into();
            p.use_hash = self.use_hash;
            p.backup_on = self.backup_on;
            p.backup_dir = backup_dir;
            p.include = include;
            p.exclude = exclude;
        }
        self.profiles.theme = if cx.theme().mode == ThemeMode::Dark {
            ThemePref::Dark
        } else {
            ThemePref::Light
        };
        self.profiles.log_open = self.log_open;
        self.profiles.settings_open = self.settings_open;
        if let Err(e) = config::save(&self.profiles) {
            self.push_log(format!("保存会话配置失败: {e}"));
        }
    }

    /// 切换/新建/重命名/删除配置档，并同步输入框与主题。
    fn switch_profile(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.profiles.active_id == id || !self.profiles.select(id) {
            return;
        }
        self.renaming = false;
        let p = self.profiles.active().clone();
        self.apply_profile_inputs(&p, window, cx);
        self.reset_for_profile(&p, cx);
        self.save_config(cx);
        self.push_log(format!("已切换配置档「{}」", p.name));
        cx.notify();
    }

    fn new_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_config(cx);
        let name = format!("配置 {}", self.profiles.profiles.len() + 1);
        let base = self.profiles.active().clone();
        let profile = Profile::create(name, Some(&base));
        if let Err(e) = self.profiles.add(profile) {
            self.push_log(format!("新建配置档失败: {e}"));
            return;
        }
        let p = self.profiles.active().clone();
        self.apply_profile_inputs(&p, window, cx);
        self.reset_for_profile(&p, cx);
        self.save_config(cx);
        self.push_log(format!("已新建配置档「{}」（复制自当前配置）", p.name));
        cx.notify();
    }

    fn toggle_profile_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.renaming {
            let old = self.profiles.active().name.clone();
            self.rename_input
                .update(cx, |s, cx| s.set_value(old, window, cx));
            self.renaming = true;
        } else {
            self.renaming = false;
        }
        cx.notify();
    }

    fn commit_profile_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let new = self.input_text(&self.rename_input, cx);
        let id = self.profiles.active_id.clone();
        match self.profiles.rename(&id, &new) {
            Ok(()) => {
                self.renaming = false;
                self.save_config(cx);
                self.push_log(format!("已将配置档重命名为「{new}」"));
            }
            Err(e) => self.push_log(format!("重命名配置档失败: {e}")),
        }
        let _ = window;
        cx.notify();
    }

    fn remove_active_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.profiles.active_id.clone();
        let name = self.profiles.active().name.clone();
        if let Err(e) = self.profiles.remove(&id) {
            self.push_log(format!("删除配置档失败: {e}"));
            return;
        }
        let p = self.profiles.active().clone();
        self.apply_profile_inputs(&p, window, cx);
        self.reset_for_profile(&p, cx);
        self.save_config(cx);
        self.push_log(format!("已删除配置档「{name}」，当前为「{}」", p.name));
        cx.notify();
    }

    fn apply_profile_inputs(&mut self, p: &Profile, window: &mut Window, cx: &mut Context<Self>) {
        self.left_input
            .update(cx, |s, cx| s.set_value(p.left.clone(), window, cx));
        self.right_input
            .update(cx, |s, cx| s.set_value(p.right.clone(), window, cx));
        self.include_input
            .update(cx, |s, cx| s.set_value(p.include.clone(), window, cx));
        self.exclude_input
            .update(cx, |s, cx| s.set_value(p.exclude.clone(), window, cx));
        self.backup_input
            .update(cx, |s, cx| s.set_value(p.backup_dir.clone(), window, cx));
        self.retention_days_input.update(cx, |s, cx| {
            s.set_value(
                p.backup_retention_days
                    .map(|d| d.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
        self.retention_versions_input.update(cx, |s, cx| {
            s.set_value(
                p.backup_max_versions
                    .map(|n| n.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
    }

    fn reset_for_profile(&mut self, p: &Profile, cx: &mut Context<Self>) {
        self.mode = ModeUi::from_config(&p.mode);
        self.conflict = ConflictUi::from_config(&p.conflict);
        self.use_hash = p.use_hash;
        self.backup_on = p.backup_on;
        self.watch_enabled = !self.screenshot_mode && p.watch_enabled;
        self.watch_interval_secs = p.watch_interval_secs;
        self.auto_sync = !self.screenshot_mode && p.auto_sync;
        self.diffs.clear();
        self.compared = None;
        self.stale = false;
        self.confirm_pending = false;
        self.plan_len = None;
        self.delete_count = 0;
        self.selected_diff = None;
        self.busy = Busy::Idle;
        self.progress_done = 0;
        self.progress_total = 0;
        self.progress_text.clear();
        let theme = match self.profiles.theme {
            ThemePref::Dark => ThemeMode::Dark,
            ThemePref::Light => ThemeMode::Light,
        };
        Theme::change(theme, None, cx);
        apply_argus_tokens(cx);
    }

    /// 立即按当前保留策略清理旧备份版本（不删除非版本目录）。
    fn prune_backups_now(&mut self, cx: &App) {
        let right = match self.input_text(&self.right_input, cx).is_empty() {
            true => None,
            false => Some(PathBuf::from(self.input_text(&self.right_input, cx))),
        };
        let base = match right {
            Some(r) => self.resolved_backup_path(&r, cx),
            None => self.input_text(&self.backup_input, cx).into(),
        };
        if base.as_os_str().is_empty() {
            self.push_log("请先填写右目录或备份目录，再清理旧备份。");
            return;
        }
        let days = parse_opt_u64(&self.input_text(&self.retention_days_input, cx));
        let max_versions = parse_opt_usize(&self.input_text(&self.retention_versions_input, cx));
        if days.is_none() && max_versions.is_none() {
            self.push_log("请先设置备份保留天数或最多份数，再清理旧备份。");
            return;
        }
        match backup::prune_versions(&base, days, max_versions, false) {
            Ok(report) => {
                self.push_log(format!(
                    "备份清理（{}）：{}",
                    base.display(),
                    report.summary()
                ));
                for (name, err) in report.errors {
                    self.push_log(format!("清理失败: {name} — {err}"));
                }
            }
            Err(e) => self.push_log(format!("读取备份目录失败 {}: {e}", base.display())),
        }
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
    fn poll_messages(&mut self, cx: &mut Context<Self>) -> bool {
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
            self.handle_msg(msg, cx);
        }
        true
    }

    fn handle_msg(&mut self, msg: Msg, cx: &mut Context<Self>) {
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
                        self.selected_diff = None;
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
                self.resume_watcher(cx);
            }
            Msg::WatchChanged { diffs, left, right } => {
                if self.busy != Busy::Idle {
                    return;
                }
                let total = diffs.len();
                self.diffs = diffs;
                self.selected_diff = None;
                self.compared = Some((left, right));
                self.stale = false;
                self.confirm_pending = false;
                self.refresh_plan_stats();
                self.push_log(format!(
                    "实时监视：检测到目录变化，已刷新差异（{total} 项，计划动作 {} 项）",
                    self.plan_len.unwrap_or(0)
                ));
                // 自动同步安全边界：仅在无删除、无冲突/类型异常时自动执行。
                if self.auto_sync {
                    let has_conflict = self.diffs.iter().any(|d| {
                        matches!(
                            d.kind,
                            DiffKind::Conflict | DiffKind::TypeMismatch | DiffKind::CaseConflict
                        )
                    });
                    if self.delete_count > 0 {
                        self.push_log("自动同步已跳过：当前计划包含删除，请在界面确认后手动执行。");
                    } else if has_conflict {
                        self.push_log("自动同步已跳过：存在冲突/类型不一致，需人工确认。");
                    } else {
                        self.push_log("自动同步：开始执行安全计划…");
                        self.start_sync(cx);
                    }
                }
            }
            Msg::WatchError(msg) => self.push_log(format!("实时监视失败：{msg}")),
        }
    }

    // ----- 实时监视 -----

    fn restart_watcher(&mut self, cx: &mut Context<Self>) {
        if let Some(mut w) = self.watcher.take() {
            w.stop();
        }
        if !self.watch_enabled || self.screenshot_mode {
            return;
        }
        let left = self.input_text(&self.left_input, cx);
        let right = self.input_text(&self.right_input, cx);
        if left.is_empty()
            || right.is_empty()
            || remote::is_remote(&left)
            || remote::is_remote(&right)
        {
            return;
        }
        let (watcher, rx) = watch::FsWatcher::start(watch::WatchConfig {
            left: PathBuf::from(left),
            right: PathBuf::from(right),
            options: CompareOptions {
                use_hash: self.use_hash,
                include: parse_patterns(&self.input_text(&self.include_input, cx)),
                exclude: parse_patterns(&self.input_text(&self.exclude_input, cx)),
                time_tolerance_secs: TIME_TOLERANCE_SECS,
            },
            interval: Duration::from_secs(self.watch_interval_secs),
        });
        let tx = self.tx.clone();
        cx.spawn(async move |_, _| loop {
            Timer::after(Duration::from_millis(100)).await;
            while let Ok(ev) = rx.try_recv() {
                let msg = match ev {
                    watch::WatchEvent::Changed { diffs, left, right } => {
                        Msg::WatchChanged { diffs, left, right }
                    }
                    watch::WatchEvent::Error(e) => Msg::WatchError(e),
                };
                if tx.send(msg).is_err() {
                    return;
                }
            }
        })
        .detach();
        self.watcher = Some(watcher);
    }

    fn pause_watcher(&self) {
        if let Some(w) = &self.watcher {
            w.pause();
        }
    }

    fn resume_watcher(&mut self, cx: &mut Context<Self>) {
        if let Some(w) = &self.watcher {
            w.resume();
        }
        // 同步可能改过路径/过滤规则，重新建立基线避免误报。
        self.restart_watcher(cx);
    }

    fn toggle_watch(&mut self, cx: &mut Context<Self>) {
        self.watch_enabled = !self.watch_enabled;
        if self.watch_enabled {
            self.push_log(format!(
                "已开启实时监视（每 {} 秒检查一次）",
                self.watch_interval_secs
            ));
        } else {
            self.push_log("已关闭实时监视。");
        }
        self.restart_watcher(cx);
        self.save_config(cx);
        cx.notify();
    }

    fn toggle_auto_sync(&mut self, cx: &mut Context<Self>) {
        self.auto_sync = !self.auto_sync;
        if self.auto_sync {
            self.push_log("已开启自动同步（仅执行无删除、无冲突的安全计划）。");
        } else {
            self.push_log("已关闭自动同步。");
        }
        self.save_config(cx);
        cx.notify();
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
        self.save_config(cx);
        cx.notify();
    }

    fn set_mode(&mut self, mode: ModeUi, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.confirm_pending = false;
        self.refresh_plan_stats();
        self.save_config(cx);
        cx.notify();
    }

    fn set_conflict(&mut self, conflict: ConflictUi, cx: &mut Context<Self>) {
        if self.conflict == conflict {
            return;
        }
        self.conflict = conflict;
        self.confirm_pending = false;
        self.refresh_plan_stats();
        self.save_config(cx);
        cx.notify();
    }

    /// 比较：校验后后台线程跑 engine::compare，界面不冻结。
    fn start_compare(&mut self, cx: &mut Context<Self>) {
        if self.busy != Busy::Idle {
            return;
        }
        let left_text = self.input_text(&self.left_input, cx);
        let right_text = self.input_text(&self.right_input, cx);
        if let Err(e) = validate_paths(&left_text, &right_text) {
            self.push_log(format!("无法比较: {e}"));
            cx.notify();
            return;
        }
        let left = PathBuf::from(&left_text);
        let right = PathBuf::from(&right_text);
        let options = CompareOptions {
            use_hash: self.use_hash,
            include: parse_patterns(&self.input_text(&self.include_input, cx)),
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
            remote::strip_credentials(&left_text),
            remote::strip_credentials(&right_text),
            if self.use_hash {
                "（哈希校验）"
            } else {
                ""
            }
        ));
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result =
                remote::compare(&left_text, &right_text, &options).map_err(|e| e.to_string());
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
        let active = self.profiles.active();
        self.pause_watcher();
        let delete_policy =
            if active.backup_retention_days.is_some() || active.backup_max_versions.is_some() {
                DeletePolicy::VersionedBackup {
                    base: backup_path.clone(),
                    retention_days: active.backup_retention_days,
                    max_versions: active.backup_max_versions,
                }
            } else {
                DeletePolicy::Backup(backup_path.clone())
            };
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
            let left_s = left.to_string_lossy().into_owned();
            let right_s = right.to_string_lossy().into_owned();
            let report = remote::execute(
                &left_s,
                &right_s,
                &plan,
                &delete_policy,
                &cancel,
                move |p| {
                    let _ = progress_tx.send(Msg::Progress {
                        done: p.done,
                        total: p.total,
                        current: p.current,
                        desc: p.action_desc,
                    });
                },
            );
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

    fn on_compare_hotkey(&mut self, _: &CompareHotkey, _: &mut Window, cx: &mut Context<Self>) {
        self.start_compare(cx);
    }

    fn on_sync_hotkey(&mut self, _: &SyncHotkey, _: &mut Window, cx: &mut Context<Self>) {
        self.start_sync(cx);
    }

    fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        let next = if cx.theme().mode == ThemeMode::Dark {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        };
        Theme::change(next, None, cx);
        apply_argus_tokens(cx);
        self.save_config(cx);
        cx.notify();
    }

    fn on_toggle_theme(&mut self, _: &ToggleTheme, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_theme(cx);
    }

    fn on_focus_filter(&mut self, _: &FocusFilter, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = true;
        let focus = self.exclude_input.read(cx).focus_handle(cx);
        focus.focus(window, cx);
        self.save_config(cx);
        cx.notify();
    }

    fn on_swap_hotkey(&mut self, _: &SwapDirsHotkey, window: &mut Window, cx: &mut Context<Self>) {
        self.swap_dirs(window, cx);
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
// 布局参照 FreeFileSync 11.x：顶部 Compare/Filter/Synchronize 工具栏、
// 左侧配置/概览边栏、双目录选择与左右对照网格（中央方向列）、底部统计与日志。
// 视觉与交互参照 Ray-lea/Argus：Fluent 语义色板、强调色淡底 + 行首竖条的
// 选中态、等宽数字与路径、浅/深色主题、可折叠设置卡片、稳定列表与键盘快捷键。

impl SyncApp {
    fn category_count(&self, filter: CategoryFilter) -> usize {
        self.diffs
            .iter()
            .filter(|d| filter.matches(&d.kind))
            .count()
    }

    fn folder_short_name(path: &str, fallback: &str) -> String {
        let trimmed = path.trim().trim_end_matches(['\\', '/']);
        match trimmed.rsplit(['\\', '/']).next() {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => fallback.to_string(),
        }
    }

    fn mono_family() -> &'static str {
        if cfg!(windows) {
            "Cascadia Mono"
        } else {
            "DejaVu Sans Mono"
        }
    }

    /// 顶部工具栏（Argus 48px 高度，主操作醒目、主题可切换）。
    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let dark = cx.theme().mode == ThemeMode::Dark;
        let busy = self.busy != Busy::Idle;
        let can_sync =
            !busy && self.compared.is_some() && !self.stale && self.plan_len.unwrap_or(0) > 0;
        let sync_label = if self.confirm_pending {
            format!("确认同步（删除 {} 项）", self.delete_count)
        } else {
            "同步".to_string()
        };

        div()
            .h(px(48.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_2()
            .px_4()
            .bg(p.surface_strong)
            .border_b_1()
            .border_color(p.stroke_strong)
            // 品牌标识：Argus 风格强调色竖条
            .child(div().w(px(4.)).h(px(22.)).rounded(px(2.)).bg(p.accent))
            .child(
                div()
                    .text_base()
                    .font_semibold()
                    .text_color(p.ink)
                    .child("ffs-rs"),
            )
            .child(
                div()
                    .ml_1()
                    .text_xs()
                    .text_color(p.faint)
                    .child("文件夹比较与同步 · 独立实现"),
            )
            .child(div().flex_1())
            .child(
                Button::new("compare")
                    .label(if self.busy == Busy::Comparing {
                        "比较中…"
                    } else {
                        "比较"
                    })
                    .primary()
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.start_compare(cx))),
            )
            .child(
                Button::new("toggle-filter")
                    .label("筛选")
                    .when(self.settings_open, |b| b.secondary())
                    .when(!self.settings_open, |b| b.ghost())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.settings_open = !this.settings_open;
                        if this.settings_open {
                            let focus = this.exclude_input.read(cx).focus_handle(cx);
                            focus.focus(window, cx);
                        }
                        this.save_config(cx);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("toggle-settings")
                    .label("同步设置")
                    .when(self.settings_open, |b| b.secondary())
                    .when(!self.settings_open, |b| b.ghost())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.settings_open = !this.settings_open;
                        this.save_config(cx);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("toggle-watch")
                    .label(if self.watch_enabled {
                        "监视中 ●"
                    } else {
                        "实时监视"
                    })
                    .when(self.watch_enabled, |b| b.secondary())
                    .when(!self.watch_enabled, |b| b.ghost())
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_watch(cx))),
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
                    .ghost()
                    .disabled(self.busy != Busy::Syncing)
                    .on_click(cx.listener(|this, _, _, cx| this.cancel_sync(cx))),
            )
            .child(div().w(px(8.)))
            .child(
                Button::new("toggle-theme")
                    .label(if dark { "浅色" } else { "深色" })
                    .ghost()
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_theme(cx))),
            )
    }

    /// 左侧边栏：当前会话配置 + Argus 风格概况数字 + FreeFileSync 类别开关。
    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let left_name =
            Self::folder_short_name(&self.input_text(&self.left_input, cx), "未选择左侧目录");
        let right_name =
            Self::folder_short_name(&self.input_text(&self.right_input, cx), "未选择右侧目录");
        let total = self.diffs.len();
        let plan_len = self.plan_len.unwrap_or(0);
        let selected = self.selected_diff.and_then(|i| self.diffs.get(i));
        let active_id = self.profiles.active_id.clone();
        let profile_items: Vec<(String, String, String, bool)> = self
            .profiles
            .profiles
            .iter()
            .map(|pr| {
                let l = Self::folder_short_name(&pr.left, "—");
                let r = Self::folder_short_name(&pr.right, "—");
                let pair = match (l.as_str(), r.as_str()) {
                    ("—", "—") => "未设置目录".to_string(),
                    (l, "—") => format!("{l} → —"),
                    ("—", r) => format!("— → {r}"),
                    (l, r) => format!("{l} ⇄ {r}"),
                };
                (pr.id.clone(), pr.name.clone(), pair, pr.id == active_id)
            })
            .collect();
        let profile_count = profile_items.len();
        let can_remove = profile_count > 1;
        let busy = self.busy != Busy::Idle;

        div()
            .w(px(228.))
            .flex_shrink_0()
            .min_h_0()
            .v_flex()
            .bg(p.surface_strong)
            .border_r_1()
            .border_color(p.stroke)
            // 配置档列表（多组目录对）
            .child(
                div()
                    .px_3()
                    .pt_3()
                    .pb_1()
                    .flex()
                    .items_center()
                    .text_xs()
                    .font_semibold()
                    .text_color(p.faint)
                    .child(format!("配置档 ({profile_count})"))
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("profile-new")
                            .text_xs()
                            .text_color(p.accent)
                            .child("+ 新建")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.new_profile(window, cx)),
                            ),
                    ),
            )
            .child(
                div()
                    .mx_2()
                    .p_2()
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.stroke)
                    .v_flex()
                    .gap_1()
                    .child(
                        div()
                            .id("profile-list")
                            .max_h(px(132.))
                            .overflow_y_scroll()
                            .v_flex()
                            .gap_1()
                            .children(profile_items.into_iter().enumerate().map(
                                |(idx, (id, name, pair, active))| {
                                    div()
                                        .id(("profile-item", idx))
                                        .px_2()
                                        .py_1()
                                        .rounded(px(6.))
                                        .bg(if active { p.selected } else { p.bg })
                                        .border_l_3()
                                        .border_color(if active { p.accent } else { p.stroke })
                                        .v_flex()
                                        .gap_0()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(if active { p.accent } else { p.ink })
                                                .truncate()
                                                .child(name),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_family(Self::mono_family())
                                                .text_color(p.faint)
                                                .truncate()
                                                .child(pair),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.switch_profile(&id, window, cx);
                                        }))
                                },
                            )),
                    )
                    .when(self.renaming, |this| {
                        this.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .pt_1()
                                .child(
                                    div().w(px(120.)).child(
                                        Input::new(&self.rename_input)
                                            .w_full()
                                            .h(px(26.))
                                            .disabled(busy),
                                    ),
                                )
                                .child(Button::new("rename-ok").label("保存").ghost().on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.commit_profile_rename(window, cx);
                                    }),
                                )),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .pt_1()
                            .child(
                                Button::new("rename-profile")
                                    .label("重命名")
                                    .ghost()
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_profile_rename(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("remove-profile")
                                    .label("删除")
                                    .ghost()
                                    .disabled(busy || !can_remove)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.remove_active_profile(window, cx);
                                    })),
                            ),
                    ),
            )
            // 配置面板（对应原软件 Configuration）
            .child(
                div()
                    .px_3()
                    .pt_3()
                    .pb_2()
                    .text_xs()
                    .font_semibold()
                    .text_color(p.faint)
                    .child("配置"),
            )
            .child(
                div()
                    .mx_2()
                    .p_2()
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.stroke)
                    .v_flex()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(div().text_xs().font_semibold().text_color(p.ok).child("✓"))
                            .child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(p.ink)
                                    .child("当前目录对"),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.accent)
                                    .child(self.mode.label()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .text_color(p.muted)
                            .truncate()
                            .child(left_name),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_xs()
                            .text_color(p.muted)
                            .truncate()
                            .child(right_name),
                    )
                    .child(
                        div().mt_1().child(
                            Button::new("reset-preview")
                                .label("清除预览")
                                .ghost()
                                .disabled(self.busy != Busy::Idle || self.compared.is_none())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.diffs.clear();
                                    this.compared = None;
                                    this.stale = false;
                                    this.plan_len = None;
                                    this.delete_count = 0;
                                    this.confirm_pending = false;
                                    this.selected_diff = None;
                                    this.push_log("已清除比较预览。");
                                    cx.notify();
                                })),
                        ),
                    ),
            )
            .child(div().mx_3().my_3().h(px(1.)).bg(p.stroke).flex_shrink_0())
            // 概览面板（Argus 大号数字 + 原软件类别筛选）
            .child(
                div()
                    .px_3()
                    .pb_1()
                    .text_xs()
                    .font_semibold()
                    .text_color(p.faint)
                    .child("概览"),
            )
            .child(
                div()
                    .mx_2()
                    .p_3()
                    .rounded(px(8.))
                    .bg(p.surface)
                    .border_1()
                    .border_color(p.stroke)
                    .v_flex()
                    .gap_2()
                    .child(
                        div()
                            .v_flex()
                            .child(
                                div()
                                    .font_family(Self::mono_family())
                                    .text_3xl()
                                    .font_semibold()
                                    .text_color(if self.compared.is_none() {
                                        p.faint
                                    } else {
                                        p.ink
                                    })
                                    .child(total.to_string()),
                            )
                            .child(div().text_xs().text_color(p.muted).child("比较条目")),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_3()
                            .border_t_1()
                            .border_color(p.stroke)
                            .pt_2()
                            .child(
                                div()
                                    .flex_1()
                                    .v_flex()
                                    .child(
                                        div()
                                            .font_family(Self::mono_family())
                                            .text_lg()
                                            .font_semibold()
                                            .text_color(p.accent)
                                            .child(plan_len.to_string()),
                                    )
                                    .child(div().text_xs().text_color(p.muted).child("计划动作")),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .v_flex()
                                    .child(
                                        div()
                                            .font_family(Self::mono_family())
                                            .text_lg()
                                            .font_semibold()
                                            .text_color(if self.delete_count > 0 {
                                                p.danger
                                            } else {
                                                p.faint
                                            })
                                            .child(self.delete_count.to_string()),
                                    )
                                    .child(div().text_xs().text_color(p.muted).child("移入备份")),
                            ),
                    ),
            )
            .child(
                div()
                    .px_3()
                    .pt_3()
                    .pb_1()
                    .text_xs()
                    .font_semibold()
                    .text_color(p.faint)
                    .child("显示类别"),
            )
            .child(
                div()
                    .px_2()
                    .v_flex()
                    .gap_0()
                    .children(CATEGORIES.into_iter().map(|cat| {
                        let count = self.category_count(cat);
                        let active = self.category_filter == cat;
                        let id = format!("cat-{cat:?}");
                        div()
                            .id(id)
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .h(px(28.))
                            .rounded(px(6.))
                            .bg(if active { p.selected } else { p.surface_strong })
                            .border_l_2()
                            .border_color(if active { p.accent } else { p.stroke })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.category_filter = cat;
                                this.selected_diff = None;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(cat.dot(p)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .text_color(if active { p.ink } else { p.muted })
                                    .child(cat.label()),
                            )
                            .child(
                                div()
                                    .font_family(Self::mono_family())
                                    .text_xs()
                                    .text_color(if active { p.accent } else { p.faint })
                                    .child(count.to_string()),
                            )
                    })),
            )
            // Argus 详情区：选中行后原位显示该项的大小与时间。
            .when(selected.is_some(), |this| {
                let d = selected.unwrap();
                let (arrow, arrow_color) = direction(self.mode, &d.kind, p);
                this.child(
                    div()
                        .mx_2()
                        .mb_2()
                        .p_2()
                        .rounded(px(8.))
                        .bg(p.selected)
                        .border_l_2()
                        .border_color(p.accent)
                        .v_flex()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(arrow_color)
                                        .child(arrow),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(p.ink)
                                        .truncate()
                                        .child(d.rel_path.display().to_string()),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child(kind_label(&d.kind)),
                        )
                        .child(
                            div()
                                .font_family(Self::mono_family())
                                .text_xs()
                                .text_color(p.faint)
                                .child(format!(
                                    "左 {}  |  右 {}",
                                    fmt_size(d.left_size),
                                    fmt_size(d.right_size)
                                )),
                        ),
                )
            })
            .child(div().flex_1())
            .child(
                div()
                    .px_3()
                    .py_3()
                    .border_t_1()
                    .border_color(p.stroke)
                    .text_xs()
                    .text_color(p.faint)
                    .child(self.mode.desc()),
            )
    }

    /// 双目录选择行（对标原软件：左路径 | 交换 | 右路径）。
    fn folder_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let busy = self.busy != Busy::Idle;
        let input = |entity: Entity<InputState>, id: &'static str, side: Side| {
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .id(id)
                        .child(Input::new(&entity).w_full().h(px(34.)).disabled(busy)),
                )
                .child(
                    Button::new(match side {
                        Side::Left => "browse-left",
                        Side::Right => "browse-right",
                    })
                    .label("浏览…")
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, _, cx| this.browse(side, cx))),
                )
        };

        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_2()
            .p_2()
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.stroke)
            .child(
                div()
                    .px_2()
                    .text_xs()
                    .font_semibold()
                    .text_color(p.faint)
                    .child("左"),
            )
            .child(input(self.left_input.clone(), "left-path", Side::Left))
            .child(
                Button::new("swap-dirs")
                    .label("⇄")
                    .secondary()
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| this.swap_dirs(window, cx))),
            )
            .child(input(self.right_input.clone(), "right-path", Side::Right))
            .child(
                div()
                    .px_2()
                    .text_xs()
                    .font_semibold()
                    .text_color(p.faint)
                    .child("右"),
            )
    }

    /// 可折叠的同步设置卡片（筛选 / 模式 / 冲突 / 哈希 / 备份）。
    /// 折叠时保留一行紧凑摘要，展开后展示完整设置，符合 Argus 卡片动效原则。
    fn settings_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let busy = self.busy != Busy::Idle;
        let card = div()
            .flex_shrink_0()
            .v_flex()
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.stroke)
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .h(px(32.))
                    .bg(p.surface_strong)
                    .border_b_1()
                    .border_color(p.stroke)
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(p.ink)
                            .child("同步设置"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .truncate()
                            .child(format!(
                                "{}模式 · 冲突：{} · 包含：{} · 排除：{} · {}{}{}",
                                self.mode.label(),
                                self.conflict.label(),
                                {
                                    let s = self.input_text(&self.include_input, cx);
                                    if s.is_empty() {
                                        "全部".to_string()
                                    } else {
                                        s
                                    }
                                },
                                {
                                    let s = self.input_text(&self.exclude_input, cx);
                                    if s.is_empty() {
                                        "无".to_string()
                                    } else {
                                        s
                                    }
                                },
                                if self.use_hash {
                                    "哈希校验"
                                } else {
                                    "时间+大小"
                                },
                                if self.backup_on {
                                    " · 删除进备份"
                                } else {
                                    " · 不删除"
                                },
                                if self.watch_enabled {
                                    format!(
                                        " · 监视 {}{}",
                                        self.watch_interval_secs,
                                        if self.auto_sync {
                                            "s/自动同步"
                                        } else {
                                            "s"
                                        }
                                    )
                                } else {
                                    String::new()
                                }
                            )),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.faint)
                            .child(if self.settings_open {
                                "收起 ▲"
                            } else {
                                "展开 ▼"
                            }),
                    ),
            );

        if !self.settings_open {
            return card;
        }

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

        card.child(
            div()
                .p_3()
                .v_flex()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .flex_wrap()
                        .child(div().text_xs().font_semibold().text_color(p.muted).child("模式"))
                        .child(mode_radio("mode-twoway", ModeUi::TwoWay, cx))
                        .child(mode_radio("mode-mirror", ModeUi::Mirror, cx))
                        .child(mode_radio("mode-update", ModeUi::Update, cx))
                        .child(div().w(px(12.)))
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(p.muted)
                                .child("冲突"),
                        )
                        .child(conflict_radio("conflict-newer", ConflictUi::KeepNewer, cx))
                        .child(conflict_radio("conflict-skip", ConflictUi::Skip, cx))
                        .child(conflict_radio("conflict-report", ConflictUi::ReportOnly, cx)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .flex_wrap()
                        .child(div().text_xs().font_semibold().text_color(p.muted).child("包含"))
                        .child(
                            div().w(px(180.)).child(
                                Input::new(&self.include_input)
                                    .w_full()
                                    .h(px(30.))
                                    .disabled(busy),
                            ),
                        )
                        .child(div().text_xs().font_semibold().text_color(p.muted).child("排除"))
                        .child(
                            div().w(px(220.)).child(
                                Input::new(&self.exclude_input)
                                    .w_full()
                                    .h(px(30.))
                                    .disabled(busy),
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
                                    this.save_config(cx);
                                    this.restart_watcher(cx);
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
                                        this.push_log(
                                            "提醒：备份已关闭，含删除的同步将被阻止（本界面不提供裸删）。",
                                        );
                                    }
                                    this.save_config(cx);
                                    cx.notify();
                                })),
                        )
                        .child(
                            div().flex_1().min_w(px(180.)).child(
                                Input::new(&self.backup_input)
                                    .w_full()
                                    .h(px(30.))
                                    .disabled(busy || !self.backup_on),
                            ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.faint)
                                .child(format!("容差 {} 秒", TIME_TOLERANCE_SECS)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(p.muted)
                                .child("版本化备份"),
                        )
                        .child(
                            div().w(px(70.)).child(
                                Input::new(&self.retention_days_input)
                                    .w_full()
                                    .h(px(28.))
                                    .disabled(busy),
                            ),
                        )
                        .child(div().text_xs().text_color(p.faint).child("天"))
                        .child(
                            div().w(px(70.)).child(
                                Input::new(&self.retention_versions_input)
                                    .w_full()
                                    .h(px(28.))
                                    .disabled(busy),
                            ),
                        )
                        .child(div().text_xs().text_color(p.faint).child("份（留空 = 不限）"))
                        .child(
                            Button::new("prune-backups")
                                .label("清理旧备份")
                                .ghost()
                                .disabled(busy || !self.backup_on)
                                .on_click(cx.listener(|this, _, _, cx| this.prune_backups_now(cx))),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .flex_wrap()
                        .child(
                            Switch::new("watch-switch")
                                .label("实时监视")
                                .checked(self.watch_enabled)
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_watch(cx))),
                        )
                        .child(
                            div().w(px(64.)).child(
                                Input::new(&self.watch_interval_input)
                                    .w_full()
                                    .h(px(28.))
                                    .disabled(!self.watch_enabled),
                            ),
                        )
                        .child(div().text_xs().text_color(p.faint).child("秒检查一次"))
                        .child(
                            Switch::new("auto-sync-switch")
                                .label("自动同步（安全计划）")
                                .checked(self.auto_sync)
                                .disabled(!self.watch_enabled)
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_auto_sync(cx))),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.faint)
                                .child("含删除或冲突时不自动执行"),
                        ),
                ),
        )
    }

    /// 左右对照网格（FreeFileSync 三栏结构 + Argus 选中态与等宽数字）。
    fn compare_grid(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let mode = self.mode;
        let total = self.diffs.len();
        let filtered: Vec<(usize, &DiffEntry)> = self
            .diffs
            .iter()
            .enumerate()
            .filter(|(_, d)| self.category_filter.matches(&d.kind))
            .collect();
        let shown = filtered.len().min(MAX_ROWS);

        let header_cell = |w: f32, text: &'static str| {
            div()
                .w(px(w))
                .flex_shrink_0()
                .text_xs()
                .font_semibold()
                .text_color(p.muted)
                .truncate()
                .child(text)
        };
        let header_flex = |text: &'static str| {
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .font_semibold()
                .text_color(p.muted)
                .truncate()
                .child(text)
        };
        let side_cell = |w: f32, text: String, muted: bool, mono: bool, color: Hsla| {
            let mut d = div()
                .w(px(w))
                .flex_shrink_0()
                .text_xs()
                .truncate()
                .text_color(color);
            if mono {
                d = d.font_family(Self::mono_family());
            }
            if muted {
                d = d.text_color(p.faint);
            }
            d.child(text)
        };

        let rows: Vec<_> = filtered
            .iter()
            .take(MAX_ROWS)
            .enumerate()
            .map(|(visible_i, &(orig_i, d))| {
                let (arrow, arrow_color) = direction(mode, &d.kind, p);
                let conflict = matches!(
                    d.kind,
                    DiffKind::Conflict | DiffKind::TypeMismatch | DiffKind::CaseConflict
                );
                let same = matches!(d.kind, DiffKind::Same);
                let selected = self.selected_diff == Some(orig_i);
                let rel = {
                    let mut s = d.rel_path.display().to_string();
                    if d.is_dir && !s.ends_with('/') && !s.ends_with('\\') {
                        s.push('/');
                    }
                    s
                };
                let path_color = if same { p.faint } else { p.ink };
                let num_color = if same { p.faint } else { p.muted };
                let bg = if selected {
                    p.selected
                } else if conflict {
                    p.danger_tint
                } else if visible_i % 2 == 1 {
                    p.row_alt
                } else {
                    p.surface
                };

                div()
                    .id(("diff-row", orig_i))
                    .flex()
                    .items_center()
                    .h(px(28.))
                    .flex_shrink_0()
                    .bg(bg)
                    .border_b_1()
                    .border_color(p.stroke)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_diff = Some(orig_i);
                        cx.notify();
                    }))
                    // Argus 选中行首竖条
                    .child(div().w(px(3.)).h_full().flex_shrink_0().bg(if selected {
                        p.accent
                    } else {
                        p.surface
                    }))
                    // 左侧栏：路径 / 大小 / 修改时间
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .pl_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(path_color)
                                    .truncate()
                                    .child(if d.left_kind.is_some() {
                                        rel.clone()
                                    } else {
                                        "—".to_string()
                                    }),
                            )
                            .child(side_cell(
                                80.,
                                if d.left_size.is_some() {
                                    fmt_size(d.left_size)
                                } else {
                                    "—".into()
                                },
                                d.left_size.is_none(),
                                true,
                                num_color,
                            ))
                            .child(side_cell(
                                142.,
                                if d.left_mtime.is_some() {
                                    fmt_time(d.left_mtime)
                                } else {
                                    "—".into()
                                },
                                d.left_mtime.is_none(),
                                true,
                                num_color,
                            )),
                    )
                    // 中央方向列（FreeFileSync 动作箭头）
                    .child(
                        div()
                            .w(px(44.))
                            .flex_shrink_0()
                            .text_sm()
                            .font_semibold()
                            .text_align(TextAlign::Center)
                            .text_color(arrow_color)
                            .child(arrow),
                    )
                    // 右侧栏：路径 / 大小 / 修改时间
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(path_color)
                                    .truncate()
                                    .child(if d.right_kind.is_some() {
                                        rel
                                    } else {
                                        "—".to_string()
                                    }),
                            )
                            .child(side_cell(
                                80.,
                                if d.right_size.is_some() {
                                    fmt_size(d.right_size)
                                } else {
                                    "—".into()
                                },
                                d.right_size.is_none(),
                                true,
                                num_color,
                            ))
                            .child(side_cell(
                                142.,
                                if d.right_mtime.is_some() {
                                    fmt_time(d.right_mtime)
                                } else {
                                    "—".into()
                                },
                                d.right_mtime.is_none(),
                                true,
                                num_color,
                            )),
                    )
            })
            .collect();

        div()
            .flex_1()
            .min_h(px(0.))
            .v_flex()
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.stroke)
            .overflow_hidden()
            // 表头：左侧 | 方向 | 右侧
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(32.))
                    .flex_shrink_0()
                    .bg(p.surface_strong)
                    .border_b_1()
                    .border_color(p.stroke_strong)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .pl_2()
                            .child(header_flex("左侧 · 相对路径"))
                            .child(header_cell(80., "大小"))
                            .child(header_cell(142., "修改时间")),
                    )
                    .child(
                        div()
                            .w(px(44.))
                            .flex_shrink_0()
                            .text_xs()
                            .font_semibold()
                            .text_color(p.muted)
                            .text_align(TextAlign::Center)
                            .child("方向"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(header_flex("右侧 · 相对路径"))
                            .child(header_cell(80., "大小"))
                            .child(header_cell(142., "修改时间")),
                    ),
            )
            .when(filtered.is_empty(), |this| {
                this.child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_sm()
                        .text_color(p.faint)
                        .child(if total == 0 {
                            if self.compared.is_none() {
                                "选择左右目录后点「比较」，结果将按左右两栏对照显示"
                            } else {
                                "两侧目录完全一致"
                            }
                        } else {
                            "当前类别没有条目，可在左侧「显示类别」切换"
                        }),
                )
            })
            .when(!filtered.is_empty(), |this| {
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
            // 底部统计行（对应原软件 Statistics）
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .h(px(26.))
                    .flex_shrink_0()
                    .bg(p.surface_strong)
                    .border_t_1()
                    .border_color(p.stroke)
                    .text_xs()
                    .text_color(p.faint)
                    .child(format!(
                        "当前类别 {shown} 项 / 共 {total} 项{}",
                        if filtered.len() > shown {
                            format!("（仅渲染前 {shown} 行，同步按全部差异执行）")
                        } else {
                            String::new()
                        }
                    )),
            )
    }

    /// 底部日志面板：失败逐项显示，可折叠与清空。
    fn log_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette(cx);
        let collapsed = div()
            .id("log-collapsed")
            .h(px(30.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.stroke)
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(p.muted)
                    .child(format!("日志（{}）", self.log.len())),
            )
            .child(div().flex_1())
            .child(div().text_xs().text_color(p.faint).child("展开 ▴"))
            .on_click(cx.listener(|this, _, _, cx| {
                this.log_open = !this.log_open;
                this.save_config(cx);
                cx.notify();
            }));

        if !self.log_open {
            return collapsed.into_any_element();
        }

        div()
            .h(px(112.))
            .flex_shrink_0()
            .v_flex()
            .rounded(px(8.))
            .bg(p.surface)
            .border_1()
            .border_color(p.stroke)
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .px_3()
                    .h(px(28.))
                    .flex_shrink_0()
                    .bg(p.surface_strong)
                    .border_b_1()
                    .border_color(p.stroke)
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(p.muted)
                            .child(format!("日志（{}）", self.log.len())),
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
                    )
                    .child(
                        div()
                            .id("log-collapse")
                            .pl_2()
                            .text_xs()
                            .text_color(p.faint)
                            .child("收起 ▾")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.log_open = !this.log_open;
                                this.save_config(cx);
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
                    .font_family(Self::mono_family())
                    .children(self.log.iter().map(|line| {
                        let color = if line.starts_with("失败")
                            || line.starts_with("⚠")
                            || line.starts_with("已阻止")
                        {
                            p.danger
                        } else {
                            p.muted
                        };
                        div().text_xs().text_color(color).child(line.clone())
                    })),
            )
            .into_any_element()
    }

    /// 底部状态栏：当前状态与键盘快捷键提示。
    fn status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let status_color = if self.busy == Busy::Syncing {
            p.accent
        } else if self.stale {
            p.warn
        } else {
            p.muted
        };
        div()
            .h(px(26.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_3()
            .px_4()
            .bg(p.surface_strong)
            .border_t_1()
            .border_color(p.stroke)
            .text_xs()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(status_color)
                    .child(self.status_text()),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(p.faint)
                    .child("F5 比较 · F6 同步 · Ctrl+F 筛选 · Ctrl+D 主题 · Ctrl+Shift+S 交换"),
            )
    }
}

impl Render for SyncApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 选择器回填的路径在这里写入输入框（set_value 需要 Window）。
        let mut picked_applied = false;
        if let Some(text) = self.pending_left.take() {
            self.left_input
                .update(cx, |s, cx| s.set_value(text, window, cx));
            picked_applied = true;
        }
        if let Some(text) = self.pending_right.take() {
            self.right_input
                .update(cx, |s, cx| s.set_value(text, window, cx));
            picked_applied = true;
        }
        if picked_applied {
            self.save_config(cx);
        }

        let p = palette(cx);
        let pct = if self.progress_total > 0 {
            (self.progress_done as f32 / self.progress_total as f32 * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let show_progress = self.busy != Busy::Idle || self.progress_total > 0;

        div()
            .size_full()
            .v_flex()
            .bg(p.bg)
            .text_color(p.ink)
            .font_family(".SystemUIFont")
            .on_action(cx.listener(Self::on_compare_hotkey))
            .on_action(cx.listener(Self::on_sync_hotkey))
            .on_action(cx.listener(Self::on_toggle_theme))
            .on_action(cx.listener(Self::on_focus_filter))
            .on_action(cx.listener(Self::on_swap_hotkey))
            .child(self.toolbar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(self.sidebar(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .v_flex()
                            .gap_2()
                            .p_3()
                            .child(self.folder_row(cx))
                            .child(self.settings_card(cx))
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
                                        .bg(p.danger_tint)
                                        .border_1()
                                        .border_color(p.danger)
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(p.danger)
                                                .child(format!(
                                                    "⚠ {}模式将删除/移入备份 {} 项。确认无误后再次点击「确认同步」执行。",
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
                            .child(self.compare_grid(cx))
                            .when(show_progress, |this| {
                                this.child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .gap_3()
                                        .px_3()
                                        .h(px(28.))
                                        .rounded(px(8.))
                                        .bg(p.surface)
                                        .border_1()
                                        .border_color(p.stroke)
                                        .child(
                                            div()
                                                .w(px(220.))
                                                .flex_shrink_0()
                                                .child(
                                                    Progress::new("sync-progress")
                                                        .value(pct)
                                                        .w_full(),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .font_family(Self::mono_family())
                                                .text_xs()
                                                .text_color(p.muted)
                                                .truncate()
                                                .child(if self.progress_total > 0 {
                                                    format!(
                                                        "{}/{}  {}",
                                                        self.progress_done,
                                                        self.progress_total,
                                                        self.progress_text
                                                    )
                                                } else {
                                                    self.progress_text.clone()
                                                }),
                                        ),
                                )
                            })
                            .child(self.log_panel(cx)),
                    ),
            )
            .child(self.status_bar(cx))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        count_deletes, default_backup_path, demo_diffs, fmt_size, parse_cli, parse_patterns,
        CategoryFilter, ConflictUi, ModeUi, CATEGORIES,
    };
    use crate::engine::{plan, ConflictPolicy, SyncMode};
    use std::path::{Path, PathBuf};

    #[test]
    fn parse_cli_args() {
        assert_eq!(
            parse_cli(["--screenshots", "shots"].map(str::to_string).into_iter()).unwrap(),
            Some(PathBuf::from("shots"))
        );
        assert_eq!(
            parse_cli(["--screenshots=out"].map(str::to_string).into_iter()).unwrap(),
            Some(PathBuf::from("out"))
        );
        assert_eq!(parse_cli(std::iter::empty::<String>()).unwrap(), None);

        let help = parse_cli(["--help"].map(str::to_string).into_iter()).unwrap_err();
        assert_eq!(help.code, 0);
        assert!(help.text.contains("--screenshots"));
        let version = parse_cli(["-V"].map(str::to_string).into_iter()).unwrap_err();
        assert_eq!(version.code, 0);
        assert!(version.text.contains("ffs-rs "));

        let unknown = parse_cli(["--bogus"].map(str::to_string).into_iter()).unwrap_err();
        assert_eq!(unknown.code, 2);
        let missing = parse_cli(["--screenshots"].map(str::to_string).into_iter()).unwrap_err();
        assert_eq!(missing.code, 2);
    }

    #[test]
    fn mode_and_conflict_config_roundtrip() {
        for mode in [ModeUi::TwoWay, ModeUi::Mirror, ModeUi::Update] {
            assert_eq!(ModeUi::from_config(mode.to_config()), mode);
        }
        for conflict in [
            ConflictUi::KeepNewer,
            ConflictUi::Skip,
            ConflictUi::ReportOnly,
        ] {
            assert_eq!(ConflictUi::from_config(conflict.to_config()), conflict);
        }
        assert_eq!(ModeUi::from_config("corrupt"), ModeUi::TwoWay);
        assert_eq!(ConflictUi::from_config("corrupt"), ConflictUi::KeepNewer);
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
    fn category_filter_partitions_diffs() {
        let diffs = demo_diffs();
        let specific = &CATEGORIES[1..];
        // 每个条目恰好落入一个具体类别，便于侧栏计数与筛选保持一致。
        let covered: usize = diffs
            .iter()
            .filter(|d| specific.iter().filter(|c| c.matches(&d.kind)).count() == 1)
            .count();
        assert_eq!(covered, diffs.len());
        assert!(CategoryFilter::All.matches(&diffs[0].kind));
        assert_eq!(
            specific
                .iter()
                .map(|c| diffs.iter().filter(|d| c.matches(&d.kind)).count())
                .sum::<usize>(),
            diffs.len()
        );
    }

    #[test]
    fn argus_palette_tints_are_opaque_and_distinct() {
        for p in [super::Palette::light(), super::Palette::dark()] {
            assert!((p.selected.a - 1.0).abs() < 0.001);
            assert!((p.danger_tint.a - 1.0).abs() < 0.001);
            assert_ne!(p.selected, p.surface);
            assert_ne!(p.danger_tint, p.surface);
        }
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
