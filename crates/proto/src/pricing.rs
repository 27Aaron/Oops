use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer};

use crate::{ProtoError, ProviderKind, ReasoningEffort, TokenUsage};

/// Per-million-token pricing stored as exact integer microdollars (1 USD = 1_000_000 micros).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelPricing {
    pub input_micros_per_million: u64,
    pub output_micros_per_million: u64,
    pub cache_read_micros_per_million: u64,
    pub cache_write_micros_per_million: u64,
}

impl ModelPricing {
    /// Constructs pricing from USD-per-million rates (e.g. `3.0` for `$3.00 / 1M tokens`).
    pub fn from_usd_per_million(
        input: f64,
        output: f64,
        cache_read: Option<f64>,
        cache_write: Option<f64>,
    ) -> Result<Self, ProtoError> {
        let input_micros = usd_to_micros(input, "model_pricing.input")?;
        let output_micros = usd_to_micros(output, "model_pricing.output")?;
        let cache_read_micros = match cache_read {
            Some(v) => usd_to_micros(v, "model_pricing.cache_read")?,
            None => input_micros / 10,
        };
        let cache_write_micros = match cache_write {
            Some(v) => usd_to_micros(v, "model_pricing.cache_write")?,
            None => input_micros,
        };
        Ok(Self {
            input_micros_per_million: input_micros,
            output_micros_per_million: output_micros,
            cache_read_micros_per_million: cache_read_micros,
            cache_write_micros_per_million: cache_write_micros,
        })
    }

    const fn from_micros(input: u64, output: u64, cache_read: u64, cache_write: u64) -> Self {
        Self {
            input_micros_per_million: input,
            output_micros_per_million: output,
            cache_read_micros_per_million: cache_read,
            cache_write_micros_per_million: cache_write,
        }
    }

    /// Estimates cost in USD for the given [`TokenUsage`].
    ///
    /// `usage.input_tokens` includes cached read and write tokens, so uncached input tokens
    /// are derived by saturating subtraction.
    #[must_use]
    pub fn estimate_cost_usd(&self, usage: TokenUsage) -> f64 {
        let cached = usage
            .cache_read_tokens
            .saturating_add(usage.cache_write_tokens);
        let uncached_input = usage.input_tokens.saturating_sub(cached);
        let pico_usd: u128 = u128::from(uncached_input)
            .saturating_mul(u128::from(self.input_micros_per_million))
            .saturating_add(
                u128::from(usage.cache_read_tokens)
                    .saturating_mul(u128::from(self.cache_read_micros_per_million)),
            )
            .saturating_add(
                u128::from(usage.cache_write_tokens)
                    .saturating_mul(u128::from(self.cache_write_micros_per_million)),
            )
            .saturating_add(
                u128::from(usage.output_tokens)
                    .saturating_mul(u128::from(self.output_micros_per_million)),
            );
        (pico_usd as f64) / 1e12
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModelPricing {
    input: f64,
    output: f64,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

impl<'de> Deserialize<'de> for ModelPricing {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawModelPricing::deserialize(deserializer)?;
        Self::from_usd_per_million(raw.input, raw.output, raw.cache_read, raw.cache_write)
            .map_err(serde::de::Error::custom)
    }
}

fn usd_to_micros(val: f64, field: &'static str) -> Result<u64, ProtoError> {
    if !val.is_finite() || val < 0.0 || val > 10_000.0 {
        return Err(ProtoError::InvalidConfig {
            field,
            reason: "must be a finite non-negative USD per-million rate",
        });
    }
    Ok((val * 1_000_000.0).round() as u64)
}

/// Named model profile layer under `[model_profiles.<name>]` in `config.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelProfileLayer {
    pub provider: Option<ProviderKind>,
    pub model: String,
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Validated named model profile retained for runtime switching (e.g. `/model fast`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModelProfile {
    pub provider: Option<ProviderKind>,
    pub model: String,
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Built-in default pricing prefixes (USD microdollars per 1M tokens).
const BUILTIN_PRICING: &[(&str, ModelPricing)] = &[
    // Anthropic family
    (
        "claude-opus-4",
        ModelPricing::from_micros(15_000_000, 75_000_000, 1_500_000, 18_750_000),
    ),
    (
        "claude-sonnet-4",
        ModelPricing::from_micros(3_000_000, 15_000_000, 300_000, 3_750_000),
    ),
    (
        "claude-3-7-sonnet",
        ModelPricing::from_micros(3_000_000, 15_000_000, 300_000, 3_750_000),
    ),
    (
        "claude-3-5-sonnet",
        ModelPricing::from_micros(3_000_000, 15_000_000, 300_000, 3_750_000),
    ),
    (
        "claude-haiku-4",
        ModelPricing::from_micros(1_000_000, 5_000_000, 100_000, 1_250_000),
    ),
    (
        "claude-3-5-haiku",
        ModelPricing::from_micros(800_000, 4_000_000, 80_000, 1_000_000),
    ),
    // OpenAI family
    (
        "gpt-5-mini",
        ModelPricing::from_micros(250_000, 2_000_000, 25_000, 250_000),
    ),
    (
        "gpt-5-nano",
        ModelPricing::from_micros(50_000, 400_000, 5_000, 50_000),
    ),
    (
        "gpt-5",
        ModelPricing::from_micros(1_250_000, 10_000_000, 125_000, 1_250_000),
    ),
    (
        "gpt-4.1-mini",
        ModelPricing::from_micros(400_000, 1_600_000, 100_000, 400_000),
    ),
    (
        "gpt-4.1-nano",
        ModelPricing::from_micros(100_000, 400_000, 25_000, 100_000),
    ),
    (
        "gpt-4.1",
        ModelPricing::from_micros(2_000_000, 8_000_000, 500_000, 2_000_000),
    ),
    (
        "gpt-4o-mini",
        ModelPricing::from_micros(150_000, 600_000, 75_000, 150_000),
    ),
    (
        "gpt-4o",
        ModelPricing::from_micros(2_500_000, 10_000_000, 1_250_000, 2_500_000),
    ),
    (
        "o4-mini",
        ModelPricing::from_micros(1_100_000, 4_400_000, 275_000, 1_100_000),
    ),
    (
        "o3-mini",
        ModelPricing::from_micros(1_100_000, 4_400_000, 550_000, 1_100_000),
    ),
    (
        "o3",
        ModelPricing::from_micros(2_000_000, 8_000_000, 500_000, 2_000_000),
    ),
];

/// Looks up pricing for `model`, preferring custom config overrides over built-in defaults.
#[must_use]
pub fn lookup_model_pricing(
    model: &str,
    overrides: &BTreeMap<String, ModelPricing>,
) -> Option<ModelPricing> {
    let needle = model.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }

    // 1. Exact case-insensitive match in user overrides.
    if let Some((_, pricing)) = overrides
        .iter()
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(&needle))
    {
        return Some(*pricing);
    }

    // 2. Longest prefix match in user overrides.
    if let Some((_, pricing)) = overrides
        .iter()
        .filter(|(k, _)| {
            let key = k.trim().to_ascii_lowercase();
            !key.is_empty() && needle.starts_with(&key)
        })
        .max_by_key(|(k, _)| k.trim().len())
    {
        return Some(*pricing);
    }

    // 3. Longest prefix match in built-in defaults.
    BUILTIN_PRICING
        .iter()
        .filter(|(prefix, _)| needle.starts_with(prefix))
        .max_by_key(|(prefix, _)| prefix.len())
        .map(|(_, pricing)| *pricing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pricing_estimates_cached_and_uncached_tokens_accurately() {
        let pricing =
            ModelPricing::from_usd_per_million(3.0, 15.0, Some(0.30), Some(3.75)).expect("pricing");
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 200_000,
            cache_read_tokens: 600_000,
            cache_write_tokens: 100_000,
        };
        // uncached = 300_000 * $3/1M = $0.90
        // cache_read = 600_000 * $0.30/1M = $0.18
        // cache_write = 100_000 * $3.75/1M = $0.375
        // output = 200_000 * $15/1M = $3.00
        // total = $4.455
        let cost = pricing.estimate_cost_usd(usage);
        assert!((cost - 4.455).abs() < 1e-9, "got {cost}");
    }

    #[test]
    fn lookup_prefers_custom_overrides_over_builtins_and_longest_prefix() {
        let mut custom = BTreeMap::new();
        let override_price =
            ModelPricing::from_usd_per_million(1.0, 2.0, None, None).expect("custom");
        custom.insert("gpt-4o-mini".to_string(), override_price);

        assert_eq!(
            lookup_model_pricing("gpt-4o-mini", &custom),
            Some(override_price)
        );
        // Longer prefix `gpt-5-mini` must win over `gpt-5`.
        let mini = lookup_model_pricing("gpt-5-mini-2025-08-07", &custom).expect("gpt-5-mini");
        assert_eq!(mini.input_micros_per_million, 250_000);
        assert_eq!(lookup_model_pricing("unknown-local-model", &custom), None);
    }

    #[test]
    fn pricing_rejects_negative_and_non_finite_rates() {
        assert!(ModelPricing::from_usd_per_million(-1.0, 2.0, None, None).is_err());
        assert!(ModelPricing::from_usd_per_million(f64::NAN, 2.0, None, None).is_err());
        assert!(ModelPricing::from_usd_per_million(1.0, f64::INFINITY, None, None).is_err());
    }
}
