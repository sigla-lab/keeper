//! Decides whether a write may go out. The answer is yes, or no with a code.
//!
//! Two things are checked: whether the deployment may open anything at all right
//! now, which is up to [`Standing`], and whether the write stays inside the
//! [`Envelope`] the user approved.
//!
//! Cancelling and reduce-only orders always pass. They can only make the risk
//! smaller, and an order that protects a position must not fail because some
//! limit is used up.

use keeper_events::{
    Intent, IntentKey, ModifyOrder, OrderKind, PlaceOrder, RejectedBy, Rejection, SetLeverage, Side,
};
use keeper_hyperliquid::Cloid;

use crate::engine::Refusal;
use crate::envelope::Envelope;
use crate::ledger::{Ledger, MarketState, Order, Stage, Write, rests};

/// The codes of [`Rejection`]s by the engine. Strategies may depend on them.
pub mod code {
    /// The kill switch is engaged.
    pub const KILL_SWITCH: &str = "kill-switch";
    /// The equity fell to the limit of the envelope at some time.
    pub const DRAWDOWN_LIMIT: &str = "drawdown-limit";
    pub const PAUSED: &str = "paused";
    /// The envelope does not name the market.
    pub const MARKET_NOT_ALLOWED: &str = "market-not-allowed";
    /// It could take more margin than was allocated.
    pub const ALLOCATION_EXCEEDED: &str = "allocation-exceeded";
    /// The leverage is above that of the envelope.
    pub const LEVERAGE_EXCEEDED: &str = "leverage-exceeded";
    /// The leverage is above what the market allows, or the market has none.
    pub const LEVERAGE_NOT_AVAILABLE: &str = "leverage-not-available";
    /// The leverage is not known: none was set since the latest start, or a change
    /// was not answered yet.
    pub const LEVERAGE_UNKNOWN: &str = "leverage-unknown";
    /// There would be more open orders than the envelope allows.
    pub const TOO_MANY_OPEN_ORDERS: &str = "too-many-open-orders";
    /// A market order that opens something can cost any amount.
    pub const NO_WORST_PRICE: &str = "no-worst-price";
    /// A sale that opens a position cannot be judged before there is a price.
    pub const PRICE_UNKNOWN: &str = "price-unknown";
    /// Another change of the order is not answered yet.
    pub const CHANGE_PENDING: &str = "change-pending";
    /// The order to be changed or cancelled is not open.
    pub const ORDER_NOT_OPEN: &str = "order-not-open";
    /// The order has no trigger price to be changed.
    pub const NOT_A_TRIGGER_ORDER: &str = "not-a-trigger-order";
    /// The clock of the machine is wrong, or was: see
    /// [`Engine::trust_clock`](crate::Engine::trust_clock).
    pub const CLOCK_NOT_TRUSTED: &str = "clock-not-trusted";
    /// The request got lost on its way and will not be carried out any more.
    pub const NEVER_ARRIVED: &str = "never-arrived";
    /// A previous opening IOC still has fills to account for.
    pub const IOC_UNCONFIRMED: &str = "ioc-unconfirmed";
}

pub(crate) fn refuse(code: &str, message: impl Into<String>) -> Rejection {
    Rejection {
        by: RejectedBy::Engine,
        code: code.into(),
        message: message.into(),
    }
}

/// What stops a deployment from opening positions.
///
/// **Every rule about the kill switch, pauses and the drawdown limit is in this
/// `impl`**, and follows `protocol/commands.md`. Changing one of them starts here:
///
/// - *Which stops also cancel opening orders that rest already?* Those in
///   [`Standing::withdraws_opening_orders`]: a pause and the kill switch. Positions
///   and orders that only reduce them stay in either case.
/// - *Do deployments go on when the kill switch is released?* No: engaging it also
///   pauses every one of them, and each has to be resumed. The
///   [`Engine`](crate::Engine) does that, also for those that were not loaded at the
///   time.
/// - *May a deployment be resumed after it reached its drawdown limit?* That is
///   [`Standing::may_resume`]. The only order the engine places on its own is
///   a reduce-only IOC requested by an explicit close.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Standing {
    pub kill_switch: bool,
    pub drawdown_reached: bool,
    pub paused: bool,
}

impl Standing {
    pub fn of(ledger: &Ledger, kill_switch: bool) -> Self {
        Self {
            kill_switch,
            drawdown_reached: ledger.drawdown_reached,
            paused: ledger.pause.is_some() || ledger.ended_at.is_some(),
        }
    }

    /// Whether anything that is not a cancellation or reduce-only may go out.
    pub fn may_open(self) -> Result<(), Rejection> {
        if self.kill_switch {
            Err(refuse(code::KILL_SWITCH, "the kill switch is engaged"))
        } else if self.drawdown_reached {
            Err(refuse(
                code::DRAWDOWN_LIMIT,
                "the deployment has lost as much as it may",
            ))
        } else if self.paused {
            Err(refuse(code::PAUSED, "the deployment is paused"))
        } else {
            Ok(())
        }
    }

    /// Whether the engine cancels the orders at Hyperliquid that would open
    /// something. Only its own: it does not know any others.
    pub const fn withdraws_opening_orders(self) -> bool {
        self.paused || self.kill_switch
    }

    /// Whether the user can let the deployment go on.
    pub const fn may_resume(self) -> Result<(), Refusal> {
        if self.kill_switch {
            Err(Refusal::KillSwitchEngaged)
        } else if !self.paused {
            Err(Refusal::WrongState)
        } else if self.drawdown_reached {
            Err(Refusal::DrawdownLimit)
        } else {
            Ok(())
        }
    }
}

/// Some strategies calculate a shortfall from the fills seen so far. A terminal
/// report alone cannot tell them how much to buy.
pub(crate) fn check_candle(ledger: &Ledger, intent: &Intent) -> Result<(), Rejection> {
    if let Intent::PlaceOrder(order) = intent
        && !order.reduce_only
        && !rests(order)
        && ledger.orders.values().any(|previous| {
            previous.terms.market == order.market
                && !previous.terms.reduce_only
                && !rests(&previous.terms)
                && (previous.awaiting_comparison || !previous.missing.is_zero())
        })
    {
        return Err(refuse(
            code::IOC_UNCONFIRMED,
            "the fills of an earlier opening IOC are not yet confirmed",
        ));
    }
    Ok(())
}

/// Judges an intent that carries a key. `ledger` has everything that was allowed
/// before it.
///
/// If it passes, this gives the write to carry out, and `ledger` includes it.
pub(crate) fn judge(
    envelope: &Envelope,
    kill_switch: bool,
    ledger: &mut Ledger,
    cloid: Cloid,
    attached_cloid: Option<Cloid>,
    intent: &Intent,
) -> Result<Write, Rejection> {
    let gate = Gate {
        envelope,
        standing: Standing::of(ledger, kill_switch),
        ledger,
    };
    let write = match intent {
        Intent::PlaceOrder(order) => gate.place(order)?,
        Intent::ModifyOrder(change) => gate.modify(change)?,
        Intent::CancelOrder(cancel) => {
            let order = open_order(ledger, &cancel.order)?;
            Write::Cancel {
                order: order.cloid,
                key: cancel.order.clone(),
                market: order.terms.market.clone(),
            }
        }
        Intent::SetLeverage(change) => gate.set_leverage(change)?,
        Intent::SetTimer(_) | Intent::CancelTimer(_) | Intent::Log(_) | Intent::Notify(_) => {
            unreachable!("only writes carry a key")
        }
    };

    let keeps_size = matches!(intent, Intent::ModifyOrder(change) if change.size.is_none());
    let mut next = ledger.clone();
    next.add_write(cloid, attached_cloid, &write, keeps_size);
    if !write.reduces_risk() {
        within(envelope, &write, Some(ledger), &next)?;
    }
    *ledger = next;
    Ok(write)
}

/// Whether everything stays inside the envelope once `write` is carried out.
/// `after` includes it, and `before` does not.
fn within(
    envelope: &Envelope,
    write: &Write,
    before: Option<&Ledger>,
    after: &Ledger,
) -> Result<(), Rejection> {
    let allocated = envelope.allocated_usdc;
    let margin = after.worst_margin();
    // After a pause, the leverage of every market is unknown and counts as 1,
    // which can be more than was allocated. Confirming it again must be possible.
    let is_no_worse = matches!(write, Write::SetLeverage { .. })
        && before.is_some_and(|before| before.worst_margin() == margin);
    if margin.is_none_or(|margin| margin > allocated) && !is_no_worse {
        let margin = margin.map_or_else(
            || "any amount".to_owned(),
            |margin| format!("{} USDC", margin.round_dp(2).normalize()),
        );
        return Err(refuse(
            code::ALLOCATION_EXCEEDED,
            format!("this could take {margin} of margin, and {allocated} USDC are allocated"),
        ));
    }

    let max = envelope.max_open_orders;
    if matches!(write, Write::Place(order) if rests(order) || order.attached_stop.is_some())
        && after.open_orders().count() > usize::try_from(max).unwrap_or(usize::MAX)
    {
        return Err(refuse(
            code::TOO_MANY_OPEN_ORDERS,
            format!("the deployment may have {max} open orders at a time"),
        ));
    }
    Ok(())
}

/// What a write is judged by.
struct Gate<'a> {
    envelope: &'a Envelope,
    standing: Standing,
    ledger: &'a Ledger,
}

impl Gate<'_> {
    /// What everything has to pass that may open something.
    fn may_open_in(&self, market: &str) -> Result<&MarketState, Rejection> {
        self.standing.may_open()?;
        self.ledger
            .markets
            .get(market)
            .filter(|_| self.envelope.markets.iter().any(|name| name == market))
            .ok_or_else(|| {
                refuse(
                    code::MARKET_NOT_ALLOWED,
                    format!("the deployment may not trade {market}"),
                )
            })
    }

    fn place(&self, order: &PlaceOrder) -> Result<Write, Rejection> {
        if !order.reduce_only {
            let market = self.may_open_in(&order.market)?;
            if matches!(&order.kind, OrderKind::Trigger(trigger) if trigger.limit_price.is_none()) {
                return Err(refuse(
                    code::NO_WORST_PRICE,
                    "an order that opens a position needs a worst price",
                ));
            }
            leverage_known(&order.market, market)?;
            if order.side == Side::Sell && market.price.is_none() {
                return Err(refuse(
                    code::PRICE_UNKNOWN,
                    format!("there is no price of {} yet", order.market),
                ));
            }
        }
        Ok(Write::Place(order.clone()))
    }

    fn modify(&self, change: &ModifyOrder) -> Result<Write, Rejection> {
        let order = open_order(self.ledger, &change.order)?;
        if !order.terms.reduce_only {
            self.may_open_in(&order.terms.market)?;
        }
        if order.stage != Stage::Placed {
            return Err(not_open(&change.order));
        }
        if order.change.is_some() {
            return Err(refuse(
                code::CHANGE_PENDING,
                format!(
                    "another change of the order {} is not answered yet",
                    change.order
                ),
            ));
        }
        let mut to = order.terms.clone();
        to.size = change.size.unwrap_or(to.size);
        match &mut to.kind {
            OrderKind::Limit(_) if change.trigger_price.is_some() => {
                return Err(refuse(
                    code::NOT_A_TRIGGER_ORDER,
                    format!("the order {} has no trigger price", change.order),
                ));
            }
            OrderKind::Limit(limit) => limit.price = change.limit_price.unwrap_or(limit.price),
            OrderKind::Trigger(trigger) => {
                trigger.trigger_price = change.trigger_price.unwrap_or(trigger.trigger_price);
                trigger.limit_price = change.limit_price.or(trigger.limit_price);
            }
        }
        Ok(Write::Modify {
            order: order.cloid,
            to,
        })
    }

    fn set_leverage(&self, change: &SetLeverage) -> Result<Write, Rejection> {
        let SetLeverage {
            market: name,
            leverage,
            ..
        } = change;
        let market = self.may_open_in(name)?;
        let max = self.envelope.max_leverage;
        if *leverage > max {
            return Err(refuse(
                code::LEVERAGE_EXCEEDED,
                format!("the leverage may be at most {max}"),
            ));
        }
        if market.max_leverage.is_none_or(|max| *leverage > max) {
            return Err(refuse(
                code::LEVERAGE_NOT_AVAILABLE,
                format!("{name} has no leverage of {leverage}"),
            ));
        }
        // With two on the way, nobody knows which one is carried out last.
        if market.pending_leverage.is_some() {
            return Err(refuse(
                code::LEVERAGE_UNKNOWN,
                format!("another change of the leverage of {name} is not answered yet"),
            ));
        }
        Ok(Write::SetLeverage {
            market: name.clone(),
            leverage: *leverage,
        })
    }
}

fn leverage_known(name: &str, market: &MarketState) -> Result<(), Rejection> {
    if market.is_leverage_known() {
        Ok(())
    } else {
        Err(refuse(
            code::LEVERAGE_UNKNOWN,
            format!("the leverage of {name} is not confirmed"),
        ))
    }
}

fn open_order<'a>(ledger: &'a Ledger, key: &IntentKey) -> Result<&'a Order, Rejection> {
    ledger
        .orders
        .get(key)
        .filter(|order| !order.is_over())
        .ok_or_else(|| not_open(key))
}

fn not_open(key: &IntentKey) -> Rejection {
    refuse(code::ORDER_NOT_OPEN, format!("the order {key} is not open"))
}

/// Judges a write that was allowed earlier once more, right before it is sent.
/// Things may have changed since.
///
/// `None` if it has to wait.
pub(crate) fn recheck(
    envelope: &Envelope,
    kill_switch: bool,
    ledger: &Ledger,
    write: &Write,
) -> Option<Result<(), Rejection>> {
    let key = match write {
        Write::Place(_) | Write::SetLeverage { .. } => None,
        Write::Modify { to, .. } => Some(&to.key),
        Write::Cancel { key, .. } => Some(key),
    };
    match key.map(|key| open_order(ledger, key)) {
        // A cancellation goes before other writes, but not before its order.
        Some(Ok(order)) if order.stage == Stage::Pending => return None,
        Some(Err(rejection)) => return Some(Err(rejection)),
        None | Some(Ok(_)) => {}
    }
    if let Write::Modify { to, .. } = write
        && to.size.is_zero()
    {
        // Filled, and its end is about to be reported.
        return Some(Err(not_open(&to.key)));
    }
    Some(if write.reduces_risk() {
        Ok(())
    } else {
        may_still_open(envelope, kill_switch, ledger, write)
    })
}

/// `ledger` includes the write.
fn may_still_open(
    envelope: &Envelope,
    kill_switch: bool,
    ledger: &Ledger,
    write: &Write,
) -> Result<(), Rejection> {
    Standing::of(ledger, kill_switch).may_open()?;
    match write {
        Write::Place(order) | Write::Modify { to: order, .. } => {
            if let Some(market) = ledger.markets.get(&order.market) {
                leverage_known(&order.market, market)?;
            }
            within(envelope, write, None, ledger)
        }
        // Whatever was allowed since then has taken it into account.
        Write::SetLeverage { .. } | Write::Cancel { .. } => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use keeper_events::{
        CancelOrder, Decimal, Event, EventPayload, LimitOrder, MarketClass, MarketInfo,
        OrderStatus, OrderUpdate, Start, StartCause, TimeInForce, TriggerDirection, TriggerOrder,
    };

    use super::*;
    use crate::cloid::Tag;
    use crate::envelope::StrategyVersion;
    use crate::ledger::PauseReason;
    use crate::package::Hash;

    fn number(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn key(text: &str) -> IntentKey {
        text.parse().unwrap()
    }

    /// 1000 USDC at a leverage of up to 5, in BTC and ETH.
    fn envelope() -> Envelope {
        let hash = Hash::of(b"");
        Envelope {
            strategy: StrategyVersion {
                publisher: "test".into(),
                id: "test".into(),
                version: "0.1.0".into(),
                component_hash: hash,
                manifest_hash: hash,
            },
            markets: vec!["BTC".into(), "ETH".into()],
            allocated_usdc: number("1000"),
            max_leverage: 5,
            max_open_orders: 2,
            max_drawdown_percent: number("50"),
            params_hash: hash,
        }
    }

    /// A deployment that has just started. SOL is a market of Hyperliquid that
    /// the envelope does not name.
    struct Desk {
        ledger: Ledger,
        kill_switch: bool,
        seq: u64,
    }

    impl Desk {
        fn new() -> Self {
            let mut desk = Self {
                ledger: Ledger::new(number("1000")),
                kill_switch: false,
                seq: 0,
            };
            let market = |market: &str, max_leverage| MarketInfo {
                market: market.into(),
                class: MarketClass::Perp,
                size_decimals: 5,
                max_leverage,
                mark_price: None,
            };
            desk.hear(EventPayload::Start(Start {
                cause: StartCause::Deployed,
                markets: vec![
                    market("BTC", Some(40)),
                    market("ETH", Some(3)),
                    market("SOL", Some(20)),
                ],
                positions: vec![],
            }));
            desk
        }

        /// With a confirmed leverage in BTC.
        fn at(leverage: u32) -> Self {
            let mut desk = Self::new();
            desk.carry_out(&set_leverage("BTC", leverage));
            desk
        }

        fn hear(&mut self, payload: EventPayload) {
            self.seq += 1;
            self.ledger.apply(&Event {
                seq: self.seq,
                time: self.seq,
                payload,
            });
        }

        fn ask(&mut self, intent: &Intent) -> Result<Write, String> {
            let cloid = cloid(intent);
            judge(
                &envelope(),
                self.kill_switch,
                &mut self.ledger,
                cloid,
                None,
                intent,
            )
            .map_err(|rejection| {
                assert_eq!(rejection.by, RejectedBy::Engine);
                rejection.code
            })
        }

        /// Asks, and Hyperliquid accepts.
        fn carry_out(&mut self, intent: &Intent) {
            let write = self.ask(intent).unwrap();
            self.ledger.mark_sent(&write);
            self.ledger
                .settle_write(cloid(intent), &write, 0, false, None);
        }

        fn code(&mut self, intent: &Intent) -> String {
            let before = self.ledger.clone();
            let code = self.ask(intent).expect_err("it is refused");
            assert_eq!(self.ledger, before, "a refusal leaves no trace");
            code
        }
    }

    fn cloid(intent: &Intent) -> Cloid {
        let key = intent.key().unwrap().as_str();
        Tag { number: 1 }.cloid("test", key, 0)
    }

    fn set_leverage(market: &str, leverage: u32) -> Intent {
        Intent::SetLeverage(SetLeverage {
            key: key("leverage"),
            market: market.into(),
            leverage,
        })
    }

    fn order(name: &str, side: Side, size: &str, price: &str) -> PlaceOrder {
        PlaceOrder {
            key: key(name),
            market: "BTC".into(),
            side,
            size: number(size),
            kind: OrderKind::Limit(LimitOrder {
                price: number(price),
                time_in_force: TimeInForce::Gtc,
            }),
            reduce_only: false,
            attached_stop: None,
        }
    }

    fn buy(name: &str, size: &str, price: &str) -> Intent {
        Intent::PlaceOrder(order(name, Side::Buy, size, price))
    }

    fn stop_loss(name: &str, limit_price: Option<&str>, reduce_only: bool) -> Intent {
        Intent::PlaceOrder(PlaceOrder {
            kind: OrderKind::Trigger(TriggerOrder {
                trigger_price: number("80000"),
                position_level: false,
                direction: TriggerDirection::StopLoss,
                limit_price: limit_price.map(number),
            }),
            reduce_only,
            ..order(name, Side::Sell, "0.001", "1")
        })
    }

    fn change(name: &str, size: Option<&str>, price: Option<&str>) -> Intent {
        Intent::ModifyOrder(ModifyOrder {
            key: key(&format!("change-{name}")),
            order: key(name),
            size: size.map(number),
            limit_price: price.map(number),
            trigger_price: None,
        })
    }

    fn cancel(name: &str) -> Intent {
        Intent::CancelOrder(CancelOrder {
            key: key(&format!("cancel-{name}")),
            order: key(name),
        })
    }

    #[test]
    fn the_allocated_funds_are_a_limit_for_everything_that_may_fill() {
        // 1000 USDC of margin at a leverage of 2.
        let mut desk = Desk::at(2);
        assert_eq!(
            desk.code(&buy("a", "0.02001", "100000")),
            code::ALLOCATION_EXCEEDED
        );
        desk.carry_out(&buy("a", "0.015", "100000"));
        assert_eq!(
            desk.code(&buy("b", "0.00501", "100000")),
            code::ALLOCATION_EXCEEDED
        );
        desk.ledger.set_price("BTC", number("100000"), 1);
        // An order the other way does not add to it: only one side can fill.
        desk.ask(&Intent::PlaceOrder(order(
            "sell",
            Side::Sell,
            "0.02",
            "100000",
        )))
        .unwrap();
        // Nobody can overflow a number to get through.
        assert_eq!(
            Desk::at(1).code(&buy("a", "70000000000000000000000000000", "100000")),
            code::ALLOCATION_EXCEEDED
        );
    }

    #[test]
    fn a_sale_is_judged_by_what_the_market_pays() {
        let mut desk = Desk::at(1);
        let sell = |size: &str| Intent::PlaceOrder(order("sell", Side::Sell, size, "50000"));
        assert_eq!(desk.code(&sell("0.001")), code::PRICE_UNKNOWN);
        desk.ledger.set_price("BTC", number("100000"), 1);
        // At its limit, this would be 550 USDC.
        assert_eq!(desk.code(&sell("0.011")), code::ALLOCATION_EXCEEDED);
        // One that waits for a higher price sells for that.
        let take_profit = Intent::PlaceOrder(PlaceOrder {
            kind: OrderKind::Trigger(TriggerOrder {
                trigger_price: number("200000"),
                position_level: false,
                direction: TriggerDirection::TakeProfit,
                limit_price: Some(Decimal::ONE),
            }),
            ..order("trigger", Side::Sell, "0.006", "1")
        });
        assert_eq!(desk.code(&take_profit), code::ALLOCATION_EXCEEDED);
        desk.ask(&sell("0.01")).unwrap();
    }

    #[test]
    fn the_leverage_has_two_limits() {
        let mut desk = Desk::new();
        assert_eq!(desk.code(&set_leverage("BTC", 6)), code::LEVERAGE_EXCEEDED);
        assert_eq!(
            desk.code(&set_leverage("ETH", 4)),
            code::LEVERAGE_NOT_AVAILABLE
        );
        desk.ask(&set_leverage("ETH", 3)).unwrap();

        // Less leverage takes more margin.
        let mut desk = Desk::at(5);
        desk.carry_out(&buy("a", "0.04", "100000"));
        assert_eq!(
            desk.code(&set_leverage("BTC", 3)),
            code::ALLOCATION_EXCEEDED
        );
        desk.ask(&set_leverage("BTC", 4)).unwrap();
    }

    /// Until it is confirmed, the lower leverage counts, in every market.
    #[test]
    fn a_change_of_the_leverage_counts_from_the_start() {
        let mut desk = Desk::at(5);
        desk.carry_out(&Intent::SetLeverage(SetLeverage {
            key: key("other"),
            market: "ETH".into(),
            leverage: 1,
        }));
        desk.carry_out(&buy("a", "0.04", "100000"));
        // 800 of margin now, 1000 with this.
        desk.ask(&set_leverage("BTC", 4)).unwrap();
        let other = PlaceOrder {
            market: "ETH".into(),
            ..order("b", Side::Buy, "1", "100")
        };
        assert_eq!(
            desk.code(&Intent::PlaceOrder(other)),
            code::ALLOCATION_EXCEEDED
        );
    }

    #[test]
    fn the_leverage_can_be_confirmed_after_a_pause() {
        let mut desk = Desk::at(5);
        desk.carry_out(&buy("a", "0.04", "100000"));
        // As a start does.
        for market in desk.ledger.markets.values_mut() {
            market.leverage = None;
        }
        assert!(desk.ledger.worst_margin() > Some(number("1000")));
        desk.carry_out(&set_leverage("BTC", 5));
        assert_eq!(desk.ledger.worst_margin(), Some(number("800")));
    }

    #[test]
    fn nothing_is_opened_at_an_unknown_leverage() {
        let mut desk = Desk::new();
        assert_eq!(
            desk.code(&buy("a", "0.001", "100000")),
            code::LEVERAGE_UNKNOWN
        );
        desk.ask(&set_leverage("BTC", 1)).unwrap();
        assert_eq!(
            desk.code(&buy("a", "0.001", "100000")),
            code::LEVERAGE_UNKNOWN
        );
        assert_eq!(desk.code(&set_leverage("BTC", 2)), code::LEVERAGE_UNKNOWN);
    }

    #[test]
    fn only_the_markets_of_the_envelope() {
        let mut desk = Desk::at(1);
        let order = PlaceOrder {
            market: "SOL".into(),
            ..order("a", Side::Buy, "1", "100")
        };
        assert_eq!(
            desk.code(&Intent::PlaceOrder(order)),
            code::MARKET_NOT_ALLOWED
        );
        assert_eq!(desk.code(&set_leverage("SOL", 1)), code::MARKET_NOT_ALLOWED);
    }

    #[test]
    fn the_number_of_open_orders_is_limited() {
        let mut desk = Desk::at(1);
        desk.carry_out(&buy("a", "0.001", "90000"));
        // Counts from the moment it is allowed.
        desk.ask(&buy("b", "0.001", "90000")).unwrap();
        assert_eq!(
            desk.code(&buy("c", "0.001", "90000")),
            code::TOO_MANY_OPEN_ORDERS
        );
        // This one never rests.
        let ioc = PlaceOrder {
            kind: OrderKind::Limit(LimitOrder {
                price: number("90000"),
                time_in_force: TimeInForce::Ioc,
            }),
            ..order("d", Side::Buy, "0.001", "90000")
        };
        desk.ask(&Intent::PlaceOrder(ioc)).unwrap();
        // Protection is never refused, but it counts.
        desk.carry_out(&stop_loss("stop", None, true));
        assert_eq!(desk.ledger.open_orders().count(), 3);

        desk.hear(EventPayload::OrderUpdate(OrderUpdate {
            order: key("a"),
            market: "BTC".into(),
            status: OrderStatus::Canceled,
            remaining_size: number("0.001"),
            detail: "canceled".into(),
            time: 1,
        }));
        assert_eq!(
            desk.code(&buy("c", "0.001", "90000")),
            code::TOO_MANY_OPEN_ORDERS
        );
    }

    #[test]
    fn an_opening_order_needs_a_worst_price() {
        let mut desk = Desk::at(1);
        assert_eq!(
            desk.code(&stop_loss("a", None, false)),
            code::NO_WORST_PRICE
        );
        desk.ledger.set_price("BTC", number("90000"), 1);
        desk.ask(&stop_loss("a", Some("79000"), false)).unwrap();
    }

    #[test]
    fn a_change_is_judged_like_a_new_order() {
        let mut desk = Desk::at(1);
        desk.ask(&buy("a", "0.005", "100000")).unwrap();
        assert_eq!(
            desk.code(&change("a", Some("0.006"), None)),
            code::ORDER_NOT_OPEN,
            "it is not placed yet"
        );
        let mut desk = Desk::at(1);
        desk.carry_out(&buy("a", "0.005", "100000"));
        assert_eq!(
            desk.code(&change("a", Some("0.0101"), None)),
            code::ALLOCATION_EXCEEDED
        );
        // Until the answer is here, the larger of the two counts.
        let smaller = change("a", Some("0.001"), None);
        let write = desk.ask(&smaller).unwrap();
        assert!(matches!(
            &write,
            Write::Modify { to, .. } if to.size == number("0.001") && to.key == key("a")
        ));
        assert_eq!(
            desk.code(&change("a", Some("0.002"), None)),
            code::CHANGE_PENDING
        );
        let rest = buy("b", "0.009", "100000");
        assert_eq!(desk.code(&rest), code::ALLOCATION_EXCEEDED);
        desk.ledger
            .settle_write(cloid(&smaller), &write, 0, false, None);
        desk.ask(&rest).unwrap();

        let trigger = Intent::ModifyOrder(ModifyOrder {
            key: key("trigger"),
            order: key("a"),
            size: None,
            limit_price: None,
            trigger_price: Some(Decimal::ONE),
        });
        assert_eq!(desk.code(&trigger), code::NOT_A_TRIGGER_ORDER);
    }

    #[test]
    fn whatever_stops_a_deployment_lets_it_reduce_its_risk() {
        for (expected, stop) in [
            (code::KILL_SWITCH, 0),
            (code::PAUSED, 1),
            (code::DRAWDOWN_LIMIT, 2),
        ] {
            let mut desk = Desk::at(1);
            desk.carry_out(&buy("a", "0.001", "90000"));
            desk.carry_out(&stop_loss("stop", None, true));
            match stop {
                0 => desk.kill_switch = true,
                1 => drop(
                    desk.ledger
                        .add_pause(9, 9, PauseReason::Requested, String::new()),
                ),
                _ => desk.ledger.drawdown_reached = true,
            }
            for opening in [
                buy("b", "0.001", "90000"),
                change("a", Some("0.0005"), None),
                set_leverage("BTC", 1),
                stop_loss("c", Some("79000"), false),
            ] {
                assert_eq!(desk.code(&opening), expected, "{opening:?}");
            }
            for reducing in [
                cancel("a"),
                cancel("stop"),
                stop_loss("d", None, true),
                change("stop", Some("0.0005"), None),
            ] {
                assert!(desk.ask(&reducing).unwrap().reduces_risk());
            }
        }
    }

    /// The gate looks again right before a write goes out.
    #[test]
    fn what_happens_before_the_request_counts() {
        let mut desk = Desk::at(1);
        desk.carry_out(&buy("a", "0.01", "100000"));
        let mut write = desk.ask(&change("a", None, Some("99000"))).unwrap();
        desk.hear(EventPayload::Fill(keeper_events::Fill {
            order: key("a"),
            market: "BTC".into(),
            side: Side::Buy,
            price: number("100000"),
            size: number("0.004"),
            fee: Decimal::ZERO,
            fee_token: "USDC".into(),
            closed_pnl: Decimal::ZERO,
            liquidity: keeper_events::Liquidity::Maker,
            trade_id: 1,
            time: 1,
        }));
        // With the size from before the fill, it would be 1.4 times the funds.
        assert!(matches!(
            recheck(&envelope(), false, &desk.ledger, &write),
            Some(Err(rejection)) if rejection.code == code::ALLOCATION_EXCEEDED
        ));
        desk.ledger.update_write(&mut write);
        assert!(matches!(&write, Write::Modify { to, .. } if to.size == number("0.006")));
        assert_eq!(
            recheck(&envelope(), false, &desk.ledger, &write),
            Some(Ok(()))
        );

        let mut desk = Desk::at(5);
        let write = desk.ask(&buy("a", "0.01", "100000")).unwrap();
        desk.ledger.markets.get_mut("BTC").unwrap().leverage = None;
        assert!(matches!(
            recheck(&envelope(), false, &desk.ledger, &write),
            Some(Err(rejection)) if rejection.code == code::LEVERAGE_UNKNOWN
        ));
    }

    #[test]
    fn only_an_open_order_can_be_cancelled() {
        let mut desk = Desk::at(1);
        assert_eq!(desk.code(&cancel("a")), code::ORDER_NOT_OPEN);
        let write = desk.ask(&buy("a", "0.001", "90000")).unwrap();
        // Allowed before the order is answered, but not sent before the order.
        let cancel = desk.ask(&cancel("a")).unwrap();
        assert_eq!(recheck(&envelope(), false, &desk.ledger, &cancel), None);
        desk.ledger.mark_sent(&write);
        assert_eq!(
            recheck(&envelope(), false, &desk.ledger, &cancel),
            Some(Ok(()))
        );
    }
}
