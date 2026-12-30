<h1 align="center">
  <img src="docs/images/litetoken.png" width="64" height="64" alt=""><br>
  LiteToken
</h1>

<p align="center">
  <strong>在 Windows 系统托盘查看 AI 编程工具的 Token 用量和预估费用。</strong><br>
  Claude Code · Codex CLI · OpenCode · Gemini CLI · Antigravity
</p>

<p align="center">
  <a href="README.md">English</a> · <strong>简体中文</strong> &nbsp; | &nbsp;
  <a href="#快速开始">快速开始</a> ·
  <a href="#构建与开发">构建</a> ·
  <a href="LICENSE">MIT</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/overview-zh-CN-dark.png">
    <img src="docs/images/overview-zh-CN-light.png" width="100%" alt="LiteToken 概览显示近 30 天的用量趋势，12 月 18 日出现峰值，右侧按 Token 用量列出五个模型">
  </picture>
  <br>
  <sub>近 30 天用量（合成数据）· <a href="docs/images/overview-zh-CN-light.png">浅色</a> · <a href="docs/images/overview-zh-CN-dark.png">深色</a></sub>
</p>

## 快速开始

LiteToken 是一款适用于 **Windows 11 x64** 的单文件便携应用。它以只读方式访问本机日志和数据库，无需安装、登录或填写 API 密钥，可离线使用。

1. [从源码构建](#构建与开发)，或解压已有的 `LiteToken.zip` 便携包。双击 `LiteToken.exe`，首次启动会自动导入历史用量。
2. 界面默认使用简体中文。如需英文，在「设置 → 常规 → 语言」选择 **English**，再点 **Save & return**。
3. 「概览」默认显示今天的用量。选择「近 30 天」查看历史趋势。如果图表仍为空，先[核对数据来源](#数据来源)。

<table>
  <tr>
    <td width="34%" align="center">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/tray-zh-CN-dark.png">
        <img src="docs/images/tray-zh-CN-light.png" width="300" alt="托盘浮窗显示 2657 万 Token、预估费用、记录数和 79.6% 的缓存命中率">
      </picture>
      <br>
      <sub><a href="docs/images/tray-zh-CN-light.png">浅色</a> · <a href="docs/images/tray-zh-CN-dark.png">深色</a></sub>
    </td>
    <td>
      <p><strong>随时查看用量</strong><br>
      关闭主窗口后，LiteToken 会留在托盘。单击或右键点击蓝色柱形图标，即可查看并刷新用量。</p>
      <p><strong>追查用量峰值</strong><br>
      点击趋势柱固定某一天，再点「打开主窗口」查看当天的模型排行和用量明细。</p>
      <p><strong>重新打开或退出</strong><br>
      双击托盘图标可重新打开主窗口。在浮窗中点「退出」可结束程序。</p>
    </td>
  </tr>
</table>

## 哪个模型让费用上涨了？

示例中，近 30 天的预估费用比上期**多了 4.67 美元**。其中 Claude Sonnet 4.6 增加了 **7.74 美元**。GPT-5.4 的 Token 用量最高，费用比上期少了 **3.80 美元**。

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/compare-zh-CN-dark.png">
    <img src="docs/images/compare-zh-CN-light.png" width="100%" alt="按模型对比相邻两个 30 天周期，预估总费用从 27.56 美元增至 32.23 美元">
  </picture>
  <br>
  <sub>各模型预估费用对比 · <a href="docs/images/compare-zh-CN-light.png">浅色</a> · <a href="docs/images/compare-zh-CN-dark.png">深色</a></sub>
</p>

- **查变化来源**　在「分析 → 对比」选择「预估费用」，按模型或工具分组。展开一行，点「本期分析」，就能按费用查看对应的会话或目录排行。
- **看缓存效果**　「分析 → 构成」分别列出新增输入、缓存读取、缓存写入和输出。缓存命中率按有效记录的缓存读取量合计除以总输入量合计计算。
- **核对单条费用**　在「明细」展开一条记录，查看金额来源和计价方式。要在电子表格中复算，可在「设置 → 数据 → 导出 CSV」中导出明细。

费用以美元显示，优先采用日志中的有效金额，其余按内置费率估算。缺少确切费率时，可能采用同厂商的[低价参考模型](docs/pricing.md#缺少型号时)。仍无法估价的记录保留 Token，按 0 美元计入并标明条数。实际扣费以渠道账单为准。

## 数据来源

点顶栏的检查时间，展开对应工具，点「检查路径」核对上次查找的位置。在「设置 → 数据」中，路径留空时自动查找，也可以输入或粘贴目录或文件路径。点「保存并返回」后生效，已导入的用量会保留。

<details>
<summary><strong>默认位置、文件格式和环境变量</strong></summary>

以下路径相对于 `%USERPROFILE%`。

| 工具 | 默认位置与格式 | 可用环境变量 |
| --- | --- | --- |
| Claude Code | `.claude\projects` 下的 JSONL | `CLAUDE_CONFIG_DIR` |
| Codex CLI | `.codex\sessions` 和 `.codex\archived_sessions` 下的 `.jsonl`、`.jsonl.zst` | `CODEX_HOME` |
| OpenCode | `.local\share\opencode` 下的 SQLite 数据库和 `storage\message` 中的旧版 JSON | `XDG_DATA_HOME`、`OPENCODE_DB` |
| Gemini CLI | `.gemini\tmp` 下各项目的 `chats` 目录及 `session-` 开头的 JSON、JSONL | `GEMINI_CLI_HOME` |
| Antigravity | `.gemini\<产品目录>\brain` 下的 `transcript_full.jsonl` | — |

Antigravity 的产品目录包括 `antigravity`、`antigravity-cli`、`antigravity-acp` 和 `antigravity-ide`。为 Codex 指定路径时，请选择会话日志或会话目录。历史列表和索引文件不含 Token 用量。

</details>

**数据管理**　点顶栏的检查时间查看[同步详情与历史](docs/usage.md#同步与设置)。在「设置 → 数据」可[导出每日汇总、备份或恢复用量库](docs/usage.md#数据管理)，也可以设置 [Codex 自动审查费用](docs/usage.md#明细与费用)。

**本机存储**　用量库位于 `%LOCALAPPDATA%\LiteToken\litetoken.sqlite3`。会话名和工作目录在本机按需匹配，原文不写入用量库、备份或 CSV。备份可能含有标识和目录指纹，请妥善保管。

## 构建与开发

在 Windows 11 x64 上安装 Rust MSVC 工具链、Visual Studio C++ Build Tools 和 Windows SDK，然后在仓库根目录执行以下命令。

```powershell
cargo test --locked
cargo build --release --locked
```

构建产物为 `target/release/LiteToken.exe`。SQLite、Slint 界面和中英文资源均编译进同一文件，字体由 Windows 提供。

<details>
<summary><strong>便携包与可选诊断版</strong></summary>

使用 Python 3 运行 `python scripts/package_release.py` 生成 `target/LiteToken.zip`。脚本确认 Release 目录中只有一个 `LiteToken.exe`，并逐字节核对压缩包内的副本。

普通版不包含诊断模块。运行 `cargo build --release --locked --features diagnostics` 可单独构建[诊断版](docs/usage.md#可选的本地诊断)，从首次启动起在本机采样 14 天。普通版打包脚本会拒绝诊断版。

</details>

## 文档

- [使用指南](docs/usage.md) · [会话与目录归属](docs/attribution-study.md) · [模型与参考单价](docs/pricing.md)
- [架构与统计口径](docs/architecture.md) · [产品路线图](docs/product-roadmap.md) · [开发计划与验收](docs/PLAN.md) · [验收基线](docs/validation-baselines.md) · [Git 提交规范](docs/git-commit-convention.md)

## 许可证

LiteToken 采用 [MIT 许可证](LICENSE)。第三方组件保留各自的许可。桌面界面按 [Slint 免版税许可 2.0](https://github.com/slint-ui/slint/blob/master/LICENSES/LicenseRef-Slint-Royalty-free-2.0.md) 使用 Slint，署名见「设置 → 常规 → 关于」。仓库内的 Parley 可按 [Apache-2.0](vendor/parley/LICENSE-APACHE) 或 [MIT](vendor/parley/LICENSE-MIT) 许可使用。
