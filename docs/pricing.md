# 模型与参考单价

**2026-12-22 更新，单位为美元／百万 Token。** Claude Code、Codex CLI、OpenCode、Gemini CLI 和 Antigravity 都能导入表外模型的用量。下列 173 个标识包含别名、历史版本和渠道专用名称，忽略大小写，不把自动匹配的日期快照和推理强度组合另计。

## 核对一笔费用

1. 日志中有有效金额时直接使用。其余记录用本版内置的标准短上下文文本价估算。更新价表会重算历史估算，日志中的有效金额保持原值。
2. 从总输入扣掉缓存读和全部缓存写，得到新增输入。从全部缓存写扣掉延长写，得到普通写。五项分别乘单价，相加后除以一百万。只有写入总量时采用普通写单价。
3. 表中的「—」表示该分项没有单价。只有实际使用该分项时才需要按下方规则兜底。

例如，Claude Opus 5.6 总输入 1,000，其中读缓存 200、写缓存 100（含一小时写入 40），另有输出 100。费用为 `(700 × 4 + 100 × 20 + 200 × 0.2 + 60 × 5 + 40 × 8) ÷ 1,000,000 = $0.00546`。

**匹配规则**　优先匹配完整 ID。支持下列各节指定的来源前缀、有效日期后缀（如 `-2026-03-05` 或 `-20251001`）以及已识别的推理强度（如 `:high`、`@medium`）。GPT、Gemini 和 Claude 也接受 `-high` 等写法。未命中精确费率的型号按下方兜底规则计算。

**适用范围**　不按请求长度切换阶梯，不推断批量、加速、地区附加费、订阅额度、缓存存储时长或工具调用费。除有明确区分的渠道 ID 外，默认使用厂商参考价。表内价格固定在更新日，后续调价需更新[内置表](../src/pricing.rs)。实际扣费以渠道账单为准。

## 缺少型号时

2026-12-27 更新归组与估价规则，参考单价沿用 2026-12-22 的版本。日志中的有效金额始终优先。

- 没有型号也没有可靠厂商信息时，显示「未知模型」，按 0 美元估算，保留全部 Token。没有填型号的历史记录也适用，不需要修改原日志。该金额不代表渠道实际免费。
- 新解析的 Codex 记录可使用明确的 `model_provider`，OpenCode 记录可使用 `providerID`。缺少型号且厂商在下表时，按对应参考模型归组、估价并导出。仅凭工具名称或同一会话中的其他请求不能确定厂商。参考模型是统计约定，不能据此认定真实调用的型号。
- Codex 同一线程、响应 ID 的副本先核对用量，再按主行实报、相符的单次快照、可信上下文、厂商参考型号的顺序确定价格。其他主行补齐缺少的缓存计数时，仍保留同时间、同输入输出和总量且已知字段相符的实报型号。快照补证要求时间和单次计数相符，缓存字段缺失和明确为零分别核对，补证不增加 Token。
- 缺少响应 ID 的 Codex 主行，只有在同线程、同序号下能归入唯一响应时，才参与该响应的型号核对。序号归属改变后，按最新归属重新确定受影响响应的价格。
- 同一文件、同一位置的独占主行撤回实报型号时，核实原响应、时间和计数后重新选择型号。其他离线副本的实报仍保留，来源未明的旧型号不会仅因一份副本缺少型号而被撤回。
- 旧库中的共享响应可能沿用较小一笔的实报型号。旧格式没有完整的副本清单，升级时只有核实全部旧 Codex 文件前缀，并确认旧型号来自较小的实报、另有同时间且计数完整相符的主行，才按完整用量重新核价。未核实的旧文件或后来追加的小额记录不能作为更正依据。
- 同级的裸名与同名的明确厂商相容时使用带厂商的名称。多个明确厂商或型号互斥时，保留冲突，按已有序号记录的规则取字典序最小的候选显示和估价。裸名不能抵消厂商冲突。仅大小写不同的同一型号不算冲突。
- 已有型号时保留名称并优先使用精确费率。Codex 和 OpenCode 新解析的型号如果未收录、没有厂商前缀且无法从名称识别系列，日志中明确的厂商会补在名称前，例如 `openai/自定义型号`。历史记录只依据已保存的信息估算。没有该型号的费率或用到缺价分项时，按已知厂商前缀或模型系列查找下表，整条记录采用同一组低价费率。无法识别厂商、缺少必要计数、计数冲突或替代费率仍然无法估算时，按 0 美元统计。Codex 自动审查仍沿用单独的计价开关。

| 厂商 | 低价参考模型 | 厂商 | 低价参考模型 |
| --- | --- | --- | --- |
| OpenAI | `gpt-5.6-luna` | Anthropic | `claude-haiku-5-5` |
| Google | `gemini-3.5-flash-lite` | Moonshot | `kimi-k3.2-flash` |
| DeepSeek | `deepseek-v4.1-flash` | 智谱 | `glm-4.7-flashx` |
| MiniMax | `minimax-m3` | 阿里云 | `qwen4-35b-a3b` |
| xAI | `grok-4.3` | 小米 | `mimo-v2.6-flash` |
| Mistral | `mistral-5-nano` | Meta | `muse-ember-1.0` |
| 腾讯 | `hy4-flash` | Amazon | `global.amazon.ergo-1.0` |

## 零金额与估价失败

按原有顺序选择日志金额、自动审查策略或参考费率。单条费用保留精确值，显示时才舍入。日志实报为零、有完整费率且计算结果为零、按策略免费的自动审查都属于已知零费用。开启 Luna 计价后，按同一套计数和费率校验判断估价是否成功。厂商替代费率计算成功也属于有效估价。

只有需要估价且最终没有有效报价的记录才按零计入并累计「无法估价」条数。数量按当前工具、模型、日期、小时及下钻条件统计，覆盖所有匹配页。两期费用对比分别统计。极小的非零金额不会被归入任何零费用原因。CSV 仍保留原来的 25 列、精确金额和来源分项。

## 价格更新

更新价表时保持数据库格式 1。程序先按原始记录计算费用，再在同步时重建概览、会话和工作目录的小时汇总及单条费用排序范围。重算保留原有 Token、来源游标和日志中的有效金额。

## OpenAI

支持 `openai/`。普通写、延长写分别对应 30 分钟和 12 小时。GPT-6.3 Astra、GPT-6.2 Sol、GPT-6.1 Terra 和 GPT-6 Luna 已按 [OpenAI Standard 短上下文价](https://developers.openai.com/api/docs/pricing?context-length=short)核对。`codex-auto-review` 沿用[自动审查选项](usage.md#明细与费用)。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `gpt-6.3-astra`、`gpt-6.2-astra` | 8 | 40 | 0.4 | 10 | 20 |
| `gpt-6.2-sol`、`gpt-6.1-sol` | 2 | 10 | 0.1 | 2.5 | 5 |
| `gpt-6-astra` | 10 | 50 | 1 | 12.5 | 25 |
| `gpt-6.1-terra` | 1 | 5 | 0.05 | 1.25 | 2.5 |
| `gpt-6-luna` | 0.1 | 0.5 | 0.01 | 0.125 | 0.25 |
| `gpt-6-sol` | 2 | 10 | 0.2 | 2.5 | 5 |
| `gpt-5.6`、`gpt-5.6-sol` | 5 | 30 | 0.5 | 6.25 | 12.5 |
| `gpt-5.6-terra` | 2 | 12 | 0.2 | 2.5 | 5 |
| `gpt-5.6-luna` | 0.2 | 1.2 | 0.02 | 0.25 | 0.5 |
| `gpt-5.5` | 5 | 30 | 0.5 | — | — |
| `gpt-5.5-pro`、`gpt-5.4-pro` | 30 | 180 | — | — | — |
| `gpt-5.4` | 2.5 | 15 | 0.25 | — | — |
| `gpt-5.4-mini` | 0.75 | 4.5 | 0.075 | — | — |
| `gpt-5.4-nano` | 0.2 | 1.25 | 0.02 | — | — |
| `gpt-5.3-codex`、`gpt-5.2-codex`、`gpt-5.2` | 1.75 | 14 | 0.175 | — | — |
| `gpt-5.2-pro` | 21 | 168 | — | — | — |
| `gpt-5.1`、`gpt-5.1-codex`、`gpt-5.1-codex-max`、`gpt-5-codex`、`gpt-5` | 1.25 | 10 | 0.125 | — | — |
| `gpt-5-pro` | 15 | 120 | — | — | — |
| `gpt-5-mini`、`gpt-5.1-codex-mini` | 0.25 | 2 | 0.025 | — | — |
| `gpt-5-nano` | 0.05 | 0.4 | 0.005 | — | — |
| `gpt-4.1`、`o3` | 2 | 8 | 0.5 | — | — |
| `gpt-4.1-mini` | 0.4 | 1.6 | 0.1 | — | — |
| `gpt-4.1-nano` | 0.1 | 0.4 | 0.025 | — | — |
| `gpt-4o` | 2.5 | 10 | 1.25 | — | — |
| `gpt-4o-mini` | 0.15 | 0.6 | 0.075 | — | — |
| `o4-mini` | 1.1 | 4.4 | 0.275 | — | — |
| `codex-mini-latest` | 1.5 | 6 | 0.375 | — | — |

## Anthropic Claude

支持 `anthropic/`。普通写、延长写分别为 5 分钟和 1 小时。Opus 5.6 和 Sonnet 5.6 各自沿用上一版的五项费率，Haiku 5.5 采用不超过 10 万输入 Token 的档位。参见 [Claude 定价](https://platform.claude.com/docs/en/about-claude/pricing)和[模型 ID](https://platform.claude.com/docs/en/models/overview)。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `claude-fable-5-2`、`claude-mythos-5-2` | 8 | 40 | 0.2 | 10 | 16 |
| `claude-fable-5-1`、`claude-mythos-5-1` | 10 | 50 | 0.25 | 12.5 | 20 |
| `claude-fable-5`、`claude-mythos-5` | 10 | 50 | 1 | 12.5 | 20 |
| `claude-opus-5-6`、`claude-opus-5.6`、`claude-opus-5-5` | 4 | 20 | 0.2 | 5 | 8 |
| `claude-sonnet-5-6`、`claude-sonnet-5.6`、`claude-sonnet-5-5` | 2 | 10 | 0.1 | 2.5 | 4 |
| `claude-haiku-5-5` | 0.1 | 0.5 | 0.01 | 0.125 | 0.2 |
| `claude-opus-5`、`claude-opus-4-8`、`claude-opus-4-7`、`claude-opus-4-6`、`claude-opus-4-5` | 5 | 25 | 0.5 | 6.25 | 10 |
| `claude-opus-4-1`、`claude-opus-4` | 15 | 75 | 1.5 | 18.75 | 30 |
| `claude-sonnet-5` | 2 | 10 | 0.2 | 2.5 | 4 |
| `claude-sonnet-4-6`、`claude-sonnet-4-5`、`claude-sonnet-4` | 3 | 15 | 0.3 | 3.75 | 6 |
| `claude-haiku-4-5` | 1 | 5 | 0.1 | 1.25 | 2 |

## Google Gemini

支持 `google/`、`models/` 及 Antigravity 产生的部分显示名。Helium 的官方 ID 为 `gemini-helium`。Argon 已[转到 Carbon](https://aistudio.google.com/docs/deprecations#gemini-4-models)。旧 ID 按 [Google Cloud 列价](https://cloud.google.com/model-garden/pricing)保留，包含 Gemini 3.5 Flash 的独立参考价。

[Gemini API 价格](https://aistudio.google.com/docs/pricing)中 3.6、3.7、3.8 Flash 的折扣截至 2026-12-31。2027-01-01 起，输入、输出和读取价将分别为 1.5、7.5 和 0.15。Google 还预告了 [2027-01-12 起的 Gemini 4 缓存写入费](https://aistudio.google.com/docs/caching#gemini-4-caching-pricing-changes)。本版未提前套用这两项调整。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `gemini-4-carbon`、`gemini-carbon`、`gemini-4-argon`、`gemini-argon` | 4 | 20 | 0.2 | — | — |
| `gemini-4-neon`、`gemini-neon` | 3 | 15 | 0.15 | — | — |
| `gemini-helium`、`gemini-4-hydrogen`、`gemini-hydrogen` | 1.5 | 7.5 | 0.075 | — | — |
| `gemini-3.8-flash`、`gemini-3.7-flash`、`gemini-3.6-flash` | 0.75 | 3.75 | 0.075 | — | — |
| `gemini-3.5-flash` | 1.5 | 9 | 0.15 | — | — |
| `gemini-3.5-flash-lite` | 0.3 | 2.5 | 0.03 | — | — |
| `gemini-3.1-pro-preview`、`gemini-3.1-pro-preview-customtools` | 2 | 12 | 0.2 | — | — |
| `gemini-3.1-flash-lite` | 0.25 | 1.5 | 0.025 | — | — |
| `gemini-3-flash-preview` | 0.5 | 3 | 0.05 | — | — |
| `gemini-2.5-pro` | 1.25 | 10 | 0.125 | — | — |
| `gemini-2.5-flash` | 0.3 | 2.5 | 0.03 | — | — |
| `gemini-2.5-flash-lite` | 0.1 | 0.4 | 0.01 | — | — |

## Kimi

支持 `moonshotai/`、`moonshot/`。普通写、延长写分别为 5 分钟和 1 小时。K3.2 Flash 按[发布公告](https://www.kimi.ai/blog/kimi-k3-2-flash)估算，核对时[公开 API 尚未全面开放](https://platform.kimi.ai/docs/pricing/chat)。K3 和 K3.1 Pro Highspeed 已补齐一小时写价。另见 [K3 系列五项费率](https://www.kimi.ai/resources/model-api)及 [K2.7 Code 定价](https://www.kimi.ai/resources/kimi-k2-7-code-pricing)。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `kimi-k3.2-flash` | 0.3 | 1.2 | 0.006 | 0.3 | 0.6 |
| `kimi-k3.1-pro` | 2 | 10 | 0.2 | 2 | 4 |
| `kimi-k3.1-pro-highspeed` | 4 | 20 | 0.2 | 4 | 8 |
| `kimi-k3` | 3 | 15 | 0.3 | 3 | 6 |
| `kimi-k2.7-code` | 0.95 | 4 | 0.19 | — | — |
| `kimi-k2.7-code-highspeed` | 1.9 | 8 | 0.38 | — | — |
| `kimi-k2.6` | 0.95 | 4 | 0.16 | — | — |
| `kimi-k2.5` | 0.6 | 3 | 0.1 | — | — |

## DeepSeek

支持 `deepseek/`、`deepseek-ai/`。`deepseek-flash` 当前对应 [V4.1 Flash 1214](https://api-docs.deepseek.com/news/news261214/)。采用[高峰参考价](https://api-docs.deepseek.com/quick_start/pricing/)，未按节假日或时段折半。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `deepseek-flash`、`deepseek-v4.1-flash`、`deepseek-v4.1-flash-1214`、`deepseek-v4.1-flash-1017`、`deepseek-v4-flash`、`deepseek-v4-flash-vision-exp` | 0.3 | 1.2 | 0.006 | — | — |
| `deepseek-v4-pro`、`deepseek-v4-pro-0813` | 1.32 | 3.96 | 0.044 | — | — |

## 智谱 GLM

支持 `zai/`、`z-ai/`、`zhipuai/`。采用 [Z.AI 美元定价](https://docs.z.ai/guides/overview/pricing)。缓存存储费不作为写入 Token 单价。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `glm-5.4`、`glm-5.3`、`glm-5.2`、`glm-5.1` | 1.4 | 4.4 | 0.26 | — | — |
| `glm-5.3-flash` | 0.15 | 0.5 | 0.03 | — | — |
| `glm-5.3-flashx`、`glm-5.3-flashx-legal` | 0.37 | 1.25 | 0.075 | — | — |
| `glm-5` | 1 | 3.2 | 0.2 | — | — |
| `glm-4.7`、`glm-4.6`、`glm-4.5` | 0.6 | 2.2 | 0.11 | — | — |
| `glm-4.7-flashx` | 0.07 | 0.4 | 0.01 | — | — |
| `glm-4.5-air` | 0.2 | 1.1 | 0.03 | — | — |
| `glm-4.5-airx` | 1.1 | 4.5 | 0.22 | — | — |
| `glm-4.5-x` | 2.2 | 8.9 | 0.45 | — | — |

## MiniMax

支持 `minimax/`。M4 与 M4 Highspeed 分开计价，采用 [MiniMax 国际站普通托管价](https://platform.minimax.io/docs/pricing/overview)。旧 M2.7 和 M2.5 的参考价见 [OpenCode Console](https://opencode.ai/docs/console/models/#pricing)。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `minimax-m4` | 0.8 | 3.1 | 0.05 | — | — |
| `minimax-m4-highspeed` | 1.6 | 6.2 | 0.1 | — | — |
| `minimax-m3.1-flash` | 0.15 | 0.6 | 0.015 | — | — |
| `minimax-m3`、`minimax-m2.7`、`minimax-m2.5` | 0.3 | 1.2 | 0.06 | — | — |

## 阿里云 Qwen

支持 `qwen/`、`alibaba/`。采用[阿里云国际部署价格](https://www.alibabacloud.com/help/en/model-studio/model-pricing)。同时支持两种缓存时，按[隐式缓存命中价](https://www.alibabacloud.com/help/en/model-studio/model-routing)估算。仅支持显式缓存的 [Qwen3.6 Plus](https://docs.modelstudio.console.alibabacloud.com/en/model-studio/qwen3-6-plus) 和 [Qwen3.5 Plus](https://docs.modelstudio.console.alibabacloud.com/en/model-studio/qwen3-5-plus) 使用各自的显式读取价。

写入使用显式创建费率，Qwen4 按 [5 分钟和 1 小时规则](https://docs.modelstudio.console.alibabacloud.com/en/model-studio/explicit-cache-qwen4)分别估算。可对照 [Qwen4-35B-A3B](https://docs.modelstudio.console.alibabacloud.com/en/model-studio/qwen4-35b-a3b)、[Qwen3.8 Max](https://docs.modelstudio.console.alibabacloud.com/en/model-studio/qwen3-8-max)、[Qwen3.8 Flash](https://docs.modelstudio.console.alibabacloud.com/en/model-studio/qwen3-8-flash) 和 [Qwen3.7 Flash](https://docs.modelstudio.console.alibabacloud.com/en/model-studio/qwen3-7-flash)。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `qwen4-max` | 1.5 | 4.5 | 0.075 | 1.875 | 3 |
| `qwen4-35b-a3b` | 0.06 | 0.36 | 0.003 | 0.075 | 0.12 |
| `qwen3.8-max`、`qwen3.8-max-0902` | 2 | 6 | 0.25 | 2.5 | — |
| `qwen3.8-flash` | 0.15 | 0.47 | 0.016 | 0.2 | — |
| `qwen3.8-omni-flash` | 0.15 | 0.47 | 0.016 | — | — |
| `qwen3.7-max` | 2.5 | 7.5 | 0.5 | 3.125 | — |
| `qwen3.7-plus` | 0.4 | 1.6 | 0.08 | 0.5 | — |
| `qwen3.7-flash` | 0.03 | 0.13 | 0.006 | 0.038 | — |
| `qwen3.6-plus` | 0.5 | 3 | 0.05 | 0.625 | — |
| `qwen3.5-plus` | 0.4 | 2.4 | 0.04 | 0.5 | — |

## Grok

支持 `xai/`、`x-ai/`。采用 [Grok 标准短上下文价格](https://docs.grok.com/developers/pricing)，`grok-build-latest` 按[官方别名](https://docs.grok.com/developers/models/grok-4.5)归入 4.5。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `grok-4.7`、`grok-4.7-latest`、`grok-4.6`、`grok-4.6-latest` | 2 | 6 | 0.5 | — | — |
| `grok-4.5`、`grok-4.5-latest`、`grok-build-latest` | 2 | 6 | 0.3 | — | — |
| `grok-4.3`、`grok-4.3-latest` | 1.25 | 2.5 | 0.2 | — | — |

## 小米 MiMo

支持 `xiaomi/`、`xiaomi-mimo/`。采用[小米 MiMo 海外实时 API 价格](https://mimo.mi.com/platform/docs/en-US/pricing)，保留 [V2.5 系列](https://mimo.mi.com/docs/pricing)供历史估算。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `mimo-v2.6-pro`、`mimo-v2.5-pro` | 0.435 | 0.87 | 0.0036 | — | — |
| `mimo-v2.6-pro-ultraspeed` | 4.35 | 8.7 | 0.036 | — | — |
| `mimo-v2.6-flash`、`mimo-v2.5` | 0.14 | 0.28 | 0.0028 | — | — |

## Mistral

支持 `mistral/`、`mistralai/`。见 [Mistral API 价格](https://docs.mistral.ai/inference/pricing)及 [5 Nano 和 5 Flash 公测公告](https://docs.mistral.ai/resources/release-notes/2026-12-17-mistral-5-nano-and-flash-public-preview)。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `mistral-5-flash`、`mistral-5-0-flash` | 0.21 | 0.6 | 0.025 | — | — |
| `mistral-5-nano`、`mistral-5-0-nano` | 0.105 | 0.3 | 0.0125 | — | — |
| `mistral-large-4`、`mistral-large-4-0` | 0.7 | 2.1 | 0.07 | — | — |
| `mistral-small-4` | 0.15 | 0.6 | — | — | — |

## Meta Muse

支持 `meta/`。采用 [Meta Model API 标准价](https://dev.meta.ai/docs/pricing-rate-limits)，Ember 1.0 使用短上下文档。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `muse-ember-1.1` | 0.07 | 0.35 | 0.002 | — | — |
| `muse-ember-1.0` | 0.1 | 0.5 | 0.004 | — | — |
| `muse-spark-1.3`、`muse-spark-1.2`、`muse-spark-1.1` | 1.25 | 4.25 | 0.15 | — | — |
| `muse-wonder-1.0` | 4 | 20 | 0.2 | — | — |

## 腾讯混元

支持 `tencent/`。采用[腾讯云国际站新加坡区目录价](https://www.tencentcloud.com/document/product/1300/78937)。该页面列出的 Hy4 限时五折截至北京时间 2026-12-31。未确认渠道时仍按下表估算，参加活动的账单可能更低。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `hy4`、`hy4-preview` | 0.834 | 2.501 | 0.042 | — | — |
| `hy4-flash` | 0.07 | 0.281 | 0.003 | — | — |

## Amazon Ergo

[Amazon Bedrock](https://docs.aws.amazon.com/bedrock/latest/userguide/model-card-amazon-ergo-1-0.html) 的全球和美国跨区 ID 分开计价，写入期限为 30 分钟。`amazon-ergo-1.0` 按 [OpenCode 公布价](https://opencode.ai/docs/console/models/#pricing)列入。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `global.amazon.ergo-1.0` | 1 | 3 | 0.03 | 1.25 | — |
| `us.amazon.ergo-1.0`、`amazon-ergo-1.0` | 1.1 | 3.3 | 0.033 | 1.375 | — |

## OpenCode Console 专用渠道

下表使用 [OpenCode Console 价目](https://opencode.ai/docs/console/models/#pricing)。仅对这些 ID，在 OpenCode 日志明确给出 `providerID=opencode` 时补上 `opencode/` 前缀。其他渠道的同名模型不会因使用 OpenCode 自动套价。普通 `gpt-5.3-codex-spark` 仍不推算。

| 模型 ID | 新增输入 | 输出 | 缓存读 | 普通写 | 延长写 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `opencode/gpt-5.3-codex-spark` | 1.75 | 14 | 0.175 | — | — |
| `opencode/deepseek-v4.1-flash-fast` | 0.6 | 2.4 | 0.012 | — | — |
| `opencode/deepseek-v4.1-flash-ultra-fast` | 1.2 | 4.8 | 0.024 | — | — |
| `opencode/glm-5.3-fast` | 2.8 | 8.8 | 0.52 | — | — |
| `opencode/kimi-k3.1-pro-fast` | 4 | 20 | 0.4 | 4 | — |
| `opencode/grok-build-0.1` | 1 | 2 | 0.2 | — | — |
| `opencode/nemotron-3.5-super-vl` | 0.15 | 0.5 | 0.02 | — | — |

**零金额**　OpenCode 记录必须明确报告零金额，且渠道为 `opencode`、ID 在已核实的免费清单中，才按日志保留为零。包括 `deepseek-v4.1-flash-free`、`mimo-v2.6-flash-free`、`muse-ember-1.1-free` 等，完整清单见[适配器](../src/collect/native/opencode/message.rs)。名称仅以 `-free` 结尾或日志缺少金额都不足以判断免费。跨库补零须保留该免费型号，其他副本明确给出不相容渠道时按冲突处理，不跨渠道补零或拼接型号。同库双表仍优先使用 V2 金额，缺失时沿用相符的 V1 金额。
