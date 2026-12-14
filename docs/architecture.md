# LiteToken 数据流与验收

## 一次同步如何进入报表

单进程内的同步线程独占写连接。查询线程使用只读连接，主窗口和托盘通过同一个 `Backend` 发起请求。WAL 让读取和导入可以同时进行。每次报表在同一个读事务内确定历史优先级、用量和筛选选项。

| 代码位置 | 负责的决策 |
| --- | --- |
| [domain](../src/domain.rs) · [price](../src/domain/price.rs) | 定义标准化用量、计价结果、筛选条件、分页游标和报表。领域类型不依赖 SQL、UI 或费率表。 |
| [adapters](../src/adapters.rs) · [collect/native](../src/collect/native.rs) | 分别解释 Claude、Codex 及其他来源的原始字段、事件时间、模型上下文、缓存和响应标识。 |
| [ingestion](../src/ingestion.rs) · [collect](../src/collect.rs) | 定义事件证据与修订优先级，控制文件发现、读取边界和批次。旧版日志的归属核验集中在 [legacy](../src/collect/legacy.rs)。 |
| [store](../src/store.rs) · [write](../src/store/write.rs) | 在同一写事务中查找旧记录、更新用量、保存核验证据并提交游标。Claude 原始计数合并后仍调用 Claude 适配器统一换算。 |
| [store/read](../src/store/read.rs) · [details](../src/store/details.rs) | 读取快照，应用时区与历史优先级，按游标返回明细。概览和明细共享同一条记录的计数和金额计算。 |
| [pricing](../src/pricing.rs) · [reporting](../src/reporting.rs) | 逐条计价，按工具、模型和日期汇总，生成图表分桶。聚合和分桶测试可脱离数据库运行。 |
| [app](../src/app.rs) · [ui](../src/ui.rs) | 应用层协调配置、同步与读请求。界面把结构化状态转为中文提示。[win32](../src/ui/win32.rs) 管理实例锁、消息窗口、托盘和系统主题。 |

## 事件身份与提交边界

同一个来源的事件键必须跨重试稳定。需要拼接多段标识时，`scoped_key` 在作用域前写入 UTF-8 字节数。计数未知和计数为零分开保存。只有确定单调递增的碎片才能逐项取最大值。修订后的完整用量可以减少。

| 来源 | 合并依据 | 提交时机 |
| --- | --- | --- |
| Claude Code | 优先消息、请求或条目标识。保留原始分项，跨批次合并后再计算总输入。 | 普通日志按完整行分批提交。 |
| Codex CLI | 使用原会话、响应标识及可核验的继承范围。无会话标识的日志通过文件身份和前缀证据核对归档。 | 普通日志按完整行分批提交。压缩文件先核验全部帧和文件状态，再一次提交。 |
| OpenCode | 同一会话内按消息标识和完成版本合并，保留日志中的有效金额。 | 外部 SQLite 使用只读快照分批导入，仅在文件与 WAL 指纹稳定后保存完成标记。 |
| Gemini CLI | JSONL 优先于旧 JSON。临时表按文件内消息 ID 留下最后一次有效用量，与之前已提交的同文件消息指纹比较。 | 旧 JSON 完整解析并复核指纹后提交。JSONL 校验本次完整行范围，损坏的检查点整体跳过。 |
| Antigravity | 完成步骤按会话和序号归属。没有会话 ID 或标准会话目录时，优先使用系统文件标识，取不到时使用规范路径哈希。 | JSONL 校验本次完整行范围。迟到的模型切换影响旧步骤时重扫该文件。 |

Gemini 和 Antigravity 的 JSONL 游标优先使用系统文件标识。同卷移动后，Antigravity 继续使用首次识别的会话归属。Gemini 按物理文件保存独立的消息指纹，另用路径哈希关联最近的文件身份。已有文件移动时沿用自己的指纹，即使原路径已被其他文件占用也不会混用。首次遇到新文件身份时才按原路径继承已观测消息，兼容原子替换和旧版路径游标。游标和指纹变更随用量一起提交。文件大小和修改时间相同仍会校验已导入前缀，因此未变文件也有读取开销。

Gemini 同一消息的最后一次有效用量缺少模型时，沿用已知模型，指纹仍按末条原始用量计算。检查点先验证所有用量消息的结构、标识、时间和计数，再写入临时表。跳过损坏检查点不会影响同一文件中的其他行。

升级时，能从旧游标、版本、时间、计数和模型核实归属的 Antigravity 匿名记录才会替换。分多次同步的旧文件中，早期步骤的修订时间可早于末次同步。仅核对旧游标覆盖且指纹验证通过的完整行，后续追加的同名步骤不能用来替换历史。离线来源无法核实的旧记录保留。此前已被覆盖且失去原始文件的用量无法凭空恢复。

## 数据库升级与查询

[版本迁移](../src/store/migrations.rs) 在写锁内复核版本，建表、旧数据修复、索引和版本号共同提交。打开更新版本的库时停止写入。版本 6 的 `token_order` 是 SQLite 虚拟列，优先使用已报告总量，其次使用可精确相加的输入与输出。缺失或超出无符号 64 位范围时保持未知。旧记录无需重算费用。

时间和总 Token 排序沿索引定位，按时间、工具和事件键打破并列。总量未知的记录排在末尾，翻页时单独查询空值范围。金额可能超过 SQLite 整数范围，费用排序继续按精确的 `u128` 金额扫描候选记录，只保留当前页和一条预读记录。对带日期或工具条件的 Token 排序，先从时间或工具与模型索引限量探测。候选范围不超过 4,096 条时直接从该范围选出当前页，避免为少量命中扫描整个 Token 索引。仅按模型筛选或大量记录中只有少量未计价时仍可能扫描许多候选项。

[查询队列](../src/app/reads.rs) 为主报表、托盘报表、覆盖范围和明细分别保留最新请求。过期请求直接取消。请求替换或托盘插队时会通知 SQLite 中断当前只读查询，即使查询还没有返回第一行也可让出查询线程。被托盘打断且仍有效的查询从新快照重新读取。同步结束后释放写连接可回收的缓存，两个窗口都关闭 30 秒后释放查询连接缓存。用户偏好与同步诊断独立保存，旧状态文案仅用于兼容显示。

### 托盘驻留

两个窗口关闭 30 秒后，查询线程释放 SQLite 缓存并通知 UI。若重新开窗或新一轮关窗计时已经开始，旧通知失效。同步期间延后处理。确认仍然空闲时，进程调用一次 [K32EmptyWorkingSet](https://learn.microsoft.com/en-us/windows/win32/api/psapi/nf-psapi-emptyworkingset) 请求系统回收本进程的驻留页。应用不会定期清空工作集，也不会更改系统的内存配额。

工作集描述当前驻留的物理页。被移出的页面可能仍在系统缓存中，重新唤起时也可能发生缺页。详见 [Windows 工作集说明](https://learn.microsoft.com/en-us/windows/win32/memory/working-set)。验收脚本同时记录私有提交量、关窗后的工作集和重新打开窗口所需时间。唤起耗时从发出消息开始，到检测到窗口可见为止，不包括异步读取报表的时间。

## 本地验收

在项目根目录下执行。基准默认跳过，单独运行时生成 1 万、10 万、50 万条合成记录，输出三次查询的中位数，单位为微秒。依次测量全部日期概览、样本末日概览、来源覆盖、时间首页和总 Token 首页。50 万条时会检查无筛选总 Token 首页低于 50 毫秒。

```powershell
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo test --release --locked --lib store::benchmarks::query_latency -- --ignored --nocapture --test-threads=1
cargo build --release --locked
```

下面的脚本需要 Windows 交互式桌面、PowerShell 7.2+ 和 Python 3。使用全新的专用目录。生成器只写合成日志和设置，验收脚本仅向测试子进程传入临时的 `LOCALAPPDATA`。存在其他 LiteToken 实例时，常规脚本会停止，避免唤起用户正在使用的窗口。第一轮验收首次导入，第二轮复用数据目录，验证重启后没有重复导入。

```powershell
$fixture = Join-Path $PWD ('target\合成 验收-' + [guid]::NewGuid().ToString('N'))
$exe = Join-Path $PWD 'target\release\LiteToken.exe'
python scripts/release_fixture.py generate $fixture
foreach ($round in 1..2) {
    .\scripts\measure-release.ps1 -Exe $exe -LocalData $fixture | ConvertTo-Json -Depth 4
    python scripts/release_fixture.py verify $fixture
    if ($LASTEXITCODE -ne 0) { throw "第 $round 轮数据校验失败" }
}
```

两份日志各 512 MiB、各 50,000 条。Claude 每条 120 Token，Codex 每条 220 Token，合计 17,000,000 Token。校验器以只读方式检查条数、各来源总量与两个已提交游标的来源和位置。资源脚本遇到跳过记录或读取错误时会报告失败。主窗口和托盘分别每秒采样一次、各 60 秒，关闭窗口后等待 32 秒再开始托盘采样。资源上限和实测数据见[开发计划](PLAN.md)。
