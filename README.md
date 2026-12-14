# LiteToken

LiteToken 是一个带系统托盘的原生 Windows 桌面应用。它从本机 AI 客户端的日志或数据库读取 Token 用量，让用户查看不同时间段、工具和模型的使用情况。

## 首版目标

- Windows 11 x64 首发，提供可双击运行的 `LiteToken.exe` 和便携 ZIP。
- 托盘右键浮窗可查看近期用量和预估费用，并提供打开主界面、立即同步及退出。主窗口提供热力图、日周月趋势、模型单价和筛选。
- 读取 Claude Code、Codex CLI、OpenCode、Gemini CLI 和 Antigravity 的本地用量，支持历史导入、按需同步和低频后台同步。
- 采用 Rust、Slint 和 SQLite，按发布体积、托盘空闲内存、主窗口内存和导入峰值验收。

## 运行

解压便携 ZIP，双击 `LiteToken.exe` 即可打开主窗口。关闭主窗口后应用留在托盘。右键托盘图标打开用量浮窗，双击托盘图标直接打开主窗口。Windows 可能先把图标放在任务栏上箭头里的隐藏图标区域。升级时，从旧版托盘退出，再运行新版。

用量浮窗在托盘图标旁打开，点击别处或按 Esc 即可收起。浮窗收起时释放窗口资源。主窗口和浮窗都关闭 30 秒后，程序会释放查询缓存，并在同步空闲时请求 Windows 回收驻留页。重新打开时可能需要重新载入部分页面。

主窗口顶部的「日期范围」同时作用于总用量、用量分布和排行。趋势可切换「按日／按周／按月」。超过 58 组时，相邻分组合并为连续时段并按段合计。鼠标悬停可查看该段的起止日期和合计。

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

应用识别 `CLAUDE_CONFIG_DIR`、`CODEX_HOME`、`GEMINI_CLI_HOME` 以及 OpenCode 的 `XDG_DATA_HOME` 和 `OPENCODE_DB`。主窗口的「设置」可指定会话目录或文件，留空即自动发现。

- Claude Code 和 Codex 缺少可用会话标识时，使用各自的文件身份区分记录。日志轮换时保留旧文件的身份，移动后的同一文件沿用身份。Codex 支持 `.jsonl` 和 `.jsonl.zst`，普通日志与归档通过内容前缀核验后共用记录，解压后追加的新记录单独计入。能够核实的多层分叉响应追溯到原会话。
- Codex 的归档可以通过已保存的文件名标识和内容指纹认回轮换前的日志。归档和普通日志均可用较短一方的前缀核对。旧版匿名文件改名时会先核验旧游标，再依据整个已导入前缀匹配旧记录。
- 普通日志只对已完整写入的行计算匹配前缀。已与归档共享前缀的日志继续追加时，会再次核对重叠的记录。确认内容分开后，两份日志的真实明细单独保留。
- Codex 会保留分叉响应的原会话、序号、标识和统计字段。同一序号出现不同的响应标识时，会重新计算之前的合并结果并保留各条可核查的记录。
- OpenCode 同时读取 SQLite 的 V1 和 V2 消息表，同一会话的同一条消息计一次。日志内有明确的正金额时，即使缺少 Token 字段也保留金额。
- Gemini CLI 支持旧 JSON 和 JSONL 会话，同一消息优先采用 JSONL。同一 JSONL 文件中，同一消息 ID 的最后一条有效用量与上次同步结果比较，只有内容变化才参与更新。重扫含多次修订的旧副本时，不会因中间版本覆盖其他文件中的新记录。修订缺少模型时保留同一消息最近已知的模型。旧 JSON 快照要完整解析并复核内容后才入库。检查点内的用量消息缺少 ID、时间无效或计数冲突时跳过整个检查点，后续有效行仍可导入。
- Antigravity 读取含用量的已完成响应。缺少会话 ID 时，先用标准目录结构中的会话名称，再用系统文件标识区分同名日志。无法获取文件标识时回退到规范路径的哈希，此时移动文件可能被视作新来源。升级后仅在旧游标和记录能够相互核实时替换旧记录，证据不足的历史仍会保留，可能与新记录重叠。
- Gemini 和 Antigravity 的 JSONL 在校验已提交前缀后继续读取。有系统文件标识时，同一文件在同一卷内移动后仍可找回游标。Gemini 保留文件与路径之间的关联。文件移动后继续沿用自己的消息指纹，新文件原子替换原路径时也能识别已读消息。扫描期间若只发生追加，本次提交已核实的完整行，新追加的内容留给下次同步。超过 2 MiB 的单条记录计入跳过数。

## 本地数据与费用

首次同步读取已有日志，之后按保存的游标和文件状态检查更新。标准化用量和同步游标保存在 `%LOCALAPPDATA%\LiteToken\usage.sqlite3`。同一目录中的 `settings.json` 保存用户设置，`sync-state.json` 保存最近同步状态。同步期间 SQLite 可能在该目录生成 `usage.sqlite3-wal` 和 `usage.sqlite3-shm`。Codex 压缩归档按文件提交，校验通过后用量和游标同时入库。

从旧版本升级后，首次打开数据库会为总 Token 排序建立索引，耗时随数据量增加。首次同步会重新核对仍可读取的日志。已有日汇总和缺少重建证据的历史记录继续保留。用户设置文件损坏时可以继续查看已入库用量。重新保存设置时，程序会另存损坏的原文件，随后恢复同步。

LiteToken 驻留托盘时，每次同步完成 15 分钟后会再次增量检查。打开用量界面或点「立即同步」可以提前检查。后台同步期间可继续查看和筛选已入库的记录，完成后刷新已打开的用量界面。托盘浮窗会优先查询，仍然需要的主窗口查询随后自动重试。关闭视图或换用新筛选时会取消过期的查询。筛选更新失败时，明细不会把旧结果标成新筛选。点击「重新加载明细」会先重试对应报表。

主窗口底部提供「立即同步」和「关于」，单行状态显示最近检查与当前数据覆盖。同步失败、报表读取失败和部分记录跳过在主窗口与托盘浮窗中分别提示。点击状态可打开「同步详情」，按工具查看检查路径、最近成功同步时间、已入库日期，以及最近一次检查中跳过的记录和读取异常。点击面板右上角的关闭图标或按 Esc 返回主窗口。

在「设置」中点选「中性灰蓝」「暖灰靛紫」或「经典青灰」，主窗口和托盘浮窗会立即预览。点「保存」记住选择，点「取消」恢复上次保存的配色。默认使用中性灰蓝，三套主题都跟随 Windows 的亮色、深色及高对比度设置。

本地用量以新增输入、输出、缓存读取和缓存写入展示。预估费用以 USD 显示。OpenCode 记录的正值费用和已知免费渠道记录的零金额按日志保留。其余已知模型按公开短上下文 API 参考价估算，DeepSeek 采用公开高峰费率。实际扣费以使用渠道的账单为准。[OpenAI API 定价](https://developers.openai.com/api/docs/pricing?context-length=short) · [Claude API 定价](https://platform.claude.com/docs/en/about-claude/pricing) · [Gemini API 定价](https://ai.google.dev/gemini-api/docs/pricing) · [Kimi API 定价](https://platform.kimi.ai/docs/pricing/chat) · [DeepSeek API 定价](https://api-docs.deepseek.com/quick_start/pricing/) · [Z.AI API 定价](https://docs.z.ai/guides/overview/pricing) · [MiniMax API 定价](https://platform.minimax.io/docs/pricing/overview)

在 Slint 主窗口点预估费用旁的图标可打开「费用详情」，查看当前筛选的计价覆盖率、数据日期、金额来源和按工具、模型整理的未计价原因。历史日汇总的金额单独展示，覆盖率按逐条记录计算。

Codex 日志中的 `codex-auto-review` 默认按 $0 估算。勾选「按 GPT-5.6 Luna 估算」后，程序按内置的 Luna 费率重算历史和当前记录。「费用详情」单列审查金额和记录数，明确的日志金额优先，实际费用以使用渠道的账单为准。配置损坏或报表重算失败时，弹窗会标明原因，并保留上次报表对应的计价选项和金额。

## 构建

在 Windows 11 x64 上使用 Rust 的 MSVC 工具链、Visual Studio C++ Build Tools 和 Windows SDK。构建时会把应用图标编译进可执行文件。

```powershell
cargo test --locked
cargo build --release --locked
```

Release 构建输出到 `target\release\LiteToken.exe`，新构建覆盖同名文件。Release 目录只保留这一份 EXE，发布包内也使用文件名 `LiteToken.exe`。[重构目标与资源预算](docs/PLAN.md) · [模块边界与验收步骤](docs/architecture.md)

Slint 界面和图标都编译进同一个 EXE，字体由 Windows 提供。主窗口底部的「关于」显示当前 LiteToken 应用版本和 Slint 授权信息。

界面使用简体中文，工具名、模型名和路径可显示英文。Slint 使用基础 Unicode 断词与换行规则，以减小单个 EXE 的体积。
