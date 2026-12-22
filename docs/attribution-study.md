# 会话与工作目录归属

归属按事件判断。会话和工作目录可以分别确认，无法确认的用量仍计入总量。直接目录来自请求上下文，工作区推断只说明会话和项目根的关联。不同工具或工作树不会按目录名合并。界面操作见[会话与工作目录](usage.md#会话与工作目录)。

## 直接归属

| 来源 | 会话依据 | 工作目录依据 |
| --- | --- | --- |
| [Claude Code](../src/adapters/claude.rs) | 消息有稳定键时采用顶层 `sessionId`。键依次取 `message.id`、`requestId`、`uuid` | 同一消息行的绝对路径 `cwd`，可独立确认 |
| [Codex CLI](../src/adapters/codex.rs) | 可核实的线程上下文或响应指明的原线程。带序号响应按最终 `origin` 重算 | 同一线程、同一轮次的 `turn_context.payload.cwd` 绝对路径 |
| [OpenCode](../src/collect/native/opencode.rs) | SQLite 消息列 `session_id`。旧 JSON 需同时提供明确且一致的会话 ID 和消息 ID | 采用 V1 或可靠旧 JSON 消息的 `path.cwd`。V2 可复用同键消息的证据，不能仅凭当前会话目录或项目根补历史 |
| [Gemini CLI](../src/collect/native/gemini.rs) | JSON 会话根、JSONL 会话头及有效 `$set` 的 `sessionId`。相同消息在不同会话中出现时保留冲突 | 无直接目录，可核对项目根 |
| [Antigravity](../src/collect/native/antigravity.rs) | 优先使用步骤的显式 `session_id`。缺失时仅接受受支持产品的标准 `brain/<UUID>/.system_generated/logs/transcript_full.jsonl` 且 UUID 与已保留的去重作用域一致 | 无直接目录，可核对会话工作区 |

[写入层](../src/store/attribution.rs)以 `(source, event_key)` 关联 `usage_events` 和 `event_attribution`。无关联或 `NULL` 代表未知，空字符串代表冲突，其余值为按工具和维度计算的 128 位指纹。两个有效副本给出不同目录时，只将目录标为冲突。目录字段损坏、重复或缺失不影响有效计数。

- Claude 的文件偏移回退键不能确认归属。全零副本不为其他文件的用量提供归属。
- Codex 事件与目录上下文的轮次标识必须匹配。只有一侧提供标识时不沿用目录。两侧均缺失的旧格式仅在未跨轮次、上下文可核实时沿用。分叉还要求目录上下文有序号且已越过继承范围，避免用子线程目录覆盖父事件。

## Google 工具的工作区推断

会话与项目根的关联单列为「按工作区推断」。关闭「含推断」时不参与目录匹配，按会话查看的用量始终保留。多个来源即使使用完全相同的 ID 和路径也分别统计。

- **Gemini CLI**　以[会话记录](https://github.com/google-gemini/gemini-cli/blob/main/packages/core/src/services/chatRecordingTypes.ts)的 `projectHash` 核验记录中的绝对路径或项目缓存中的 `.project_root`。Windows 使用系统 SHA-256 对原始 UTF-8 路径逐字节核对，大小写不同也不猜测。在多个路径指向同一文件时分别保存验证结果，按物理文件合并，按会话核对全局唯一性。未匹配的目录、文件名和缓存目录名都不能证明项目归属。
- **Antigravity**　[只读索引](../src/collect/native/antigravity/summaries.rs)按会话 ID 匹配产品目录中 `conversation_summaries.db` 的 `conversation_summaries` 表，仅接受单一本地 `file` URI。多工作区、矛盾副本、远程地址和缺失索引不提供推断，子代理不继承父会话工作区。字段依赖本地版本，参见[上游会话与工作区说明](https://antigravity.google/docs/hooks/)。

## Codex 目录推断

[目录查询](../src/store/analysis.rs)优先使用直接归属，只为目录未知的记录匹配下表。每条记录最多命中一项。推断和人工确认不写回直接归属，也不成为其他事件的推断依据。证据判断先于日期和模型筛选。

| 顺序 | 归属方式 | 必要证据与撤回条件 |
| --- | --- | --- |
| 1 | 按会话推断 | 会话至少有一条直接确认目录的用量，全部历史的直接目录唯一。会话或轮次上下文可否决推断，单独的上下文不能建立归属。 |
| 2 | 按轮次推断 | 缺轮次标识的快照落在已登记日志的同一轮开始和结束或中止之间。序号递增，快照在有效目录上下文之后。同轮目录冲突只撤回该轮推断。 |
| 3 | 子代理启动目录推断 | 子线程启动目录、唯一父线程、显式指向子线程的响应和父子双方登记目录一致。子线程缺启动目录时不能借用父目录。 |
| 4 | 历史继承推断 | 在当前分支保留的片段或子代理独立历史中核实原线程、完整轮次、目录和事件。只在目录下查看会话时可临时补齐缺失的会话。 |
| 5 | 父子目录一致推断 | 子代理独立轮次仍带父线程元数据，启动关系和双方目录一致。仅补目录，保留原会话。 |
| 6 | 人工确认 | 父会话缺少原日志、线程登记和轮次索引。子代理指向该父线程和根会话，启动时间落在用量跨度内，候选目录一致。用户确认后才生效，可撤销。 |

### 证据如何更新

- **轮次和子代理**　[采集器](../src/collect/codex_inference.rs)只读打开 `state_5.sqlite`，将登记位置与已发现的日志匹配。只核对主同步已经提交的完整行。[轮次解析](../src/adapters/codex/inference.rs)遇到损坏行、跨线程、超长行或未闭合区间时放弃该段。单轮最多暂存 4,096 个快照，键与模型合计不超过 4 MiB。[候选表](../src/store/codex_inference.rs)按文件原子更新，来源无法核实时撤回对应候选。
- **历史继承**　[历史核验](../src/collect/codex_lineage.rs)还读取 `thread_history_1.sqlite`。[解析器](../src/adapters/codex/lineage.rs)沿 `history_base.thread_id` 追溯物理片段，核对逻辑父线程、分叉截止序号、解压后的字节偏移、轮次首尾和时间。缺段、循环、断序或越界都会使该链失效。子代理的轮次须在独立历史起点之后。
- **人工确认**　[存储层](../src/store/codex_lineage.rs)在独立事务中比对并更新 `codex_recovery` 和 `codex_review`。确认覆盖父会话的全部待核对记录，提交时复核报表版本、候选目录、成员、子代理摘要与原确认状态。索引暂时无法读取时撤回展示，只在 `codex_suspended_reviews` 保留已确认的会话和目录指纹、证据摘要及子代理数量。下次成功读取后逐项比对，丢弃未匹配的凭据。索引明确缺失或证据矛盾时撤回确认。过期页面不能提交。

## 旧记录与显示名称

旧库只补齐可核实的关联。回填保留事件键、用量、费用和已提交偏移，归属变更与游标升级按文件一起提交。来源离线时保留旧记录，等来源恢复再核验。只有日汇总的历史无法补出会话或明细。

- [Claude 回填](../src/collect/claude.rs)核对物理文件、已读长度和前缀指纹，再重建消息片段。按稳定键比对片段数、时间、模型和原始分项，允许单独补齐会话或目录。
- [Codex 回填](../src/collect/codex.rs)先核实普通日志或压缩归档的已提交前缀。带序号响应还要核对原始观察、显式线程、序号和响应 ID。直接响应与快照按稳定键、时间、模型和各项计数比对。旧库中唯一且匹配的显式线程观察可在迁移时单独补会话。

[标题与路径](../src/collect/titles.rs)在报表读事务结束后按需查找，按工具与完整指纹匹配，不影响分组、排序或计价。指纹没有本机密钥，知道候选路径的人可以比对。

| 显示项 | 查找顺序 |
| --- | --- |
| 会话名 | 本机别名优先。Codex 依次查 `state_5.sqlite` 的 `threads.name`、`session_index.jsonl` 的 `thread_name`。Claude 手动名称 `customTitle` 或 `custom-title.json` 优先于 `aiTitle`。OpenCode 从 `session.title` 和 `session_v2.title` 中选取 `time_updated` 最新的有效标题，并列时优先 V2。Gemini 只使用已有的 `summary`，Antigravity 按精确会话 ID 读取索引中的 `title`。 |
| 目录路径 | Codex 先查 `threads.cwd`，再查匹配日志或归档的目录上下文。Claude 按片段找到 `assistant` 行的 `cwd`。当前路径只能用于匹配指纹，不能证明历史归属。 |

普通明细先完成排序和分页，再按当前页的事件键查会话归属。五种来源共用标题查询，只为当前页匹配本机名称。上游离线、锁定或没有标题时，已识别会话回退到短标识。没有可靠会话依据的记录不从正文、预览或文件名猜测标题。上游标题只用于本次展示，不写入用量库、备份、设置或 CSV。

## 合成样本与对账

在仓库根目录运行[五来源集成测试](../tests/attribution_study.rs)。测试使用独立的中文和空格路径，显式指定合成来源，交换文件到达顺序，并检查追加、移动、轮换和重启。**五种来源的真实覆盖率均未测。**

```powershell
cargo test --locked --test attribution_study -- --nocapture
```

`production (session, directory)` 输出的是直接写入结果，数组顺序为未知、已归属、冲突。每格为「记录数 / Token 数」，括号为占 500 Token 的比例。测试末尾的 `total` 还包含假设的 OpenCode 项目关联，不用于核对实际目录归属。

| 维度 | 未知 | 已归属 | 冲突 | 合计 |
| --- | ---: | ---: | ---: | ---: |
| 会话 | 4 / 50（10%） | 14 / 420（84%） | 2 / 30（6%） | 20 / 500 |
| 工作目录 | 14 / 300（60%） | 5 / 180（36%） | 1 / 20（4%） | 20 / 500 |

以下回归分别核对推断、撤回和总量守恒。

| 样本 | 预期结果 |
| --- | --- |
| [全历史目录变化](../src/store/analysis/tests.rs) | 直接确认 10 Token、会话推断 40。次日另一模型使用第二个目录后，即使只查首日，也撤回这 40 Token 的推断。 |
| [轮次和子代理](../src/collect/tests/codex_inference.rs) | 开启全部推断、关闭子代理、只看直接确认时，已归属量依次为 30、18、10 Token，三次总量都是 30。 |
| [历史与人工确认](../src/collect/tests/codex_inference/lineage.rs) | 同秒响应与快照各 6 Token，索引失配后仍共 12。缺原日志的另一个样本为 10 Token，确认前和撤销后均不计入目录。 |
| [目录覆盖率](../src/store/analysis/tests.rs) | 两个目录各 600 和 250 Token，未归属 100，仅历史汇总 50。合计 1,000，按总量计算的归属率为 85%。 |
