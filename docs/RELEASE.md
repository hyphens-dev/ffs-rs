# 发布流程

## 1. 版本号

遵循语义化版本 `MAJOR.MINOR.PATCH`（`Cargo.toml` 中的 `version` 与 Git 标签 `vX.Y.Z` 保持一致）。

- `PATCH`：缺陷修复、依赖安全更新
- `MINOR`：向后兼容的功能增加
- `MAJOR`：配置格式、同步语义或界面结构的破坏性变更

## 2. 发布前检查清单

1. 工作区干净，本地与 `origin/main` 同步：
   ```bash
   git status --short
   git pull --rebase origin main
   ```
2. 本地全套检查通过：
   ```bash
   cargo fmt --all -- --check
   cargo clippy --locked --all-targets
   cargo test --locked
   cargo check --locked --target x86_64-pc-windows-gnu
   cargo build --locked --release
   ```
3. 更新 `Cargo.toml` 的 `version`、`CHANGELOG.md`，并按需要更新 `README.md` 与 `docs/`。
4. 提交并推送到 `main`，等待 Windows CI 与 Linux CI 均为 success，确认自动回传的 `screenshots/main.png` 已更新。
5. 合并所有待处理的 Dependabot PR（确认 CI 通过后再合并）。

## 3. 打标签与产物

```bash
git tag -a v0.1.0 -m "ffs-rs v0.1.0"
git push origin v0.1.0
```

`release.yml` 由 `v*` 标签触发，完成：

- Windows / Linux 各自执行 `cargo test --locked` 与 `cargo build --locked --release`
- 打包 `ffs-rs-<tag>-windows-x86_64.zip` 与 `ffs-rs-<tag>-linux-x86_64.tar.gz`（含二进制、README、DESIGN、CHANGELOG、LICENSE 与 `docs/`）
- 汇总 `SHA256SUMS.txt`
- 创建 GitHub Release 并上传全部产物（Release Notes 自动生成）

手动触发 `workflow_dispatch` 只构建并上传 Actions 产物，不创建 Release，可用于预演。

## 4. 发布后核对

- 下载两份压缩包，检查文件完整性与 `SHA256SUMS.txt` 校验结果
- Windows 上双击运行二进制，确认无控制台残留、界面与截图一致
- 确认 Release Notes、README 徽章与 `screenshots/main.png` 正常显示

## 5. 回滚

若发布包存在严重问题：在 GitHub Release 页面将其标记为 pre-release 或删除，修复后发布下一个 PATCH 版本；Git 标签不建议删除重写，除非确认无人拉取。
