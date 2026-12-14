//! Fetches candle snapshots over dxLink and prints a summary of each.
//!
//! Usage: candles [live] [SYMBOL{=PERIOD} ...] (default: SPY{=d} SPY{=5m})
//! Env: TT_OAUTH_CLIENT_ID, TT_OAUTH_CLIENT_SECRET, TT_OAUTH_REFRESH_TOKEN,
//!      CANDLES_FROM_MS (epoch ms, default 30 days ago)

use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tastytrade_rs::api::oauth2::OAuth2Config;
use tastytrade_rs::TastyTrade;

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .try_init();

    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let live = args.first().map(String::as_str) == Some("live");
    if live {
        args.remove(0);
    }
    if args.is_empty() {
        args = vec!["SPY{=d}".to_string(), "SPY{=5m}".to_string()];
    }
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;
    let from_ms = std::env::var("CANDLES_FROM_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(now_ms - 30 * 86_400_000);

    let config = OAuth2Config {
        client_id: env("TT_OAUTH_CLIENT_ID"),
        client_secret: env("TT_OAUTH_CLIENT_SECRET"),
        redirect_uri: std::env::var("TT_OAUTH_REDIRECT_URI")
            .unwrap_or_else(|_| "http://localhost".to_string()),
        scopes: vec!["read".to_string()],
    };
    let tasty = TastyTrade::from_refresh_token(config, &env("TT_OAUTH_REFRESH_TOKEN"), !live).await?;
    let streamer = tasty.create_dxlink_quote_streamer().await?;
    let mut candles = streamer.open_candle_channel().await?;

    for symbol in &args {
        let started = std::time::Instant::now();
        match candles
            .fetch_snapshot(symbol, from_ms, Duration::from_secs(20))
            .await
        {
            Ok(bars) => {
                let no_trade = bars.iter().filter(|b| b.close.is_nan()).count();
                println!(
                    "{symbol}: {} bars ({} without a trade) in {:?}",
                    bars.len(),
                    no_trade,
                    started.elapsed()
                );
                for bar in bars.iter().take(1).chain(bars.iter().rev().take(2).rev()) {
                    println!(
                        "  t={} o={} h={} l={} c={} v={}",
                        bar.time, bar.open, bar.high, bar.low, bar.close, bar.volume
                    );
                }
            }
            Err(e) => println!("{symbol}: error: {e}"),
        }
    }
    candles.close().await;
    Ok(())
}
