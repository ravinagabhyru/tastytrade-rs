use serde::{Deserialize, Serialize};

/// Response from the /api-quote-tokens endpoint
#[derive(Debug, Deserialize)]
pub struct ApiQuoteTokens {
    pub data: ApiQuoteTokensData,
    pub context: String,
}

/// Data nested within the ApiQuoteTokens response
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ApiQuoteTokensData {
    /// Authentication token for the quote streamer
    pub token: String,
    /// URL for the quote streamer service, renamed from "dxlink-url" in the API
    pub dxlink_url: String,
    /// Service level/plan of the quote streamer
    pub level: String,
}

/// Tokens required for establishing a quote streaming connection
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct QuoteStreamerTokens {
    /// Authentication token for the quote streamer
    pub token: String,
    /// URL for the quote streamer service
    pub streamer_url: String,
    /// WebSocket URL for establishing the connection
    pub websocket_url: String,
    /// Service level/plan of the quote streamer
    pub level: String,
}

/// Represents a single quote data point
#[derive(Debug, Clone)]
pub struct QuoteData {
    /// The symbol being quoted
    pub symbol: String,
    /// Current bid price
    pub bid_price: Option<f64>,
    /// Current ask price
    pub ask_price: Option<f64>,
    /// Size of the current bid
    pub bid_size: Option<f64>,
    /// Size of the current ask
    pub ask_size: Option<f64>,
    /// Timestamp of the quote event
    pub event_time: Option<u64>,
    /// Cumulative day volume (populated for Trade events, None for Quote events)
    pub day_volume: Option<f64>,
}

/// Represents Greeks data for an option
#[derive(Debug, Clone)]
pub struct GreeksData {
    /// The symbol being quoted
    pub symbol: String,
    /// Implied volatility
    pub volatility: Option<f64>,
    /// Delta (price sensitivity to underlying price change)
    pub delta: Option<f64>,
    /// Gamma (delta sensitivity to underlying price change)
    pub gamma: Option<f64>,
    /// Theta (time decay)
    pub theta: Option<f64>,
    /// Rho (interest rate sensitivity)
    pub rho: Option<f64>,
    /// Vega (volatility sensitivity)
    pub vega: Option<f64>,
    /// Timestamp of the Greeks event
    pub event_time: Option<u64>,
}

/// Represents Summary data for a symbol
#[derive(Debug, Clone)]
pub struct SummaryData {
    /// The symbol being quoted
    pub symbol: String,
    /// Day opening price
    pub day_open_price: Option<f64>,
    /// Day high price
    pub day_high_price: Option<f64>,
    /// Day low price
    pub day_low_price: Option<f64>,
    /// Day closing price
    pub day_close_price: Option<f64>,
    /// Previous day closing price
    pub prev_day_close_price: Option<f64>,
    /// Open interest (for options and futures)
    pub open_interest: Option<f64>,
    /// Timestamp of the Summary event
    pub event_time: Option<u64>,
}

/// One candle (OHLCV bar) of a time-series snapshot
#[derive(Debug, Clone, PartialEq)]
pub struct CandleData {
    /// The candle symbol, e.g. `SPY{=5m}`
    pub symbol: String,
    /// Start of the candle, epoch milliseconds
    pub time: u64,
    /// Open price (`NaN` when the feed has no trade for the bar)
    pub open: f64,
    /// High price
    pub high: f64,
    /// Low price
    pub low: f64,
    /// Close price
    pub close: f64,
    /// Volume (`NaN` when the feed sends none)
    pub volume: f64,
}

/// Different types of streaming data
#[derive(Debug, Clone)]
pub enum StreamerEventData {
    Quote(QuoteData),
    Greeks(GreeksData),
    Summary(SummaryData),
}

/// Represents an event from the quote streamer
#[derive(Debug, Clone)]
pub struct StreamerEvent {
    /// Type of the event (e.g., "Quote", "Greeks")
    pub event_type: String,
    /// The actual data associated with the event
    pub data: StreamerEventData,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DxFeedSymbol(pub String);
