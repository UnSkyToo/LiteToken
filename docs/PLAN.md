# LiteToken 开发计划与验收

## 首版目标与里程碑

首个稳定版面向 Windows 11 x64，交付可离线运行的单文件 `LiteToken.exe` 和便携 ZIP。用户能在本机导入五种工具的用量，从托盘快速查看，再到主窗口核对日期、模型、会话和费用。[产品路线图](product-roadmap.md)记录后续取舍，[架构说明](architecture.md)记录实现约束。

| 里程碑 | 验收条件 | 进度 |
| --- | --- | --- |
| 采集与存储 | 五来源只读导入，追加、重扫、重启与失败重试后不重不漏，用量和游标一起提交 | 已集成 |
| 桌面与分析 | 托盘和主窗口同范围总量一致，周期变化、目录归属、明细与费用可逐层核对 | 已集成 |
| 数据管理与交付 | 备份能恢复，CSV 可复算，Windows Release 包符合资源上限 | 已完成本机验收 |
| v1.0 发布检查 | 在实际发布环境验证解压、离线运行、缩放、多屏和托盘恢复 | 待复验 |

## 发布前待办

- [ ] 在干净的 Windows 11 x64 系统离线解压 ZIP，检查运行依赖，以普通用户身份完成启动、导入、查看与退出。
- [ ] 在实际 150% 和 200% 系统缩放下验证主窗口、浮窗、窄窗口和跨屏移动，检查位置、文字、点击区域与键盘焦点。
- [ ] 实际重启 Explorer，确认托盘图标恢复，浮窗、双击唤起、立即同步和退出仍可用。

建议连续使用 2 至 4 周，观察漏计、重复、恢复失败和持续资源增长。大批修订后、小时汇总完成前的响应时间仍超过[查询目标](#查询基准)，复测时单独记录。

## 回归检查

仓库样本只使用合成数据。按改动选择相关用例，发布前执行完整验收。变更运行依赖、绘制方式或后台同步时，复测包体积、工作集和空闲 CPU。

| 范围 | 验收重点 |
| --- | --- |
| [五来源同步](../tests/attribution_study.rs) | 对照全量导入与增量追加，覆盖中文和空格路径、写入中的半行、重复、缺字段、坏行、修订、截断、轮换和归档。验证失败回滚后从已提交游标继续。 |
| [日期与周期](../src/store/comparison/tests.rs) | 核对跨日、周、月、闰日、跨年和时区边界。上期 80 万、本期 100 万 Token 应增加 20 万、25%。任一期费用未完全计价时隐藏费用增幅。 |
| [排行与明细](../src/store/details/tests.rs) | 用高 Token 低费用、低 Token 高费用两组检查排序与点击。覆盖同价、零费用、未计价、缺失读取量、双向翻页和跨页修订。数据或计价变化后旧游标失效。 |
| [归属](attribution-study.md#合成样本与对账) | 分别核对会话和目录。推断开关、证据变化、人工确认和撤销不能改变总量或费用。小时汇总与逐条查询的排序、翻页和合计一致。 |
| [OpenCode 会话名](../src/collect/tests/session_names.rs) | 核对单表、双表、旧副本、已提交改名、锁定和离线。会话列表、明细翻页及单条费用沿用本机别名，空标题回退到有效副本或短标识。确认上游标题不进用量库、设置和 CSV。 |
| [桌面](../src/ui/slint_surface_tests.rs) | 切换日期、工具、模型和主题，检查弹窗焦点与 Esc 逐层返回。导入时仍可读取已提交记录，托盘优先，过期查询取消。区分无数据、读取失败和来源异常。 |
| [备份](../src/store/backup/tests.rs)与 [CSV](../src/store/export/tests.rs) | 导入中备份，核对旧库升级、离线恢复、重启与取消。损坏、版本过高或空间不足时保护原库。导出覆盖全部匹配页，检查缺失标记、中文、引号、换行和公式前缀。 |

## 本地验收

从仓库根目录执行，构建环境见 [README](../README.md#构建与开发)。

```powershell
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo test --release --locked --lib -- --include-ignored --nocapture --test-threads=1
cargo build --release --locked
```

Release 库测试包含默认跳过的[概览与归属基准](../src/store/benchmarks.rs)、[费用排序基准](../src/store/details/benchmarks.rs)和 [432 组汇总对照](../src/store/rollups/tests.rs)。基准输出单位为微秒，记录写入、维护和查询耗时，区分首次查询与翻页。

### Windows 资源复测

在 Windows 交互式桌面使用 PowerShell 7.2+ 和 Python 3。先从托盘退出其他 LiteToken 实例。[生成器](../scripts/release_fixture.py)写入专用合成目录，[测量脚本](../scripts/measure-release.ps1)只为测试子进程设置 `LOCALAPPDATA`。第一轮导入，第二轮复用同一目录验证重启。

```powershell
$fixture = Join-Path $PWD ('target\合成 验收-' + [guid]::NewGuid().ToString('N'))
$exe = Join-Path $PWD 'target\release\LiteToken.exe'
python scripts/release_fixture.py generate $fixture
if ($LASTEXITCODE -ne 0) { throw "生成验收样本失败" }
foreach ($round in 1..2) {
    .\scripts\measure-release.ps1 -Exe $exe -LocalData $fixture | ConvertTo-Json -Depth 4
    python scripts/release_fixture.py verify $fixture
    if ($LASTEXITCODE -ne 0) { throw "第 $round 轮数据校验失败" }
}
```

- 两份日志各 512 MiB、50,000 条。Claude 每条 120 Token，Codex 每条 220 Token，共 17,000,000 Token。两轮都要核对格式、来源合计、游标、小时汇总、费用边界、归属覆盖和 SQLite 快检。
- 主窗口静置后、关闭两窗 32 秒后各采样 60 秒，每秒一次，取最大工作集。首次导入取进程峰值。空闲 CPU 按进程 CPU 时间增量占单个逻辑核心的比例计算。记录 Windows 版本、DPI、私有提交量以及重新唤起至窗口可见的耗时。
- 可另加 `-ExerciseDesktop` 检查多屏移动并向测试程序发送 `TaskbarCreated`。`-TestScale 1.5` 和 `-TestScale 2` 仅模拟 Slint 缩放。这些检查不能替代[真实环境复验](#发布前待办)。

### 交付检查

本地交付固定为 `target/release/LiteToken.exe`。交付前核对该目录只有这一份当前构建的 EXE，ZIP 内也只含 `LiteToken.exe`。比对解压文件和构建产物的 SHA-256，确认文件版本、产品版本与「关于」均匹配 [Cargo.toml](../Cargo.toml)。打包后从解压目录启动复查。

## 0.9.10 验收基线

以下为本版已有记录。包体积与校验值来自恢复固定文件名后的交付构建。**桌面资源和查询计时来自文件名调整前的同版构建。** 后续发布更新本节的实测值、条件与未达标项。更早的逐版记录可用 `git show 86b705e:docs/PLAN.md` 查阅。

- 格式检查、严格 Clippy 和 320 项常规测试通过。Release 库测试 279 项通过，包含 3 项专项。五来源手算样本全量与增量均为 5 条，输入 83、输出 18，共 101 Token、0.0003009 美元。有效缓存样本 4 条，输入 71、读取 12。
- 固定文件名后，从 ZIP 解压运行两次。五来源首轮 9 条、129 Token，修正旧副本模型并补齐尾行后 10 条、142 Token，逐来源金额、小时汇总和游标核对通过。
- 另用 1 GiB 样本验证在线备份、取消恢复、隔离恢复与重建。14 行汇总和 100,000 条明细分别合计 17,000,000 Token、58.15 美元，缓存样本输入 15,600,000、读取 2,000,000。

### 资源验收

| 指标 | 发布上限 | 本机实测 |
| --- | ---: | ---: |
| 便携 ZIP | 5 MiB | 4.55 MiB |
| 解压后的全部程序文件 | 10 MiB | 9.67 MiB |
| 首次导入 1 GiB 工作集峰值 | 96 MiB | 36.078 MiB |
| 主窗口工作集峰值 | 60 MiB | 34.172 MiB |
| 托盘空闲工作集峰值 | 30 MiB | 2.219 MiB |
| 托盘空闲 CPU，单逻辑核心 | 0.5% | 0.0000% |

包体积符合发布上限，尚未达到 EXE 9 MiB、ZIP 4.5 MiB 的优化目标。交付 EXE 与 ZIP 解压文件的 SHA-256 相同，为 `BE49A76BFCE5607F91090F7AE78433C01657A9285C25A03A37B1D6FB4BC604A7`。

Windows 11 x64、双屏均为 96 DPI。首次同步 8.853 秒，重启复用 0.081 秒。托盘私有提交峰值 6.480 MiB，唤起至窗口可见 22.75 ms。双屏移动和模拟任务栏恢复通知通过。

### 查询基准

50 万条合成事件，以下为完成小时汇总后的结果。前三项由测试断言三次查询的中位数，后两类为优化目标。冷查使用新只读连接，未清空系统文件缓存。计时不含界面绘制、排队和外部名称查找。

| 查询 | 目标 | 实测 |
| --- | ---: | ---: |
| 全历史概览 | < 150 ms | 19.151 ms |
| 来源覆盖 | < 75 ms | 9.994 ms |
| 无筛选总 Token 首页 | < 50 ms | 0.067 ms |
| 会话、目录首页冷查 | < 500 ms | 35.171、20.554 ms |
| 费用明细、仅未计价首页冷查 | < 100 ms | 6.506、2.182 ms |

**汇总完成前仍有慢查询。** 50,001 条归属修订提交后，目录首页含推断耗时 2,472.749 ms，仅直接确认耗时 1,581.321 ms，重建相关小时耗时 2.139 秒。首次维护前费用明细冷查 346.129 ms，仅未计价冷查 806.934 ms。大量分散的推断证据或超出分组预算也可能触发逐条扫描。
