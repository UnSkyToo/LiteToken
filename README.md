<h1 align="center">
  <img src="docs/images/litetoken.png" width="64" height="64" alt=""><br>
  LiteToken
</h1>

<p align="center">
  <strong>Track token usage and estimated costs from the Windows system tray.</strong><br>
  Claude Code · Codex CLI · OpenCode · Gemini CLI · Antigravity
</p>

<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a> &nbsp; | &nbsp;
  <a href="#quick-start">Quick start</a> ·
  <a href="#build-from-source">Build</a> ·
  <a href="LICENSE">MIT</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/overview-en-dark.png">
    <img src="docs/images/overview-en-light.png" width="100%" alt="LiteToken overview showing 30 days of usage, a spike on December 18, and five models ranked by tokens">
  </picture>
  <br>
  <sub>30 days of synthetic usage · <a href="docs/images/overview-en-light.png">Light</a> · <a href="docs/images/overview-en-dark.png">Dark</a></sub>
</p>

## Quick start

LiteToken is a single portable executable for **Windows 11 x64**. It reads local logs and databases without changing them. No account, API key or internet connection is required.

1. [Build from source](#build-from-source) or unzip the portable package, `LiteToken.zip`. Run `LiteToken.exe` to import your usage history.
2. The app opens in Simplified Chinese. Go to **设置 → 常规 → 语言**, choose **English**, then click **Save & return**.
3. **Overview** starts on **Today**. Select **30 days** to see earlier activity. If the chart is still empty, check your [data sources](#data-sources).

<table>
  <tr>
    <td width="34%" align="center">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/tray-en-dark.png">
        <img src="docs/images/tray-en-light.png" width="300" alt="Tray panel showing 26.6 million tokens, estimated cost, record count and a 79.6% cache hit rate">
      </picture>
      <br>
      <sub><a href="docs/images/tray-en-light.png">Light</a> · <a href="docs/images/tray-en-dark.png">Dark</a></sub>
    </td>
    <td>
      <p><strong>Check usage</strong><br>
      Close the main window to keep LiteToken in the tray. Click or right-click its blue icon to refresh your totals.</p>
      <p><strong>Investigate a spike</strong><br>
      Click a bar to pin a day. Choose <strong>Open app</strong> to see that day’s model rankings and inspect individual records.</p>
      <p><strong>Reopen or quit</strong><br>
      Double-click the icon to reopen the main window. Choose <strong>Quit</strong> in the tray panel to exit.</p>
    </td>
  </tr>
</table>

## What drove the cost increase?

In this example, estimated costs rose **$4.67** compared with the previous 30 days. Claude Sonnet 4.6 accounted for the largest increase at **$7.74**. GPT-5.4 led in token usage and its cost **fell by $3.80**.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/compare-en-dark.png">
    <img src="docs/images/compare-en-light.png" width="100%" alt="Comparison by model showing estimated costs rising from $27.56 to $32.23 over two consecutive 30-day periods">
  </picture>
  <br>
  <sub>Estimated cost by model · <a href="docs/images/compare-en-light.png">Light</a> · <a href="docs/images/compare-en-dark.png">Dark</a></sub>
</p>

- In **Analysis → Compare**, select estimated cost and group by model or tool. Expand a row and choose **Analyze this period** to rank the associated sessions or folders by cost.
- **Analysis → Breakdown** separates fresh input, cache reads, cache writes and output. The cache hit rate shows what share of eligible input tokens came from cache.
- Expand a record in **Details** to see how LiteToken calculated the amount. To check the numbers in a spreadsheet, use **Settings → Data → Export CSV**.

LiteToken uses valid costs from the logs first, then built-in USD rates. If an exact rate is missing, it can use a fallback model from the same provider. Unpriced records keep their tokens and count as $0 with a warning. Check your provider’s bill for actual charges.

## Data sources

Click the last check time, expand a tool and select **Paths checked** to see where LiteToken looked. In **Settings → Data**, leave the path blank for automatic discovery or enter a folder or file path. Click **Save & return** to apply the change. Previously imported usage stays available.

<details>
<summary><strong>Default locations, file formats and environment variables</strong></summary>

Paths are relative to `%USERPROFILE%`.

| Tool | Default location and format | Environment variables |
| --- | --- | --- |
| Claude Code | JSONL under `.claude\projects` | `CLAUDE_CONFIG_DIR` |
| Codex CLI | `.jsonl` and `.jsonl.zst` under `.codex\sessions` and `.codex\archived_sessions` | `CODEX_HOME` |
| OpenCode | SQLite databases under `.local\share\opencode` and legacy JSON under `storage\message` | `XDG_DATA_HOME`, `OPENCODE_DB` |
| Gemini CLI | Project `chats` folders and `session-*` JSON or JSONL files under `.gemini\tmp` | `GEMINI_CLI_HOME` |
| Antigravity | `transcript_full.jsonl` under `.gemini\<product>\brain` | — |

Antigravity product folders include `antigravity`, `antigravity-cli`, `antigravity-acp` and `antigravity-ide`. For Codex, select a session log or folder. History and index files do not contain token counts.

</details>

Click the last check time to see **sync history**. Under **Settings → Data**, you can export daily totals, back up or restore the database, and configure pricing for Codex auto-reviews.

LiteToken stores usage in `%LOCALAPPDATA%\LiteToken\litetoken.sqlite3`. It looks up session names and working folders locally as needed. Their original text stays out of the database, backups and CSV exports. Backups can contain identifiers and directory fingerprints.

## Build from source

Install the Rust MSVC toolchain, Visual Studio C++ Build Tools and the Windows SDK on Windows 11 x64. Run these commands from the repository root.

```powershell
cargo test --locked
cargo build --release --locked
```

The build produces `target/release/LiteToken.exe` with SQLite, the Slint UI and both languages built in. Windows supplies the fonts.

<details>
<summary><strong>Portable ZIP and optional diagnostics</strong></summary>

Run `python scripts/package_release.py` with Python 3 to create `target/LiteToken.zip`. The script checks that `LiteToken.exe` is the only executable in the release directory and verifies the packaged copy byte for byte.

The standard build excludes diagnostics. To build the separate 14-day local diagnostics trial, run `cargo build --release --locked --features diagnostics`. The standard packaging script rejects diagnostics builds.

</details>

## Documentation

The detailed guides are in Simplified Chinese.

- [User guide](docs/usage.md) · [Session and folder attribution](docs/attribution-study.md) · [Model pricing](docs/pricing.md)
- [Architecture](docs/architecture.md) · [Roadmap](docs/product-roadmap.md) · [Development plan](docs/PLAN.md) · [Validation baselines](docs/validation-baselines.md) · [Commit guidelines](docs/git-commit-convention.md)

## License

LiteToken is released under the [MIT License](LICENSE). Third-party components retain their own licenses. The desktop UI uses Slint under its [Royalty-free License 2.0](https://github.com/slint-ui/slint/blob/master/LICENSES/LicenseRef-Slint-Royalty-free-2.0.md), with attribution in **Settings → General → About**. The bundled copy of Parley is available under [Apache-2.0](vendor/parley/LICENSE-APACHE) or [MIT](vendor/parley/LICENSE-MIT).
