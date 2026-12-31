use std::collections::HashMap;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::api::base::Result;
use crate::api::market_data::option_decimal;
use crate::TastyTrade;

/// Volatility, earnings and dividend metrics of one underlying, from
/// `GET /market-metrics`.
///
/// Values are as tastytrade sends them. Every metric is optional: an ETF has
/// no earnings, a non-payer no dividend. Fields without a typed member are in
/// [`Self::extra`].
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct MarketMetrics {
    pub symbol: String,
    #[serde(default, deserialize_with = "option_decimal")]
    /// A fraction: `0.26` is 26%. The ranks and the percentile are fractions
    /// too, but the 30/60/90-day volatilities below are in percentage points.
    pub implied_volatility_index: Option<Decimal>,
    #[serde(default, deserialize_with = "option_decimal")]
    pub implied_volatility_index_rank: Option<Decimal>,
    /// Which of the two ranks below `implied_volatility_index_rank` is.
    #[serde(default)]
    pub implied_volatility_index_rank_source: Option<String>,
    #[serde(default, deserialize_with = "option_decimal")]
    pub tos_implied_volatility_index_rank: Option<Decimal>,
    #[serde(default, deserialize_with = "option_decimal")]
    pub tw_implied_volatility_index_rank: Option<Decimal>,
    #[serde(default, deserialize_with = "option_decimal")]
    pub implied_volatility_percentile: Option<Decimal>,
    #[serde(default)]
    pub implied_volatility_updated_at: Option<String>,
    #[serde(
        default,
        rename = "implied-volatility-30-day",
        deserialize_with = "option_decimal"
    )]
    pub implied_volatility_30_day: Option<Decimal>,
    #[serde(
        default,
        rename = "historical-volatility-30-day",
        deserialize_with = "option_decimal"
    )]
    pub historical_volatility_30_day: Option<Decimal>,
    #[serde(
        default,
        rename = "historical-volatility-60-day",
        deserialize_with = "option_decimal"
    )]
    pub historical_volatility_60_day: Option<Decimal>,
    #[serde(
        default,
        rename = "historical-volatility-90-day",
        deserialize_with = "option_decimal"
    )]
    pub historical_volatility_90_day: Option<Decimal>,
    #[serde(
        default,
        rename = "iv-hv-30-day-difference",
        deserialize_with = "option_decimal"
    )]
    pub iv_hv_30_day_difference: Option<Decimal>,
    #[serde(default)]
    pub earnings: Option<EarningsInfo>,
    #[serde(default, deserialize_with = "option_date")]
    /// The next ex-date once declared, else the last one, so it is often in the
    /// past. `1970-01-01` for a company that pays no dividend.
    pub dividend_ex_date: Option<NaiveDate>,
    #[serde(default, deserialize_with = "option_date")]
    /// Not the next ex-date: seen years out of date (2022 in December 2026).
    pub dividend_next_date: Option<NaiveDate>,
    #[serde(default, deserialize_with = "option_date")]
    pub dividend_pay_date: Option<NaiveDate>,
    #[serde(default, deserialize_with = "option_decimal")]
    pub dividend_rate_per_share: Option<Decimal>,
    #[serde(default)]
    pub dividend_updated_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

/// The `earnings` object of [`MarketMetrics`].
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct EarningsInfo {
    /// May be in the past: tastytrade can keep the last report here until the
    /// next one is scheduled.
    #[serde(default, deserialize_with = "option_date")]
    pub expected_report_date: Option<NaiveDate>,
    /// tastytrade's flag for an estimated date. Seen `false` for every symbol,
    /// also where no time of day was given, so it does not prove a date.
    #[serde(default)]
    pub estimated: Option<bool>,
    /// `"BTO"` (before the open) or `"AMC"` (after the close); often absent.
    #[serde(default)]
    pub time_of_day: Option<String>,
    #[serde(default)]
    pub visible: Option<bool>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(flatten)]
    pub extra: HashMap<String, Value>,
}

#[derive(Debug, Deserialize)]
struct MarketMetricsPayload {
    items: Vec<MarketMetrics>,
}

impl TastyTrade {
    /// Fetch market metrics for `symbols` (underlyings) in one request.
    ///
    /// Match the result by `symbol`: a symbol tastytrade does not know may be
    /// missing. No symbols means no request.
    pub async fn market_metrics<S: AsRef<str>>(&self, symbols: &[S]) -> Result<Vec<MarketMetrics>> {
        if symbols.is_empty() {
            return Ok(Vec::new());
        }
        let joined = symbols
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<_>>()
            .join(",");
        let payload: MarketMetricsPayload = self
            .get_with_query("/market-metrics", &[("symbols", joined.as_str())])
            .await?;
        Ok(payload.items)
    }
}

/// A `YYYY-MM-DD` date. Null, empty and unparseable values are `None`, so one
/// odd date does not fail the whole batch.
fn option_date<'de, D>(deserializer: D) -> std::result::Result<Option<NaiveDate>, D::Error>
where
    D: Deserializer<'de>,
{
    let Some(text) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        Ok(date) => Ok(Some(date)),
        Err(error) => {
            tracing::warn!(value = text, %error, "ignoring unparseable market-metrics date");
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: Value) -> MarketMetrics {
        serde_json::from_value(value).expect("market metrics")
    }

    #[test]
    fn stock_with_earnings_and_dividend() {
        let m = parse(json!({
            "symbol": "AAPL",
            "implied-volatility-index": "0.3125",
            "implied-volatility-index-rank": "0.25",
            "implied-volatility-index-rank-source": "tos",
            "tw-implied-volatility-index-rank": "0.27",
            "implied-volatility-percentile": "0.6",
            "historical-volatility-30-day": "21.5",
            "iv-hv-30-day-difference": "9.75",
            "dividend-ex-date": "2026-11-09",
            "dividend-next-date": null,
            "earnings": {
                "visible": true,
                "expected-report-date": "2027-01-28",
                "estimated": true,
                "time-of-day": "AMC",
                "consensus-estimate": "2.10"
            },
            "liquidity-rating": 4
        }));
        assert_eq!(m.implied_volatility_index_rank, Some(Decimal::new(25, 2)));
        assert_eq!(m.implied_volatility_percentile, Some(Decimal::new(6, 1)));
        assert_eq!(m.historical_volatility_30_day, Some(Decimal::new(215, 1)));
        assert_eq!(m.iv_hv_30_day_difference, Some(Decimal::new(975, 2)));
        assert_eq!(m.dividend_ex_date, NaiveDate::from_ymd_opt(2026, 11, 9));
        assert_eq!(m.dividend_next_date, None);
        assert_eq!(m.extra["liquidity-rating"], json!(4));
        let e = m.earnings.expect("earnings");
        assert_eq!(e.expected_report_date, NaiveDate::from_ymd_opt(2027, 1, 28));
        assert_eq!(e.estimated, Some(true));
        assert_eq!(e.time_of_day.as_deref(), Some("AMC"));
    }

    #[test]
    fn symbol_without_metrics() {
        let m = parse(json!({ "symbol": "SPX" }));
        assert!(m.earnings.is_none());
        assert_eq!(m.implied_volatility_index_rank, None);
        assert_eq!(m.dividend_ex_date, None);
    }

    /// Shapes seen live on 2026-12-30: a reported date still listed, the epoch
    /// for a non-payer, and an ETF's empty earnings object.
    #[test]
    fn live_shapes() {
        let brk = parse(json!({
            "symbol": "BRK/B",
            "dividend-ex-date": "1970-01-01",
            "earnings": { "expected-report-date": "2026-11-07", "time-of-day": "BTO" }
        }));
        assert_eq!(brk.dividend_ex_date, NaiveDate::from_ymd_opt(1970, 1, 1));
        let earnings = brk.earnings.expect("earnings");
        assert_eq!(earnings.time_of_day.as_deref(), Some("BTO"));

        let spy = parse(json!({
            "symbol": "SPY",
            "earnings": { "visible": false, "estimated": false, "late-flag": 0 }
        }));
        let earnings = spy.earnings.expect("earnings object");
        assert_eq!(earnings.expected_report_date, None);
        assert_eq!(earnings.visible, Some(false));
    }

    #[test]
    fn odd_dates_are_none() {
        for odd in ["", "0000-00-00", "soon"] {
            let m = parse(json!({ "symbol": "X", "dividend-ex-date": odd }));
            assert_eq!(m.dividend_ex_date, None, "{odd:?}");
        }
    }
}
