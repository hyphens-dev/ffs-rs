# 功能规格与实现细节

本文是 `ffs-rs` 的行为契约：说明比较、分类、过滤、计划与执行的确切口径。界面操作见 [用户手册](USER_GUIDE.md)，代码结构见 [架构说明](ARCHITECTURE.md)。

> 版本口径：对应 `0.1.0`；与 FreeFileSync 官方无关联，仅作功能对照。

## 1. 核心流程

```
选择左/右目录 → 配置过滤与同步设置 → 比较（后台线程）
  → 差异列表（含 Same）→ 预览计划与统计 → [删除二次确认]
  → 执行计划（后台线程，进度/取消/逐项错误）→ 报告与日志
  → 预览作废，需重新比较才能再次同步
```

三个纯逻辑阶段全部位于 `src/engine.rs`，可脱离 GUI 单测：

| 阶段 | 入口 | 输入 | 输出 |
| --- | --- | --- | --- |
| 比较 | `engine::compare` | 左右根目录 + `CompareOptions` | 按相对路径排序的 `Vec<DiffEntry>`（含 `Same`） |
| 计划 | `engine::plan` | 差异列表 + `SyncMode` + `ConflictPolicy` | 已排序的 `Vec<PlannedAction>` |
| 执行 | `engine::execute` | 计划 + 根目录 + `DeletePolicy` + 取消标志 + 进度回调 | `SyncReport` |

## 2. 比较口径

### 2.1 扫描规则

- 根目录必须存在且为目录；**根目录允许本身是指向目录的符号链接**。
- 左右两侧分别递归收集 `相对路径 -> 元数据`（`EntryKind`、大小、修改时间），按 `/` 规范化相对路径后取并集排序。
- 子目录读取失败返回带路径的 `Err`，不会静默跳过。
- 不跟随任何符号链接：使用 `symlink_metadata` 记录为 `EntryKind::Symlink`，不进入其目标。
- 引擎复制产生的临时文件（文件名包含 `.ffs-rs-tmp-`）在比较时自动忽略。
- FIFO、设备、socket 等记为 `EntryKind::Other`，不参与同步。

### 2.2 差异分类

| `DiffKind` | 界面名称 | 判定条件 |
| --- | --- | --- |
| `OnlyLeft` | 仅左 | 相对路径只存在于左侧 |
| `OnlyRight` | 仅右 | 相对路径只存在于右侧 |
| `LeftNewer` | 左新 | 两侧普通文件，左侧修改时间超出容差更新（哈希模式还要求内容不同） |
| `RightNewer` | 右新 | 同上，右侧较新 |
| `Conflict` | 冲突 | 大小不同但修改时间在容差内；哈希模式内容不同且时间在容差内；符号链接目标不同；特殊文件 |
| `Same` | 相同 | 目录两侧都存在（目录不比时间）；普通文件默认"大小相同且时间在容差内"，哈希模式"内容哈希相同" |
| `TypeMismatch` | 类型不一致 | 两侧条目类型不同（如一侧文件、一侧目录） |
| `CaseConflict` | 大小写冲突 | 同目录内存在仅大小写不同的名字（在两侧并集上检测），整组标记 |

补充规则：

- **时间容差**：默认 `2` 秒（`TIME_TOLERANCE_SECS`，与 `CompareOptions::default()` 一致），用于兼容 FAT 等粗粒度时间戳文件系统。差值 ≤ 容差视为"无法判断新旧"。
- **哈希校验开关**：开启后对大小相同的两侧文件计算内容哈希（`hash_file`，FNV-1a 变体 + splitmix64 收尾的非加密 64 位哈希）。哈希相同一律判 `Same`（即使修改时间不同）；哈希不同时再按时间差判新旧或冲突。大小不同时跳过哈希以省 I/O。
- **符号链接**：仅比较链接目标字符串是否相同，不同判 `Conflict`，附注"符号链接，不复制"；计划阶段一律 `Skip`，不复制、不跟随。

### 2.3 过滤规则（通配）

界面提供 **包含** 与 **排除** 两个输入框，规则以逗号或分号（`,` `;` `，` `；`）分隔，自动去空白与空项。引擎字段为 `CompareOptions.include` / `exclude`。

匹配语义（`engine::match_pattern`）：

| 语法 | 含义 | 示例 |
| --- | --- | --- |
| `*.tmp` | 不含 `/` 的模式匹配**任意层级**的同名文件/目录名；`*` 与 `?` 不跨 `/` | 命中 `a/b/foo.tmp`、`cache.tmp` |
| `node_modules/` | 以 `/` 结尾表示目录；命中目录后**整棵子树剪掉** | 命中 `node_modules` 及 `src/node_modules/x.js` |
| `src/*.log` | 含 `/` 的模式从根目录起匹配整条相对路径 | 命中 `src/a.log`，不命中 `lib/a.log` |
| `**/*.tmp` | `**` 匹配零或多层目录段 | 命中 `a.tmp`、`a/b/c.tmp` |
| `build/**` | 匹配 `build` 本身及其下全部内容 | 排除时整棵剪掉 |
| `src/?.txt` | `?` 匹配单个 Unicode 字符 | 命中 `src/a.txt` |

优先级与剪枝：

1. **排除优先**：命中排除模式的目录不入遍历栈，整棵剪掉；命中排除模式的文件不记录。
2. **包含**：包含非空时，文件必须命中包含模式才进入差异列表；目录先记录，随后剪掉既不命中包含、又没有命中后代的目录条目（但有 `TypeMismatch`/`CaseConflict` 的目录保留）。
3. 包含为空表示不限制；默认排除为 `*.tmp`。

界面侧栏的「显示类别」只改变**网格显示**，不改变 `compare`/`plan` 的结果，也不缩小同步范围。

### 2.4 大小写冲突检测

`mark_case_conflicts` 在差异列表生成后，按相对路径小写形式分组；一组内存在多于一个路径时，整组 `kind` 覆写为 `CaseConflict` 并附注原因。该机制用于在 Windows/macOS 等大小写不敏感文件系统上避免同名互相覆盖；这类条目在计划阶段始终为 `Conflict` 动作，不自动处理。

## 3. 同步模式与动作计划

### 3.1 模式定义

| 模式 | 方向 | 删除 | 说明 |
| --- | --- | --- | --- |
| `TwoWay` 双向 | 双向互补 | 不删除 | 仅左复制到右，仅右复制到左，较新覆盖较旧（默认模式，最安全） |
| `Mirror` 镜像 | 左 → 右 | 删除右侧多余项 | 右侧为准被左侧完全覆盖；右侧较新或被判冲突也由左侧覆盖；**冲突策略在此模式不生效** |
| `Update` 更新 | 左 → 右 | 不删除 | 只复制左侧新增/较新项；右侧较新、仅右项跳过且不回写左侧 |

### 3.2 差异 → 动作矩阵

| 差异分类 | 双向 `TwoWay` | 镜像 `Mirror` | 更新 `Update` |
| --- | --- | --- | --- |
| `OnlyLeft`（文件） | 复制 左→右 | 复制 左→右 | 复制 左→右 |
| `OnlyLeft`（目录） | 创建右侧目录 | 创建右侧目录 | 创建右侧目录 |
| `OnlyRight`（文件） | 复制 右→左 | **删除右侧** | 跳过（保留右侧） |
| `OnlyRight`（目录） | 创建左侧目录 | **删除右侧空目录** | 跳过（保留右侧） |
| `LeftNewer` | 复制 左→右 | 复制 左→右 | 复制 左→右 |
| `RightNewer` | 复制 右→左 | 复制 左→右（左覆盖右） | 跳过（不覆盖右侧较新） |
| `Conflict` | 按冲突策略 | 复制 左→右（策略不生效） | 按冲突策略 |
| `TypeMismatch` | `Conflict` 动作 | `Conflict` 动作 | `Conflict` 动作 |
| `CaseConflict` | `Conflict` 动作 | `Conflict` 动作 | `Conflict` 动作 |
| `Symlink` / `Other` | `Skip`（不复制） | 仅 `OnlyRight` 时删除链接本身，其余 `Skip` | `Skip` |
| `Same` | 不生成动作 | 不生成动作 | 不生成动作 |

> 删除目录前，计划保证更深层条目先处理；执行阶段只删除**空目录**，非空则报错并保留，避免误删被过滤掉的内容。

### 3.3 冲突策略

仅作用于 `TwoWay` / `Update` 的 `Conflict` 分类；`TypeMismatch`、`CaseConflict` 始终生成 `Conflict` 动作，任何策略都不会自动解决。

| 策略 | 行为 |
| --- | --- |
| `KeepNewer` 保留较新 | 按修改时间严格较新的一侧复制；`Update` 模式下若右侧较新仍跳过；时间相同无法判断时生成 `Conflict` 动作 |
| `Skip` 跳过 | 生成 `Skip` 动作，附原因说明 |
| `ReportOnly` 仅报告 | 生成 `Conflict` 动作，在日志与统计中报告，不执行写入 |

### 3.4 计划排序

`engine::plan` 对动作排序，保证文件系统操作安全：

1. `CreateDirLeft` / `CreateDirRight`（建目录）
2. `CopyLeftToRight` / `CopyRightToLeft`（复制文件）
3. `DeleteLeft` / `DeleteRight`（**删除按路径深度从深到浅**）
4. `Skip` / `Conflict`（仅统计与报告）

同优先级按路径字典序。侧栏「计划动作」统计包含 `Skip`/`Conflict` 在内的全部计划条目；「移入备份」精确统计 `DeleteLeft`/`DeleteRight` 数量。

## 4. 执行语义与安全边界

### 4.1 复制

- 执行前校验相对路径仅由普通分量组成（拒绝 `..`、绝对路径、盘符），并逐段检查祖先目录不是符号链接。
- 复查源：必须是普通文件（拒绝符号链接/目录），目标不能是目录，拒绝自覆盖（canonicalize 比较相同文件）。
- 写入目标同目录临时文件 `.{文件名}.ffs-rs-tmp-{pid}-{序号}`，`sync_all()` 后设置源文件修改时间与权限，最后重命名落位（Unix 原子替换；Windows 先移除旧目标再重命名）。
- 复制过程按 256 KB 分块检查取消标志；取消或失败时清理临时文件。
- 单项失败只写入 `SyncReport.failures`，不中断其余条目。

### 4.2 删除

- 界面按是否设置保留策略构造 `DeletePolicy::Backup` 或 `DeletePolicy::VersionedBackup`，**不提供裸删或回收站**；「删除进备份目录」开关关闭时，任何含删除的计划会被拒绝。
- 备份默认路径为右目录同级的 `.ffs-backup`（右目录无父目录时为其内部），可在设置中修改；若备份路径位于同步根目录内部，执行前记日志提醒。
- 备份结构：`<备份根>/<YYYYMMDD-HHMMSSZ[-N]>/left|right/<相对路径>`；同秒多次执行自动加 `-1`、`-2` 后缀（也用于版本化删除的多次备份）；目标已存在自动加 `.1`、`.2` 后缀，**绝不覆盖已有备份**。
- **版本化保留**：设置「保留天数」和/或「最多份数」后，整批同步结束时按 UTC 时间从新到旧保留，自动清理旧版本；也可点击「清理旧备份」或运行 `backup prune` 手动执行。清理只处理严格匹配 `YYYYMMDD-HHMMSSZ[-N]` 的目录，非版本目录与符号链接一律跳过。`SyncReport.pruned_versions` 记录清理份数。
- 删除目录前校验确实为空；只读文件（Windows）先清只读位再删。
- 引擎通用 API 另有 `DeletePolicy::RecycleBin`（Linux XDG Trash / macOS `~/.Trash` 已实现，Windows 返回 `Unsupported`）与 `DeletePolicy::Permanent`，当前 GUI 均未开放。

### 4.3 删除二次确认

当计划含删除项时，第一次点击「同步」**不执行任何写入**，只进入确认状态：按钮变为「确认同步（删除 N 项）」并输出备份目录路径；第二次点击才真正执行。修改目录、过滤、哈希、模式、冲突策略或备份路径都会立即清除确认状态，防止设置变更后沿用旧确认。

### 4.4 多组配置档（会话配置）

| 平台 | 路径 |
| --- | --- |
| Windows | `%APPDATA%\ffs-rs\config.json` |
| Linux / macOS | `$XDG_CONFIG_HOME/ffs-rs/config.json`（未设置时为 `~/.config/ffs-rs/config.json`） |

- v2 格式含 `profiles: Profile[]`、`active_id`、`theme`、`log_open`、`settings_open`；每个配置档保存目录对、包含/排除规则、模式、冲突策略、哈希/备份开关与路径、备份保留策略、实时监视与自动同步设置。
- v1（扁平单组配置）启动时自动迁移为含一个配置档的 v2，不丢原设置；字段均带 `#[serde(default)]`，未知字段忽略。
- 每次设置变更即通过临时文件 + `sync_all` + 重命名原子落盘；最多 64 个配置档，至少保留一个；文件损坏或超过 128 KB 时回退默认值并记日志。
- 演示截图模式（`--screenshots`）不读写用户配置。
- 配置不含比较结果与凭据；SFTP URL 中内嵌的密码在入盘前被剥离，目录与备份路径以明文保存。

### 4.5 命令行（批处理模式）

无参数或 GUI 选项启动图形界面；以子命令开头则直接进入无界面批处理模式：

| 子命令 | 用途 |
| --- | --- |
| `sync` | 比较并按计划同步；支持 `--left/--right/--profile/--config`、`--mode`、`--conflict`、`--include/--exclude`、`--hash`、`--backup/--recycle/--permanent`、`--days/--max-versions`、`--dry-run`、`--yes`、`--json` |
| `compare` | 仅输出差异列表（文本或 `--json`），不修改文件 |
| `backup list` / `backup prune` | 枚举版本 / 按保留策略清理，支持 `--dry-run` 与 `--json` |
| `profiles list/show/add/remove/use` | 管理多组配置档，支持 `--config` 指定独立配置文件 |
| `remote test/list` | 测试 SFTP 连接与列举远程文件树 |

GUI 选项：`-h`/`--help`、`-V`/`--version`、`--screenshots <目录>`（CI 专用离屏演示截图：填充 12 条虚构差异，渲染主界面存为 `<目录>/main.png` 后退出，仅 Windows 支持离屏渲染；不读取真实目录）。

退出码：`0` 成功；`1` 运行/同步失败（含逐项失败或取消）；`2` 参数/配置错误；`3` `--dry-run` 存在待执行变更。安全边界：计划含删除时必须 `--yes`；`--permanent` 必须 `--yes`；`--backup/--recycle/--permanent` 互斥。

## 5. 实时监控与自动同步

- `watch::FsWatcher` 在独立后台线程按可配置间隔（1–3600 秒，默认 5 秒）调用 `engine::compare` 生成差异签名（路径、类别、大小、mtime），与基线不同才上报 `WatchChanged`；目录不存在或读取失败时报告一次错误，恢复后继续。
- 路径/包含/排除/哈希/间隔变更或切换配置档会重启监视器；开始同步时 `pause()` 并清空基线，同步完成后 `resume()` 重建基线，避免自触发与误报。
- 收到变化后自动刷新差异网格与计划统计；开启「自动同步」时仅在计划**无删除、无冲突/类型不一致**时自动执行，否则记日志要求人工确认。
- 实时监视仅支持本地目录对；任一侧为 `sftp://` 时自动跳过监视器（避免频繁网络轮询）。

## 6. SFTP 远程目录

- 任一或两侧路径可为 `sftp://[user[:password]@]host[:port]/path`；缺省端口 22，缺省用户取 `USER`/`USERNAME`。
- 认证优先级：URL 密码 > `FFS_SFTP_PASSWORD` > 私钥（`FFS_SFTP_KEY`，默认 `~/.ssh/id_ed25519`、`~/.ssh/id_rsa`，口令 `FFS_SFTP_KEY_PASSPHRASE`）。
- 主机密钥默认按 `~/.ssh/known_hosts` 严格校验，密钥变更始终拒绝；仅当 `FFS_SFTP_ACCEPT_NEW_HOST=1` 时允许首次写入新主机密钥（TOFU）。
- 远程文件树收集为与本地一致的 `Meta` 映射，交给 `engine::classify` / `engine::plan` 判定；`--hash` 模式下经 SFTP 读取并用同一 `ContentHasher` 计算哈希。
- 执行阶段：上传先写同目录 `.ffs-rs-tmp-` 临时文件再重命名并设 mtime；删除远程文件走 `DeletePolicy::Backup` 时先把内容下载到本地备份目录再删除远端，远程空目录在备份中以 `*.ffs-dir` 标记记录。远程侧不支持系统回收站删除。
- 相对路径仅允许普通分量，拒绝 `..` 与绝对路径；符号链接记录但不跟随/不复制。

## 7. 界面边界与已知限制

- 对照网格最多渲染 **500** 行，超出时给出总数提示，避免大目录导致界面卡顿；同步仍以完整计划为准，不受渲染上限影响。
- 日志最多保留 **1000** 行，超出丢弃最早记录。
- 不跟随符号链接，不提供符号链接同步选项。
- 过滤语法为简化通配，不兼容 FreeFileSync 过滤器的全部语义（如布尔组合、正则表达式、大小/属性条件）。
- 不兼容 `.ffs_gui` / `.ffs_batch` 配置文件。
- 远程目录仅支持 SFTP，不含 FTP / WebDAV / 云盘；实时监视不支持远程目录。
- 不含 FreeFileSync 的 RealTimeSync 配置导入与 `.ffs_batch` 脚本格式。
- 长路径依赖操作系统与 Rust 标准库处理，未做 `\\?\` 前缀改写。
- Linux 无原生文件夹选择器时（缺 zenity/kdialog/XDG portal），可在输入框手动填写路径；Windows/macOS 使用 `rfd`。
- Release 构建 `opt-level = 1`：规避上游 `gpui-base` VirtualList 在 Windows `opt-level = 3` 下的析构崩溃（见 `Cargo.toml` 注释）。
