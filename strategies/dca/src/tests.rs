use keeper_strategy_sdk::strategy::{Candle, MarketInfo, RejectedBy, Rejection};

use super::*;

const SECOND: u64 = 1000;
const HOUR: u64 = 3600 * SECOND;

/// A deployment that buys 25 USDC of BTC per hour, 100 in total.
struct Test {
    params: Params,
    state: State,
    seq: u64,
}

impl Test {
    fn new() -> Self {
        Self {
            params: Params {
                market: "BTC".into(),
                amount_per_purchase: Decimal::from(25),
                total_amount: Decimal::from(100),
                interval: 3600,
                max_slippage: Decimal::ONE,
            },
            state: State::default(),
            seq: 0,
        }
    }

    /// Started at 0, with the leverage confirmed.
    fn started() -> Self {
        let mut test = Self::new();
        let intents = test.start(0, StartCause::Deployed, Some(40));
        assert_eq!(leverage_keys(&intents), ["leverage-1"]);
        assert_eq!(timers(&intents), [HOUR]);
        assert_eq!(test.answer(1, "leverage-1", None).len(), 0);
        test
    }

    fn event(&mut self, time: u64, payload: EventPayload) -> Vec<Intent> {
        self.seq += 1;
        // Through JSON, as between two events.
        let state = keeper_strategy_sdk::evaluate::<Dca>(
            &self.params,
            &serde_json::to_vec(&self.state).unwrap(),
            &Event {
                seq: self.seq,
                time,
                payload,
            },
        )
        .unwrap();
        self.state = serde_json::from_slice(&state.state).unwrap();
        state.intents
    }

    fn start(&mut self, time: u64, cause: StartCause, max_leverage: Option<u32>) -> Vec<Intent> {
        let class = match max_leverage {
            Some(_) => MarketClass::Perp,
            None => MarketClass::Spot,
        };
        let markets = vec![MarketInfo {
            market: "BTC".into(),
            class,
            size_decimals: 5,
            max_leverage,
            mark_price: None,
        }];
        let positions = Vec::new();
        self.event(
            time,
            EventPayload::Start(Start {
                cause,
                markets,
                positions,
            }),
        )
    }

    /// A candle that closed right now.
    fn candle(&mut self, time: u64, close: &str) -> Vec<Intent> {
        let candle = Candle {
            market: "BTC".into(),
            interval: "1m".into(),
            open_time: time.saturating_sub(MINUTE_MS),
            close_time: time,
            open: close.into(),
            high: close.into(),
            low: close.into(),
            close: close.into(),
            volume: "1".into(),
            trades: 1,
        };
        self.event(time, EventPayload::CandleClosed(candle))
    }

    fn answer(&mut self, time: u64, key: &str, rejected: Option<&str>) -> Vec<Intent> {
        let outcome = rejected.map_or(IntentOutcome::Accepted, |message| {
            IntentOutcome::Rejected(Rejection {
                by: RejectedBy::Venue,
                code: "test".into(),
                message: message.into(),
            })
        });
        let key = key.into();
        self.event(
            time,
            EventPayload::IntentResult(IntentResult { key, outcome }),
        )
    }

    fn finish(&mut self, time: u64, key: &str, remaining: &str) -> Vec<Intent> {
        let update = OrderUpdate {
            order: key.into(),
            market: "BTC".into(),
            status: OrderStatus::Canceled,
            remaining_size: remaining.into(),
            detail: "canceled".into(),
            time,
        };
        self.event(time, EventPayload::OrderUpdate(update))
    }

    fn timer(&mut self, at: u64, now: u64) -> Vec<Intent> {
        let timer = Timer {
            id: TIMER.into(),
            at,
        };
        let payload = if now == at {
            EventPayload::TimerFired(timer)
        } else {
            EventPayload::TimerMissed(timer)
        };
        self.event(now, payload)
    }
}

fn leverage_keys(intents: &[Intent]) -> Vec<&str> {
    pick(intents, |intent| match intent {
        Intent::SetLeverage(set) => {
            assert_eq!(set.leverage, 1);
            Some(set.key.as_str())
        }
        _ => None,
    })
}

fn timers(intents: &[Intent]) -> Vec<u64> {
    pick(intents, |intent| match intent {
        Intent::SetTimer(timer) => Some(timer.at),
        _ => None,
    })
}

/// Key, size and price.
fn orders(intents: &[Intent]) -> Vec<(&str, &str, &str)> {
    pick(intents, |intent| match intent {
        Intent::PlaceOrder(order) => match &order.kind {
            OrderKind::Limit(limit) => Some((
                order.key.as_str(),
                order.size.as_str(),
                limit.price.as_str(),
            )),
            OrderKind::Trigger(_) => None,
        },
        _ => None,
    })
}

fn titles(intents: &[Intent]) -> Vec<&str> {
    pick(intents, |intent| match intent {
        Intent::Notify(notification) => Some(notification.title.as_str()),
        _ => None,
    })
}

fn pick<'a, T>(intents: &'a [Intent], pick: impl Fn(&'a Intent) -> Option<T>) -> Vec<T> {
    intents.iter().filter_map(pick).collect()
}

#[test]
fn never_pays_more_than_the_amount() {
    let mut test = Test::started();
    let intents = test.candle(MINUTE_MS, "87500");
    // 1% above the close, and 25 / 88375 cut off to five decimals.
    assert_eq!(orders(&intents), [("buy-0", "0.00028", "88375")]);
    // One order per purchase.
    assert_eq!(test.candle(2 * MINUTE_MS, "87500").len(), 0);
}

#[test]
fn spends_the_total_and_finishes() {
    let mut test = Test::started();
    let mut count = 0;
    for hour in 0..4 {
        let planned = hour * HOUR;
        if hour > 0 {
            test.candle(planned - 1, "87500");
            let intents = test.timer(planned, planned);
            assert_eq!(timers(&intents), [planned + HOUR]);
            count += orders(&intents).len();
        } else {
            count += orders(&test.candle(1, "87500")).len();
        }
        let intents = test.finish(planned + 2, &format!("buy-{planned}"), "0");
        let finished: &[&str] = if hour == 3 { &["DCA finished"] } else { &[] };
        assert_eq!(titles(&intents), finished, "{hour}");
    }
    assert_eq!(count, 4);
    assert_eq!(test.state.spent, Decimal::ONE_HUNDRED);
    // The timer from the last purchase is still there.
    assert_eq!(test.timer(4 * HOUR, 4 * HOUR).len(), 0);
}

/// An order without an answer may have been filled.
#[test]
fn silence_holds_the_money_back() {
    let mut test = Test::started();
    test.candle(1, "87500");
    for hour in 1..6 {
        test.candle(hour * HOUR - 1, "87500");
        let intents = test.timer(hour * HOUR, hour * HOUR);
        assert_eq!(orders(&intents).len(), usize::from(hour < 4), "{hour}");
        assert_eq!(timers(&intents).len(), 1, "keeps waiting");
    }
}

#[test]
fn what_was_not_bought_can_be_spent_later() {
    let mut test = Test::started();
    test.candle(1, "87500");
    assert_eq!(
        titles(&test.answer(2, "buy-0", Some("no match"))),
        ["DCA purchase rejected"]
    );
    assert_eq!(test.state.spent, Decimal::ZERO);

    test.candle(HOUR - 1, "87500");
    test.timer(HOUR, HOUR);
    let intents = test.finish(HOUR + 1, &format!("buy-{HOUR}"), "0.00021");
    assert_eq!(titles(&intents), ["DCA purchase not filled in full"]);
    assert_eq!(decimal_to_text(test.state.spent), "6.25");
}

#[test]
fn a_missed_purchase_is_not_made_up_for() {
    let mut test = Test::started();
    test.candle(1, "87500");
    let now = 3 * HOUR + 5 * MINUTE_MS;
    let intents = test.timer(HOUR, now);
    assert_eq!(orders(&intents), []);
    assert_eq!(timers(&intents), [4 * HOUR], "stays on schedule");
    assert_eq!(orders(&test.candle(now + 1, "87500")), []);
}

#[test]
fn a_purchase_does_not_wait_for_a_price_for_long() {
    let mut test = Test::started();
    test.candle(1, "87500");
    // The last candle is an hour old.
    assert_eq!(orders(&test.timer(HOUR, HOUR)), []);
    let mut late = Test {
        params: Test::new().params,
        state: serde_json::from_value(serde_json::to_value(&test.state).unwrap()).unwrap(),
        seq: test.seq,
    };

    let in_time = test.candle(HOUR + LONGEST_WAIT_MS, "87500");
    assert_eq!(orders(&in_time).len(), 1);
    let too_late = late.candle(HOUR + LONGEST_WAIT_MS + 1, "87500");
    assert_eq!(orders(&too_late), []);
    assert_eq!(late.state.due, None);
}

#[test]
fn nothing_is_bought_before_the_leverage_is_set() {
    let mut test = Test::new();
    test.start(0, StartCause::Deployed, Some(40));
    assert_eq!(orders(&test.candle(1, "87500")), []);
    let intents = test.answer(2, "leverage-1", Some("no"));
    assert_eq!(titles(&intents), ["DCA could not set the leverage"]);

    // The next purchase asks again, and goes ahead with the answer.
    test.candle(HOUR - 1, "87500");
    let intents = test.timer(HOUR, HOUR);
    assert_eq!(orders(&intents), []);
    assert_eq!(leverage_keys(&intents), ["leverage-5"], "a new key");
    assert_eq!(orders(&test.answer(HOUR + 1, "leverage-5", None)).len(), 1);
}

#[test]
fn a_pause_drops_the_purchase_that_waits() {
    let mut test = Test::started();
    test.event(5, EventPayload::Stop(StopCause::Paused));
    let intents = test.start(10, StartCause::Resumed, Some(40));
    assert_eq!(leverage_keys(&intents), ["leverage-4"]);
    assert_eq!(timers(&intents), [0; 0], "the old one is still there");
    test.answer(11, "leverage-4", None);
    assert_eq!(orders(&test.candle(12, "87500")), []);
}

#[test]
fn a_market_without_leverage_needs_none() {
    let mut test = Test::new();
    let intents = test.start(0, StartCause::Deployed, None);
    assert_eq!(leverage_keys(&intents), [""; 0]);
    assert_eq!(orders(&test.candle(1, "87500")).len(), 1);
}

/// The next purchase stays planned: an error would have discarded its timer.
#[test]
fn a_price_that_makes_no_valid_order_is_reported() {
    for price in ["99999999", "0", "0.00000001"] {
        let mut test = Test::started();
        test.event(1, EventPayload::Stop(StopCause::Paused));
        test.candle(HOUR - 1, price);
        let intents = test.timer(HOUR, HOUR);
        assert_eq!(orders(&intents), [], "{price}");
        assert_eq!(titles(&intents), ["DCA purchase skipped"], "{price}");
        assert_eq!(timers(&intents), [2 * HOUR], "{price}");
    }
}

#[test]
fn a_total_below_one_purchase_is_refused() {
    let mut params = Test::new().params;
    params.total_amount = Decimal::from(25);
    assert!(Dca::check(&params).is_ok());
    params.total_amount = Decimal::from(24);
    assert!(Dca::check(&params).is_err());
}
