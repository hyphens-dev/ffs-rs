# ffs-rs

用 Rust + GPUI 独立重写的文件夹比较与同步工具，核心功能对标 FreeFileSync 的常用流程：选左右目录 → 比较 → 预览差异 → 按模式同步。

> 本项目为独立实现，与 FreeFileSync 官方无关，未复制其源码；FreeFileSync 是其作者的商标/项目名，此处仅作功能对照说明。

## 界面预览

![主界面](screenshots/main.png)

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
cargo test
cargo build --release   # opt-level=1，见 Cargo.toml 说明
```

Windows CI 见 `.github/workflows/windows.yml`（构建 + 测试 + 自动截图）。
