# 更新日志

本项目遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## 0.2.0

### 新增

- **多组目录对配置档**：侧栏新建/切换/重命名/删除配置档；v1 单组配置自动迁移到 v2；`profiles` 子命令支持脚本化管理。
- **版本化删除**：`DeletePolicy::VersionedBackup` 与 `backup.rs`，按保留天数/最多份数自动清理旧版本，支持手动「清理旧备份」与 `backup list/prune`；只处理合法版本目录。
- **实时监控同步**：`watch.rs` 后台快照轮询、变化签名与防抖；工具栏监视开关、间隔设置与安全自动同步策略（无删除/无冲突）。
- **批处理命令行模式**：`cli.rs` 提供 `sync` / `compare` / `backup` / `profiles` / `remote` 子命令、`--dry-run`、`--json`、`--yes` 与语义化退出码（0/1/2/3）。
- **SFTP 远程目录**：`remote.rs` 基于纯 Rust `russh` + `russh-sftp`，支持任一侧 `sftp://...` 双向比较与同步、主机密钥严格校验、主机密钥与密码环境变量、远程删除进本地版本备份。
- 依赖新增 `russh`、`russh-sftp`、`tokio`（纯 Rust，可交叉编译到 Windows）。

## Unreleased

### 新增

- **包含过滤规则**：同步设置卡片新增「包含」通配输入，与「排除」共同控制比较范围；排除优先、目录整棵剪枝。
- **会话配置自动保存/恢复**：目录对、模式、冲突策略、过滤规则、哈希/备份开关、主题与面板状态原子写入平台配置目录，异常配置自动回退默认。
- **命令行参数**：`-h`/`--help`、`-V`/`--version` 与非法参数提示；保留 CI 专用 `--screenshots <dir>`。
- **文档体系**：新增 `docs/USER_GUIDE.md`、`docs/FEATURES.md`、`docs/ARCHITECTURE.md`、`docs/RELEASE.md`，补充 `CHANGELOG.md`、`CONTRIBUTING.md`、`LICENSE` 与 Issue/PR 模板。
- **筛选交互**：点击「筛选」按钮自动聚焦排除规则输入框。

### 变更

- 依赖升级：`rfd 0.14.1 → 0.18.0`（合并 Dependabot PR #1）。

## 0.1.0

### 新增

- Rust + GPUI 独立实现的文件比较与同步引擎：双目录递归比较、大小+时间判定、可选内容哈希校验、差异分类（仅左/仅右/左新/右新/冲突/相同/类型不一致/大小写冲突）。
- 三种同步模式（双向、镜像、更新）与三种冲突策略（保留较新、跳过、仅报告）。
- 简化通配过滤、计划预览、删除二次确认与安全备份删除、逐项失败报告与取消。
- 中文 GPUI 界面：布局对标 FreeFileSync，UI/UX 对标 Argus（浅/深色主题、语义色板、选中态与快捷键）。
- GitHub Actions：Windows CI（构建 + 测试 + 自动截图回传）、Linux CI、Release 打包与 Dependabot 依赖更新。
- `build.rs` 构建期解码内嵌兜底字体，CI 崩溃弹窗抑制，去除弃用的 `filetime` 依赖。
