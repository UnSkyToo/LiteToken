use crate::domain::{Source, Tokens};

// Rates are microdollars per million tokens. Multiplication by the token
// count produces units of 10^-12 USD, so reports only round when displayed.
pub const UNITS_PER_USD: u128 = 1_000_000_000_000;
const UNITS_PER_CENT: u128 = UNITS_PER_USD / 100;
pub const PRICE_TABLE_DATE: &str = "2026-12-27";
pub const CODEX_AUTO_REVIEW_MODEL: &str = "codex-auto-review";
pub const CODEX_AUTO_REVIEW_LUNA_MODEL: &str = "gpt-5.6-luna";

pub use crate::domain::{PriceBasis, Rates, UsagePrice};

mod catalog;
pub use catalog::model_rates;
pub(crate) use catalog::{
    model_provider_default, model_with_vendor, opencode_console_rates, provider_default,
};
use catalog::{published_rates, vendor_rates};

// Cache the rule, never a prior event's result. Missing or conflicting
// counts on one event must not affect the next event for the same model.
#[derive(Clone, Copy)]
struct PriceRule {
    basis: PriceBasis,
    rates: Option<Rates>,
}

impl PriceRule {
    fn new(source: &str, model: &str, luna: bool) -> Self {
        if source == Source::Codex.id() && model == CODEX_AUTO_REVIEW_MODEL {
            return Self {
                basis: if luna {
                    PriceBasis::ReviewLuna
                } else {
                    PriceBasis::ReviewZero
                },
                rates: if luna {
                    published_rates(CODEX_AUTO_REVIEW_LUNA_MODEL)
                } else {
                    None
                },
            };
        }
        Self {
            basis: PriceBasis::Reference,
            rates: model_rates(model).or_else(|| vendor_rates(model)),
        }
    }

    fn apply(self, model: &str, tokens: Tokens) -> UsagePrice {
        let priced = self
            .rates
            .and_then(|rates| rates.quote(tokens, || vendor_rates(model)));
        UsagePrice {
            basis: self.basis,
            amount: priced.map_or(0, |(amount, _)| amount),
            rates: priced.map(|(_, rates)| rates),
        }
    }
}

pub(crate) fn usage_price(
    source: &str,
    model: Option<&str>,
    tokens: Tokens,
    recorded: Option<u128>,
    codex_review_luna: bool,
) -> UsagePrice {
    if let Some(amount) = recorded {
        return UsagePrice {
            basis: PriceBasis::Recorded,
            amount,
            rates: None,
        };
    }
    let name = model.unwrap_or_default();
    PriceRule::new(source, name, codex_review_luna).apply(name, tokens)
}

#[derive(Default)]
pub(crate) struct PagePricing {
    review_luna: bool,
    source: String,
    model: String,
    rule: Option<PriceRule>,
}

impl PagePricing {
    pub(crate) fn new(review_luna: bool) -> Self {
        Self {
            review_luna,
            ..Self::default()
        }
    }

    pub(crate) fn price(
        &mut self,
        source: &str,
        model: Option<&str>,
        tokens: Tokens,
        recorded: Option<u128>,
    ) -> UsagePrice {
        if recorded.is_some() {
            return usage_price(source, model, tokens, recorded, self.review_luna);
        }
        let name = model.unwrap_or_default();
        if let Some(rule) = self.rule
            && self.source == source
            && self.model == name
        {
            return rule.apply(name, tokens);
        }
        let rule = PriceRule::new(source, name, self.review_luna);
        source.clone_into(&mut self.source);
        name.clone_into(&mut self.model);
        self.rule = Some(rule);
        rule.apply(name, tokens)
    }
}

impl Rates {
    // Only a missing rate can justify retrying with a different rate card.
    // Invalid counts and arithmetic overflow end the calculation immediately.
    fn quote(
        self,
        tokens: Tokens,
        fallback: impl FnOnce() -> Option<Self>,
    ) -> Option<(u128, Self)> {
        for rates in std::iter::once(self).chain(std::iter::once_with(fallback).flatten()) {
            let parts = rates.components(tokens)?;
            if parts.iter().any(|&(count, rate)| count > 0 && rate == 0) {
                continue;
            }
            let amount = parts
                .into_iter()
                .map(|(count, rate)| u128::from(count) * u128::from(rate))
                .try_fold(0u128, u128::checked_add)?;
            return Some((amount, rates));
        }
        None
    }

    /// (Token count, rate) for input, output, cache read, standard write, and extended write.
    pub fn components(self, tokens: Tokens) -> Option<[(u64, u64); 5]> {
        let input = tokens.input?;
        let output = tokens.output?;
        let read = match tokens.cache_read {
            Some(read) => read,
            None if input == 0 || self.cache_read == 0 => 0,
            None => return None,
        };
        // Older Codex logs omit writes. When only the write total is available,
        // apply the standard retention rate to the entire count.
        let extended = tokens.cache_write_extended.unwrap_or_default();
        let write = match tokens.cache_write {
            Some(write) => write,
            None if extended == 0 => 0,
            None => return None,
        };
        let uncached = input
            .checked_sub(read)
            .and_then(|remaining| remaining.checked_sub(write))?;
        let standard_write = write.checked_sub(extended)?;

        Some([
            (uncached, self.input),
            (output, self.output),
            (read, self.cache_read),
            (standard_write, self.cache_write),
            (extended, self.cache_write_extended),
        ])
    }
}

pub fn usd(amount: Option<u128>) -> String {
    let Some(amount) = amount else {
        return "—".to_owned();
    };
    if amount > 0 && amount < UNITS_PER_CENT {
        return "<$0.01".to_owned();
    }
    let cents = amount / UNITS_PER_CENT + u128::from(amount % UNITS_PER_CENT >= UNITS_PER_CENT / 2);
    let digits = (cents / 100).to_string();
    let mut display = String::with_capacity(digits.len() + digits.len() / 3 + 4);
    display.push('$');
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            display.push(',');
        }
        display.push(digit);
    }
    use std::fmt::Write;
    let _ = write!(display, ".{:02}", cents % 100);
    display
}

pub fn rate_label(rate: u64) -> String {
    let whole = rate / 1_000_000;
    let fraction = rate % 1_000_000;
    if fraction == 0 {
        format!("${whole}")
    } else {
        format!(
            "${whole}.{}",
            format!("{fraction:06}").trim_end_matches('0')
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Rates {
        fn estimate(self, tokens: Tokens) -> Option<u128> {
            self.quote(tokens, || None).map(|(amount, _)| amount)
        }
    }

    fn estimate_model(id: &str, tokens: Tokens) -> Option<u128> {
        model_rates(id)?.estimate(tokens)
    }

    #[test]
    fn published_table_matches_ids_and_all_five_display_rates() {
        let guide = include_str!("../docs/pricing.md");
        assert!(guide.contains(PRICE_TABLE_DATE));
        let mut ids = std::collections::BTreeSet::new();
        for row in guide.lines().filter(|s| s.starts_with("| `")) {
            let mut cells = row.trim_matches('|').split('|').map(str::trim);
            let names = cells.next().unwrap();
            let prices = cells.collect::<Vec<_>>();
            for name in names.split('、').map(|s| s.trim_matches('`')) {
                assert!(ids.insert(name), "duplicate ID: {name}");
                let rates = model_rates(name).unwrap_or_else(|| panic!("no rates for {name}"));
                let displayed = [
                    rates.input,
                    rates.output,
                    rates.cache_read,
                    rates.cache_write,
                    rates.cache_write_extended,
                ]
                .map(|rate| match rate {
                    0 => "—".to_owned(),
                    _ => rate_label(rate).trim_start_matches('$').to_owned(),
                });
                assert_eq!(prices, displayed, "{name}");
            }
        }
        assert!(guide.contains(&format!("{} 个标识", ids.len())));
    }

    #[test]
    fn recent_models_charge_reads_and_both_write_ttls_once() {
        // 700 new inputs, 100 outputs, 200 reads, 60 short and 40 extended writes.
        let usage = Tokens {
            input: Some(1_000),
            output: Some(100),
            cache_read: Some(200),
            cache_write: Some(100),
            cache_write_extended: Some(40),
            ..Tokens::default()
        };
        for (model, amount) in [
            ("anthropic/claude-opus-5-6", 5_460_000_000),
            ("claude-sonnet-5-6-20261218:high", 2_730_000_000),
            ("moonshotai/kimi-k3.2-flash", 373_200_000),
            ("moonshot/kimi-k3.1-pro-highspeed", 5_400_000_000),
            ("kimi-k3", 4_080_000_000),
            ("qwen/qwen4-max", 1_747_500_000),
            ("alibaba/qwen4-35b-a3b", 87_900_000),
        ] {
            assert_eq!(estimate_model(model, usage), Some(amount), "{model}");
        }
        assert_eq!(estimate_model("opencode/kimi-k3.1-pro-fast", usage), None);
    }

    #[test]
    fn mixed_case_ids_and_named_snapshots_use_their_own_rates() {
        let usage = Tokens {
            input: Some(1_000),
            output: Some(100),
            cache_read: Some(200),
            ..Tokens::default()
        };
        for (model, amount) in [
            ("models/gemini-helium-high", 1_965_000_000),
            ("gemini-carbon-max", 5_240_000_000),
            ("google/gemini-3.6-flash", 990_000_000),
            ("deepseek-ai/DeepSeek-V4.1-Flash-1214", 361_200_000),
            ("deepseek/DeepSeek-V4-Pro-0813", 1_460_800_000),
            ("z-ai/GLM-5.3-FlashX-Legal", 436_000_000),
            ("minimax/MiniMax-M4-Highspeed", 1_920_000_000),
            ("x-ai/grok-4.7", 2_300_000_000),
            ("xiaomi/mimo-v2.6-pro", 435_720_000),
            ("mistralai/mistral-5-nano", 116_500_000),
            ("meta/muse-ember-1.1", 91_400_000),
            ("tencent/hy4-flash", 84_700_000),
            ("opencode/deepseek-v4.1-flash-ultra-fast", 1_444_800_000),
        ] {
            assert_eq!(estimate_model(model, usage), Some(amount), "{model}");
        }
        for id in [
            "openai/claude-opus-5-6",
            "google/gemini-helium-preview",
            "gemini-3.8-flash-tts",
            "custom/deepseek-v4.1-flash-1214",
            "deepseek-v4.1-flash-1231",
            "deepseek/deepseek-v4.1-flash-fast",
            "minimax-m4-highspeed-free",
            "moonshot/kimi-k3.1-pro-fast",
            "opencode/unknown",
            "alibaba/glm-5.4",
        ] {
            assert_eq!(model_rates(id), None, "{id}");
        }
    }

    #[test]
    fn gpt_63_astra_uses_standard_rates_for_each_cache_component() {
        let usage = Tokens {
            input: Some(1_000_000),
            output: Some(100_000),
            cache_read: Some(200_000),
            cache_write: Some(100_000),
            cache_write_extended: Some(40_000),
            ..Tokens::default()
        };
        for model in ["gpt-6.3-astra", "openai/gpt-6.3-astra-xhigh"] {
            assert_eq!(
                model_rates(model).unwrap().components(usage),
                Some([
                    (700_000, 8_000_000),
                    (100_000, 40_000_000),
                    (200_000, 400_000),
                    (60_000, 10_000_000),
                    (40_000, 20_000_000),
                ])
            );
            assert_eq!(estimate_model(model, usage), Some(11_080_000_000_000));
        }
        assert!(model_rates("gpt-6.3-astra-fast").is_none());
        assert!(model_rates("gpt-6.3-sol").is_none());
    }

    #[test]
    fn prices_recent_text_models_with_published_standard_rates() {
        let usage = Tokens {
            input: Some(1_000_000),
            output: Some(1_000_000),
            cache_read: Some(500_000),
            ..Tokens::default()
        };
        for (model, amount) in [
            ("moonshotai/kimi-k3.1-pro", 11_100_000_000_000),
            ("moonshot/kimi-k3.1-pro-highspeed", 22_100_000_000_000),
            ("deepseek/deepseek-flash", 1_353_000_000_000),
            ("deepseek/deepseek-v4-flash-vision-exp", 1_353_000_000_000),
            ("google/gemini-3.5-flash-lite", 2_665_000_000_000),
            ("zai/glm-5.4", 5_230_000_000_000),
            ("zhipuai/glm-5.3-flash", 590_000_000_000),
            ("glm-5.3-flashx", 1_472_500_000_000),
            ("minimax/MiniMax-M4", 3_525_000_000_000),
            ("minimax-m3.1-flash", 682_500_000_000),
            ("MiniMax-M3", 1_380_000_000_000),
        ] {
            assert_eq!(estimate_model(model, usage), Some(amount), "{model}");
        }
        assert_eq!(
            estimate_model(
                "kimi-k3.1-pro",
                Tokens {
                    cache_write: Some(200_000),
                    cache_write_extended: Some(100_000),
                    ..usage
                }
            ),
            Some(11_300_000_000_000)
        );
        assert!(model_rates("custom/kimi-k3.1-pro").is_none());
    }

    #[test]
    fn cache_tokens_use_their_own_rates_without_counting_as_uncached_input() {
        let samples = [("gpt-6.2-sol", "$2.67"), ("claude-sonnet-4-6", "$4.04")];
        for (model, expected) in samples {
            let rate = model_rates(model).unwrap();
            let amount = rate.estimate(Tokens {
                input: Some(1_000_000),
                output: Some(100_000),
                cache_read: Some(200_000),
                cache_write: Some(100_000),
                ..Tokens::default()
            });
            assert_eq!(usd(amount), expected);
        }
    }

    #[test]
    fn uses_standard_retention_when_extended_writes_are_unspecified() {
        let usage = Tokens {
            input: Some(1_000_000),
            output: Some(100_000),
            cache_read: Some(200_000),
            cache_write: Some(100_000),
            cache_write_extended: Some(40_000),
            ..Tokens::default()
        };
        assert_eq!(
            estimate_model("gpt-6.2-sol", usage),
            Some(2_770_000_000_000)
        );
        assert_eq!(
            estimate_model("claude-fable-5-2", usage),
            Some(10_880_000_000_000)
        );
        assert_eq!(
            model_rates("claude-fable-5-2").unwrap().components(usage),
            Some([
                (700_000, 8_000_000),
                (100_000, 40_000_000),
                (200_000, 200_000),
                (60_000, 10_000_000),
                (40_000, 16_000_000),
            ])
        );
        assert_eq!(
            estimate_model(
                "claude-fable-5-2",
                Tokens {
                    cache_write_extended: None,
                    ..usage
                }
            ),
            Some(10_640_000_000_000)
        );
    }

    #[test]
    fn normalizes_documented_aliases_without_pricing_unverified_variants() {
        let sol = model_rates("gpt-5.6-sol").unwrap();
        assert_eq!(sol.input, 5_000_000);
        assert_eq!(sol.output, 30_000_000);
        assert_eq!(sol.cache_read, 500_000);
        assert_eq!(sol.cache_write, 6_250_000);
        assert_eq!(sol.cache_write_extended, 12_500_000);
        for alias in [
            "gpt-5.6",
            "openai/gpt-5.6-sol-xhigh",
            "openai/gpt-5.6-sol-2026-07-09:medium",
        ] {
            assert_eq!(model_rates(alias), Some(sol), "{alias}");
        }
        assert_eq!(
            model_rates("gpt-5.1-codex-max"),
            model_rates("gpt-5.1-codex")
        );
        assert_ne!(model_rates("gpt-5.4-pro"), model_rates("gpt-5.4"));
        for unknown in [
            "codex-auto-review",
            "gpt-5.3-codex-spark",
            "gpt-5.3-codex-spark:xhigh",
            "gpt-5.6-sol-preview",
            "gpt-5.6-sol-2026-02-30",
            "anthropic/gpt-5.6-sol",
        ] {
            assert_eq!(model_rates(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn prices_kimi_k3_and_deepseek_v4_pro_at_documented_reference_rates() {
        let sample = Tokens {
            input: Some(1_000_000),
            output: Some(1_000_000),
            cache_read: Some(500_000),
            ..Tokens::default()
        };
        assert_eq!(usd(estimate_model("moonshotai/kimi-k3", sample)), "$16.65");
        assert_eq!(
            estimate_model("deepseek/deepseek-v4-pro", sample),
            Some(4_642_000_000_000)
        );
        assert!(model_rates("custom/kimi-k3").is_none());
    }

    #[test]
    fn exact_rates_check_snapshot_names_and_cache_counts() {
        assert_eq!(model_rates("gpt-5.4-2026-03-05"), model_rates("gpt-5.4"));
        assert_eq!(
            model_rates("anthropic/claude-haiku-4-5-20251001"),
            model_rates("claude-haiku-4-5")
        );
        assert!(model_rates("gpt-5.4-proxy").is_none());
        let rate = model_rates("gpt-6.2-sol").unwrap();
        let sample = Tokens {
            input: Some(100),
            output: Some(3),
            ..Tokens::default()
        };
        assert!(rate.estimate(sample).is_none());
        assert!(
            rate.estimate(Tokens {
                cache_read: Some(101),
                ..sample
            })
            .is_none()
        );
        assert_eq!(
            usd(rate.estimate(Tokens {
                cache_read: Some(10),
                ..sample
            })),
            "<$0.01"
        );
    }

    #[test]
    fn vendor_models_have_rates_and_unknown_usage_stays_distinct_from_an_unlisted_id() {
        let usage = Tokens {
            input: Some(1_000_000),
            cache_read: Some(0),
            output: Some(0),
            ..Default::default()
        };
        for provider in [
            "openai",
            "anthropic",
            "google",
            "moonshotai",
            "deepseek",
            "zai",
            "minimax",
            "qwen",
            "xai",
            "xiaomi",
            "mistral",
            "meta",
            "tencent",
            "amazon",
        ] {
            let id = provider_default(provider).unwrap();
            assert!(estimate_model(id, usage).unwrap() > 0, "{id}");
        }
        assert_eq!(provider_default(" OpenAI "), Some("gpt-5.6-luna"));
        assert_eq!(
            estimate_model(provider_default("openai").unwrap(), usage),
            Some(200_000_000_000)
        );
        assert_eq!(provider_default("openai-proxy"), None);
        assert_eq!(provider_default("opencode"), None);
        for review in [false, true] {
            let mut page = PagePricing::new(review);
            for model in [None, Some(""), None] {
                let price = page.price("codex", model, usage, None);
                assert_eq!(price.amount, 0);
                assert!(price.rates.is_none());
                assert!(!price.basis.is_review());
                assert_eq!(page.price("codex", model, usage, Some(55)).amount, 55);
            }
            assert_eq!(
                page.price("codex", Some("other-model"), usage, None).amount,
                0
            );
        }
    }

    #[test]
    fn exact_zero_reasons_follow_the_selected_rule_and_quote() {
        use crate::domain::ZeroReason::*;
        let zero = Tokens {
            input: Some(0),
            output: Some(0),
            ..Default::default()
        };
        let one = Tokens {
            input: Some(1),
            cache_read: Some(0),
            ..zero
        };
        let model = "gpt-5.4";
        let review = CODEX_AUTO_REVIEW_MODEL;
        for (id, tokens, logged, luna, reason, amount) in [
            (review, one, Some(0), false, Some(Logged), 0),
            (model, zero, None, false, Some(Quoted), 0),
            (review, zero, None, true, Some(Quoted), 0),
            (review, one, None, false, Some(ReviewPolicy), 0),
            (
                review,
                Tokens::default(),
                None,
                true,
                Some(EstimateFailed),
                0,
            ),
            ("unlisted", zero, None, false, Some(EstimateFailed), 0),
            (
                model,
                Tokens::default(),
                None,
                false,
                Some(EstimateFailed),
                0,
            ),
            ("OpenAI/new", one, None, false, None, 200_000),
            (model, one, Some(1), false, None, 1),
        ] {
            let price = usage_price("codex", Some(id), tokens, logged, luna);
            assert_eq!(
                (price.zero_reason(), price.amount),
                (reason, amount),
                "{id}"
            );
            assert_eq!(
                PagePricing::new(luna).price("codex", Some(id), tokens, logged),
                price
            );
        }
    }

    #[test]
    fn effective_costs_use_vendor_defaults_then_zero_and_never_cache_a_row_failure() {
        let tokens = Tokens {
            input: Some(1_000_000),
            output: Some(0),
            cache_read: Some(0),
            ..Default::default()
        };
        let mut page = PagePricing::new(false);
        for (id, amount) in [
            ("OpenAI/unlisted", 200_000_000_000),
            ("gpt-future", 200_000_000_000),
            ("claude-new", 100_000_000_000),
            ("google/gemini-next", 300_000_000_000),
            ("proxy/gpt-future", 0),
            ("custom-model", 0),
            ("gpt-5.4", 2_500_000_000_000),
        ] {
            let price = |counts| usage_price("codex", Some(id), counts, None, false);
            let invalid = Tokens {
                cache_read: Some(1_000_001),
                ..tokens
            };
            for counts in [Tokens::default(), tokens, invalid, tokens] {
                let cached = page.price("codex", Some(id), counts, None);
                assert_eq!(cached, price(counts));
                assert_eq!(
                    cached.amount,
                    if counts == tokens { amount } else { 0 },
                    "{id}"
                );
                if counts != tokens {
                    assert!(cached.rates.is_none());
                }
            }
            assert_eq!(page.price("codex", Some(id), tokens, Some(907)).amount, 907);
        }
        // The exact GPT-5.4 reference lacks a cache write price. Use the
        // entire Luna rate card for that row, then return to the exact rate.
        let writes = Tokens {
            cache_write: Some(1_000_000),
            ..tokens
        };
        let price = page.price("codex", Some("gpt-5.4"), writes, None);
        assert_eq!(price.amount, 250_000_000_000);
        assert_eq!(price.rates, model_rates("gpt-5.6-luna"));
        assert_eq!(
            page.price("codex", Some("gpt-5.4"), tokens, None).amount,
            2_500_000_000_000
        );
    }

    #[test]
    fn exact_rates_reject_missing_or_inconsistent_inputs_and_overflow() {
        let usage = Tokens {
            input: Some(20),
            output: Some(10),
            cache_read: Some(2),
            cache_write: Some(9),
            cache_write_extended: Some(2),
            ..Tokens::default()
        };
        assert_eq!(estimate_model("custom-model", usage), None);
        assert_eq!(estimate_model("gpt-5.5", usage), None);
        let rates = model_rates("gpt-6.2-sol").unwrap();
        assert_eq!(
            rates.estimate(Tokens {
                cache_read: None,
                ..usage
            }),
            None
        );
        assert_eq!(
            rates.estimate(Tokens {
                cache_write: None,
                ..usage
            }),
            None
        );
        assert_eq!(
            rates.estimate(Tokens {
                cache_write_extended: Some(10),
                ..usage
            }),
            None
        );
        assert_eq!(
            rates.estimate(Tokens {
                cache_read: Some(12),
                ..usage
            }),
            None
        );
        let extreme = Rates {
            input: u64::MAX,
            output: u64::MAX,
            ..rates
        };
        assert_eq!(
            extreme.estimate(Tokens {
                input: Some(u64::MAX),
                output: Some(u64::MAX),
                cache_read: Some(0),
                ..Tokens::default()
            }),
            None
        );
    }

    #[test]
    fn keeps_cent_rounding_and_rate_precision() {
        assert_eq!(usd(Some(0)), "$0.00");
        assert_eq!(usd(Some(1_245_675 * UNITS_PER_CENT)), "$12,456.75");
        assert_eq!(rate_label(75_000), "$0.075");
        assert_eq!(rate_label(10_000_000), "$10");
    }
}
