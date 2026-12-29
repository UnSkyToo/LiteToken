# LiteToken

LiteToken 在 Windows 11 x64 上统计 AI 编程工具的 Token 用量和预估费用。它以只读方式访问本机日志和数据库，无需登录，可离线使用。从系统托盘可以快速查看今日用量，在主窗口可以按模型、工作目录和会话分析费用变化。

## 快速开始

1. 解压便携 ZIP，双击 `LiteToken.exe`。首次启动会自动导入可访问的历史记录，同步期间可查看已入库的用量。
2. 在「概览」点快捷范围或点击日期自选起止日期，再选择工具和模型。点指标卡切换趋势和排行。点趋势柱或日历中的日期，排行就只看这个时段。点时段旁的「明细」核对记录，点一条记录就地核对计价依据、精确金额、适用单价和小计。需要导出 CSV 时，打开「设置 → 数据」，在「导出 CSV」中单独选择日期。要找出用量变化的原因，在[分析页](docs/usage.md#分析页)查看「排行」「构成」或「对比」。
3. 关闭主窗口后程序留在托盘。单击或右键点击图标打开浮窗，双击打开主窗口。要完全退出，在浮窗中点「退出」。找不到图标时，展开任务栏的隐藏图标区。

在「设置 → 常规 → 语言」点选「简体中文」或「English」即可预览。点击右上角的「保存并返回」或「Save & return」保留选择。默认使用简体中文。

Open **设置 → 常规 → 语言** and select **English** to preview the interface immediately. Click **Save & return** to keep it.

首次打开没有看到记录时，可按[趋势区的提示](docs/usage.md#趋势图没有数据时)检查数据来源、切换日期或清除工具和模型筛选。报表读取失败时可单独重试，不需要重新导入。

首版的数据库格式和小时汇总策略均为 1。用量库位于 `%LOCALAPPDATA%\LiteToken\litetoken.sqlite3`。如果本地库只有小时汇总表多出字段，程序会从已有用量重建汇总。其他结构差异会阻止打开，原文件保持不变。恢复备份要求结构完全匹配。详见[备份与恢复](docs/usage.md#备份与恢复)。

## 数据来源

下表列出相对于 `%USERPROFILE%` 的默认位置。在「设置 → 数据」的「Token 数据源」中，五个路径框留空时都显示「自动查找目录」。也可手动指定目录或文件。修改路径会保留已导入的用量。同一页还可设置 [Codex 自动审查费用](docs/usage.md#明细与费用)。

| 工具 | 默认位置与格式 | 可用环境变量 |
| --- | --- | --- |
| Claude Code | `.claude\projects` 下的 JSONL | `CLAUDE_CONFIG_DIR` |
| Codex CLI | `.codex\sessions` 和 `.codex\archived_sessions` 下的 `.jsonl`、`.jsonl.zst` | `CODEX_HOME` |
| OpenCode | `.local\share\opencode` 下的 SQLite 数据库和 `storage\message` 中的旧 JSON | `XDG_DATA_HOME`、`OPENCODE_DB` |
| Gemini CLI | `.gemini\tmp` 下各项目的 `chats` 及 `session-` 开头的 JSON、JSONL | `GEMINI_CLI_HOME` |
| Antigravity | `.gemini` 下 `antigravity-cli`、`antigravity`、`antigravity-acp`、`antigravity-ide` 各自的 `brain` 目录中的 `transcript_full.jsonl` | — |

五个来源都支持在会话列表、明细和单条费用中查看已识别的会话名。同步时会为在线来源补齐可核实的归属。工作目录中标有「按工作区推断」的记录来自 Gemini CLI 项目标记或 Antigravity 工作区，关闭「含推断」可只看直接确认的目录。详见[归属依据和限制](docs/attribution-study.md)。

打开托盘浮窗时会检查增量。点顶栏的刷新图标会先增量同步，更新主窗口和浮窗的 Token 和预估费用，再在后台执行全量校验。常驻时每隔 15 分钟检查增量。首次使用或距离上次成功全量校验满 24 小时，程序会自动全量校验。点刷新图标右侧的检查时间，再点「同步历史」，可查看最近两类检查的耗时和下次校验时间。详见[同步与设置](docs/usage.md#同步与设置)。用量库和设置保存在 `%LOCALAPPDATA%\LiteToken`。

## 使用指南

| 想了解什么 | 从哪里看 |
| --- | --- |
| 怎样在托盘查看缓存命中率和用量趋势？ | [托盘浮窗](docs/usage.md#托盘浮窗) |
| 哪个模型或工具让费用上升了？ | [周期对比与变化来源](docs/usage.md#周期对比与变化来源) |
| 单条用量如何计价？缓存命中率怎么算？ | [明细与费用](docs/usage.md#明细与费用) |
| 哪些模型可以估价？缓存读写单价是多少？ | [模型与参考单价](docs/pricing.md) |
| 如何找到刚聊过的会话、查看高消耗会话或核对推断的目录？ | [会话与工作目录](docs/usage.md#会话与工作目录) |
| 为什么有些记录没同步？ | [同步与设置](docs/usage.md#同步与设置) |
| 如何导出当前筛选结果或迁移历史？ | [数据管理](docs/usage.md#数据管理) |

费用以美元显示，优先采用日志中的有效金额，其余按内置参考费率估算。缺少型号或费率时，优先采用可识别厂商的[低价参考模型](docs/pricing.md#缺少型号时)。仍无法估算的记录按 0 美元计，保留原有 Token，汇总会标明这类记录的数量。展开单条可核对[零费用的原因](docs/pricing.md#零金额与估价失败)。实际扣费以使用渠道的账单为准。

## 构建与开发

在 Windows 11 x64 上安装 Rust MSVC 工具链、Visual Studio C++ Build Tools 和 Windows SDK，在仓库根目录执行以下命令。

```powershell
cargo test --locked
cargo build --release --locked
```

构建产物为 `target/release/LiteToken.exe`。SQLite、图标、Slint 界面和中英文资源编译进同一文件，字体由 Windows 提供。文件版本、产品版本和「关于」中的版本号取自 [Cargo.toml](Cargo.toml)。Slint 授权信息见「关于」。

生成普通版便携包时，在仓库根目录运行 `python scripts/package_release.py`。脚本使用 Python 3 标准库，确认 Release 目录只有一个 `LiteToken.exe`。检测到诊断版的试用标记时，脚本会停止并保留已有 ZIP。普通版使用 Deflate 最高压缩级别打包，解压内容与原文件逐字节一致后才写入 `target/LiteToken.zip`。

默认构建不包含试用诊断。只有通过 `cargo build --release --locked --features diagnostics` 构建的[诊断版](docs/usage.md#可选的本地诊断)会在首次启动后进行 14 天本地采样。诊断包文件名包含 `-diagnostics-`，请和普通版分开保存。

包体积、内存、空闲 CPU 和桌面响应的理想目标与发布上限见[性能验收标准](docs/PLAN.md#性能验收标准)。大库查询按[查询基准](docs/PLAN.md#查询基准)单独核对。

[开发计划与验收](docs/PLAN.md) · [产品路线图](docs/product-roadmap.md) · [架构与统计口径](docs/architecture.md) · [归属规则与验证](docs/attribution-study.md) · [Git 提交规范](docs/git-commit-convention.md)
