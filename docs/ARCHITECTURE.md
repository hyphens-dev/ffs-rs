# 架构说明

## 1. 模块划分

| 文件 | 职责 |
| --- | --- |
| `src/engine.rs` | 纯逻辑同步引擎：比较、通配匹配、流式内容哈希、动作计划、文件执行与删除策略；不依赖 GUI，可独立单测 |
| `src/config.rs` | 多组配置档（v2）与全局偏好模型、v1 自动迁移、原子读写（serde_json）；损坏时回退 |
| `src/backup.rs` | 版本化备份：版本目录名解析、枚举、按天数/份数安全清理（只处理合法版本目录） |
| `src/watch.rs` | 跨平台目录快照监视：后台轮询、差异签名、防抖、暂停/恢复 |
| `src/remote.rs` | SFTP 远程目录：URL 解析、主机密钥校验、russh/russh-sftp 连接、远程树收集与远程执行；复用引擎分类与计划 |
| `src/cli.rs` | 无界面批处理：sync/compare/backup/profiles/remote 子命令、参数覆盖、JSON 报告与退出码 |
| `src/main.rs` | GPUI 图形界面、入口分发、崩溃处理、原生文件夹选择器、前后台消息桥接 |
| `build.rs` | 构建期把 `assets/*.b64` 解码为 `OUT_DIR` 中的兜底字体（`include_bytes!` 引用） |
| `vendor/gpui-pre-macros`、`vendor/gpui-pre-windows` | 上游补丁：宏与 Windows HLSL 内嵌渲染，保证 Linux 上可交叉编译 Windows 目标 |
| `tests/engine_tests.rs` | 引擎集成测试（23 项），自建临时目录，不引额外 dev-dependency |

## 2. 线程与消息模型

GPUI 主线程只负责渲染、输入与状态更新；磁盘扫描与大文件 I/O 全部在 `std::thread::spawn` 后台线程执行：

```
UI 线程 (SyncApp)                     后台线程
   │  start_compare() ──────────────▶ engine::compare()
   │                                        │
   │  ◀──── mpsc::Sender<Msg> ───────────────┘ CompareDone { left, right, result }
   │
   │  start_sync() ─────────────────▶ engine::execute(&plan, ..., &cancel, |p| ...)
   │                                        │ Progress(done, total, current, desc)
   │  ◀──── mpsc::Sender<Msg> ───────────────┘ SyncDone(SyncReport)
   │
   │  browse() ─────────────────────▶ 系统文件夹选择器
   │  ◀──── mpsc::Sender<Msg> ───────────────┘ Picked { side, path }
   │
   │  restart_watcher() ────────────▶ watch::FsWatcher（独立线程，签名比对）
   │  ◀──── mpsc::Sender<Msg> ───────────────┘ WatchChanged / WatchError
```

- 含 `sftp://` 的比较与同步在后台线程经 `remote::compare` / `remote::execute` 执行；`SftpClient` 内建独立 `tokio` current-thread 运行时，把异步 russh API 封装为同步调用，避免与 GUI 的 `smol` 运行时混用。
- 批处理模式在 `main()` 入口识别子命令后直接调用 `cli::run`，不初始化 GPUI 与窗口。

- `SyncApp` 用 `smol::Timer` + `cx.spawn` 每 100 ms 轮询一次 `mpsc::Receiver<Msg>`，仅在收到消息时 `cx.notify()` 触发重绘，避免空转。
- `CompareDone` 携带比较发起时的左右路径快照，防止与用户随后修改的输入错配。
- 取消通过 `Arc<AtomicBool>` 传递：引擎在每项开始前与大文件复制的每个 256 KB 块之间检查，取消后 `SyncReport.cancelled = true`。
- 原生文件夹选择器在后台线程弹出，结果通过 `pending_left/right` 暂存，在 `render`（持有 `Window`）中回填输入框并触发配置保存。
- `plan` 是纯函数，UI 线程在设置变更时用于刷新预览统计；真正执行前再次 `plan`，把动作列表所有权交给后台线程。

## 3. 状态一致性约定

- `compared: Option<(PathBuf, PathBuf)>` 表示已有一次成功比较；`stale` 表示差异或设置已变化。
- 触发 `stale = true` 的操作：修改左右路径、包含/排除规则、切换哈希校验、交换目录、一次同步完成。
- 切换模式/冲突策略只需重新 `plan` 刷新预览，不置 `stale`（差异列表未变）。
- `confirm_pending` 是删除二次确认的一次性令牌；任何相关设置变更、重新比较或开始同步都会清除它。
- 同步完成后一律置 `stale = true`，强制重新比较，避免基于过期预览重复写入。

## 4. 安全边界

详见 [功能规格 §4](FEATURES.md#4-执行语义与安全边界)。核心不变量：

1. 比较与执行均不跟随符号链接；执行前逐段检查祖先目录不是符号链接。
2. 相对路径仅允许 `Component::Normal`，拒绝 `..` 与绝对路径。
3. 复制先写同目录临时文件，`sync_all` 后再设置 mtime/权限并重命名；失败时删除临时文件。
4. 删除只针对空目录或普通文件；类型与目标状态变化时拒绝执行。
5. GUI 只构造 `DeletePolicy::Backup` / `VersionedBackup`，关闭备份开关时拒绝含删除的计划；备份不覆盖已有文件；版本清理只删除严格匹配 `YYYYMMDD-HHMMSSZ[-N]` 的目录。
6. 根目录校验阻止左右目录相同或互为父子，防止自我递归；批处理含删除必须 `--yes`。
7. SFTP 主机密钥默认按 `~/.ssh/known_hosts` 校验，密钥变更始终拒绝；URL 密码在入盘前剥离，远程相对路径拒绝 `..` 与绝对路径；自动同步仅在无删除、无冲突时执行。

## 5. 构建与测试策略

- 工具链：`nightly`（`rust-toolchain.toml`）；`build.rs` 无外部依赖，纯 Rust 解码 base64 字体。
- 单元测试：`cargo test --locked`（`src/config.rs` 配置往返/迁移/损坏回退、`src/backup.rs` 版本解析与清理、`src/watch.rs` 变化检测与暂停、`src/cli.rs` 参数解析、`src/remote.rs` URL 解析与哈希一致性、`src/main.rs` CLI/色板/统计/筛选划分）。
- 集成测试：`tests/engine_tests.rs` 覆盖比较分类、通配、哈希、三种模式、冲突策略、备份删除、版本化清理、取消、失败隔离、符号链接与路径穿越防护。
- 端到端 SFTP 验证：可在本地起临时 sshd，用 `remote test/list` 与 `sync --left/--right sftp://...` 验证认证、双向传输、哈希比较和远程删除进备份。
- 静态检查：`cargo fmt --all -- --check`、`cargo clippy --locked --all-targets`。
- Windows 交叉编译：在 Linux 上用 `cargo check --locked --target x86_64-pc-windows-gnu` 验证 Windows 侧代码（含 `rfd`），并由 Windows CI 做真机构建与离屏截图。
- `CI=true` 时跳过原生崩溃弹窗，防止自动化任务被模态框挂起；崩溃堆栈始终写入 stderr 与系统临时目录的 `ffs-rs-crash.log`。
