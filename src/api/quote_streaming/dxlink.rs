use dxlink_rs::core::auth::DxLinkAuthState;
use dxlink_rs::core::client::DxLinkConnectionState;
use dxlink_rs::feed::events::FeedEvent as DxLinkFeedEvent;
use dxlink_rs::feed::{Feed, FeedAcceptConfig, FeedContract, FeedOptions};
use dxlink_rs::websocket_client::{DxLinkWebSocketClient, DxLinkWebSocketClientConfig};
use dxlink_rs::core::channel::DxLinkChannelState;
use dxlink_rs::FeedDataFormat;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, watch, Mutex};
use tracing::{debug, error, info, warn};

use super::error::QuoteStreamingError;
use super::types::{
    CandleData, GreeksData, QuoteData, StreamerEvent, StreamerEventData, SummaryData,
};
use crate::api::base::TastyError;
use crate::api::quote_streaming::ApiQuoteTokensData;
use crate::Result;
use crate::TastyTrade;

/// A quote streamer implementation using DxLink
///
/// This struct manages the underlying WebSocket connection to the quote streaming service
/// using the `dxlink-rs` library. It provides methods for creating logical channels
/// (each represented by a `dxlink_rs::feed::Feed` instance), subscribing to data feeds
/// (like Quotes and Trades) on those channels, and receiving events.
pub struct DxLinkQuoteStreamer {
    /// Map of channel ID to Feed service instance
    feeds: HashMap<u64, Feed>,
    /// The WebSocket client wrapped in an Arc<Mutex> for thread-safe access
    client: Arc<Mutex<DxLinkWebSocketClient>>,
    /// Map of channel ID to receiver for data events
    receivers: HashMap<u64, broadcast::Receiver<DxLinkFeedEvent>>,
    /// Latched to `true` once the connection is lost after it was ready (see [`LinkWatch`])
    lost: watch::Receiver<bool>,
}

/// Watches the dxLink client's connection and auth state for a lost connection.
///
/// `dxlink-rs` does not reconnect a session on its own: once a session that was
/// connected and authorized drops (socket closed, token expired), the client stays
/// `NotConnected` / `Unauthorized` while the feed's broadcast sender stays alive,
/// so a receiver would wait forever. The watch is armed once the streamer is
/// ready; any later move away from `Connected` or `Authorized` latches `lost`.
/// It never clears: a lost streamer must be replaced with a new one.
struct LinkWatch {
    armed: Arc<AtomicBool>,
    lost: watch::Receiver<bool>,
}

impl LinkWatch {
    /// Registers the connection and auth state listeners on `client`.
    async fn install(client: &DxLinkWebSocketClient) -> Self {
        let armed = Arc::new(AtomicBool::new(false));
        let (lost_tx, lost) = watch::channel(false);
        let lost_tx = Arc::new(lost_tx);

        let (conn_armed, conn_tx) = (armed.clone(), lost_tx.clone());
        client
            .add_connection_state_listener(Box::new(move |new_state, _old_state| {
                if conn_armed.load(Ordering::SeqCst)
                    && *new_state != DxLinkConnectionState::Connected
                    && !*conn_tx.borrow()
                {
                    warn!("dxLink connection lost: connection state is {:?}", new_state);
                    conn_tx.send_replace(true);
                }
            }))
            .await;

        let (auth_armed, auth_tx) = (armed.clone(), lost_tx);
        client
            .add_auth_state_listener(Box::new(move |new_state, _old_state| {
                if auth_armed.load(Ordering::SeqCst)
                    && *new_state != DxLinkAuthState::Authorized
                    && !*auth_tx.borrow()
                {
                    warn!("dxLink connection lost: auth state is {:?}", new_state);
                    auth_tx.send_replace(true);
                }
            }))
            .await;

        Self { armed, lost }
    }

    /// Starts treating any move away from connected + authorized as a lost connection.
    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }
}

/// Resolves once `lost` is latched; never resolves if its sender is gone.
async fn wait_until_lost(lost: &mut watch::Receiver<bool>) {
    if lost.wait_for(|lost| *lost).await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn connection_lost_error() -> TastyError {
    TastyError::from(QuoteStreamingError::Connection(
        "dxLink connection lost (disconnected or unauthorized); create a new streamer".to_string(),
    ))
}

impl DxLinkQuoteStreamer {
    /// Whether the dxLink connection was lost after the streamer became ready.
    ///
    /// Once true it stays true: `dxlink-rs` does not restore the session, so the
    /// caller must create a new streamer (and re-subscribe). While lost,
    /// [`Self::receive_event`] and [`Self::receive_event_from_channel`] return an error.
    pub fn is_connection_lost(&self) -> bool {
        *self.lost.borrow()
    }

    /// Creates a new feed channel with the specified contract type
    ///
    /// # Arguments
    /// * `contract` - The contract type for the feed
    /// * `data_format` - Optional data format (defaults to Full if None)
    ///
    /// # Returns
    /// * `Result<u64>` - The channel ID on success, error otherwise
    pub async fn create_channel(
        &mut self,
        contract: FeedContract,
        data_format: Option<FeedDataFormat>,
    ) -> Result<u64> {
        debug!("Creating new feed channel");

        // Create feed options for subscription batching
        let options = Some(FeedOptions {
            batch_subscriptions_time: 100, // milliseconds
            max_send_subscription_chunk_size: 100,
            ..FeedOptions::default()
        });

        match Feed::new(self.client.clone(), contract, options, data_format).await {
            Ok(feed) => {
                // Generate a unique channel ID
                let channel_id = self.generate_channel_id();
                debug!("Successfully created feed for channel {}", channel_id);

                // Store the feed
                self.feeds.insert(channel_id, feed);

                // Subscribe to feed events
                let receiver = self
                    .feeds
                    .get(&channel_id)
                    .expect("Feed was just inserted")
                    .subscribe_to_data_events();

                self.receivers.insert(channel_id, receiver);

                // Set up the feed with FEED_SETUP message
                // self.setup_feed(channel_id).await?;

                debug!("Channel {} created successfully", channel_id);
                Ok(channel_id)
            }
            Err(e) => {
                error!("Failed to create feed service: {}", e);
                Err(TastyError::from(QuoteStreamingError::Streamer(format!(
                    "Failed to create feed service: {}",
                    e
                ))))
            }
        }
    }

    /// Generates a unique channel ID
    fn generate_channel_id(&self) -> u64 {
        static CHANNEL_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        CHANNEL_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    }

    /// Creates a feed channel with the Auto contract type and Full data format
    ///
    /// # Returns
    /// * `Result<u64>` - The channel ID on success, error otherwise
    pub async fn create_default_channel(&mut self) -> Result<u64> {
        self.create_channel(FeedContract::Auto, Some(FeedDataFormat::Full))
            .await
    }

    /// Closes a logical channel by its ID by removing the associated feed and receiver
    /// from the streamer's internal tracking.
    ///
    /// This stops the streamer from processing further events for this channel ID.
    ///
    /// # Arguments
    /// * `channel_id` - The ID of the channel to close
    ///
    /// # Returns
    /// * `Result<()>` - Ok if successful, Err otherwise
    pub async fn close_channel(&mut self, channel_id: u64) -> Result<()> {
        if !self.feeds.contains_key(&channel_id) {
            return Err(TastyError::from(QuoteStreamingError::Streamer(format!(
                "Channel {} does not exist",
                channel_id
            ))));
        }

        debug!("Closing channel {}", channel_id);

        // There's no close_channel method on the client
        // We'll just remove our references to the feed, channel, and receiver

        // Remove the feed, channel, and receiver for this channel
        self.feeds.remove(&channel_id);
        self.receivers.remove(&channel_id);

        debug!("Channel {} closed successfully", channel_id);
        Ok(())
    }

    /// Subscribes to a specific event type for the given symbols on a channel
    ///
    /// # Arguments
    /// * `channel_id` - The channel ID to subscribe on
    /// * `event_type` - The type of event to subscribe to (e.g., "Quote", "Trade")
    /// * `symbols` - A slice of symbols to subscribe to
    ///
    /// # Returns
    /// * `Result<()>` - Ok if subscription was successful, Err otherwise
    pub async fn subscribe(
        &self,
        channel_id: u64,
        event_type: &str,
        symbols: &[impl AsRef<str>],
    ) -> Result<()> {
        if !self.feeds.contains_key(&channel_id) {
            return Err(TastyError::from(QuoteStreamingError::Streamer(format!(
                "Channel {} does not exist",
                channel_id
            ))));
        }

        debug!(
            "Subscribing to {} events for symbols on channel {}: {:?}",
            event_type,
            channel_id,
            symbols.iter().map(|s| s.as_ref()).collect::<Vec<_>>()
        );

        let subscriptions: Vec<serde_json::Value> = symbols
            .iter()
            .map(|s| {
                serde_json::json!({
                    "type": event_type,
                    "symbol": s.as_ref().to_string(),
                })
            })
            .collect();

        if subscriptions.is_empty() {
            debug!("No symbols provided for subscription, returning early");
            return Ok(());
        }

        debug!(
            "Sending subscription request for {} symbols",
            subscriptions.len()
        );
        debug!(
            "Subscription payload: {}",
            serde_json::to_string_pretty(&subscriptions).unwrap()
        );

        let feed = self
            .feeds
            .get(&channel_id)
            .expect("Channel existence was just checked");

        // Also send through the feed's add_subscriptions method
        feed.add_subscriptions(subscriptions)
            .await
            .map_err(|e| -> TastyError {
                error!("Failed to subscribe to {}: {}", event_type, e);
                QuoteStreamingError::Subscription(format!("dxLink subscription error: {}", e))
                    .into()
            })?;

        debug!(
            "Successfully sent subscription requests for channel {}",
            channel_id
        );
        Ok(())
    }

    /// Subscribes to quotes for the given symbols on a channel
    ///
    /// # Arguments
    /// * `channel_id` - The channel ID to subscribe on
    /// * `symbols` - A slice of symbols to subscribe to
    ///
    /// # Returns
    /// * `Result<()>` - Ok if subscription was successful, Err otherwise
    pub async fn subscribe_quotes(
        &self,
        channel_id: u64,
        symbols: &[impl AsRef<str>],
    ) -> Result<()> {
        self.subscribe(channel_id, "Quote", symbols).await
    }

    /// Subscribes to trades for the given symbols on a channel
    ///
    /// # Arguments
    /// * `channel_id` - The channel ID to subscribe on
    /// * `symbols` - A slice of symbols to subscribe to
    ///
    /// # Returns
    /// * `Result<()>` - Ok if subscription was successful, Err otherwise
    pub async fn subscribe_trades(
        &self,
        channel_id: u64,
        symbols: &[impl AsRef<str>],
    ) -> Result<()> {
        self.subscribe(channel_id, "Trade", symbols).await
    }

    /// Subscribes to Greeks for the given symbols on a channel
    ///
    /// # Arguments
    /// * `channel_id` - The channel ID to subscribe on
    /// * `symbols` - A slice of symbols to subscribe to
    ///
    /// # Returns
    /// * `Result<()>` - Ok if subscription was successful, Err otherwise
    pub async fn subscribe_greeks(
        &self,
        channel_id: u64,
        symbols: &[impl AsRef<str>],
    ) -> Result<()> {
        self.subscribe(channel_id, "Greeks", symbols).await
    }

    /// Subscribes to Summary events for the given symbols on a channel
    ///
    /// Summary events include day open/high/low/close prices, previous day close,
    /// and open interest (for options and futures).
    ///
    /// # Arguments
    /// * `channel_id` - The channel ID to subscribe on
    /// * `symbols` - A slice of symbols to subscribe to
    ///
    /// # Returns
    /// * `Result<()>` - Ok if subscription was successful, Err otherwise
    pub async fn subscribe_summary(
        &self,
        channel_id: u64,
        symbols: &[impl AsRef<str>],
    ) -> Result<()> {
        self.subscribe(channel_id, "Summary", symbols).await
    }

    /// Unsubscribes from a specific event type for the given symbols on a channel
    ///
    /// # Arguments
    /// * `channel_id` - The channel ID to unsubscribe from
    /// * `event_type` - The type of event to unsubscribe from
    /// * `symbols` - A slice of symbols to unsubscribe from
    ///
    /// # Returns
    /// * `Result<()>` - Ok if unsubscription was successful, Err otherwise
    pub async fn unsubscribe(
        &self,
        channel_id: u64,
        event_type: &str,
        symbols: &[impl AsRef<str>],
    ) -> Result<()> {
        if !self.feeds.contains_key(&channel_id) {
            return Err(TastyError::from(QuoteStreamingError::Streamer(format!(
                "Channel {} does not exist",
                channel_id
            ))));
        }

        debug!(
            "Unsubscribing from {} events for symbols on channel {}: {:?}",
            event_type,
            channel_id,
            symbols.iter().map(|s| s.as_ref()).collect::<Vec<_>>()
        );

        let subscriptions: Vec<serde_json::Value> = symbols
            .iter()
            .map(|s| {
                serde_json::json!({
                    "type": event_type,
                    "symbol": s.as_ref().to_string(),
                })
            })
            .collect();

        if subscriptions.is_empty() {
            debug!("No symbols provided for unsubscription, returning early");
            return Ok(());
        }

        debug!(
            "Sending unsubscription request for {} symbols",
            subscriptions.len()
        );
        let feed = self
            .feeds
            .get(&channel_id)
            .expect("Channel existence was just checked");

        feed.remove_subscriptions(subscriptions)
            .await
            .map_err(|e| -> TastyError {
                error!("Failed to unsubscribe from {}: {}", event_type, e);
                QuoteStreamingError::Subscription(format!("dxLink unsubscription error: {}", e))
                    .into()
            })
    }

    /// Resets all subscriptions on a specific channel by removing all current subscriptions
    ///
    /// # Arguments
    /// * `channel_id` - The channel ID to reset subscriptions for
    ///
    /// # Returns
    /// * `Result<()>` - Ok if reset was successful, Err otherwise
    pub async fn reset_subscriptions(&self, channel_id: u64) -> Result<()> {
        if !self.feeds.contains_key(&channel_id) {
            return Err(TastyError::from(QuoteStreamingError::Streamer(format!(
                "Channel {} does not exist",
                channel_id
            ))));
        }

        debug!("Resetting all subscriptions on channel {}", channel_id);
        let feed = self
            .feeds
            .get(&channel_id)
            .expect("Channel existence was just checked");

        // Since there is no direct reset_subscriptions method, we'll use remove_subscriptions
        // with an empty vector to request removal of all subscriptions
        feed.remove_subscriptions(vec![])
            .await
            .map_err(|e| -> TastyError {
                error!("Failed to reset subscriptions: {}", e);
                QuoteStreamingError::Subscription(format!("dxLink subscription reset error: {}", e))
                    .into()
            })
    }

    /// Receives the next event from a specific channel
    ///
    /// # Arguments
    /// * `channel_id` - The channel ID to receive from
    ///
    /// # Returns
    /// * `Result<Option<StreamerEvent>>` - Ok(Some(event)) if an event was received,
    ///   Ok(None) if the event was ignored, Err if an error occurred (including a
    ///   lost connection, see [`Self::is_connection_lost`])
    pub async fn receive_event_from_channel(
        &mut self,
        channel_id: u64,
    ) -> Result<Option<StreamerEvent>> {
        let mut lost = self.lost.clone();
        if *lost.borrow() {
            error!("dxLink connection lost; cannot receive on channel {}", channel_id);
            return Err(connection_lost_error());
        }

        let receiver = self
            .receivers
            .get_mut(&channel_id)
            .ok_or_else(|| -> TastyError {
                error!(
                    "Attempted to receive events from non-existent channel {}",
                    channel_id
                );
                QuoteStreamingError::Streamer(format!("Channel {} does not exist", channel_id))
                    .into()
            })?;

        loop {
            let received = tokio::select! {
                received = receiver.recv() => received,
                () = wait_until_lost(&mut lost) => {
                    error!("dxLink connection lost while receiving on channel {}", channel_id);
                    return Err(connection_lost_error());
                }
            };
            match received {
                Ok(feed_event) => {
                    // Process the event based on its type
                    match &feed_event {
                        DxLinkFeedEvent::Quote(quote_event) => {
                            debug!(
                                "Received quote event for symbol: {} on channel {}",
                                quote_event.event_symbol, channel_id
                            );
                            let quote_data = QuoteData {
                                symbol: quote_event.event_symbol.clone(),
                                bid_price: quote_event.bid_price.as_ref().map(|jd| jd.to_f64()),
                                ask_price: quote_event.ask_price.as_ref().map(|jd| jd.to_f64()),
                                bid_size: quote_event.bid_size.as_ref().map(|jd| jd.to_f64()),
                                ask_size: quote_event.ask_size.as_ref().map(|jd| jd.to_f64()),
                                event_time: quote_event.event_time,
                                day_volume: None,
                            };
                            return Ok(Some(StreamerEvent {
                                event_type: "Quote".to_string(),
                                data: StreamerEventData::Quote(quote_data),
                            }));
                        }
                        DxLinkFeedEvent::Trade(trade_event) => {
                            debug!(
                                "Received trade event for symbol: {} on channel {}",
                                trade_event.event_symbol, channel_id
                            );
                            // We convert trade events to QuoteData, carrying day_volume through
                            let quote_data = QuoteData {
                                symbol: trade_event.event_symbol.clone(),
                                bid_price: None,
                                ask_price: trade_event.price.as_ref().map(|jd| jd.to_f64()),
                                bid_size: None,
                                ask_size: trade_event.size.as_ref().map(|jd| jd.to_f64()),
                                event_time: trade_event.event_time,
                                day_volume: trade_event.day_volume.as_ref().map(|jd| jd.to_f64()),
                            };
                            return Ok(Some(StreamerEvent {
                                event_type: "Trade".to_string(),
                                data: StreamerEventData::Quote(quote_data),
                            }));
                        }
                        DxLinkFeedEvent::Greeks(greeks_event) => {
                            debug!(
                                "Received Greeks event for symbol: {} on channel {}",
                                greeks_event.event_symbol, channel_id
                            );
                            let greeks_data = GreeksData {
                                symbol: greeks_event.event_symbol.clone(),
                                volatility: greeks_event.volatility.as_ref().map(|jd| jd.to_f64()),
                                delta: greeks_event.delta.as_ref().map(|jd| jd.to_f64()),
                                gamma: greeks_event.gamma.as_ref().map(|jd| jd.to_f64()),
                                theta: greeks_event.theta.as_ref().map(|jd| jd.to_f64()),
                                rho: greeks_event.rho.as_ref().map(|jd| jd.to_f64()),
                                vega: greeks_event.vega.as_ref().map(|jd| jd.to_f64()),
                                event_time: greeks_event.event_time,
                            };
                            return Ok(Some(StreamerEvent {
                                event_type: "Greeks".to_string(),
                                data: StreamerEventData::Greeks(greeks_data),
                            }));
                        }
                        DxLinkFeedEvent::Summary(summary_event) => {
                            debug!(
                                "Received Summary event for symbol: {} on channel {}",
                                summary_event.event_symbol, channel_id
                            );
                            let summary_data = SummaryData {
                                symbol: summary_event.event_symbol.clone(),
                                day_open_price: summary_event.day_open_price.as_ref().map(|jd| jd.to_f64()),
                                day_high_price: summary_event.day_high_price.as_ref().map(|jd| jd.to_f64()),
                                day_low_price: summary_event.day_low_price.as_ref().map(|jd| jd.to_f64()),
                                day_close_price: summary_event.day_close_price.as_ref().map(|jd| jd.to_f64()),
                                prev_day_close_price: summary_event.prev_day_close_price.as_ref().map(|jd| jd.to_f64()),
                                open_interest: summary_event.open_interest.map(|oi| oi as f64),
                                event_time: summary_event.event_time,
                            };
                            return Ok(Some(StreamerEvent {
                                event_type: "Summary".to_string(),
                                data: StreamerEventData::Summary(summary_data),
                            }));
                        }
                        _ => {
                            debug!(
                                "Ignoring unsupported dxLink event type on channel {}: {:?}",
                                channel_id, feed_event
                            );
                            continue;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!(
                        "Quote streamer on channel {} lagged, skipped {} messages.",
                        channel_id, n
                    );
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    error!("Streamer channel {} unexpectedly closed", channel_id);
                    return Err(TastyError::from(QuoteStreamingError::Event(format!(
                        "Streamer channel {} unexpectedly closed",
                        channel_id
                    ))));
                }
            }
        }
    }

    /// Receives the next event from any channel
    ///
    /// # Returns
    /// * `Result<Option<(u64, StreamerEvent)>>` - Ok(Some((channel_id, event))) if an event was received,
    ///   Ok(None) if all channels are closed, Err if an error occurred
    pub async fn receive_event(&mut self) -> Result<Option<(u64, StreamerEvent)>> {
        if self.receivers.is_empty() {
            return Err(TastyError::from(QuoteStreamingError::Streamer(
                "No channels available to receive events from".to_string(),
            )));
        }

        // Collect all channel IDs first to avoid borrowing issues
        let channel_ids: Vec<u64> = self.receivers.keys().copied().collect();

        // Iterate over the collected channel IDs
        for channel_id in channel_ids {
            // Check if this channel still exists (might have been removed by another iteration)
            if !self.receivers.contains_key(&channel_id) {
                continue;
            }

            match self.receive_event_from_channel(channel_id).await {
                Ok(Some(event)) => return Ok(Some((channel_id, event))),
                Ok(None) => continue,
                Err(e) => {
                    // Check if this is an API error about closed channels
                    match &e {
                        TastyError::Api(api_err)
                            if api_err.message.contains("unexpectedly closed") =>
                        {
                            // Channel is closed, remove it
                            self.receivers.remove(&channel_id);
                            continue;
                        }
                        _ => return Err(e),
                    }
                }
            }
        }

        // If we got here, we checked all channels and none had events
        Ok(None)
    }

    /// Get all active channel IDs
    ///
    /// # Returns
    /// * `Vec<u64>` - List of active channel IDs
    pub fn get_channel_ids(&self) -> Vec<u64> {
        self.feeds.keys().copied().collect()
    }
}

/// dxFeed event flag: the event removes the bar at its time.
const FLAG_REMOVE_EVENT: u64 = 0x02;
/// dxFeed event flags that mark the last event of a snapshot (SNAPSHOT_END, SNAPSHOT_SNIP).
const FLAGS_SNAPSHOT_DONE: u64 = 0x08 | 0x10;
/// A dxLink candle snapshot holds at most 8,000 bars; the data channel must hold them all.
const CANDLE_DATA_CHANNEL_CAPACITY: usize = 16_384;
/// How long to keep reading after the snapshot-end event. dxlink-rs forwards each
/// FEED_DATA message from its own task, so the message carrying the end marker can
/// overtake earlier ones.
const CANDLE_SNAPSHOT_GRACE: Duration = Duration::from_millis(300);
/// Fields requested for Candle events (the server's default set has no eventFlags).
const CANDLE_FIELDS: [&str; 9] = [
    "eventType",
    "eventSymbol",
    "eventFlags",
    "time",
    "open",
    "high",
    "low",
    "close",
    "volume",
];

/// A dxLink channel for candle history, separate from the quote channels.
///
/// It shares the streamer's connection but not its channel maps, so
/// [`DxLinkQuoteStreamer::receive_event`] never sees candle events and a candle
/// fetch never waits on the quote loop. One fetch at a time per channel.
pub struct CandleChannel {
    feed: Feed,
    receiver: broadcast::Receiver<DxLinkFeedEvent>,
    lost: watch::Receiver<bool>,
}

impl CandleChannel {
    /// Fetches the candle snapshot of `symbol` (e.g. `SPY{=5m}`) from `from_time_ms`
    /// (epoch milliseconds) to now: subscribes, collects until the snapshot ends,
    /// unsubscribes. Bars come back sorted by time, one per time, with removed bars
    /// dropped. Bars the feed has no trade for keep a `NaN` close.
    ///
    /// dxLink returns at most the 8,000 newest bars; an older `from_time_ms` is clipped.
    /// A symbol the feed does not know sends nothing, so it ends in the timeout error.
    pub async fn fetch_snapshot(
        &mut self,
        symbol: &str,
        from_time_ms: u64,
        timeout: Duration,
    ) -> Result<Vec<CandleData>> {
        // Drop what a previous fetch left behind (live updates sent before its unsubscribe landed).
        while !matches!(
            self.receiver.try_recv(),
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed)
        ) {}

        let subscription = serde_json::json!({
            "type": "Candle",
            "symbol": symbol,
            "fromTime": from_time_ms,
        });
        debug!("Subscribing to candle snapshot {} from {}", symbol, from_time_ms);
        self.feed
            .add_subscriptions(vec![subscription])
            .await
            .map_err(|e| -> TastyError {
                error!("Failed to subscribe to candles for {}: {}", symbol, e);
                QuoteStreamingError::Subscription(format!("dxLink subscription error: {}", e))
                    .into()
            })?;

        let collected =
            collect_candle_snapshot(&mut self.receiver, &mut self.lost, symbol, timeout).await;

        let unsubscribe = serde_json::json!({ "type": "Candle", "symbol": symbol });
        if let Err(e) = self.feed.remove_subscriptions(vec![unsubscribe]).await {
            warn!("Failed to unsubscribe from candles for {}: {}", symbol, e);
        }

        match &collected {
            Ok(bars) => info!("Candle snapshot for {}: {} bars", symbol, bars.len()),
            Err(e) => error!("Candle snapshot for {} failed: {}", symbol, e),
        }
        collected
    }

    /// Closes the channel.
    pub async fn close(mut self) {
        self.feed.close().await;
    }
}

/// Closes a candle feed that never reached the caller, because the open failed or its
/// future was dropped after the channel was registered.
struct CloseFeedUnlessReturned(Option<Feed>);

impl Drop for CloseFeedUnlessReturned {
    fn drop(&mut self) {
        let Some(mut feed) = self.0.take() else { return };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            debug!("Candle channel open abandoned; closing its feed");
            handle.spawn(async move {
                feed.close().await;
            });
        }
    }
}

/// Reads Candle events for `symbol` until the snapshot-end flag, then for a short
/// grace period; returns the bars sorted by time.
async fn collect_candle_snapshot(
    receiver: &mut broadcast::Receiver<DxLinkFeedEvent>,
    lost: &mut watch::Receiver<bool>,
    symbol: &str,
    timeout: Duration,
) -> Result<Vec<CandleData>> {
    let mut bars: BTreeMap<u64, CandleData> = BTreeMap::new();
    let mut deadline = tokio::time::Instant::now() + timeout;
    let mut done = false;

    loop {
        let received = tokio::select! {
            received = receiver.recv() => received,
            () = wait_until_lost(lost) => return Err(connection_lost_error()),
            () = tokio::time::sleep_until(deadline) => {
                if done {
                    return Ok(bars.into_values().collect());
                }
                return Err(TastyError::from(QuoteStreamingError::Event(format!(
                    "Timed out after {:?} waiting for the candle snapshot of {} ({} bars received)",
                    timeout,
                    symbol,
                    bars.len()
                ))));
            }
        };
        let candle = match received {
            Ok(DxLinkFeedEvent::Candle(candle)) if candle.event_symbol == symbol => candle,
            Ok(_) => continue,
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                return Err(TastyError::from(QuoteStreamingError::Event(format!(
                    "Candle snapshot of {} is incomplete: receiver lagged, {} events skipped",
                    symbol, skipped
                ))));
            }
            Err(broadcast::error::RecvError::Closed) => {
                return Err(TastyError::from(QuoteStreamingError::Event(format!(
                    "Candle channel closed while reading the snapshot of {}",
                    symbol
                ))));
            }
        };

        let flags = candle.event_flags.unwrap_or(0);
        if let Some(time) = candle.time {
            if flags & FLAG_REMOVE_EVENT != 0 {
                bars.remove(&time);
            } else {
                let value = |v: &Option<dxlink_rs::feed::JSONDouble>| {
                    v.as_ref().map_or(f64::NAN, |jd| jd.to_f64())
                };
                bars.insert(
                    time,
                    CandleData {
                        symbol: candle.event_symbol.clone(),
                        time,
                        open: value(&candle.open),
                        high: value(&candle.high),
                        low: value(&candle.low),
                        close: value(&candle.close),
                        volume: value(&candle.volume),
                    },
                );
            }
        }
        if !done && flags & FLAGS_SNAPSHOT_DONE != 0 {
            done = true;
            deadline = tokio::time::Instant::now() + CANDLE_SNAPSHOT_GRACE;
        }
    }
}

impl DxLinkQuoteStreamer {
    /// Opens a [`CandleChannel`] on this streamer's connection.
    pub async fn open_candle_channel(&self) -> Result<CandleChannel> {
        if self.is_connection_lost() {
            error!("dxLink connection lost; cannot open a candle channel");
            return Err(connection_lost_error());
        }
        let options = FeedOptions {
            data_channel_capacity: CANDLE_DATA_CHANNEL_CAPACITY,
            ..FeedOptions::default()
        };
        let feed = Feed::new(
            self.client.clone(),
            FeedContract::Auto,
            Some(options),
            Some(FeedDataFormat::Full),
        )
        .await
        .map_err(|e| -> TastyError {
            error!("Failed to create candle feed: {}", e);
            QuoteStreamingError::Streamer(format!("Failed to create candle feed: {}", e)).into()
        })?;
        let mut unreturned = CloseFeedUnlessReturned(Some(feed.clone()));

        // The field list is only sent once the channel is open.
        let opened = tokio::time::timeout(Duration::from_secs(10), async {
            while feed.state() != DxLinkChannelState::Opened {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        if opened.is_err() {
            error!("Timeout waiting for the candle channel to open");
            return Err(TastyError::from(QuoteStreamingError::Streamer(
                "Timeout waiting for the candle channel to open".to_string(),
            )));
        }
        let fields = CANDLE_FIELDS.iter().map(|f| f.to_string()).collect();
        feed.configure(FeedAcceptConfig {
            accept_aggregation_period: None,
            accept_data_format: Some(FeedDataFormat::Full),
            accept_event_fields: Some(HashMap::from([("Candle".to_string(), fields)])),
        })
        .await
        .map_err(|e| -> TastyError {
            error!("Failed to configure candle feed: {}", e);
            QuoteStreamingError::Streamer(format!("Failed to configure candle feed: {}", e)).into()
        })?;

        let receiver = feed.subscribe_to_data_events();
        unreturned.0 = None;
        debug!("Candle channel opened");
        Ok(CandleChannel {
            feed,
            receiver,
            lost: self.lost.clone(),
        })
    }
}

impl TastyTrade {
    /// Creates a new DxLink quote streamer with multi-channel support
    ///
    /// This method:
    /// 1. Fetches the necessary tokens
    /// 2. Creates and configures the WebSocket client
    /// 3. Establishes the connection
    /// 4. Waits for authentication
    /// 5. Returns the streamer instance (channels can be created separately)
    ///
    /// # Returns
    /// * `Result<DxLinkQuoteStreamer>` - The configured quote streamer if successful
    pub async fn create_dxlink_quote_streamer(&self) -> Result<DxLinkQuoteStreamer> {
        info!("Starting to create DxLink quote streamer");

        // Fetch tokens
        info!("Fetching API quote tokens");
        let tokens = match self.get::<ApiQuoteTokensData, _>("/api-quote-tokens").await {
            Ok(t) => {
                info!("Successfully fetched API quote tokens");
                debug!("Using dxLink URL: {}", t.dxlink_url);
                debug!("Token length: {}", t.token.len());
                t
            }
            Err(e) => {
                error!("Failed to fetch API quote tokens: {}", e);
                error!("Error details: {:?}", e);
                return Err(e);
            }
        };

        // Create client configuration
        debug!("Creating DxLink WebSocket client configuration");
        let config = DxLinkWebSocketClientConfig::default();

        // Create and wrap client
        debug!("Creating DxLink WebSocket client");
        let client = DxLinkWebSocketClient::new(config);
        let client_arc_mutex = Arc::<Mutex<DxLinkWebSocketClient>>::new(Mutex::new(client));

        // Add state listeners for debugging
        info!("Setting up DxLink client state listeners");
        {
            let client_guard = client_arc_mutex.lock().await;
            let _ = client_guard
                .add_connection_state_listener(Box::new(|new_state, old_state| {
                    info!(
                        "Connection State Change: {:?} -> {:?}",
                        old_state, new_state
                    );
                }))
                .await;
            let _ = client_guard
                .add_auth_state_listener(Box::new(|new_state, old_state| {
                    info!("Auth State Change: {:?} -> {:?}", old_state, new_state);
                }))
                .await;
            let _ = client_guard
                .add_error_listener(Box::new(|error| {
                    error!("dxLink Error: {:?}", error);
                }))
                .await;
        }
        let link_watch = LinkWatch::install(&*client_arc_mutex.lock().await).await;

        // Set auth token and connect
        info!("Setting auth token");
        match client_arc_mutex
            .lock()
            .await
            .set_auth_token(tokens.token.clone())
            .await
        {
            Ok(_) => debug!("Auth token set successfully"),
            Err(e) => {
                error!("Failed to set auth token: {}", e);
                return Err(TastyError::from(QuoteStreamingError::Authentication(
                    format!("Failed to set auth token: {}", e),
                )));
            }
        }

        info!("Connecting to WebSocket at URL: {}", tokens.dxlink_url);
        match client_arc_mutex
            .lock()
            .await
            .connect(tokens.dxlink_url.clone())
            .await
        {
            Ok(_) => debug!("WebSocket connect request sent successfully"),
            Err(e) => {
                error!("Failed to connect to WebSocket: {}", e);
                return Err(TastyError::from(QuoteStreamingError::Connection(format!(
                    "Failed to connect: {}",
                    e
                ))));
            }
        }

        // Wait for connection
        info!("Waiting for WebSocket connection to establish");
        match tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let state = client_arc_mutex.lock().await.get_connection_state().await;
                debug!("Current connection state: {:?}", state);
                if state == DxLinkConnectionState::Connected {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        {
            Ok(_) => info!("WebSocket connection established"),
            Err(_) => {
                error!("Timeout waiting for dxLink connection");
                return Err(TastyError::from(QuoteStreamingError::Connection(
                    "Timeout waiting for dxLink connection".to_string(),
                )));
            }
        }

        // Check and wait for authorization
        info!("Checking authentication state");
        let auth_state = client_arc_mutex.lock().await.get_auth_state().await;
        debug!("Current auth state: {:?}", auth_state);

        if auth_state != DxLinkAuthState::Authorized {
            info!("Not authorized yet, sending auth message");
            match client_arc_mutex
                .lock()
                .await
                .send_auth_message(tokens.token.clone())
                .await
            {
                Ok(_) => debug!("Auth message sent successfully"),
                Err(e) => {
                    error!("Failed to send auth message: {}", e);
                    return Err(TastyError::from(QuoteStreamingError::Authentication(
                        format!("Failed to send auth message: {}", e),
                    )));
                }
            }

            info!("Waiting for authorization");
            match tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let state = client_arc_mutex.lock().await.get_auth_state().await;
                    debug!("Current auth state: {:?}", state);
                    if state == DxLinkAuthState::Authorized {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            {
                Ok(_) => info!("DxLink client authorized successfully"),
                Err(_) => {
                    error!("Timeout waiting for dxLink authorization");
                    return Err(TastyError::from(QuoteStreamingError::Authentication(
                        "Timeout waiting for dxLink authorization".to_string(),
                    )));
                }
            }
        } else {
            warn!("dxLink connection established, but no auth token was set/sent. Assuming auth not required.");
        }

        info!("DxLink client connected and authorized.");

        // From here on, any move away from connected + authorized means the session is gone.
        link_watch.arm();

        // Return new streamer with empty channel collections
        info!("Creating DxLink quote streamer instance");
        Ok(DxLinkQuoteStreamer {
            feeds: HashMap::new(),
            client: client_arc_mutex,
            receivers: HashMap::new(),
            lost: link_watch.lost,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Yields until the client's spawned listener tasks have run.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    async fn armed_watch() -> (DxLinkWebSocketClient, LinkWatch) {
        let client = DxLinkWebSocketClient::new(DxLinkWebSocketClientConfig::default());
        let watch = LinkWatch::install(&client).await;
        client.set_connection_state(DxLinkConnectionState::Connected);
        client.set_auth_state(DxLinkAuthState::Authorized);
        settle().await;
        watch.arm();
        (client, watch)
    }

    fn candle(symbol: &str, time: u64, close: f64, flags: u64) -> DxLinkFeedEvent {
        serde_json::from_value(serde_json::json!({
            "eventType": "Candle",
            "eventSymbol": symbol,
            "eventFlags": flags,
            "time": time,
            "open": close,
            "high": close,
            "low": close,
            "close": close,
            "volume": 10.0,
        }))
        .expect("candle event")
    }

    fn never_lost() -> (watch::Sender<bool>, watch::Receiver<bool>) {
        watch::channel(false)
    }

    #[tokio::test]
    async fn candle_snapshot_is_sorted_deduplicated_and_ends_on_the_flag() {
        let (tx, mut rx) = broadcast::channel(64);
        let (_lost_tx, mut lost) = never_lost();
        // Newest first, as dxLink sends it; another symbol, a removed bar and a
        // late update of the newest bar are mixed in.
        tx.send(candle("SPY{=d}", 300, 3.0, 0x04)).unwrap();
        tx.send(candle("QQQ{=d}", 300, 9.0, 0)).unwrap();
        tx.send(candle("SPY{=d}", 200, 2.0, 0)).unwrap();
        tx.send(candle("SPY{=d}", 100, 1.0, 0)).unwrap();
        tx.send(candle("SPY{=d}", 200, 0.0, 0x02)).unwrap();
        tx.send(candle("SPY{=d}", 50, f64::NAN, 0x08 | 0x02)).unwrap();
        tx.send(candle("SPY{=d}", 300, 3.5, 0)).unwrap();

        let bars = collect_candle_snapshot(&mut rx, &mut lost, "SPY{=d}", Duration::from_secs(5))
            .await
            .expect("snapshot");

        let seen: Vec<(u64, f64)> = bars.iter().map(|b| (b.time, b.close)).collect();
        assert_eq!(seen, vec![(100, 1.0), (300, 3.5)]);
    }

    #[tokio::test]
    async fn candle_snapshot_without_an_end_flag_times_out() {
        let (tx, mut rx) = broadcast::channel(8);
        let (_lost_tx, mut lost) = never_lost();
        tx.send(candle("SPY{=d}", 100, 1.0, 0)).unwrap();

        let result =
            collect_candle_snapshot(&mut rx, &mut lost, "SPY{=d}", Duration::from_millis(50)).await;

        let message = format!("{:?}", result.expect_err("timeout"));
        assert!(message.contains("Timed out"), "{message}");
    }

    #[tokio::test]
    async fn candle_snapshot_fails_when_the_receiver_lagged() {
        let (tx, mut rx) = broadcast::channel(2);
        let (_lost_tx, mut lost) = never_lost();
        for time in 0..5 {
            tx.send(candle("SPY{=d}", time, 1.0, 0)).unwrap();
        }

        let result =
            collect_candle_snapshot(&mut rx, &mut lost, "SPY{=d}", Duration::from_secs(5)).await;

        let message = format!("{:?}", result.expect_err("lagged"));
        assert!(message.contains("lagged"), "{message}");
    }

    #[tokio::test]
    async fn candle_snapshot_fails_when_the_connection_is_lost() {
        let (_tx, mut rx) = broadcast::channel::<DxLinkFeedEvent>(2);
        let (lost_tx, mut lost) = never_lost();
        lost_tx.send_replace(true);

        let result =
            collect_candle_snapshot(&mut rx, &mut lost, "SPY{=d}", Duration::from_secs(5)).await;

        let message = format!("{:?}", result.expect_err("lost"));
        assert!(message.contains("connection lost"), "{message}");
    }

    fn streamer_with(lost: watch::Receiver<bool>) -> (DxLinkQuoteStreamer, broadcast::Sender<DxLinkFeedEvent>) {
        let (tx, rx) = broadcast::channel(16);
        let client = DxLinkWebSocketClient::new(DxLinkWebSocketClientConfig::default());
        let streamer = DxLinkQuoteStreamer {
            feeds: HashMap::new(),
            client: Arc::new(Mutex::new(client)),
            receivers: HashMap::from([(1, rx)]),
            lost,
        };
        (streamer, tx)
    }

    #[tokio::test]
    async fn not_connected_after_ready_latches_lost() {
        let (client, watch) = armed_watch().await;
        assert!(!*watch.lost.borrow());

        client.set_connection_state(DxLinkConnectionState::NotConnected);
        settle().await;
        assert!(*watch.lost.borrow());

        // The latch never clears, even if the client reports connected again.
        client.set_connection_state(DxLinkConnectionState::Connected);
        settle().await;
        assert!(*watch.lost.borrow());
    }

    #[tokio::test]
    async fn unauthorized_after_ready_latches_lost() {
        let (client, watch) = armed_watch().await;
        client.set_auth_state(DxLinkAuthState::Unauthorized);
        settle().await;
        assert!(*watch.lost.borrow());
    }

    #[tokio::test]
    async fn state_changes_before_arming_do_not_latch() {
        let client = DxLinkWebSocketClient::new(DxLinkWebSocketClientConfig::default());
        let watch = LinkWatch::install(&client).await;
        client.set_connection_state(DxLinkConnectionState::Connecting);
        client.set_auth_state(DxLinkAuthState::Authorizing);
        settle().await;
        assert!(!*watch.lost.borrow());
    }

    #[tokio::test]
    async fn receive_event_errors_when_connection_is_lost_while_waiting() {
        let (lost_tx, lost_rx) = watch::channel(false);
        let (mut streamer, _feed_tx) = streamer_with(lost_rx);
        assert!(!streamer.is_connection_lost());

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            lost_tx.send_replace(true);
            // Keep the sender alive, as the client's listeners do.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        // The feed sender stays alive, so without the latch this would block forever.
        let result = tokio::time::timeout(Duration::from_secs(2), streamer.receive_event())
            .await
            .expect("receive_event must return once the connection is lost");
        assert!(result.is_err());
        assert!(streamer.is_connection_lost());
    }

    #[tokio::test]
    async fn receive_event_errors_immediately_when_already_lost() {
        let (_lost_tx, lost_rx) = watch::channel(true);
        let (mut streamer, _feed_tx) = streamer_with(lost_rx);
        let result = tokio::time::timeout(Duration::from_millis(100), streamer.receive_event())
            .await
            .expect("receive_event must not block when the connection is already lost");
        let err = result.expect_err("lost connection must be an error");
        assert!(format!("{err:?}").contains("connection lost"), "unexpected error: {err:?}");
    }

    #[tokio::test]
    async fn receive_event_keeps_waiting_while_connected() {
        let (_lost_tx, lost_rx) = watch::channel(false);
        let (mut streamer, _feed_tx) = streamer_with(lost_rx);
        let waited = tokio::time::timeout(Duration::from_millis(100), streamer.receive_event()).await;
        assert!(waited.is_err(), "a quiet but healthy stream must keep waiting");
    }
    /// A server that completes SETUP but never authorizes, so a channel open stays
    /// pending; it records the CHANNEL_CANCEL messages the client sends.
    async fn unauthorized_server() -> (String, Arc<std::sync::Mutex<Vec<u64>>>) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::protocol::Message as WsMessage;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let cancelled = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = cancelled.clone();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (mut write, mut read) =
                tokio_tungstenite::accept_async(stream).await.unwrap().split();
            while let Some(Ok(WsMessage::Text(text))) = read.next().await {
                let value: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
                match value["type"].as_str() {
                    Some("SETUP") => {
                        let setup = serde_json::json!({"type": "SETUP", "channel": 0,
                            "version": "0.1-test", "keepaliveTimeout": 60,
                            "acceptKeepaliveTimeout": 60});
                        if write.send(WsMessage::Text(setup.to_string().into())).await.is_err() {
                            return;
                        }
                    }
                    Some("CHANNEL_CANCEL") => {
                        seen.lock().unwrap().push(value["channel"].as_u64().unwrap());
                    }
                    _ => {}
                }
            }
        });
        (url, cancelled)
    }

    #[tokio::test]
    async fn abandoned_candle_channel_open_closes_its_feed() {
        let (url, cancelled) = unauthorized_server().await;
        let (_lost_tx, lost_rx) = watch::channel(false);
        let (streamer, _feed_tx) = streamer_with(lost_rx);
        streamer.client.lock().await.connect(url).await.expect("connect");
        for _ in 0..200 {
            if streamer.client.lock().await.connection_state().await
                == DxLinkConnectionState::Connected
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // The channel never opens (no authorization); drop the open while it waits.
        let open = streamer.open_candle_channel();
        assert!(tokio::time::timeout(Duration::from_millis(200), open).await.is_err());

        for _ in 0..200 {
            if *cancelled.lock().unwrap() == vec![1] {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the abandoned candle channel was never cancelled: {:?}", cancelled.lock().unwrap());
    }
}
