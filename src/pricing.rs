use crate::domain::{Source, Tokens};

// Rates are microdollars per million tokens. Multiplication by the token
// count produces units of 10^-12 USD, so reports only round when displayed.
pub const UNITS_PER_USD: u128 = 1_000_000_000_000;
const UNITS_PER_CENT: u128 = UNITS_PER_USD / 100;
pub const PRICE_TABLE_DATE: &str = "2026-12-12";
pub const CODEX_AUTO_REVIEW_MODEL: &str = "codex-auto-review";
pub const CODEX_AUTO_REVIEW_LUNA_MODEL: &str = "gpt-5.6-luna";

pub use crate::domain::{PriceBasis, PriceError, Rates, UsagePrice};

pub(crate) fn usage_price(
    source: &str,
    model: Option<&str>,
    tokens: Tokens,
    recorded: Option<u128>,
    codex_review_luna: bool,
) -> UsagePrice {
    if let Some(recorded) = recorded {
        return UsagePrice {
            basis: PriceBasis::Recorded,
            amount: Ok(recorded),
            rates: None,
        };
    }
    let is_review = source == Source::Codex.id() && model == Some(CODEX_AUTO_REVIEW_MODEL);
    if is_review && !codex_review_luna {
        return UsagePrice {
            basis: PriceBasis::ReviewZero,
            amount: Ok(0),
            rates: None,
        };
    }
    let (basis, model) = if is_review {
        (PriceBasis::ReviewLuna, Some(CODEX_AUTO_REVIEW_LUNA_MODEL))
    } else {
        (PriceBasis::Reference, model)
    };
    let rates = model.and_then(model_rates);
    let amount = rates
        .ok_or(PriceError::UnknownModel)
        .and_then(|rates| rates.estimate_checked(tokens));
    UsagePrice {
        basis,
        amount,
        rates,
    }
}

// Only retain one model's pricing rule per query, even on logs with unique
// model names. Recorded amounts always override the model and review policy.
#[derive(Default)]
pub(crate) struct PagePricing {
    review_luna: bool,
    source: String,
    model: String,
    rule: Option<UsagePrice>,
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
        if let Some(mut rule) = self.rule
            && self.source == source
            && self.model == name
        {
            // With no rates, usage_price returns a fixed zero or unknown
            // model. Every other rule must check the current row's counts.
            if let Some(rates) = rule.rates {
                rule.amount = rates.estimate_checked(tokens);
            }
            return rule;
        }
        let price = usage_price(source, model, tokens, None, self.review_luna);
        source.clone_into(&mut self.source);
        name.clone_into(&mut self.model);
        self.rule = Some(price);
        price
    }
}

impl Rates {
    pub fn estimate(self, tokens: Tokens) -> Option<u128> {
        self.estimate_checked(tokens).ok()
    }

    pub fn estimate_checked(self, tokens: Tokens) -> Result<u128, PriceError> {
        self.components(tokens)?
            .into_iter()
            .map(|(count, rate)| u128::from(count) * u128::from(rate))
            .try_fold(0u128, u128::checked_add)
            .ok_or(PriceError::InvalidCounts)
    }

    /// (Token count, rate) for input, output, cache read, standard write, and extended write.
    pub fn components(self, tokens: Tokens) -> Result<[(u64, u64); 5], PriceError> {
        let input = tokens.input.ok_or(PriceError::MissingCounts)?;
        let output = tokens.output.ok_or(PriceError::MissingCounts)?;
        let read = match tokens.cache_read {
            Some(read) => read,
            None if input == 0 || self.cache_read == 0 => 0,
            None => return Err(PriceError::MissingCounts),
        };
        // Older Codex logs omit writes. When only the write total is available,
        // apply the standard retention rate to the entire count.
        let extended = tokens.cache_write_extended.unwrap_or_default();
        let write = match tokens.cache_write {
            Some(write) => write,
            None if extended == 0 => 0,
            None => return Err(PriceError::MissingCounts),
        };
        let uncached = input
            .checked_sub(read)
            .and_then(|remaining| remaining.checked_sub(write))
            .ok_or(PriceError::InvalidCounts)?;
        let standard_write = write
            .checked_sub(extended)
            .ok_or(PriceError::InvalidCounts)?;

        let components = [
            (uncached, self.input),
            (output, self.output),
            (read, self.cache_read),
            (standard_write, self.cache_write),
            (extended, self.cache_write_extended),
        ];
        if components
            .iter()
            .any(|&(count, rate)| count > 0 && rate == 0)
        {
            return Err(PriceError::MissingRate);
        }
        Ok(components)
    }
}

pub fn estimate_model(model: Option<&str>, tokens: Tokens) -> Result<u128, PriceError> {
    model
        .and_then(model_rates)
        .ok_or(PriceError::UnknownModel)?
        .estimate_checked(tokens)
}

pub fn model_rates(model: &str) -> Option<Rates> {
    let model = model.trim();
    let model = match model.split_once('/') {
        Some(("openai", id)) if id.starts_with("gpt-") => id,
        Some(("anthropic", id)) if id.starts_with("claude-") => id,
        Some(("google" | "models", id)) if id.starts_with("gemini-") => id,
        Some(("moonshotai" | "moonshot", id)) if id.starts_with("kimi-") => id,
        Some(("deepseek", id)) if id.starts_with("deepseek-") => id,
        Some(("zai" | "zhipuai", id)) if id.starts_with("glm-") => id,
        Some(("minimax", id)) if id.starts_with("MiniMax-") || id.starts_with("minimax-") => id,
        Some(_) => return None,
        None => model,
    };
    published_rates(without_snapshot_date(model)).or_else(|| {
        let base = without_reasoning_effort(model)?;
        published_rates(without_snapshot_date(base))
    })
}

// Published standard short-context text API rates. The two write columns
// correspond to 30 min / 12 h for GPT and 5 min / 1 h for Claude and Kimi.
fn published_rates(model: &str) -> Option<Rates> {
    let (input, output, cache_read, cache_write, cache_write_extended) = match model {
        "gpt-6.3-astra" | "gpt-6.2-astra" => {
            (8_000_000, 40_000_000, 400_000, 10_000_000, 20_000_000)
        }
        "gpt-6.2-sol" | "gpt-6.1-sol" => (2_000_000, 10_000_000, 100_000, 2_500_000, 5_000_000),
        "gpt-6-astra" => (10_000_000, 50_000_000, 1_000_000, 12_500_000, 25_000_000),
        "gpt-6.1-terra" => (1_000_000, 5_000_000, 50_000, 1_250_000, 2_500_000),
        "gpt-6-luna" => (100_000, 500_000, 10_000, 125_000, 250_000),
        "gpt-6-sol" => (2_000_000, 10_000_000, 200_000, 2_500_000, 5_000_000),
        "gpt-5.6" | "gpt-5.6-sol" => (5_000_000, 30_000_000, 500_000, 6_250_000, 12_500_000),
        "gpt-5.6-terra" => (2_000_000, 12_000_000, 200_000, 2_500_000, 5_000_000),
        CODEX_AUTO_REVIEW_LUNA_MODEL => (200_000, 1_200_000, 20_000, 250_000, 500_000),
        "gpt-5.5" => (5_000_000, 30_000_000, 500_000, 0, 0),
        "gpt-5.5-pro" | "gpt-5.4-pro" => (30_000_000, 180_000_000, 0, 0, 0),
        "gpt-5.4" => (2_500_000, 15_000_000, 250_000, 0, 0),
        "gpt-5.4-mini" => (750_000, 4_500_000, 75_000, 0, 0),
        "gpt-5.4-nano" => (200_000, 1_250_000, 20_000, 0, 0),
        "gpt-5.3-codex" | "gpt-5.2-codex" | "gpt-5.2" => (1_750_000, 14_000_000, 175_000, 0, 0),
        "gpt-5.2-pro" => (21_000_000, 168_000_000, 0, 0, 0),
        "gpt-5.1" | "gpt-5.1-codex" | "gpt-5.1-codex-max" | "gpt-5-codex" | "gpt-5" => {
            (1_250_000, 10_000_000, 125_000, 0, 0)
        }
        "gpt-5-pro" => (15_000_000, 120_000_000, 0, 0, 0),
        "gpt-5-mini" | "gpt-5.1-codex-mini" => (250_000, 2_000_000, 25_000, 0, 0),
        "gpt-5-nano" => (50_000, 400_000, 5_000, 0, 0),
        "gemini-4-carbon" | "gemini-4-argon" => (4_000_000, 20_000_000, 200_000, 0, 0),
        "gemini-4-neon" => (3_000_000, 15_000_000, 150_000, 0, 0),
        "gemini-4-hydrogen" => (1_500_000, 7_500_000, 75_000, 0, 0),
        "gemini-3.8-flash" => (750_000, 3_750_000, 75_000, 0, 0),
        "gemini-3.5-flash-lite" => (300_000, 2_500_000, 30_000, 0, 0),
        "gemini-3.1-pro-preview" => (2_000_000, 12_000_000, 200_000, 0, 0),
        "gemini-2.5-flash-lite" => (100_000, 400_000, 10_000, 0, 0),
        "kimi-k3.1-pro" => (2_000_000, 10_000_000, 200_000, 2_000_000, 4_000_000),
        "kimi-k3.1-pro-highspeed" => (4_000_000, 20_000_000, 200_000, 4_000_000, 0),
        "kimi-k3" => (3_000_000, 15_000_000, 300_000, 3_000_000, 0),
        // DeepSeek reference rates use the published peak tier.
        "deepseek-flash"
        | "deepseek-v4.1-flash"
        | "deepseek-v4.1-flash-1017"
        | "deepseek-v4-flash"
        | "deepseek-v4-flash-vision-exp" => (300_000, 1_200_000, 6_000, 0, 0),
        "deepseek-v4-pro" => (1_320_000, 3_960_000, 44_000, 0, 0),
        "glm-5.4" | "glm-5.3" | "glm-5.2" | "glm-5.1" => (1_400_000, 4_400_000, 260_000, 0, 0),
        "glm-5.3-flash" => (150_000, 500_000, 30_000, 0, 0),
        "glm-5.3-flashx" => (370_000, 1_250_000, 75_000, 0, 0),
        "MiniMax-M4" | "minimax-m4" => (800_000, 3_100_000, 50_000, 0, 0),
        "MiniMax-M3.1-Flash" | "minimax-m3.1-flash" => (150_000, 600_000, 15_000, 0, 0),
        "MiniMax-M3" | "minimax-m3" => (300_000, 1_200_000, 60_000, 0, 0),
        "claude-fable-5-2" | "claude-mythos-5-2" => {
            (8_000_000, 40_000_000, 200_000, 10_000_000, 16_000_000)
        }
        "claude-fable-5-1" | "claude-mythos-5-1" => {
            (10_000_000, 50_000_000, 250_000, 12_500_000, 20_000_000)
        }
        "claude-fable-5" | "claude-mythos-5" => {
            (10_000_000, 50_000_000, 1_000_000, 12_500_000, 20_000_000)
        }
        "claude-opus-5-5" => (4_000_000, 20_000_000, 200_000, 5_000_000, 8_000_000),
        "claude-sonnet-5-5" => (2_000_000, 10_000_000, 100_000, 2_500_000, 4_000_000),
        "claude-haiku-5-5" => (100_000, 500_000, 10_000, 125_000, 200_000),
        "claude-opus-5" | "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6"
        | "claude-opus-4-5" => (5_000_000, 25_000_000, 500_000, 6_250_000, 10_000_000),
        "claude-opus-4-1" | "claude-opus-4" => {
            (15_000_000, 75_000_000, 1_500_000, 18_750_000, 30_000_000)
        }
        "claude-sonnet-5" => (2_000_000, 10_000_000, 200_000, 2_500_000, 4_000_000),
        "claude-sonnet-4-6" | "claude-sonnet-4-5" | "claude-sonnet-4" => {
            (3_000_000, 15_000_000, 300_000, 3_750_000, 6_000_000)
        }
        "claude-haiku-4-5" => (1_000_000, 5_000_000, 100_000, 1_250_000, 2_000_000),
        _ => return None,
    };
    Some(Rates {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_extended,
    })
}

fn without_reasoning_effort(model: &str) -> Option<&str> {
    let (base, effort) = model.rsplit_once([':', '@']).or_else(|| {
        if model.starts_with("gpt-") || model.starts_with("gemini-") {
            model.rsplit_once('-')
        } else {
            None
        }
    })?;
    matches!(
        effort,
        "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
    )
    .then_some(base)
}

fn without_snapshot_date(model: &str) -> &str {
    for (length, format) in [(8, "%Y%m%d"), (10, "%Y-%m-%d")] {
        let Some(split) = model.len().checked_sub(length) else {
            continue;
        };
        if let Some((base, suffix)) = model.split_at_checked(split)
            && let Some(base) = base.strip_suffix('-')
            && suffix.starts_with("20")
            && chrono::NaiveDate::parse_from_str(suffix, format).is_ok()
        {
            return base;
        }
    }
    model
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
                Ok([
                    (700_000, 8_000_000),
                    (100_000, 40_000_000),
                    (200_000, 400_000),
                    (60_000, 10_000_000),
                    (40_000, 20_000_000),
                ])
            );
            assert_eq!(estimate_model(Some(model), usage), Ok(11_080_000_000_000));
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
            assert_eq!(estimate_model(Some(model), usage), Ok(amount), "{model}");
        }
        assert_eq!(
            estimate_model(
                Some("kimi-k3.1-pro"),
                Tokens {
                    cache_write: Some(200_000),
                    cache_write_extended: Some(100_000),
                    ..usage
                }
            ),
            Ok(11_300_000_000_000)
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
    fn uses_explicit_extended_writes_and_standard_retention_for_legacy_counts() {
        let usage = Tokens {
            input: Some(1_000_000),
            output: Some(100_000),
            cache_read: Some(200_000),
            cache_write: Some(100_000),
            cache_write_extended: Some(40_000),
            ..Tokens::default()
        };
        assert_eq!(
            estimate_model(Some("gpt-6.2-sol"), usage),
            Ok(2_770_000_000_000)
        );
        assert_eq!(
            estimate_model(Some("claude-fable-5-2"), usage),
            Ok(10_880_000_000_000)
        );
        assert_eq!(
            model_rates("claude-fable-5-2").unwrap().components(usage),
            Ok([
                (700_000, 8_000_000),
                (100_000, 40_000_000),
                (200_000, 200_000),
                (60_000, 10_000_000),
                (40_000, 16_000_000),
            ])
        );
        assert_eq!(
            estimate_model(
                Some("claude-fable-5-2"),
                Tokens {
                    cache_write_extended: None,
                    ..usage
                }
            ),
            Ok(10_640_000_000_000)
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
        assert_eq!(
            usd(estimate_model(Some("moonshotai/kimi-k3"), sample).ok()),
            "$16.65"
        );
        assert_eq!(
            estimate_model(Some("deepseek/deepseek-v4-pro"), sample),
            Ok(4_642_000_000_000)
        );
        assert!(model_rates("custom/kimi-k3").is_none());
    }

    #[test]
    fn recognizes_released_snapshots_and_leaves_unknown_models_or_counts_unpriced() {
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
    fn distinguishes_unpriced_records_and_checks_for_overflow() {
        let usage = Tokens {
            input: Some(20),
            output: Some(10),
            cache_read: Some(2),
            cache_write: Some(9),
            cache_write_extended: Some(2),
            ..Tokens::default()
        };
        assert_eq!(estimate_model(None, usage), Err(PriceError::UnknownModel));
        assert_eq!(
            estimate_model(Some("gpt-5.5"), usage),
            Err(PriceError::MissingRate)
        );
        let rates = model_rates("gpt-6.2-sol").unwrap();
        assert_eq!(
            rates.estimate_checked(Tokens {
                cache_read: None,
                ..usage
            }),
            Err(PriceError::MissingCounts)
        );
        assert_eq!(
            rates.estimate_checked(Tokens {
                cache_write: None,
                ..usage
            }),
            Err(PriceError::MissingCounts)
        );
        assert_eq!(
            rates.estimate_checked(Tokens {
                cache_write_extended: Some(10),
                ..usage
            }),
            Err(PriceError::InvalidCounts)
        );
        assert_eq!(
            rates.estimate_checked(Tokens {
                cache_read: Some(12),
                ..usage
            }),
            Err(PriceError::InvalidCounts)
        );
        let extreme = Rates {
            input: u64::MAX,
            output: u64::MAX,
            ..rates
        };
        assert_eq!(
            extreme.estimate_checked(Tokens {
                input: Some(u64::MAX),
                output: Some(u64::MAX),
                cache_read: Some(0),
                ..Tokens::default()
            }),
            Err(PriceError::InvalidCounts)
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
