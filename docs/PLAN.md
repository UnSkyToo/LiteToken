# LiteToken 开发计划

## v0.1 目标

LiteToken 首版面向 Windows 11 x64，交付可双击运行的原生桌面应用 `LiteToken.exe` 和便携 ZIP。同步、设置和查询均在桌面界面完成。首批数据来源是 Claude Code 与 Codex CLI 的本地会话日志。应用可离线运行，以只读方式导入历史和增量用量，支持从设置中更改日志路径。

## 界面与交互

参考 CC Switch 的主窗口和托盘用量概览。LiteToken 的界面以总 Token 为视觉重点，采用系统字体、中性色底和青绿色用量色阶，适配 Windows 浅色、深色和高 DPI。用卡片底色和留白区分内容，突出主操作、选中状态和关键数字。[CC Switch 用量统计](https://github.com/farion1231/cc-switch/blob/main/docs/user-manual/zh/4-proxy/4.4-usage.md)

- 双击可执行文件或托盘图标打开主窗口，重复启动时唤起现有主窗口。关闭主窗口后保留托盘图标。
- 右键托盘图标，在图标上方打开集成用量与操作的浮窗。左键单击在系统双击等待时间后打开同一浮窗。日期可选今天、近 7 天、近 30 天和全部，趋势可切换 Token 或费用。「全部」按连续日期区间汇总，悬停显示对应起止日期与指标合计。底部提供打开主界面、立即同步和退出。[Windows 双击消息](https://learn.microsoft.com/en-us/windows/win32/inputdev/wm-lbuttondblclk)
- 主窗口顶部显示总量、预估费用、输入、输出和有记录的缓存读写。主体左侧在趋势与日历热力图之间切换，右侧显示工具或模型排行、估算金额和模型单价。窄窗口将四张指标卡排成两行，并上下排列图表和排行。支持日期范围、工具和模型筛选，以及日、周、月聚合。点击热力图中的某一天可查看当天用量。
- 浮窗先展示已有用量，再按需在后台同步。主窗口显示最近同步时间、来源状态及跳过记录数。首次导入时显示进度，数据源未找到或筛选结果为空时显示相应提示。

## 技术路线

- 用 Rust 和 `windows-sys` 调用 Win32。托盘图标由 `Shell_NotifyIconW` 注册，窗口、菜单和编辑控件使用系统 API，趋势和热力图使用 GDI 绘制。界面按需重绘，窗口关闭时销毁绘制资源。[Windows Rust 绑定](https://github.com/microsoft/windows-rs) · [系统托盘](https://learn.microsoft.com/en-us/windows/win32/shell/notification-area) · [原生绘制](https://learn.microsoft.com/en-us/windows/win32/gdi/windows-gdi)
- 逐行读取会话日志，用 `serde_json` 解析统计所需字段，使用 `rusqlite` 将 SQLite 静态链接进程序。Release 构建使用 MSVC 目标与 Windows GUI 子系统，静态链接 C 运行库，在干净的 Windows 11 环境核对可执行文件的依赖与离线启动。[SQLite 静态构建](https://github.com/rusqlite/rusqlite#notes-on-building-rusqlite-and-libsqlite3-sys) · [Rust C 运行库链接](https://doc.rust-lang.org/reference/linkage.html#static-and-dynamic-c-runtimes)
- 单进程运行，后台线程负责聚合查询和分批导入，浮窗与主窗口共用查询逻辑。启动、打开用量界面或手动同步时按需检查增量，合并重叠的同步请求。关闭界面时释放绘制资源，导入时限制读取缓冲和写入批次。用量数据库与配置存放于 `%LOCALAPPDATA%\LiteToken`。

## 并行任务

统一日期筛选、用量记录、查询结果和同步游标的数据结构后，界面、日志适配和存储同步推进。

| 工作 | 交付 | 验收 |
| --- | --- | --- |
| 桌面界面 | 系统托盘、浮窗、主窗口、筛选与来源设置 | 托盘打开、关闭驻留、重新唤起和退出可用。汇总、趋势和热力图使用同一统计结果。 |
| 日志适配 | Claude Code 会话记录、Codex CLI 历史与当前用量事件 | 用合成样本核对缓存、重复记录、缺失字段和恢复后的计数。 |
| SQLite 与统计 | 去重入库、原子游标、日期分组、工具和模型汇总 | 中断后可重试，跨日、跨周和跨月的结果与手算一致。 |
| 集成与验收 | 文件发现、限量读取、后台任务、发布构建和资源实测 | 用两个来源的合成日志完成导入与界面验收，比较 Release 实测结果和资源上限。 |

## 资源验收

以下为首版发布上限，先在代表性原型上测量，再用完整功能的 Windows x64 Release 构建复验。

| 指标 | 上限 | 测试场景 |
| --- | --- | --- |
| 便携 ZIP | 5 MiB | 完整可分发下载包。 |
| 解压后的程序文件 | 10 MiB | 计入所有随包运行文件和资源，用量数据库按测试样本另记。 |
| 托盘空闲工作集 | 30 MiB | 打开主窗口和托盘浮窗后关闭界面，在驻留时采样。 |
| 主窗口工作集 | 60 MiB | 打开含趋势、热力图和模型汇总的窗口，在查看后静置采样。 |
| 首次导入峰值工作集 | 96 MiB | 主窗口打开时首次导入 1 GiB 的合成日志，两个来源合计至少 10 万条可入库记录。 |
| 托盘空闲 CPU | 单逻辑核心的 0.5% | 托盘空闲 60 秒，按进程 CPU 时间增量计算平均值。 |

空闲工作集使用稳定后 60 秒内每秒采样的最大值，首次导入使用进程峰值工作集。保存测试环境的 Windows 版本、缩放比例和样本信息，以便复测。[Windows 进程内存指标](https://learn.microsoft.com/en-us/windows/win32/psapi/process-memory-usage-information)

### v0.5.6 界面复测

2026 年 12 月 2 日在 Windows 11 x64、100% 缩放下，用合成数据查看浅色、深色及窄窗口。验证了窄窗口的两行指标和滚动、趋势与日历切换、设置和日期弹窗、托盘悬停及打开主窗口。36 项 Rust 测试和 Clippy 均通过。

使用独立实例标识的 Release 构建进行采样。浅色主窗口完成绘制后隐藏，主窗口和托盘状态各采样 60 秒，最大工作集分别为 17.05 MiB 和 17.04 MiB，托盘空闲 CPU 为单逻辑核心的 0.00%。单 EXE 为 2.01 MiB，便携 ZIP 为 1.12 MiB。

### v0.5.5 托盘交互与显示复测

2026 年 12 月 2 日在 Windows 11 x64、100% 缩放下，使用独立实例标识的 Release 构建验证分段合计、悬停移出和重复点击指标。用合成数据核对了同一区间 37,000 Token 和 $11.10，并在 255 像素宽的浮窗验证提示位置。在 Explorer 隐藏图标区实际双击测试图标，直接打开主窗口。另行验证了右键、左键单击及双击后续消息。36 项 Rust 测试和 Clippy 均通过。

主窗口工作集为 17.69 MiB，浮窗工作集为 17.75 MiB。托盘空闲 60 秒的最大工作集为 17.77 MiB，单逻辑核心 CPU 占用为 0.00%。单 EXE 为 2.01 MiB，便携 ZIP 为 1.12 MiB。

### v0.5.4 托盘趋势悬停复测

2026 年 12 月 2 日在 Windows 11 x64、100% 缩放下，用合成数据验证 Token、费用、未计价、空列及鼠标移出。全部日期按区间绘制时，提示显示当前指标峰值对应的日期和数值。托盘浮窗工作集为 16.38 MiB，关闭浮窗后采样 60 秒，托盘最大工作集为 16.38 MiB，空闲 CPU 为单逻辑核心的 0.00%。单 EXE 为 2.01 MiB，便携 ZIP 为 1.12 MiB。34 项 Rust 测试和 Clippy 均通过。

### v0.5.3 首次导入复测

2026 年 12 月 2 日在本机 Windows 11 x64 以相同桌面权限和独立空库测量导入阶段。Claude Code、Codex CLI 和 OpenCode 的本机历史从 53.37 秒降至 15.48 秒，其中 Codex 有 1,463 份压缩归档。旧版 SQLite 事务提交耗时 28.12 秒。两次本机测量之间，活动日志有少量新增记录。

固定的 1 GiB 合成样本从 4.85 秒降至 1.68 秒，两版均入库 100,000 条，合计 21,049,908 Token。新版用量库使用 WAL 和 `synchronous=FULL`。Codex 归档解压一次，整份校验通过后在同一事务提交用量和游标。已验证旧库续跑、追加半行、损坏归档回滚及五种来源的桌面导入与重启。34 项 Rust 测试和 Clippy 均通过。[SQLite WAL](https://sqlite.org/wal.html)

使用独立实例标识的 Release 构建复测 1 GiB 样本。从桌面进程启动到同步完成约 1.73 秒，峰值工作集为 25.04 MiB。主窗口绘制后隐藏，主窗口和托盘状态各采样 60 秒，最大工作集分别为 20.60 MiB 和 20.55 MiB，托盘空闲 CPU 为单逻辑核心的 0.00%。重启后计数一致。便携 ZIP 为 1.12 MiB，单 EXE 为 2.00 MiB。

### v0.5.2 图标与资源复测

2026 年 12 月 2 日在 Windows 11 x64、100% 缩放下验证正式版。标题栏使用 16×16 像素图标，主窗口和托盘浮窗页眉均使用带透明抗锯齿的 32×32 像素图标。逐一验证了 Windows 100% 到 500% 预设缩放所需的图标资源。便携 ZIP 为 1.12 MiB，单 EXE 为 2.00 MiB。

首次导入 1 GiB 合成日志的 100,000 条记录约用 5.30 秒，峰值工作集为 21.54 MiB。主窗口完成绘制后移到屏幕外，主窗口和托盘状态各采样 60 秒，最大工作集均为 19.41 MiB，托盘空闲 CPU 为单逻辑核心的 0.00%。重启后计数一致。

### v0.5.0 本机实测

Windows x64 便携 ZIP 为 1.11 MiB，解压后为 3.77 MiB。五种来源的合成样本均经过 Windows 桌面导入、路径设置和重启验证，33 项自动化测试和 Clippy 均通过。

1 GiB 合成日志导入 100,000 条记录，含 16 个压缩归档。首次导入约用 4.39 秒，峰值工作集为 20.64 MiB。主窗口和托盘各采样约 60 秒，工作集上限分别为 18.43 MiB 和 18.34 MiB，托盘空闲时进程 CPU 增量为 0.00%。重启后计数一致。

### v0.4.0 本机复验

Windows 11 x64 Release 便携 ZIP 为 1.05 MiB，解压后为 3.62 MiB。升级测试确认主窗口只展示本地统计，设置中只显示两个日志来源，旧库中已保存的日汇总和日期优先策略可以正常读取。

1 GiB 合成日志导入 100,000 条记录，含 16 个压缩归档。首次导入约用 5.23 秒，峰值工作集为 20.59 MiB。5 秒托盘空闲复测中，最大工作集为 16.16 MiB，进程 CPU 增量为 0.00%。重启后计数和归档游标一致。30 项自动化测试和 Clippy 均通过。

### v0.3.0 本机实测

2026 年 12 月 2 日在 Windows 11 x64（内部版本 26300.9974、100% 缩放）测试。样本有 1 GiB 解码后日志，包含 16 个 Codex 压缩归档。首次导入 100,000 条记录约用 6.19 秒，重启后计数仍为 21,049,908 Token。完整 60 秒采样使用调整「新增输入」标签宽度前的 Release 构建。

| 指标 | 实测 |
| --- | ---: |
| 便携 ZIP | 1.08 MiB |
| 解压后的程序文件 | 3.68 MiB |
| 关闭界面后的托盘工作集 | 16.27 MiB |
| 主窗口空闲工作集 | 16.27 MiB |
| 首次导入峰值工作集 | 20.65 MiB |
| 托盘空闲 CPU | 0.00% |

36 项自动化测试和 Clippy 均通过。Windows 桌面用合成库验证了该版本的历史保存策略。最终包再次导入同一份 1 GiB 样本，峰值工作集为 20.67 MiB，3 秒托盘复测的最大工作集为 16.23 MiB，重启后计数与游标一致。

### v0.2.0 本机实测

2026 年 12 月 2 日在 Windows 11 x64（内部版本 26300.9974、100% 缩放）验证右键浮窗位于托盘图标上方，底部按钮可打开主界面和退出。已有设置时首开 EXE、从托盘再次启动 EXE 均能打开主窗口。导入 1 GiB 合成日志后重启，仍为 100,000 条记录和 21,049,908 Token。

| 指标 | 实测 |
| --- | ---: |
| 便携 ZIP | 0.98 MiB |
| 解压后的程序文件 | 3.35 MiB |
| 关闭界面后的托盘空闲工作集 | 16.35 MiB |
| 主窗口空闲工作集 | 16.21 MiB |
| 首次导入峰值工作集 | 18.09 MiB |
| 托盘空闲 CPU | 0.00% |

19 项自动化测试和 Clippy 均通过。金额回归覆盖已缓存数据、缓存读写、日期与来源聚合，以及无价记录。

### v0.1.0 本机实测

2026 年 12 月 2 日在 Windows 11 x64（内部版本 26300.9974、100% 缩放）测试 Release 便携版。导入 1 GiB 合成日志约用 3.47 秒，入库 100,000 条记录，Claude Code 为 7,899,944 Token，Codex CLI 为 13,149,964 Token。重启后再次同步，记录数和总量一致。

| 指标 | 实测 |
| --- | ---: |
| 便携 ZIP | 1.06 MiB |
| 解压后的程序文件 | 3.32 MiB |
| 托盘空闲工作集 | 冷启动 10.97 MiB，关闭界面后 22.27 MiB |
| 主窗口空闲工作集 | 22.45 MiB |
| 首次导入峰值工作集 | 23.45 MiB |
| 托盘空闲 CPU | 两种驻留状态均为 0.00% |

15 项自动化测试和 Clippy 均通过。干净系统、多屏、高缩放和任务栏重启纳入发布复验。

## 统计口径

- 适配器先统一输入、输出和总量口径，再交给公共逻辑聚合。缓存读写作为明细展示，已包含在输入中的缓存用量只计一次。采用 Anthropic `usage` 口径时，总输入由未缓存输入、缓存写入和缓存读取相加。[Anthropic 缓存计数说明](https://platform.claude.com/docs/en/build-with-claude/prompt-caching)
- 使用事件发生时间，入库时转为 UTC。查询按系统时区的日历边界分组，周一为每周起点。优先采用事件自身的模型，无法从同一会话确认时归入「未知模型」。缺失的计数字段保留为未知，汇总时标明数据不完整。
- Claude Code 核对同一模型响应跨多行记录时的去重依据。Codex CLI 核对单次用量与会话累计量的语义，覆盖重复快照、会话恢复与计数重置。未写完的日志尾行留待下次同步，已确定损坏的记录计入诊断。[Claude Code 会话日志](https://code.claude.com/docs/en/hooks) · [Codex 会话日志实现](https://github.com/openai/codex/blob/main/codex-rs/rollout/src/recorder.rs) · [Codex 重复快照案例](https://github.com/openai/codex/issues/14489)
- Codex CLI 支持 `sessions` 和 `archived_sessions` 下的普通和压缩 JSONL，兼容 `token_count` 与 `token_usage_record`。同一逻辑文件的两种形态共享解压后偏移身份。压缩归档通过流式校验后分批导入，物理内容未变化时利用已有游标跳过解压。[CC Switch 采集参考](https://github.com/farion1231/cc-switch/blob/main/src-tauri/src/services/session_usage_codex.rs) · [Codex 压缩归档实现](https://github.com/openai/codex/blob/main/codex-rs/rollout/src/compression.rs)
- 新读入的 Codex 记录按原始线程和响应标识处理重放，分叉有明确继承边界时跳过已有历史。旧式分叉缺少来源标识时，继承用量仍可能重计。升级保留已入库的 Codex 明细。
- 本地费用采用 2026 年 12 月 2 日核对的标准短上下文 API 单价。普通输入、缓存读写和输出分别计价。Claude 日志中的 1 小时写入按相应费率计，时长缺失时按 Claude 5 分钟和对应 OpenAI 模型 30 分钟估算。主窗口列出模型无价、计数缺失、计数冲突和缺少费率。[OpenAI 标准定价](https://developers.openai.com/api/docs/pricing?context-length=short) · [OpenAI 缓存计费](https://developers.openai.com/api/docs/guides/prompt-caching) · [Claude 标准定价](https://platform.claude.com/docs/en/about-claude/pricing)

## 新数据源

- OpenCode 只读扫描 V1 `message` 和 V2 `session_message`。同一会话及消息标识优先采用较新的已完成记录。数据库和 WAL 文件的指纹用于跳过无变化的扫描，记录采用任一布局中的原始日期。已记录的正值 USD 费用按原值保留，输出包含思考 Token。[OpenCode 用量归一源码](https://github.com/anomalyco/opencode/blob/dev/packages/opencode/src/session/session.ts)
- Gemini CLI 读取会话 JSON、JSONL 消息和 `$set` 检查点，按消息 ID 合并。有效输入包含缓存读和额外的工具提示 Token，思考 Token 计入输出。[Gemini CLI 用量字段](https://github.com/google-gemini/gemini-cli/blob/main/packages/core/src/services/chatRecordingTypes.ts) · [Gemini 用量元数据](https://ai.google.dev/api/generate-content)
- Antigravity 读取 CLI、桌面和 ACP 导出的 `transcript_full.jsonl`，按会话和已完成响应的步骤编号合并。输入和缓存是独立字段，型号采用响应或可核实的模型切换记录。[Antigravity 导出读法参考](https://github.com/farion1231/cc-switch/blob/main/src-tauri/src/services/session_usage_agy.rs)

## 开发期对账

- 开发期参考 CC Switch 的明细、历史日汇总和已存金额。先按工具和日期度量覆盖差异，再在双方都有的请求上核对新增输入、输出、缓存读写和估算费用。[CC Switch 汇总与去重](https://github.com/farion1231/cc-switch/blob/main/src-tauri/src/services/usage_stats.rs) · [日汇总实现](https://raw.githubusercontent.com/farion1231/cc-switch/main/src-tauri/src/database/dao/usage_rollup.rs)
- v0.4 的应用数据源是本地会话日志及 LiteToken 自己的数据库。v0.3 已写入 LiteToken 数据库的日汇总按保存的日期优先策略继续展示。
- 验收覆盖普通与压缩副本、归档移动、损坏重试、增量和旧库升级。回归样本包含本地明细与已有历史汇总重叠的日期，确保每个工具当天只统计一次。
- v0.5 对账从当前可读的源日志和数据库重新采集。开发期比较匹配到的本地日期和会话明细，OpenCode 与 Claude Code 按消息标识配对，Codex 按会话内唯一秒级时间戳配对。匹配过程独立于计数，历史日汇总留在此明细对账范围之外。

## 里程碑

| 阶段 | 主要任务 | 验收条件 |
| --- | --- | --- |
| 1. 并行实现 | 界面、适配器和存储按共享结构同时开发。 | 两个来源均有合成样本，窗口与托盘入口可运行。 |
| 2. 功能集成 | 接通后台同步与统计视图，用合成日志核对完整流程。 | 重复导入、追加和截断后的结果正确，托盘和主窗口同范围总量一致。 |
| 3. 首个可运行版 | 在 Windows 11 x64 用 Release 版验收体积、内存和 CPU，打包便携 ZIP。 | 双击可运行，托盘闭环可用，记录实测和未覆盖的环境。 |
| 4. 发布检查 | 在干净的 Windows 11 x64 复验离线运行，并检查多屏、150% 和 200% 缩放及任务栏重启。 | 所有资源指标达标，普通用户可完成解压、启动、导入和查看。 |

## 首版之后

评估 Gemini CLI、OpenCode 和 Ollama 的历史用量覆盖率，优先接入能提供事件时间和 Token 计数的来源。数据库型来源沿用只读适配器与共用统计逻辑。请求次数与耗时在确认可回溯的请求粒度及时间字段后规划。
