//! Print IV rank, earnings and dividend metrics (read-only).
//!
//! Usage: market-metrics [live] [--raw] [SYMBOL ...] (default: AAPL SPY SPX)
//! Env: TT_OAUTH_CLIENT_ID, TT_OAUTH_CLIENT_SECRET, TT_OAUTH_REFRESH_TOKEN

use tastytrade_rs::{OAuth2Config, TastyTrade};

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let live = args.first().map(String::as_str) == Some("live");
    if live {
        args.remove(0);
    }
    let raw = args.iter().any(|a| a == "--raw");
    args.retain(|a| a != "--raw");
    if args.is_empty() {
        args = ["AAPL", "SPY", "SPX"].map(String::from).to_vec();
    }

    let config = OAuth2Config {
        client_id: env("TT_OAUTH_CLIENT_ID"),
        client_secret: env("TT_OAUTH_CLIENT_SECRET"),
        redirect_uri: std::env::var("TT_OAUTH_REDIRECT_URI")
            .unwrap_or_else(|_| "http://localhost".to_string()),
        scopes: vec!["read".to_string()],
    };
    let tasty =
        TastyTrade::from_refresh_token(config, &env("TT_OAUTH_REFRESH_TOKEN"), !live).await?;

    let metrics = tasty.market_metrics(&args).await?;
    println!("asked for {}, got {}", args.len(), metrics.len());
    for m in &metrics {
        if raw {
            println!("{m:#?}");
            continue;
        }
        println!(
            "{}: iv={:?} rank={:?} ({:?}) tos={:?} tw={:?} pct={:?} iv30={:?} hv30={:?} iv-hv={:?} at={:?}",
            m.symbol,
            m.implied_volatility_index,
            m.implied_volatility_index_rank,
            m.implied_volatility_index_rank_source,
            m.tos_implied_volatility_index_rank,
            m.tw_implied_volatility_index_rank,
            m.implied_volatility_percentile,
            m.implied_volatility_30_day,
            m.historical_volatility_30_day,
            m.iv_hv_30_day_difference,
            m.implied_volatility_updated_at,
        );
        println!(
            "    dividend: ex={:?} next={:?} pay={:?} rate={:?}",
            m.dividend_ex_date,
            m.dividend_next_date,
            m.dividend_pay_date,
            m.dividend_rate_per_share
        );
        if let Some(e) = &m.earnings {
            println!(
                "    earnings: {:?} {:?} estimated={:?} visible={:?} at={:?}",
                e.expected_report_date, e.time_of_day, e.estimated, e.visible, e.updated_at
            );
        }
    }
    Ok(())
}
