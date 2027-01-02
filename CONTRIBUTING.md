# 贡献指南

欢迎提交 Issue、文档改进与代码 PR。开始前请先阅读 [功能规格](docs/FEATURES.md) 与 [架构说明](docs/ARCHITECTURE.md)。

## 开发环境

- Rust nightly（由 `rust-toolchain.toml` 指定）
- Linux 额外依赖：`libxkbcommon-x11-dev libxkbcommon-dev libwayland-dev libx11-xcb-dev libxcb-xkb-dev libvulkan-dev libfontconfig1-dev libfreetype-dev pkg-config`
- 可选（Linux 原生文件夹选择器）：`zenity` 或 `kdialog`
- 可选（Windows 交叉编译检查）：`rustup target add --toolchain nightly x86_64-pc-windows-gnu` 与 MinGW-w64

## 提交前检查

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets
cargo test --locked
cargo check --locked --target x86_64-pc-windows-gnu   # 可选，但涉及平台代码时建议执行
```

依赖变更需同步 `Cargo.lock`；CI 全部使用 `--locked`，锁文件过期会直接失败。

## 代码与行为约定

- **引擎与界面分离**：`src/engine.rs` 保持纯逻辑、不依赖 GUI；新增比较/同步语义必须配套 `tests/engine_tests.rs` 集成测试。
- **安全第一**：不跟随符号链接、拒绝路径穿越、删除默认走备份且不覆盖已有备份；任何放宽安全边界的改动都需说明理由与测试。
- **状态失效**：影响比较结果的设置变更必须清除同步预览并重置删除确认状态。
- **配置兼容**：`src/config.rs` 的结构体带 `#[serde(default)]`，新增字段需有合理默认值，不破坏旧配置文件。
- **提交信息**：使用 `feat:` / `fix:` / `ui:` / `docs:` / `ci:` / `test:` / `refactor:` / `build(deps):` 前缀，中文描述即可。

## PR 流程

1. 从 `main` 创建特性分支，改动保持聚焦。
2. 如上运行本地检查；涉及界面改动时，Windows CI 会自动生成 `screenshots/main.png` 并回传，请核对渲染效果。
3. 提交 PR，填写模板中的变更说明、验证方式与影响范围，等待 Windows CI 与 Linux CI 通过。
4. Dependabot 依赖 PR 由维护者核对 CI 结果与 MSRV 后合并。

## 报告问题

使用 Issue 模板提供复现步骤、期望与实际行为、平台版本；若为崩溃，请附上系统临时目录中的 `ffs-rs-crash.log`（Windows 为 `%TEMP%\ffs-rs-crash.log`）。涉及具体文件同步异常时，**不要上传真实敏感数据**，用最小复现目录描述结构即可。
