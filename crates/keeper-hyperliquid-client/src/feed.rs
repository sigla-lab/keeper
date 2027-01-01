use crate::{
    client::{Client, Inner, ReadError},
    event::{
        Event, Fill, History, Message, Subscription, TwapFill, UserFills, UserTwapFills,
        WireCandle, WirePrice,
    },
    merge::{Candles, Fills, Orders},
    transport::{Lost, Socket},
};
use futures_util::stream::{FuturesUnordered, StreamExt};
use keeper_events::{Candle, CandleInterval, Funding, Timestamp};
use keeper_hyperliquid::Address;
use serde_json::json;
use std::{convert::Infallible, future::Future, pin::pin, sync::Arc, time::Duration};
use tokio::{
    select,
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    task::JoinHandle,
    time::{Instant, sleep, timeout},
    try_join,
};

const ACK_TIMEOUT: Duration = Duration::from_secs(10);
/// Doubles from the first to the second. Hyperliquid allows 30 new connections a
/// minute per IP address.
const RETRY: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(30));
/// A connection that lasted this long was a good one.
const STABLE: Duration = Duration::from_secs(60);

/// What a [`Feed`] is to deliver.
#[derive(Clone, Debug)]
pub struct FeedConfig {
    /// The account, not its agent: for an agent, Hyperliquid reports nothing.
    pub user: Address,
    /// Deliver fills and order updates from this time on. After a restart, go back
    /// to a minute before the last one that was stored, since they do not always
    /// arrive in the order of their time, and drop what is there already.
    pub since: Timestamp,
    pub candles: Vec<CandleConfig>,
    /// Markets to deliver the mark price of.
    pub prices: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct CandleConfig {
    pub market: String,
    pub interval: CandleInterval,
    /// The open time of the last candle that was delivered before. The feed goes
    /// on with the next one. `None` starts with the one that is open now.
    pub after: Option<Timestamp>,
}

/// The fills, order updates and candles of one account, over one WebSocket that
/// is replaced whenever it breaks. Ends when it is dropped.
pub struct Feed {
    events: UnboundedReceiver<Event>,
    task: JoinHandle<()>,
}

impl Client {
    /// Read the account's fills since an order was sent, for reconciliation
    /// after a terminal report. Refuse to infer a remainder from a cut history.
    pub async fn fills_since(
        &self,
        user: Address,
        since: Timestamp,
    ) -> Result<Vec<Fill>, ReadError> {
        let (fills, cut) =
            all_pages(since, |start| self.0.fills(user, start), |fill| fill.time).await?;
        if cut || Fills::new(since).is_cut_off(&fills) {
            return Err(ReadError::Connection(
                "the fill history is incomplete".into(),
            ));
        }
        Ok(Fills::new(since).add(fills))
    }

    /// Every funding payment since `since`, oldest first. Neighboring pages overlap,
    /// so a payment can be there twice.
    pub async fn funding_since(
        &self,
        user: Address,
        since: Timestamp,
    ) -> Result<Vec<Funding>, ReadError> {
        let read = |start| self.0.funding(user, start);
        let (payments, cut) = all_pages(since, read, |payment| payment.time).await?;
        if cut {
            return Err(ReadError::Connection(
                "the funding history is incomplete".into(),
            ));
        }
        Ok(payments)
    }

    /// Starts a feed. If all of [`Config::websockets`](crate::Config::websockets)
    /// are in use, it stays silent until another feed is dropped.
    ///
    /// # Panics
    ///
    /// Outside of a Tokio runtime.
    pub fn feed(&self, config: FeedConfig) -> Feed {
        let (sender, events) = unbounded_channel();
        let worker = Worker {
            client: self.0.clone(),
            events: sender,
            user: config.user,
            fills: Fills::new(config.since),
            twap_fills: Fills::new(config.since),
            orders: Orders::new(config.since),
            candles: config.candles.into_iter().map(Track::new).collect(),
            prices: config.prices,
            markets_checked: false,
        };
        Feed {
            events,
            task: tokio::spawn(worker.run()),
        }
    }
}

impl Feed {
    /// Waits for the next event. Can be dropped without losing one. `None` means
    /// that the feed has failed for good, which is a bug.
    pub async fn next(&mut self) -> Option<Event> {
        self.events.recv().await
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Worker {
    client: Arc<Inner>,
    events: UnboundedSender<Event>,
    user: Address,
    fills: Fills,
    twap_fills: Fills,
    orders: Orders,
    candles: Vec<Track>,
    prices: Vec<String>,
    markets_checked: bool,
}

/// One candle subscription.
struct Track {
    market: String,
    interval: CandleInterval,
    candles: Candles,
    /// What arrives while the candles missed before are still being read.
    held: Option<Vec<Candle>>,
    refused: bool,
}

impl Track {
    fn new(config: CandleConfig) -> Self {
        Self {
            market: config.market,
            interval: config.interval,
            candles: Candles::new(config.after),
            held: None,
            refused: false,
        }
    }
}

impl Worker {
    async fn run(mut self) {
        let client = self.client.clone();
        let _connection = client.websockets.acquire().await;
        let mut delay = RETRY.0;
        loop {
            let started = Instant::now();
            let Err(Lost(reason)) = self.session().await;
            self.emit(Event::Down { reason });
            if started.elapsed() >= STABLE {
                delay = RETRY.0;
            }
            sleep(delay).await;
            delay = (delay * 2).min(RETRY.1);
        }
    }

    /// One connection, from the first subscription until it breaks.
    ///
    /// Subscribing comes first and reading the history second, so that the two
    /// overlap. What arrives in between is held back until the history is in.
    async fn session(&mut self) -> Result<Infallible, Lost> {
        self.check_markets().await?;
        let mut socket = self.client.transport.websocket().await?;
        let mut held = Vec::new();
        self.subscribe(&mut socket, &mut held).await?;

        let client = self.client.clone();
        let gaps = self.missed_candles().into_iter();
        let mut missed: FuturesUnordered<_> = gaps.map(|gap| gap.read(&client)).collect();
        for message in self.catch_up(&client, &mut socket).await? {
            held.push(message);
        }
        for message in held {
            self.handle(message);
        }
        self.emit(Event::Live);
        loop {
            select! {
                Some((gap, candles)) = missed.next() => match candles {
                    Ok(candles) => self.close_gap(gap.index, candles),
                    Err(error) => {
                        self.emit(Event::CandlesDelayed {
                            market: gap.market.clone(),
                            interval: gap.interval,
                            reason: error.to_string(),
                        });
                        missed.push(gap.read(&client));
                    }
                },
                message = receive(&mut socket) => self.handle(message?),
            }
        }
    }

    /// Leaves out the markets that do not exist. Seen on testnet: subscribing to
    /// one gets no answer. The server drops the whole connection, every time.
    async fn check_markets(&mut self) -> Result<(), Lost> {
        if self.markets_checked || (self.candles.is_empty() && self.prices.is_empty()) {
            return Ok(());
        }
        let markets = self.client.markets().await;
        let markets = markets.map_err(|error| Lost(format!("cannot read the markets: {error}")))?;
        let exists = |name: &str| markets.iter().any(|market| market.name == name);
        for index in 0..self.candles.len() {
            if !exists(&self.candles[index].market) {
                self.refuse(index, "no such market".into());
            }
        }
        let (prices, unknown): (Vec<_>, _) =
            self.prices.drain(..).partition(|market| exists(market));
        self.prices = prices;
        for market in unknown {
            let message = "no such market".into();
            self.emit(Event::PricesRefused { market, message });
        }
        self.markets_checked = true;
        Ok(())
    }

    fn refuse(&mut self, index: usize, message: String) {
        let track = &mut self.candles[index];
        track.refused = true;
        let (market, interval) = (track.market.clone(), track.interval);
        self.emit(Event::CandlesRefused {
            market,
            interval,
            message,
        });
    }

    /// Subscribes one by one. An answer does not reliably say which request it
    /// belongs to, and a refusal never does.
    async fn subscribe(
        &mut self,
        socket: &mut Socket,
        held: &mut Vec<Message>,
    ) -> Result<(), Lost> {
        let user = self.user;
        for own in [
            Subscription::UserFills { user },
            Subscription::UserTwapSliceFills { user },
            Subscription::OrderUpdates { user },
        ] {
            if let Ack::Refused(message) = subscribe(socket, &own, held).await? {
                return Err(Lost(format!("subscription refused: {message}")));
            }
        }
        for index in 0..self.candles.len() {
            let track = &self.candles[index];
            if track.refused {
                continue;
            }
            let candles = Subscription::Candle {
                coin: track.market.clone(),
                interval: track.interval,
            };
            if let Ack::Refused(message) = subscribe(socket, &candles, held).await? {
                self.refuse(index, message);
            }
        }
        for market in self.prices.clone() {
            let coin = market.clone();
            let prices = Subscription::ActiveAssetCtx { coin };
            if let Ack::Refused(message) = subscribe(socket, &prices, held).await? {
                self.prices.retain(|other| *other != market);
                self.emit(Event::PricesRefused { market, message });
            }
        }
        Ok(())
    }

    /// Delivers the fills and order updates since the last ones, and returns what
    /// has arrived on the socket in the meantime.
    async fn catch_up(
        &mut self,
        client: &Inner,
        socket: &mut Socket,
    ) -> Result<Vec<Message>, Lost> {
        let user = self.user;
        let (since, twap_since) = (self.fills.since(), self.twap_fills.since());
        let mut history = pin!(async {
            try_join!(
                all_pages(since, |start| client.fills(user, start), |fill| fill.time),
                all_pages(
                    twap_since,
                    |start| client.twap_fills(user, start),
                    |fill| fill.time
                ),
                client.orders(user),
            )
        });
        let mut held = Vec::new();
        let (fills, twap_fills, orders) = loop {
            select! {
                history = &mut history => {
                    break history.map_err(|error| Lost(format!("cannot read what was missed: {error}")))?;
                }
                message = receive(socket) => held.push(message?),
            }
        };
        for (what, lost) in [
            (History::Fills, fills.1 || self.fills.is_cut_off(&fills.0)),
            (
                History::TwapFills,
                twap_fills.1 || self.twap_fills.is_cut_off(&twap_fills.0),
            ),
            (History::Orders, self.orders.is_cut_off(&orders)),
        ] {
            if lost {
                self.emit(Event::HistoryLost { what });
            }
        }
        self.handle(Message::UserFills(UserFills { fills: fills.0 }));
        let twap_slice_fills = twap_fills.0.into_iter().map(TwapFill).collect();
        self.handle(Message::UserTwapSliceFills(UserTwapFills {
            twap_slice_fills,
        }));
        self.handle(Message::OrderUpdates(orders));
        Ok(held)
    }

    /// What to read about candles. Newer ones are held back until then. These
    /// questions come last in the queue, so nothing else waits for them.
    fn missed_candles(&mut self) -> Vec<Gap> {
        let mut missed = Vec::new();
        for (index, track) in self.candles.iter_mut().enumerate() {
            track.held = None;
            let Some(since) = track.candles.since().filter(|_| !track.refused) else {
                continue;
            };
            track.held = Some(Vec::new());
            missed.push(Gap {
                index,
                market: track.market.clone(),
                interval: track.interval,
                since,
                delay: Duration::ZERO,
            });
        }
        missed
    }

    fn close_gap(&mut self, index: usize, missed: Vec<Candle>) {
        let track = &mut self.candles[index];
        let held = track.held.take().unwrap_or_default();
        let since = track.candles.since();
        if missed.first().map(|candle| candle.open_time) > since {
            // Start anew. Going on would take the hole for candles without trades.
            track.candles = Candles::new(None);
            let (market, interval) = (track.market.clone(), track.interval);
            self.emit(Event::CandlesLost { market, interval });
        }
        for candle in missed.into_iter().chain(held) {
            self.handle(Message::Candle(WireCandle(candle)));
        }
    }

    fn handle(&mut self, message: Message) {
        match message {
            Message::UserFills(UserFills { fills }) => {
                let fills = self.fills.add(fills);
                fills
                    .into_iter()
                    .for_each(|fill| self.emit(Event::Fill(fill)));
            }
            Message::UserTwapSliceFills(UserTwapFills { twap_slice_fills }) => {
                let fills = twap_slice_fills.into_iter().map(|fill| fill.0).collect();
                let fills = self.twap_fills.add(fills);
                fills
                    .into_iter()
                    .for_each(|fill| self.emit(Event::Fill(fill)));
            }
            Message::OrderUpdates(updates) => {
                let updates = self.orders.add_all(updates);
                updates
                    .into_iter()
                    .for_each(|update| self.emit(Event::OrderUpdate(update)));
            }
            Message::Candle(WireCandle(candle)) => {
                let track = self.candles.iter_mut().find(|track| {
                    track.market == candle.market && track.interval == candle.interval
                });
                let Some(track) = track else { return };
                if let Some(held) = &mut track.held {
                    held.push(candle);
                    return;
                }
                for candle in track.candles.add(candle) {
                    self.emit(Event::CandleClosed(candle));
                }
            }
            Message::ActiveAssetCtx(WirePrice { coin, ctx }) => {
                self.emit(Event::MarkPrice {
                    market: coin,
                    price: ctx.mark_px,
                });
            }
            Message::Error(message) | Message::Unreadable(message) => {
                self.emit(Event::Unreadable { message });
            }
            Message::SubscriptionResponse(_) | Message::Pong => {}
        }
    }

    fn emit(&self, event: Event) {
        // Fails only while the feed is being dropped, which ends this task too.
        let _ = self.events.send(event);
    }
}

/// Candles that were missed.
struct Gap {
    index: usize,
    market: String,
    interval: CandleInterval,
    since: Timestamp,
    /// To wait before reading. Grows with every attempt.
    delay: Duration,
}

type GapRead = (Gap, Result<Vec<Candle>, ReadError>);

impl Gap {
    async fn read(mut self, client: &Inner) -> GapRead {
        sleep(self.delay).await;
        self.delay = (self.delay * 2).clamp(RETRY.0, RETRY.1);
        let candles = client.candles(&self.market, self.interval, self.since);
        let candles = candles.await;
        (self, candles)
    }
}

/// How a subscription was answered.
enum Ack {
    Accepted,
    Refused(String),
}

async fn subscribe(
    socket: &mut Socket,
    subscription: &Subscription,
    held: &mut Vec<Message>,
) -> Result<Ack, Lost> {
    let request = json!({ "method": "subscribe", "subscription": subscription });
    socket.send(request.to_string()).await?;
    let answer = async {
        loop {
            match receive(socket).await? {
                Message::SubscriptionResponse(_) => return Ok(Ack::Accepted),
                Message::Error(message) => return Ok(Ack::Refused(message)),
                message => held.push(message),
            }
        }
    };
    timeout(ACK_TIMEOUT, answer)
        .await
        .unwrap_or_else(|_| Err(Lost("a subscription was not answered".into())))
}

async fn receive(socket: &mut Socket) -> Result<Message, Lost> {
    let text = socket.next().await?;
    Ok(serde_json::from_str(&text)
        .unwrap_or_else(|error| Message::Unreadable(format!("{error}: {text}"))))
}

/// Reads page after page. Neighboring pages share what is from one millisecond.
///
/// The documentation gives two numbers for the length of a page: 2000 for fills,
/// and 500 for everything that takes a time range. A page is the last one if it is
/// shorter than either.
///
/// Also returns whether a page held a single millisecond, whose other entries cannot
/// be asked for.
async fn all_pages<T, F: Future<Output = Result<Vec<T>, ReadError>>>(
    mut start: Timestamp,
    read: impl Fn(Timestamp) -> F,
    time: impl Fn(&T) -> Timestamp,
) -> Result<(Vec<T>, bool), ReadError> {
    let (mut all, mut is_cut) = (Vec::new(), false);
    loop {
        let page = read(start).await?;
        let last = page.last().map(&time);
        let is_full = page.len() >= 500;
        all.extend(page);
        match last {
            Some(last) if is_full && last > start => start = last,
            Some(_) if is_full => {
                is_cut = true;
                start += 1;
            }
            _ => return Ok((all, is_cut)),
        }
    }
}
