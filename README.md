# LiteToken

LiteToken 是一个带系统托盘的原生 Windows 桌面应用。它从本机 AI 客户端的日志或数据库读取 Token 用量，让用户查看不同时间段、工具和模型的使用情况。

## 首版目标

- Windows 11 x64 首发，提供可双击运行的 `LiteToken.exe` 和便携 ZIP。
- 托盘右键浮窗可查看近期用量和预估费用，并提供打开主界面、立即同步及退出。主窗口提供热力图、日周月趋势、模型单价和筛选。
- 读取 Claude Code、Codex CLI、OpenCode、Gemini CLI 和 Antigravity 的本地用量，支持历史导入和按需同步。
- 采用 Rust、Slint 和 SQLite，按发布体积、托盘空闲内存、主窗口内存和导入峰值验收。

## 运行

解压便携 ZIP，双击 `LiteToken.exe` 即可打开主窗口。关闭主窗口后应用留在托盘。右键托盘图标打开用量浮窗，双击托盘图标直接打开主窗口。Windows 可能先把图标放在任务栏上箭头里的隐藏图标区域。升级时，从旧版托盘退出，再运行新版。

用量浮窗在托盘图标旁打开，点击别处或按 Esc 即可收起。浮窗收起时释放窗口资源。

主窗口可在用量排行标题旁切换「模型／工具」。点击排行中的模型或工具会同步选中顶部对应筛选项。再次点击已选中的模型，或在顶部选择「全部模型」，即可恢复当前范围内的全部模型。排行按面板高度自动分页，有多页时在底部显示页码和翻页按钮。

主窗口点「明细」会在同一个窗口打开用量明细。点趋势柱或日历日期可查看相应时段，沿用概览的工具和模型筛选。「清除时段」将明细扩展到概览日期范围。点左上角「返回概览」可回到原筛选、图表和滚动位置。

明细每页最多显示 12 条记录，可按时间、费用或总 Token 倒序排列，也可勾选「只看未计价」。点击某条记录可查看美元金额的来源，估算金额列出新增输入、输出、缓存读写对应的精确计费数量、单价和小计，未计价记录列出原因。历史日汇总计入总览，明细展示有逐条记录的用量。

托盘趋势的「全部」视图会把连续日期分段，按段汇总 Token 和预估费用。鼠标悬停在柱上可查看起止日期和当前指标的合计。Token 数达到一万后使用万、亿或万亿，保留一位小数。

| 来源 | 默认日志目录 |
| --- | --- |
| Claude Code | `%USERPROFILE%\.claude\projects` |
| Codex CLI | `%USERPROFILE%\.codex\sessions` 和 `%USERPROFILE%\.codex\archived_sessions` |
| OpenCode | `%USERPROFILE%\.local\share\opencode` 下的 SQLite 与 `storage\message` 下的旧消息文件 |
| Gemini CLI | `%USERPROFILE%\.gemini\tmp` 下各项目的 `chats` |
| Antigravity | `%USERPROFILE%\.gemini` 下 `antigravity-cli`、`antigravity`、`antigravity-acp` 的 `brain` 会话日志 |

应用识别 `CLAUDE_CONFIG_DIR`、`CODEX_HOME`、`GEMINI_CLI_HOME` 以及 OpenCode 的 `XDG_DATA_HOME` 和 `OPENCODE_DB`。主窗口的「设置」可指定会话目录或文件，留空即自动发现。Codex 支持普通 `.jsonl` 和压缩 `.jsonl.zst`，两种形态同时存在时优先读普通文件。OpenCode 同时读取 SQLite 的 V1 和 V2 消息表，同一会话的同一条消息计一次。Gemini CLI 支持旧 JSON 和 JSONL 会话。Antigravity 读取包含 Token 字段的已完成响应。超过 2 MiB 的单条记录计入跳过数。

## 本地数据与费用

首次同步读取已有日志，之后按保存的位置增量同步。标准化用量和同步游标保存在 `%LOCALAPPDATA%\LiteToken\usage.sqlite3`，数据源设置和最近同步状态保存在同目录的 `settings.json`。同步期间 SQLite 可能在该目录生成 `usage.sqlite3-wal` 和 `usage.sqlite3-shm`。Codex 压缩归档按文件提交，校验通过后用量和游标同时入库。升级沿用原有用量库，包括旧版已保存的日汇总和日期优先策略。

后台同步期间可用日期、工具和模型筛选已入库的记录。同步结束后，打开的用量界面会刷新统计。

主窗口底部提供「立即同步」和「关于」，单行状态显示最近检查与当前数据覆盖。点击状态可打开「同步详情」，按工具查看检查路径、最近成功同步时间、已入库日期，以及最近一次检查中跳过的记录和读取异常。点击面板右上角的关闭图标或按 Esc 返回主窗口。

在「设置」中点选「中性灰蓝」「暖灰靛紫」或「经典青灰」，主窗口和托盘浮窗会立即预览。点「保存」记住选择，点「取消」恢复上次保存的配色。默认使用中性灰蓝，三套主题都跟随 Windows 的亮色、深色及高对比度设置。

本地用量以新增输入、输出、缓存读取和缓存写入展示。预估费用以 USD 显示。OpenCode 记录的正值费用和已知免费渠道记录的零金额按日志保留。其余已知模型按公开 API 参考价估算，DeepSeek V4 Pro 采用公开高峰费率。实际扣费以使用渠道的账单为准。[OpenAI API 定价](https://developers.openai.com/api/docs/pricing?context-length=short) · [Claude API 定价](https://platform.claude.com/docs/en/about-claude/pricing) · [Gemini API 定价](https://ai.google.dev/gemini-api/docs/pricing) · [Kimi API 单价](https://platform.kimi.ai/zh-hans) · [DeepSeek API 单价](https://api-docs.deepseek.com/quick_start/pricing/)

在 Slint 主窗口点预估费用旁的图标可打开「费用详情」，查看当前筛选的计价覆盖率、数据日期、金额来源和按工具、模型整理的未计价原因。历史日汇总的金额单独展示，覆盖率按逐条记录计算。

Codex 日志中的 `codex-auto-review` 默认按 $0 估算。勾选「按 GPT-5.6 Luna 估算」后，程序按内置的 Luna 费率重算历史和当前记录。「费用详情」单列审查金额和记录数，明确的日志金额优先，实际费用以使用渠道的账单为准。

## 构建

在 Windows 11 x64 上使用 Rust 的 MSVC 工具链、Visual Studio C++ Build Tools 和 Windows SDK。构建时会把应用图标编译进可执行文件。

```powershell
cargo test --locked
cargo build --release --locked
```

可执行文件位于 `target\release\LiteToken.exe`。[并行开发方案与资源预算](docs/PLAN.md)

Slint 界面和图标都编译进同一个 EXE，字体由 Windows 提供。主窗口底部的「关于」可查看 Slint 授权信息。

界面使用简体中文，工具名、模型名和路径可显示英文。Slint 使用基础 Unicode 断词与换行规则，以减小单个 EXE 的体积。
