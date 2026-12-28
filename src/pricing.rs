use crate::domain::{Source, Tokens};

// Rates are microdollars per million tokens. Multiplication by the token
// count produces units of 10^-12 USD, so reports only round when displayed.
pub const UNITS_PER_USD: u128 = 1_000_000_000_000;
const UNITS_PER_CENT: u128 = UNITS_PER_USD / 100;
pub const PRICE_TABLE_DATE: &str = "2026-12-27";
pub const CODEX_AUTO_REVIEW_MODEL: &str = "codex-auto-review";
pub const CODEX_AUTO_REVIEW_LUNA_MODEL: &str = "gpt-5.6-luna";

pub use crate::domain::{PriceBasis, Rates, UsagePrice};

// A tool may use multiple vendors. Only an explicit provider ID can supply
// a missing model, and never replace an actual model or a logged amount.
pub(crate) fn provider_default(provider: &str) -> Option<&'static str> {
    match provider.trim().to_ascii_lowercase().as_str() {
        "openai" => Some("gpt-5.6-luna"),
        "anthropic" => Some("claude-haiku-5-5"),
        "google" | "google-ai" | "gemini" => Some("gemini-3.5-flash-lite"),
        "moonshotai" | "moonshot" => Some("kimi-k3.2-flash"),
        "deepseek" | "deepseek-ai" => Some("deepseek-v4.1-flash"),
        "zai" | "z-ai" | "zhipuai" => Some("glm-4.7-flashx"),
        "minimax" => Some("minimax-m3"),
        "qwen" | "alibaba" => Some("qwen4-35b-a3b"),
        "xai" | "x-ai" => Some("grok-4.3"),
        "xiaomi" | "xiaomi-mimo" => Some("mimo-v2.6-flash"),
        "mistral" | "mistralai" => Some("mistral-5-nano"),
        "meta" => Some("muse-ember-1.0"),
        "tencent" => Some("hy4-flash"),
        "amazon" => Some("global.amazon.ergo-1.0"),
        _ => None,
    }
}

// An explicit vendor namespace wins over any family-like name behind a
// gateway. Never use the logging tool alone to infer a model vendor.
fn vendor_namespace(id: &str) -> Option<&str> {
    let id = id.strip_prefix("opencode/").unwrap_or(id);
    let vendor = if let Some((namespace, id)) = id.split_once('/') {
        match namespace {
            "models" if id.starts_with("gemini-") => "google",
            name => name,
        }
    } else {
        match id.split('-').next()? {
            "gpt" | "o1" | "o3" | "o4" => "openai",
            "claude" => "anthropic",
            "gemini" => "google",
            "kimi" => "moonshot",
            "deepseek" => "deepseek",
            "glm" => "zai",
            "minimax" => "minimax",
            "grok" => "xai",
            "mimo" => "xiaomi",
            "mistral" => "mistral",
            "muse" => "meta",
            "hy4" => "tencent",
            name if name.starts_with("qwen") => "qwen",
            "amazon" | "us.amazon.ergo" | "global.amazon.ergo" => "amazon",
            _ => return None,
        }
    };
    Some(vendor)
}

fn vendor_rates(model: &str) -> Option<Rates> {
    let lower = model.trim().to_ascii_lowercase();
    published_rates(provider_default(vendor_namespace(&lower)?)?)
}

// The event table stores a model ID, not a provider column. Keep the vendor
// on an opaque, unlisted ID only when losing it would lose the fallback rate.
pub(crate) fn model_with_vendor(model: Option<&str>, fallback: Option<&str>) -> Option<String> {
    let Some(id) = model else {
        return fallback.map(str::to_owned);
    };
    if let Some(vendor) = fallback.and_then(vendor_namespace)
        && id != CODEX_AUTO_REVIEW_MODEL
        && !id.contains('/')
        && vendor_namespace(id).is_none()
        && model_rates(id).is_none()
        && vendor_rates(id).is_none()
    {
        return Some(format!("{vendor}/{id}"));
    }
    Some(id.to_owned())
}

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

pub fn model_rates(model: &str) -> Option<Rates> {
    let model = model.trim();
    // Some providers publish mixed-case IDs (MiniMax-M4, DeepSeek-V4.1-Flash,
    // GLM-5.3-FlashX). Keep the original ID for grouping and export.
    let lowercase;
    let model = if model.bytes().any(|byte| byte.is_ascii_uppercase()) {
        lowercase = model.to_ascii_lowercase();
        lowercase.as_str()
    } else {
        model
    };
    let model = match model.split_once('/') {
        // A provider's Fast offering need not be the model vendor's
        // Highspeed offering. Keep the namespace for Console-only prices.
        Some(("opencode", id)) => return opencode_console_rates(id),
        Some(("openai", id))
            if id.starts_with("gpt-")
                || id.starts_with("o3")
                || id.starts_with("o4-")
                || id.starts_with("codex-") =>
        {
            id
        }
        Some(("anthropic", id)) if id.starts_with("claude-") => id,
        Some(("google" | "models", id)) if id.starts_with("gemini-") => id,
        Some(("moonshotai" | "moonshot", id)) if id.starts_with("kimi-") => id,
        Some(("deepseek" | "deepseek-ai", id)) if id.starts_with("deepseek-") => id,
        Some(("zai" | "z-ai" | "zhipuai", id)) if id.starts_with("glm-") => id,
        Some(("minimax", id)) if id.starts_with("minimax-") => id,
        Some(("qwen" | "alibaba", id)) if id.starts_with("qwen") => id,
        Some(("xai" | "x-ai", id)) if id.starts_with("grok-") => id,
        Some(("xiaomi" | "xiaomi-mimo", id)) if id.starts_with("mimo-") => id,
        Some(("mistral" | "mistralai", id)) if id.starts_with("mistral-") => id,
        Some(("meta", id)) if id.starts_with("muse-") => id,
        Some(("tencent", id)) if id.starts_with("hy4") => id,
        Some(_) => return None,
        None => model,
    };
    published_rates(without_snapshot_date(model)).or_else(|| {
        let base = without_reasoning_effort(model)?;
        published_rates(without_snapshot_date(base))
    })
}

// Published standard short-context text API rates (see docs/pricing.md).
// Input, output, cache read, standard write, extended write. A zero is a
// missing rate, never a free token. Match whole IDs before stripping effort.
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
        "gpt-4.1" | "o3" => (2_000_000, 8_000_000, 500_000, 0, 0),
        "gpt-4.1-mini" => (400_000, 1_600_000, 100_000, 0, 0),
        "gpt-4.1-nano" => (100_000, 400_000, 25_000, 0, 0),
        "gpt-4o" => (2_500_000, 10_000_000, 1_250_000, 0, 0),
        "gpt-4o-mini" => (150_000, 600_000, 75_000, 0, 0),
        "o4-mini" => (1_100_000, 4_400_000, 275_000, 0, 0),
        "codex-mini-latest" => (1_500_000, 6_000_000, 375_000, 0, 0),
        // Antigravity turns display names such as "Gemini Carbon (High)"
        // into hyphenated IDs. Argon now routes to Carbon.
        "gemini-4-carbon" | "gemini-carbon" | "gemini-4-argon" | "gemini-argon" => {
            (4_000_000, 20_000_000, 200_000, 0, 0)
        }
        "gemini-4-neon" | "gemini-neon" => (3_000_000, 15_000_000, 150_000, 0, 0),
        "gemini-helium" | "gemini-4-hydrogen" | "gemini-hydrogen" => {
            (1_500_000, 7_500_000, 75_000, 0, 0)
        }
        // Google lists these discounted rates through December 31, 2026.
        "gemini-3.8-flash" | "gemini-3.7-flash" | "gemini-3.6-flash" => {
            (750_000, 3_750_000, 75_000, 0, 0)
        }
        "gemini-3.5-flash" => (1_500_000, 9_000_000, 150_000, 0, 0),
        "gemini-3.5-flash-lite" => (300_000, 2_500_000, 30_000, 0, 0),
        "gemini-3.1-pro-preview" | "gemini-3.1-pro-preview-customtools" => {
            (2_000_000, 12_000_000, 200_000, 0, 0)
        }
        "gemini-3.1-flash-lite" => (250_000, 1_500_000, 25_000, 0, 0),
        "gemini-3-flash-preview" => (500_000, 3_000_000, 50_000, 0, 0),
        "gemini-2.5-pro" => (1_250_000, 10_000_000, 125_000, 0, 0),
        "gemini-2.5-flash" => (300_000, 2_500_000, 30_000, 0, 0),
        "gemini-2.5-flash-lite" => (100_000, 400_000, 10_000, 0, 0),
        "kimi-k3.2-flash" => (300_000, 1_200_000, 6_000, 300_000, 600_000),
        "kimi-k3.1-pro" => (2_000_000, 10_000_000, 200_000, 2_000_000, 4_000_000),
        "kimi-k3.1-pro-highspeed" => (4_000_000, 20_000_000, 200_000, 4_000_000, 8_000_000),
        "kimi-k3" => (3_000_000, 15_000_000, 300_000, 3_000_000, 6_000_000),
        "kimi-k2.7-code" => (950_000, 4_000_000, 190_000, 0, 0),
        "kimi-k2.7-code-highspeed" => (1_900_000, 8_000_000, 380_000, 0, 0),
        "kimi-k2.6" => (950_000, 4_000_000, 160_000, 0, 0),
        "kimi-k2.5" => (600_000, 3_000_000, 100_000, 0, 0),
        // DeepSeek reference rates use the published peak tier.
        "deepseek-flash"
        | "deepseek-v4.1-flash"
        | "deepseek-v4.1-flash-1214"
        | "deepseek-v4.1-flash-1017"
        | "deepseek-v4-flash"
        | "deepseek-v4-flash-vision-exp" => (300_000, 1_200_000, 6_000, 0, 0),
        "deepseek-v4-pro" | "deepseek-v4-pro-0813" => (1_320_000, 3_960_000, 44_000, 0, 0),
        "glm-5.4" | "glm-5.3" | "glm-5.2" | "glm-5.1" => (1_400_000, 4_400_000, 260_000, 0, 0),
        "glm-5.3-flash" => (150_000, 500_000, 30_000, 0, 0),
        "glm-5.3-flashx" | "glm-5.3-flashx-legal" => (370_000, 1_250_000, 75_000, 0, 0),
        "glm-5" => (1_000_000, 3_200_000, 200_000, 0, 0),
        "glm-4.7" | "glm-4.6" | "glm-4.5" => (600_000, 2_200_000, 110_000, 0, 0),
        "glm-4.7-flashx" => (70_000, 400_000, 10_000, 0, 0),
        "glm-4.5-air" => (200_000, 1_100_000, 30_000, 0, 0),
        "glm-4.5-airx" => (1_100_000, 4_500_000, 220_000, 0, 0),
        "glm-4.5-x" => (2_200_000, 8_900_000, 450_000, 0, 0),
        "minimax-m4" => (800_000, 3_100_000, 50_000, 0, 0),
        "minimax-m4-highspeed" => (1_600_000, 6_200_000, 100_000, 0, 0),
        "minimax-m3.1-flash" => (150_000, 600_000, 15_000, 0, 0),
        "minimax-m3" | "minimax-m2.7" | "minimax-m2.5" => (300_000, 1_200_000, 60_000, 0, 0),
        "claude-fable-5-2" | "claude-mythos-5-2" => {
            (8_000_000, 40_000_000, 200_000, 10_000_000, 16_000_000)
        }
        "claude-fable-5-1" | "claude-mythos-5-1" => {
            (10_000_000, 50_000_000, 250_000, 12_500_000, 20_000_000)
        }
        "claude-fable-5" | "claude-mythos-5" => {
            (10_000_000, 50_000_000, 1_000_000, 12_500_000, 20_000_000)
        }
        "claude-opus-5-6" | "claude-opus-5.6" | "claude-opus-5-5" => {
            (4_000_000, 20_000_000, 200_000, 5_000_000, 8_000_000)
        }
        "claude-sonnet-5-6" | "claude-sonnet-5.6" | "claude-sonnet-5-5" => {
            (2_000_000, 10_000_000, 100_000, 2_500_000, 4_000_000)
        }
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
        // Model Studio International. Prefer implicit reads when supported.
        "qwen4-max" => (1_500_000, 4_500_000, 75_000, 1_875_000, 3_000_000),
        "qwen4-35b-a3b" => (60_000, 360_000, 3_000, 75_000, 120_000),
        "qwen3.8-max" | "qwen3.8-max-0902" => (2_000_000, 6_000_000, 250_000, 2_500_000, 0),
        "qwen3.8-flash" => (150_000, 470_000, 16_000, 200_000, 0),
        "qwen3.8-omni-flash" => (150_000, 470_000, 16_000, 0, 0),
        "qwen3.7-max" => (2_500_000, 7_500_000, 500_000, 3_125_000, 0),
        "qwen3.7-plus" => (400_000, 1_600_000, 80_000, 500_000, 0),
        "qwen3.7-flash" => (30_000, 130_000, 6_000, 38_000, 0),
        "qwen3.6-plus" => (500_000, 3_000_000, 50_000, 625_000, 0),
        "qwen3.5-plus" => (400_000, 2_400_000, 40_000, 500_000, 0),
        "grok-4.7" | "grok-4.7-latest" | "grok-4.6" | "grok-4.6-latest" => {
            (2_000_000, 6_000_000, 500_000, 0, 0)
        }
        "grok-4.5" | "grok-4.5-latest" | "grok-build-latest" => {
            (2_000_000, 6_000_000, 300_000, 0, 0)
        }
        "grok-4.3" | "grok-4.3-latest" => (1_250_000, 2_500_000, 200_000, 0, 0),
        "mimo-v2.6-pro" | "mimo-v2.5-pro" => (435_000, 870_000, 3_600, 0, 0),
        "mimo-v2.6-pro-ultraspeed" => (4_350_000, 8_700_000, 36_000, 0, 0),
        "mimo-v2.6-flash" | "mimo-v2.5" => (140_000, 280_000, 2_800, 0, 0),
        "mistral-5-flash" | "mistral-5-0-flash" => (210_000, 600_000, 25_000, 0, 0),
        "mistral-5-nano" | "mistral-5-0-nano" => (105_000, 300_000, 12_500, 0, 0),
        "mistral-large-4" | "mistral-large-4-0" => (700_000, 2_100_000, 70_000, 0, 0),
        "mistral-small-4" => (150_000, 600_000, 0, 0, 0),
        "muse-ember-1.1" => (70_000, 350_000, 2_000, 0, 0),
        "muse-ember-1.0" => (100_000, 500_000, 4_000, 0, 0),
        "muse-spark-1.3" | "muse-spark-1.2" | "muse-spark-1.1" => {
            (1_250_000, 4_250_000, 150_000, 0, 0)
        }
        "muse-wonder-1.0" => (4_000_000, 20_000_000, 200_000, 0, 0),
        "hy4" | "hy4-preview" => (834_000, 2_501_000, 42_000, 0, 0),
        "hy4-flash" => (70_000, 281_000, 3_000, 0, 0),
        "global.amazon.ergo-1.0" => (1_000_000, 3_000_000, 30_000, 1_250_000, 0),
        "us.amazon.ergo-1.0" | "amazon-ergo-1.0" => (1_100_000, 3_300_000, 33_000, 1_375_000, 0),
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

// Only for explicit OpenCode Console routes without a vendor reference
// under this ID. OpenCode as the logging tool alone is insufficient.
pub(crate) fn opencode_console_rates(id: &str) -> Option<Rates> {
    let (input, output, cache_read, cache_write) = match id {
        "gpt-5.3-codex-spark" => (1_750_000, 14_000_000, 175_000, 0),
        "deepseek-v4.1-flash-fast" => (600_000, 2_400_000, 12_000, 0),
        "deepseek-v4.1-flash-ultra-fast" => (1_200_000, 4_800_000, 24_000, 0),
        "glm-5.3-fast" => (2_800_000, 8_800_000, 520_000, 0),
        "kimi-k3.1-pro-fast" => (4_000_000, 20_000_000, 400_000, 4_000_000),
        "grok-build-0.1" => (1_000_000, 2_000_000, 200_000, 0),
        "nemotron-3.5-super-vl" => (150_000, 500_000, 20_000, 0),
        _ => return None,
    };
    Some(Rates {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_extended: 0,
    })
}

fn without_reasoning_effort(model: &str) -> Option<&str> {
    let (base, effort) = model.rsplit_once([':', '@']).or_else(|| {
        if model.starts_with("gpt-") || model.starts_with("gemini-") || model.starts_with("claude-")
        {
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
