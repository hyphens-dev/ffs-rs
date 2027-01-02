# ffs-rs

[![Windows CI](https://github.com/hyphens-dev/ffs-rs/actions/workflows/windows.yml/badge.svg)](https://github.com/hyphens-dev/ffs-rs/actions/workflows/windows.yml)
[![Linux CI](https://github.com/hyphens-dev/ffs-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/hyphens-dev/ffs-rs/actions/workflows/ci.yml)
[![Release](https://github.com/hyphens-dev/ffs-rs/actions/workflows/release.yml/badge.svg)](https://github.com/hyphens-dev/ffs-rs/actions/workflows/release.yml)

用 Rust + GPUI 独立重写的文件夹比较与同步工具，核心功能对标 FreeFileSync 的常用流程：选左右目录 → 比较 → 预览差异 → 按模式同步。

> 本项目为独立实现，与 FreeFileSync 官方无关，未复制其源码；FreeFileSync 是其作者的商标/项目名，此处仅作功能对照说明。

## 界面预览

![主界面](screenshots/main.png)

## 界面设计与快捷键

- **布局参照 FreeFileSync**：顶部「比较 / 筛选 / 同步设置 / 同步」工具栏，左侧「配置 + 概览」边栏，主区双目录选择与左右对照网格（中央方向列），底部统计、进度与日志。
- **UI/UX 参照 [Argus](https://github.com/Ray-lea/Argus)**：Fluent 语义色板与浅/深色主题、强调色淡底 + 行首竖条的选中态、等宽数字与路径、概况大数字 + 选中详情、可折叠设置/日志卡片、稳定列表交互。

| 快捷键 | 功能 |
| --- | --- |
| `F5` | 比较 |
| `F6` | 同步（含删除需二次确认） |
| `Ctrl+F` | 展开筛选设置并聚焦排除规则输入 |
| `Ctrl+D` | 切换浅色 / 深色主题 |
| `Ctrl+Shift+S` | 交换左右目录 |
| `Alt+F4` | 退出 |

侧栏「显示类别」可按差异类别筛选对照网格；点击任意行可在侧栏查看该项详情。

## 功能（v0.1）

- 双目录递归比较：大小 + 修改时间，可选内容哈希校验
- 差异分类：仅左 / 仅右 / 左新 / 右新 / 冲突 / 相同
- 同步模式：双向、镜像（左→右，删除右多余）、更新（左→右不删除）
- 过滤规则：包含/排除通配（如 `*.tmp`、`node_modules/`）
- 同步前预览清单；执行逐项复制/删除/建目录，保留修改时间
- 失败逐项报告不中断全程，支持取消
- 删除默认进备份目录（安全删除），镜像删除前确认将删除数量
- 冲突策略：保留新者 / 跳过 / 仅报告
- 中文 GPUI 界面，Windows / Linux

## 与原版的差异

- 无实时同步（RealTimeSync）、无批处理脚本、无版本化/回收站多策略、无云存储（FTP/SFTP/Google Drive）、无符号链接同步选项
- 过滤语法为简化通配，不兼容原版过滤器全部语义
- 不兼容原版 `.ffs_gui` / `.ffs_batch` 配置文件

## 路线图

- 配置保存/加载（多组目录对）
- 实时监控同步
- 版本化删除（按日期保留多份）
- 批处理命令行模式
- SFTP 等远程目录

## 构建

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets
cargo test --locked
cargo build --release   # opt-level=1，见 Cargo.toml 说明
```

内嵌兜底字体以 base64 形式存于 `assets/*.b64`，`build.rs` 会在构建时自动解码到 `OUT_DIR`，无需手动生成 `.ttf`。

Linux 构建需要 GPUI 的图形与字体链接库：`libxkbcommon-x11-dev libxkbcommon-dev libwayland-dev libx11-xcb-dev libxcb-xkb-dev libvulkan-dev libfontconfig1-dev libfreetype-dev pkg-config`。

## CI / 发布工作流

| 工作流 | 触发条件 | 内容 |
| --- | --- | --- |
| `.github/workflows/windows.yml` | `main` 推送、PR、手动 | 格式/Clippy/测试/Release 构建，调试版 `--screenshots` 自动截图并回传到 `screenshots/main.png` |
| `.github/workflows/ci.yml` | `main` 推送、PR、手动 | Linux 构建与测试，上传可执行文件 |
| `.github/workflows/release.yml` | `v*` 标签、手动 | 打包 Windows zip / Linux tar.gz，生成 `SHA256SUMS.txt` 并创建 GitHub Release（手动触发只构建产物） |
| `.github/dependabot.yml` | 每周 | Cargo 与 GitHub Actions 依赖更新 |

`--screenshots <dir>` 为 CI 专用演示模式（填充演示差异列表，不读取真实目录），仅 Windows 平台支持离屏截图；所有产物均在 Actions 页面提供下载。
