//! A made-up Hyperliquid that behaves like the real one where it matters here:
//! nonces, `expiresAfter`, client order ids that may repeat, and reports that come
//! by themselves. What it does was seen on testnet; see [`crate::outcome`].

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use keeper_events::{
    Candle, CandleInterval, Decimal, Funding, Liquidity, OrderStatus, Side, Timestamp,
};
use keeper_hyperliquid::{
    Action, Address, Cloid, ExchangeError, HexBytes, Network, OrderType, Status, Tif,
};
use keeper_hyperliquid_client::{
    AccountState, Event, FeedConfig, Fill, FundsMode, Leverage, Market, NamedAgent, OpenOrder,
    OrderState, OrderUpdate, Position, ReadError, RequestLimit, Role, SendError, ServerTime,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::{Instant, sleep};

use crate::exchange::{Events, Exchange, STOPPED};
use crate::start::AGENT_NAME;

pub const T0: Timestamp = 1_800_000_000_000;
pub const ACCOUNT: Address = HexBytes([0xaa; 20]);
pub const AGENT: Address = HexBytes([0xbb; 20]);

/// What goes wrong with an action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// It never arrives, and the sender does not know.
    Lost,
    /// It arrives and is carried out, but the answer gets lost.
    AnswerLost,
    /// The sender gives up, and it arrives this many seconds later.
    Late(u64),
}

pub struct Order {
    pub state: OrderState,
    pub side: Side,
    pub builder_fee: Option<u32>,
    pub attached: Option<Cloid>,
}

pub struct Venue {
    began: Instant,
    /// Time that passed while the clocks that only count stood still.
    asleep: u64,
    pub price: Decimal,
    pub position: Decimal,
    pub liquidity: Option<Decimal>,
    pub leverage: Leverage,
    pub perp: Decimal,
    pub spot: Decimal,
    /// How many orders the user has in another market.
    pub elsewhere: u64,
    pub request_limit: RequestLimit,
    pub mode: FundsMode,
    pub role: Role,
    pub agents: Vec<NamedAgent>,
    pub approved_fee: u32,
    pub orders: Vec<Order>,
    /// Every action that arrived, whatever came of it.
    pub arrived: Vec<Action>,
    /// Every action that was sent.
    pub sent: Vec<(Action, u64, Option<Timestamp>)>,
    /// One per action other than `noop`, in the order they are sent.
    pub faults: VecDeque<Option<Fault>>,
    /// It refuses to cancel orders at this price.
    pub stubborn: Option<Decimal>,
    /// How long an action waits for its turn.
    pub queue: Duration,
    /// How long it takes to read who the agent is.
    pub answers_after: Duration,
    nonces: BTreeSet<u64>,
    /// Fills and order updates, to be told again to whoever connects.
    history: Vec<(Timestamp, Event)>,
    listener: Option<UnboundedSender<Event>>,
    /// Payments of the account. Nothing reports them by itself.
    pub funding: Vec<Funding>,
    /// Nothing can be read.
    pub is_offline: bool,
    pub silent: bool,
    pub oid_only: bool,
    pub status_delayed: bool,
    pub reply_delay: Duration,
    pub is_fee_unreadable: bool,
    /// The agent is not approved any more.
    pub is_agent_gone: bool,
}

#[derive(Clone)]
pub struct Fake(pub Rc<RefCell<Venue>>);

impl Fake {
    pub fn new() -> Self {
        Self(Rc::new(RefCell::new(Venue {
            began: Instant::now(),
            asleep: 0,
            price: Decimal::from(50_000),
            position: Decimal::ZERO,
            liquidity: None,
            leverage: Leverage {
                is_isolated: false,
                value: 20,
            },
            perp: Decimal::from(1_000),
            spot: Decimal::ZERO,
            elsewhere: 0,
            request_limit: RequestLimit {
                used: 0,
                cap: 10_000,
                surplus: 0,
            },
            mode: FundsMode::Separate,
            role: Role::Agent { user: ACCOUNT },
            agents: vec![NamedAgent {
                name: AGENT_NAME.into(),
                address: AGENT,
                valid_until: Some(T0 + 86_400_000),
            }],
            approved_fee: 50,
            orders: Vec::new(),
            arrived: Vec::new(),
            sent: Vec::new(),
            faults: VecDeque::new(),
            stubborn: None,
            queue: Duration::ZERO,
            answers_after: Duration::ZERO,
            nonces: BTreeSet::new(),
            history: Vec::new(),
            listener: None,
            funding: Vec::new(),
            is_offline: false,
            silent: false,
            oid_only: false,
            status_delayed: false,
            reply_delay: Duration::ZERO,
            is_fee_unreadable: false,
            is_agent_gone: false,
        })))
    }

    pub fn now(&self) -> Timestamp {
        self.0.borrow().now()
    }

    /// The candle of the minute that has just passed, and the price.
    pub fn close_candle(&self) {
        let venue = self.0.borrow();
        let open_time = venue.now() / 60_000 * 60_000 - 60_000;
        let price = venue.price;
        venue.tell(Event::MarkPrice {
            market: "BTC".into(),
            price,
        });
        venue.tell(Event::CandleClosed(Candle {
            market: "BTC".into(),
            interval: CandleInterval::M1,
            open_time,
            close_time: open_time + 59_999,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: Decimal::ONE,
            trades: 1,
        }));
    }

    /// The user does something by hand, without Keeper hearing of it.
    pub fn by_hand(&self, change: impl FnOnce(&mut Venue)) {
        change(&mut self.0.borrow_mut());
    }

    fn read<T>(&self, value: impl FnOnce(&Venue) -> T) -> Result<T, ReadError> {
        let venue = self.0.borrow();
        if venue.is_offline {
            return Err(ReadError::Connection("offline".into()));
        }
        Ok(value(&venue))
    }
}

impl Venue {
    fn now(&self) -> Timestamp {
        T0 + self.asleep + u64::try_from(self.began.elapsed().as_millis()).unwrap()
    }

    fn tell(&self, event: Event) {
        if let Some(listener) = &self.listener {
            let _ = listener.send(event);
        }
    }

    pub fn report(&mut self, mut event: Event) {
        if self.silent {
            return;
        }
        if self.oid_only {
            match &mut event {
                Event::Fill(fill) => fill.cloid = None,
                Event::OrderUpdate(update) => update.cloid = None,
                _ => {}
            }
        }
        self.history.push((self.now(), event.clone()));
        self.tell(event);
    }

    /// The connection is dead, and nobody has noticed.
    pub fn cut_silently(&mut self) {
        // Kept, so that the other end does not see it close.
        std::mem::forget(self.listener.take());
    }

    pub fn pass(&mut self, milliseconds: u64) {
        self.asleep += milliseconds;
    }

    /// Somebody trades with the first order.
    pub fn fill_first(&mut self) {
        let time = self.now();
        let order = &mut self.orders[0];
        let state = &mut order.state;
        state.update.status = Some(OrderStatus::Filled);
        state.update.detail = "filled".into();
        state.update.remaining_size = Decimal::ZERO;
        state.update.time = time;
        let fill = fill(state, order.side, state.limit_price, time);
        self.position += state.original_size;
        let update = state.update.clone();
        self.report(Event::Fill(fill));
        self.report(Event::OrderUpdate(update));
    }

    /// The fill is available in the account history but never reaches the socket.
    pub fn cancel_after_partial_fill(&mut self) {
        let time = self.now();
        let order = &mut self.orders[0];
        let state = &mut order.state;
        state.update.status = Some(OrderStatus::Canceled);
        state.update.detail = "selfTradeCanceled".into();
        state.update.time = time;
        let mut fill = fill(state, order.side, state.limit_price, time);
        fill.size = Decimal::new(4, 4);
        self.position += fill.size;
        self.history.push((time, Event::Fill(fill)));
        self.report(Event::HistoryLost {
            what: keeper_hyperliquid_client::History::Orders,
        });
    }

    pub fn trigger_stop(&mut self) {
        let time = self.now();
        let order = &mut self.orders[1];
        let state = &mut order.state;
        state.update.status = Some(OrderStatus::Filled);
        state.update.detail = "filled".into();
        state.update.remaining_size = Decimal::ZERO;
        state.update.time = time;
        let fill = fill(state, order.side, self.price, time);
        self.position -= state.original_size;
        self.report(Event::Fill(fill));
    }

    /// An order by hand.
    pub fn rest(&mut self, order: &keeper_hyperliquid::Order) {
        assert!(matches!(self.place(order, None), Status::Resting { .. }));
    }

    pub fn open(&self) -> impl Iterator<Item = &Order> {
        let is_open = |order: &&Order| order.state.update.status == Some(OrderStatus::Open);
        self.orders.iter().filter(is_open)
    }

    fn find(&self, cloid: Cloid) -> Option<&Order> {
        let is_it = |order: &&Order| order.state.update.cloid == Some(cloid);
        self.orders.iter().find(is_it)
    }

    fn carry_out(
        &mut self,
        action: Action,
        nonce: u64,
        expires_after: Option<Timestamp>,
    ) -> Result<Vec<Status>, SendError> {
        let refused =
            |message: String| Err(SendError::Refused(ExchangeError::Rejected { message }));
        if self.is_agent_gone {
            let signer = AGENT;
            return Err(SendError::Refused(ExchangeError::UnknownSigner { signer }));
        }
        if !self.nonces.insert(nonce) {
            return refused(format!("Invalid nonce: duplicate nonce {nonce}"));
        }
        // The nonce is gone all the same.
        if expires_after.is_some_and(|time| self.now() > time) {
            return refused("Action already expired".into());
        }
        self.arrived.push(action.clone());
        Ok(match action {
            Action::Noop => vec![],
            Action::UpdateLeverage {
                is_cross, leverage, ..
            } => {
                self.leverage = Leverage {
                    is_isolated: !is_cross,
                    value: leverage,
                };
                vec![]
            }
            Action::Order {
                orders, builder, ..
            } => {
                let fee = builder.map(|builder| builder.fee);
                if fee.is_some_and(|fee| fee > self.approved_fee) {
                    return Ok(vec![Status::Error(
                        "Builder fee has not been approved.".into(),
                    )]);
                }
                let parent = self.place(&orders[0], fee);
                if let Some(stop) = orders.get(1) {
                    let waiting = matches!(parent, Status::Resting { .. });
                    if waiting {
                        self.orders.last_mut().unwrap().attached = stop.cloid;
                    }
                    self.place(stop, fee);
                    let child = if waiting {
                        Status::WaitingForFill
                    } else {
                        Status::WaitingForTrigger
                    };
                    vec![parent, child]
                } else {
                    vec![parent]
                }
            }
            Action::CancelByCloid { cancels, .. } => vec![self.cancel(cancels[0].cloid)],
            other => panic!("Keeper does not send {other:?}"),
        })
    }

    fn place(&mut self, order: &keeper_hyperliquid::Order, builder_fee: Option<u32>) -> Status {
        let (price, size) = (Decimal::from(order.price), Decimal::from(order.size));
        let trigger = matches!(order.order_type, OrderType::Trigger { .. });
        let matches = if trigger {
            false
        } else if order.is_buy {
            price >= self.price
        } else {
            price <= self.price
        };
        let is_ioc = matches!(order.order_type, OrderType::Limit { tif: Tif::Ioc });
        let (status, detail) = if !order.reduce_only && size * price < Decimal::TEN {
            (OrderStatus::Rejected, "minTradeNtlRejected")
        } else {
            match (matches, is_ioc) {
                (true, _) => (OrderStatus::Filled, "filled"),
                (false, true) => (OrderStatus::Rejected, "iocCancelRejected"),
                (false, false) => (OrderStatus::Open, "open"),
            }
        };
        let oid = 1_000 + self.orders.len() as u64;
        let time = self.now();
        let update = OrderUpdate {
            order_id: oid,
            cloid: order.cloid,
            market: "BTC".into(),
            status: Some(status),
            remaining_size: if matches { Decimal::ZERO } else { size },
            detail: detail.into(),
            time,
        };
        let side = if order.is_buy { Side::Buy } else { Side::Sell };
        self.orders.push(Order {
            state: OrderState {
                update: update.clone(),
                limit_price: price,
                original_size: size,
            },
            side,
            builder_fee,
            attached: None,
        });
        match status {
            OrderStatus::Filled => {
                let total_size = if is_ioc {
                    self.liquidity.take().unwrap_or(size).min(size)
                } else {
                    size
                };
                self.position += if order.is_buy {
                    total_size
                } else {
                    -total_size
                };
                let state = &self.orders.last().unwrap().state;
                let mut fill = fill(state, side, self.price, time);
                fill.size = total_size;
                self.report(Event::Fill(fill));
                self.report(Event::OrderUpdate(update));
                Status::Filled {
                    oid,
                    total_size,
                    average_price: self.price,
                }
            }
            OrderStatus::Open => {
                self.report(Event::OrderUpdate(update));
                if trigger {
                    Status::WaitingForTrigger
                } else {
                    Status::Resting { oid }
                }
            }
            OrderStatus::Rejected if detail == "minTradeNtlRejected" => {
                self.report(Event::OrderUpdate(update));
                Status::Error("Order must have minimum value of $10. asset=0".into())
            }
            _ => Status::Error(
                "Order could not immediately match against any resting orders. asset=0".into(),
            ),
        }
    }

    pub fn cancel(&mut self, cloid: Cloid) -> Status {
        let price = self.find(cloid).map(|order| order.state.limit_price);
        if price.is_some() && price == self.stubborn {
            return Status::Error("Too many requests".into());
        }
        let time = self.now();
        let open = self.orders.iter_mut().find(|order| {
            order.state.update.cloid == Some(cloid)
                && order.state.update.status == Some(OrderStatus::Open)
        });
        let Some(order) = open else {
            return Status::Error(
                "Order was never placed, already canceled, or filled. asset=0".into(),
            );
        };
        let child = order.attached;
        let update = &mut order.state.update;
        update.status = Some(OrderStatus::Canceled);
        update.detail = "canceled".into();
        update.time = time;
        let update = update.clone();
        self.report(Event::OrderUpdate(update));
        if let Some(child) = child {
            self.cancel(child);
        }
        Status::Success
    }
}

impl Exchange for Fake {
    type Events = Reports;

    fn network(&self) -> Network {
        Network::Testnet
    }

    fn agent(&self) -> Address {
        AGENT
    }

    fn account(&self) -> Address {
        ACCOUNT
    }

    async fn send(
        &self,
        action: Action,
        nonce: u64,
        expires_after: Option<Timestamp>,
        is_wanted: impl Fn() -> bool,
    ) -> Result<Vec<Status>, SendError> {
        let queue = self.0.borrow().queue;
        sleep(queue).await;
        if !is_wanted() {
            return Err(SendError::NotSent(STOPPED.into()));
        }
        let fault = {
            let mut venue = self.0.borrow_mut();
            venue.sent.push((action.clone(), nonce, expires_after));
            if matches!(action, Action::Noop) {
                None
            } else {
                venue.faults.pop_front().flatten()
            }
        };
        sleep(Duration::from_millis(200)).await;
        let unknown = Err(SendError::Unknown("timed out".into()));
        match fault {
            None => {
                let result = self.0.borrow_mut().carry_out(action, nonce, expires_after);
                let delay = self.0.borrow().reply_delay;
                sleep(delay).await;
                result
            }
            Some(Fault::Lost) => unknown,
            Some(Fault::AnswerLost) => {
                let _ = self.0.borrow_mut().carry_out(action, nonce, expires_after);
                unknown
            }
            Some(Fault::Late(seconds)) => {
                let venue = self.0.clone();
                tokio::task::spawn_local(async move {
                    sleep(Duration::from_secs(seconds)).await;
                    let _ = venue.borrow_mut().carry_out(action, nonce, expires_after);
                });
                unknown
            }
        }
    }

    async fn time(&self) -> Result<ServerTime, ReadError> {
        // The time of the latest block.
        self.read(|venue| ServerTime {
            time: venue.now() - 1_000,
            round_trip: Duration::ZERO,
        })
    }

    async fn order(&self, order: Cloid) -> Result<Option<OrderState>, ReadError> {
        self.read(|venue| {
            if venue.status_delayed {
                return None;
            }
            venue.find(order).map(|order| order.state.clone())
        })
    }

    async fn open_orders(&self) -> Result<Vec<OpenOrder>, ReadError> {
        self.read(|venue| {
            venue
                .open()
                .map(|order| OpenOrder {
                    order_id: order.state.update.order_id,
                    cloid: if venue.oid_only {
                        None
                    } else {
                        order.state.update.cloid
                    },
                    market: "BTC".into(),
                    side: order.side,
                    remaining_size: order.state.update.remaining_size,
                    limit_price: order.state.limit_price,
                })
                .chain((0..venue.elsewhere).map(|index| OpenOrder {
                    order_id: 1_000_000 + index,
                    cloid: None,
                    market: "ETH".into(),
                    side: Side::Buy,
                    remaining_size: Decimal::ONE,
                    limit_price: Decimal::ONE,
                }))
                .collect()
        })
    }

    async fn fills_since(&self, since: Timestamp) -> Result<Vec<Fill>, ReadError> {
        self.read(|venue| {
            venue
                .history
                .iter()
                .filter_map(|(_, event)| match event {
                    Event::Fill(fill) if fill.time >= since => Some(fill.clone()),
                    _ => None,
                })
                .collect()
        })
    }

    async fn funding_since(&self, since: Timestamp) -> Result<Vec<Funding>, ReadError> {
        self.read(|venue| {
            let payments = venue.funding.iter();
            payments.filter(|it| it.time >= since).cloned().collect()
        })
    }

    async fn state(&self) -> Result<AccountState, ReadError> {
        self.read(|venue| AccountState {
            time: venue.now(),
            withdrawable: venue.perp,
            positions: (!venue.position.is_zero())
                .then(|| Position {
                    market: "BTC".into(),
                    size: venue.position,
                    entry_price: venue.price,
                    leverage: venue.leverage,
                })
                .into_iter()
                .collect(),
        })
    }

    async fn spot_usdc(&self) -> Result<Decimal, ReadError> {
        self.read(|venue| venue.spot)
    }

    async fn request_limit(&self) -> Result<RequestLimit, ReadError> {
        self.read(|venue| venue.request_limit)
    }

    async fn funds_mode(&self) -> Result<FundsMode, ReadError> {
        self.read(|venue| venue.mode.clone())
    }

    async fn leverage(&self, _: &str) -> Result<Leverage, ReadError> {
        self.read(|venue| venue.leverage)
    }

    async fn max_builder_fee(&self, _: Address) -> Result<u32, ReadError> {
        if self.0.borrow().is_fee_unreadable {
            return Err(ReadError::Connection("no answer".into()));
        }
        self.read(|venue| venue.approved_fee)
    }

    async fn agent_role(&self) -> Result<Role, ReadError> {
        self.read(|venue| venue.role.clone())
    }

    async fn named_agents(&self) -> Result<Vec<NamedAgent>, ReadError> {
        let wait = self.0.borrow().answers_after;
        sleep(wait).await;
        self.read(|venue| venue.agents.clone())
    }

    async fn mark_price(&self, market: &str) -> Result<Decimal, ReadError> {
        assert_eq!(market, "BTC");
        self.read(|venue| venue.price)
    }

    async fn markets(&self) -> Result<Vec<Market>, ReadError> {
        self.read(|_| {
            vec![Market {
                asset: 0,
                name: "BTC".into(),
                size_decimals: 5,
                max_leverage: 40,
                is_delisted: false,
            }]
        })
    }

    fn listen(&self, config: FeedConfig) -> Reports {
        let (sender, receiver) = unbounded_channel();
        let mut venue = self.0.borrow_mut();
        for (time, event) in &venue.history {
            if *time >= config.since {
                sender.send(event.clone()).unwrap();
            }
        }
        sender.send(Event::Live).unwrap();
        venue.listener = Some(sender);
        Reports(receiver)
    }
}

pub struct Reports(UnboundedReceiver<Event>);

impl Events for Reports {
    async fn next(&mut self) -> Option<Event> {
        self.0.recv().await
    }
}

/// All of an order at once.
fn fill(order: &OrderState, side: Side, price: Decimal, time: Timestamp) -> Fill {
    Fill {
        order_id: order.update.order_id,
        cloid: order.update.cloid,
        twap_id: None,
        market: "BTC".into(),
        side,
        price,
        size: order.original_size,
        fee: Decimal::new(1, 2),
        fee_token: "USDC".into(),
        closed_pnl: Decimal::ZERO,
        liquidity: Liquidity::Taker,
        trade_id: order.update.order_id,
        time,
    }
}

/// How often each client order id was carried out.
pub fn times_placed(venue: &Venue) -> BTreeMap<Cloid, usize> {
    let mut times = BTreeMap::new();
    for order in &venue.orders {
        *times.entry(order.state.update.cloid.unwrap()).or_default() += 1;
    }
    times
}
