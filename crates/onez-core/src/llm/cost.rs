//! 按 `ModelCost` 计算单次请求的用量费用。

use crate::llm::types::{ModelCost, ModelCostRates, Usage, UsageCost};

/// 按模型的费率与阶梯计算 `usage.cost`。
///
/// 计费输入为 `input + cache_read + cache_write`，命中阈值最高且不大于计费输入的阶梯费率。
pub fn calculate_cost(cost: &ModelCost, usage: &Usage) -> UsageCost {
    let input_tokens = usage.input + usage.cache_read + usage.cache_write;

    let mut rates: ModelCostRates = cost.rates;
    let mut matched_threshold: i64 = -1;
    for tier in &cost.tiers {
        if input_tokens > tier.input_tokens_above && tier.input_tokens_above > matched_threshold {
            rates = tier.rates;
            matched_threshold = tier.input_tokens_above;
        }
    }

    let input_cost = (rates.input / 1_000_000.0) * usage.input as f64;
    let output_cost = (rates.output / 1_000_000.0) * usage.output as f64;
    let cache_read_cost = (rates.cache_read / 1_000_000.0) * usage.cache_read as f64;
    let cache_write_cost = (rates.cache_write / 1_000_000.0) * usage.cache_write as f64;
    let total = input_cost + output_cost + cache_read_cost + cache_write_cost;

    UsageCost {
        input: input_cost,
        output: output_cost,
        cache_read: cache_read_cost,
        cache_write: cache_write_cost,
        total,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::ModelCostTier;

    fn rates(input: f64, output: f64, cache_read: f64, cache_write: f64) -> ModelCostRates {
        ModelCostRates {
            input,
            output,
            cache_read,
            cache_write,
        }
    }

    fn usage(input: i64, output: i64, cache_read: i64, cache_write: i64) -> Usage {
        Usage {
            input,
            output,
            cache_read,
            cache_write,
            total_tokens: input + output + cache_read + cache_write,
            cost: UsageCost::default(),
        }
    }

    #[test]
    fn base_rates_compute_each_component() {
        let cost = ModelCost {
            rates: rates(5.0, 25.0, 0.5, 6.25),
            tiers: vec![],
        };
        let c = calculate_cost(&cost, &usage(100, 5, 0, 1_000_000));
        assert!((c.input - 0.0005).abs() < 1e-9);
        assert!((c.cache_write - 6.25).abs() < 1e-9);
        assert!((c.total - (0.0005 + 6.25 + 5.0 * 25.0 / 1_000_000.0)).abs() < 1e-9);
    }

    #[test]
    fn tier_promotion_picks_largest_matching_threshold() {
        let cost = ModelCost {
            rates: rates(5.0, 25.0, 0.5, 6.25),
            tiers: vec![
                ModelCostTier {
                    rates: rates(10.0, 40.0, 1.0, 12.5),
                    input_tokens_above: 1_000,
                },
                ModelCostTier {
                    rates: rates(3.0, 15.0, 0.25, 4.0),
                    input_tokens_above: 100_000,
                },
            ],
        };
        let first = calculate_cost(&cost, &usage(5_000, 0, 0, 0));
        assert!((first.input - (10.0 / 1_000_000.0) * 5_000.0).abs() < 1e-9);
        let second = calculate_cost(&cost, &usage(200_000, 0, 0, 0));
        assert!((second.input - (3.0 / 1_000_000.0) * 200_000.0).abs() < 1e-9);
    }
}
