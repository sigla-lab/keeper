//! The whole client against recorded testnet data, over real sockets on this
//! machine. `record.rs` says what the recorded account did.
use crate::{
    CandleConfig, Client, Event, Feed, FeedConfig, Fill, OrderUpdate, SendError,
    event::WireCandle,
    limiter::Limiter,
    stand_in::{Answer, Connection, First, StandIn, recording},
};
use keeper_events::{Candle, CandleInterval, Funding, Liquidity, OrderStatus, Side};
use keeper_hyperliquid::{
    Action, Address, Cancel, Cloid, ExchangeError, Grouping, HexBytes, L1Request, Network,
    OidOrCloid, Order, OrderType, Signer, Status, Tif,
};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};
use tokio::time::timeout;

const USER: Address = HexBytes([0x11; 20]);

fn cloid(number: u8) -> Option<Cloid> {
    Some(HexBytes([number; 16]))
}

fn unlimited() -> Limiter {
    Limiter::new(u32::MAX)
}

fn btc(after: Option<u64>) -> CandleConfig {
    CandleConfig {
        market: "BTC".into(),
        interval: CandleInterval::M1,
        after,
    }
}

fn follow(client: &Client, candles: Vec<CandleConfig>) -> Feed {
    client.feed(FeedConfig {
        user: USER,
        since: recording().start,
        candles,
        prices: vec![],
    })
}

async fn next(feed: &mut Feed) -> Event {
    let event = timeout(Duration::from_secs(10), feed.next()).await;
    event.expect("no event").expect("the feed failed")
}

/// Everything up to and including the event that `last` accepts.
async fn until(feed: &mut Feed, last: impl Fn(&Event) -> bool) -> Vec<Event> {
    let mut events = Vec::new();
    loop {
        events.push(next(feed).await);
        if last(&events[events.len() - 1]) {
            return events;
        }
    }
}

fn fills(events: &[Event]) -> Vec<&Fill> {
    let fills = events.iter().filter_map(|event| match event {
        Event::Fill(fill) => Some(fill),
        _ => None,
    });
    fills.collect()
}

fn updates(events: &[Event]) -> Vec<&OrderUpdate> {
    let updates = events.iter().filter_map(|event| match event {
        Event::OrderUpdate(update) => Some(update),
        _ => None,
    });
    updates.collect()
}

fn candles(events: &[Event]) -> Vec<&Candle> {
    let candles = events.iter().filter_map(|event| match event {
        Event::CandleClosed(candle) => Some(candle),
        _ => None,
    });
    candles.collect()
}

/// The ids of the trades in the recorded history, TWAP slices included.
fn recorded_trades(connection: &Connection) -> BTreeSet<u64> {
    let fills = connection.reads["userFillsByTime"].iter();
    let slices = connection.reads["userTwapSliceFillsByTime"].iter();
    let slices = slices.map(|slice| &slice["fill"]);
    let ids = fills.chain(slices).map(|fill| fill["tid"].as_u64());
    ids.map(Option::unwrap).collect()
}

/// The fills that testnet sends right after a subscription would hide a missing
/// recovery. They are only the latest few.
fn without_snapshots(connections: &mut [Connection]) {
    for (_, messages) in connections.iter_mut().flat_map(|c| &mut c.subscribed) {
        messages.retain(|message| !message.contains(r#""isSnapshot":true"#));
    }
}

async fn replay_the_reconnect(connections: Vec<Connection>, first: First) {
    let missed: BTreeSet<_> = recorded_trades(&connections[1])
        .difference(&recorded_trades(&connections[0]))
        .copied()
        .collect();
    let stand_in = StandIn::replay(connections.clone(), first).await;
    let client = stand_in.client(unlimited());
    let mut feed = follow(&client, vec![btc(None)]);

    let before = until(&mut feed, |event| matches!(event, Event::Down { .. })).await;
    assert!(before.contains(&Event::Live));
    let gap = until(&mut feed, |event| *event == Event::Live).await;
    // The last things that happened: order 5 was canceled, a candle was closed.
    let mut all = [&before[..], &gap[..]].concat();
    let last_candle = last_candle(&connections[1]);
    while !updates(&all)
        .iter()
        .any(|update| update.cloid == cloid(5) && update.status == Some(OrderStatus::Canceled))
        || !candles(&all)
            .iter()
            .any(|candle| candle.close_time + 1 == last_candle)
    {
        all.push(next(&mut feed).await);
    }

    // The subscriptions are restored, all of them and in the same order.
    let subscriptions = stand_in.subscriptions.lock().unwrap().clone();
    assert_eq!(subscriptions[0], subscriptions[1]);
    let expected = [
        json!({ "type": "userFills", "user": USER }),
        json!({ "type": "userTwapSliceFills", "user": USER }),
        json!({ "type": "orderUpdates", "user": USER }),
        json!({ "type": "candle", "coin": "BTC", "interval": "1m" }),
    ];
    assert_eq!(subscriptions[0], expected);

    // What was missed has arrived before the feed calls itself live: a trade that
    // was sent over HTTP, the rest of an order that had been resting, and TWAP
    // slices.
    let of_gap = fills(&gap);
    assert!(of_gap.iter().any(|fill| fill.cloid == cloid(4)));
    assert!(of_gap.iter().any(|fill| fill.liquidity == Liquidity::Maker));
    assert!(of_gap.iter().any(|fill| fill.twap_id.is_some()));
    let live: BTreeSet<_> = fills(&before).iter().map(|fill| fill.trade_id).collect();
    let recovered: BTreeSet<_> = of_gap.iter().map(|fill| fill.trade_id).collect();
    assert!(
        missed
            .difference(&live)
            .all(|trade| recovered.contains(trade))
    );

    let is_problem =
        |event: &Event| matches!(event, Event::HistoryLost { .. } | Event::Unreadable { .. });
    assert!(!all.iter().any(is_problem));
    // No fill is missing and none came twice.
    let delivered: Vec<_> = fills(&all).iter().map(|fill| fill.trade_id).collect();
    let unique: BTreeSet<_> = delivered.iter().copied().collect();
    assert_eq!(delivered.len(), unique.len());
    assert!(unique.is_superset(&recorded_trades(&connections[1])));
    // Order 6 was sent after the second connection was up.
    assert!(fills(&all).iter().any(|fill| fill.cloid == cloid(6)));

    // Each order ends once, with the status that testnet gave it.
    let mut ends = BTreeMap::new();
    for update in updates(&all) {
        if update.status == Some(OrderStatus::Open) {
            assert!(!ends.contains_key(&update.order_id), "{update:?}");
        } else {
            let end = (update.cloid, update.status);
            assert!(ends.insert(update.order_id, end).is_none());
        }
    }
    use OrderStatus::{Canceled, Filled};
    for (number, status) in [
        (1, Canceled),
        (2, Filled),
        (4, Filled),
        (5, Canceled),
        (6, Filled),
    ] {
        let end = (cloid(number), Some(status));
        assert_eq!(ends.values().filter(|found| **found == end).count(), 1);
    }
    let maker = of_gap
        .iter()
        .find(|fill| fill.liquidity == Liquidity::Maker);
    assert_eq!(ends[&maker.unwrap().order_id].1, Some(Filled));

    // The closed candles are the recorded ones, without a hole.
    let recorded: Vec<Candle> = connections[1].reads["candleSnapshot"]
        .iter()
        .map(|candle| {
            serde_json::from_value::<WireCandle>(candle.clone())
                .unwrap()
                .0
        })
        .collect();
    let closed = candles(&all);
    let start = recorded.iter().position(|candle| candle == closed[0]);
    let recorded = &recorded[start.unwrap()..];
    assert!(closed.len() >= 2);
    for (closed, recorded) in closed.iter().zip(recorded) {
        assert_eq!(*closed, recorded);
    }
}

/// The open time of the last candle that arrived.
fn last_candle(connection: &Connection) -> u64 {
    let messages = connection
        .subscribed
        .iter()
        .flat_map(|(_, messages)| messages);
    let times = messages.filter_map(|message| {
        let message: Value = serde_json::from_str(message).unwrap();
        message["data"]["t"].as_u64()
    });
    times.max().unwrap()
}

#[tokio::test]
async fn fills_and_subscriptions_survive_a_lost_connection() {
    replay_the_reconnect(recording().connections, First::History).await;
}

#[tokio::test]
async fn live_messages_may_overtake_the_history() {
    replay_the_reconnect(recording().connections, First::Live).await;
}

#[tokio::test]
async fn recovery_does_not_depend_on_the_snapshot_after_subscribing() {
    let mut connections = recording().connections;
    without_snapshots(&mut connections);
    replay_the_reconnect(connections, First::History).await;
}

#[tokio::test]
async fn reads_all_fields_of_a_recorded_fill_and_order() {
    let connections = recording().connections;
    let stand_in = StandIn::replay(connections, First::History).await;
    let client = stand_in.client(unlimited());
    let mut feed = follow(&client, vec![btc(None)]);
    let events = until(&mut feed, |event| matches!(event, Event::Down { .. })).await;
    let maker = fills(&events)
        .into_iter()
        .find(|fill| fill.liquidity == Liquidity::Maker)
        .unwrap();
    let history = &recording().connections[1].reads["userFillsByTime"];
    let raw = history.iter().find(|fill| fill["tid"] == maker.trade_id);
    let raw = raw.unwrap();
    let decimal = |key: &str| Decimal::from_str_exact(raw[key].as_str().unwrap()).unwrap();
    assert_eq!(maker.price, decimal("px"));
    assert_eq!(maker.size, Decimal::new(3, 4));
    assert_eq!(maker.fee, decimal("fee"));
    assert_eq!(maker.closed_pnl, decimal("closedPnl"));
    assert_eq!(maker.fee_token, "USDC");
    assert_eq!((maker.market.as_str(), maker.side), ("BTC", Side::Sell));
    assert_eq!(raw["time"], maker.time);
    assert_eq!(raw["oid"], maker.order_id);
    // Another account took half of the order while it rested. That is no news for
    // Hyperliquid's order updates.
    let updates: Vec<_> = updates(&events)
        .into_iter()
        .filter(|update| update.order_id == maker.order_id)
        .map(|update| (update.detail.as_str(), update.remaining_size))
        .collect();
    assert_eq!(updates, [("open", Decimal::new(6, 4))]);
}

/// Continues where an earlier run of the program stopped.
#[tokio::test]
async fn candles_go_on_after_the_last_one_delivered() {
    let recording = recording();
    let recorded = &recording.connections[1].reads["candleSnapshot"];
    let times: Vec<_> = recorded.iter().map(|c| c["t"].as_u64().unwrap()).collect();
    let connections = recording.connections[1..].to_vec();
    let stand_in = StandIn::replay(connections, First::History).await;
    let client = stand_in.client(unlimited());
    let mut feed = follow(&client, vec![btc(Some(times[0]))]);
    let events = until(&mut feed, |event| matches!(event, Event::CandleClosed(_))).await;
    assert_eq!(candles(&events)[0].open_time, times[1]);
}

/// Hyperliquid keeps only so many. The rest must not pass for candles without
/// trades.
#[tokio::test]
async fn candles_that_are_no_longer_kept_are_reported() {
    let mut recording = recording();
    let history = recording.connections[1].reads.get_mut("candleSnapshot");
    let history = history.unwrap();
    let last_delivered = history.remove(0)["t"].as_u64().unwrap();
    let oldest = history[0]["t"].as_u64().unwrap();
    let connections = recording.connections[1..].to_vec();
    let stand_in = StandIn::replay(connections, First::History).await;
    let client = stand_in.client(unlimited());
    let mut feed = follow(&client, vec![btc(Some(last_delivered))]);
    let events = until(&mut feed, |event| matches!(event, Event::CandleClosed(_))).await;
    let is_lost = |event: &Event| matches!(event, Event::CandlesLost { .. });
    assert!(events.iter().any(is_lost));
    assert_eq!(candles(&events)[0].open_time, oldest);
}

/// 1300 trades, of which the server returns at most 500 at a time.
#[tokio::test]
async fn long_history_is_read_page_by_page() {
    let mut recording = recording();
    let start = recording.start;
    let connection = &mut recording.connections[1];
    let history = connection.reads.get_mut("userFillsByTime").unwrap();
    let last = history.last().unwrap().clone();
    // Three to a millisecond, so that pages end in the middle of one.
    *history = (0..1300)
        .map(|index| {
            let mut fill = last.clone();
            fill["tid"] = json!(index);
            fill["time"] = json!(start + index / 3);
            fill
        })
        .collect();
    let stand_in = StandIn::replay(vec![connection.clone()], First::History).await;
    let client = stand_in.client(unlimited());
    let mut feed = follow(&client, Vec::new());
    let events = until(&mut feed, |event| *event == Event::Live).await;
    let trades = fills(&events);
    let trades: Vec<_> = trades
        .iter()
        .map(|fill| fill.trade_id)
        .filter(|id| *id < 1300)
        .collect();
    assert_eq!(trades, (0..1300).collect::<Vec<_>>());
}

#[tokio::test]
async fn unknown_market_does_not_take_the_rest_down() {
    let connection = recording().connections[1].clone();
    let stand_in = StandIn::replay(vec![connection], First::History).await;
    let client = stand_in.client(unlimited());
    let unknown = CandleConfig {
        market: "NOPE".into(),
        ..btc(None)
    };
    let mut feed = follow(&client, vec![unknown, btc(None)]);
    let events = until(&mut feed, |event| *event == Event::Live).await;
    assert!(matches!(&events[0], Event::CandlesRefused { market, .. } if market == "NOPE"));
    let subscriptions = stand_in.subscriptions.lock().unwrap()[0].clone();
    let coins: Vec<_> = subscriptions.iter().map(|s| s["coin"].clone()).collect();
    assert_eq!(coins, [Value::Null, Value::Null, Value::Null, json!("BTC")]);
}

#[tokio::test]
async fn failing_candle_history_is_reported_and_holds_up_nothing_else() {
    let mut connection = recording().connections[1].clone();
    connection.reads.remove("candleSnapshot");
    let stand_in = StandIn::replay(vec![connection], First::History).await;
    let client = stand_in.client(unlimited());
    let mut feed = follow(&client, vec![btc(Some(0))]);
    let is_delayed = |event: &Event| matches!(event, Event::CandlesDelayed { .. });
    let events = until(&mut feed, is_delayed).await;
    assert!(events.contains(&Event::Live));
    // It is tried again.
    let events = until(&mut feed, is_delayed).await;
    assert!(candles(&events).is_empty());
}

/// Every question about fills or orders reserves most of the limit.
#[tokio::test]
async fn feed_recovers_under_a_tight_limit() {
    let connection = recording().connections[1].clone();
    let trades = recorded_trades(&connection);
    let stand_in = StandIn::replay(vec![connection], First::Live).await;
    let window = Duration::from_millis(200);
    let client = stand_in.client(Limiter::with_times(130, window, window));
    let mut feed = follow(&client, vec![btc(None)]);
    let events = until(&mut feed, |event| *event == Event::Live).await;
    let delivered: BTreeSet<_> = fills(&events).iter().map(|fill| fill.trade_id).collect();
    assert!(delivered.is_superset(&trades));
}

#[tokio::test]
async fn feeds_wait_for_a_free_connection() {
    let connection = recording().connections[1].clone();
    let stand_in = StandIn::replay(vec![connection; 3], First::History).await;
    // Two by default.
    let client = stand_in.client(unlimited());
    let mut first = follow(&client, Vec::new());
    let mut second = follow(&client, Vec::new());
    until(&mut first, |event| *event == Event::Live).await;
    until(&mut second, |event| *event == Event::Live).await;
    let mut third = follow(&client, Vec::new());
    let early = timeout(Duration::from_millis(200), third.next()).await;
    assert!(early.is_err());
    drop(first);
    until(&mut third, |event| *event == Event::Live).await;
}

// ---- Requests ----

fn order(size: &str) -> Order {
    Order {
        asset: 3,
        is_buy: true,
        price: "40000".parse().unwrap(),
        size: size.parse().unwrap(),
        reduce_only: false,
        order_type: OrderType::Limit { tif: Tif::Gtc },
        cloid: cloid(1),
    }
}

fn place(sizes: &[&str]) -> Action {
    Action::Order {
        orders: sizes.iter().map(|size| order(size)).collect(),
        grouping: Grouping::Na,
        builder: None,
    }
}

fn cancel(oid: u64) -> Action {
    Action::Cancel {
        cancels: vec![Cancel { asset: 3, oid }],
        fast: false,
    }
}

async fn send(client: &Client, action: Action) -> Result<Vec<Status>, SendError> {
    let turn = client.turn(&action).await;
    let signer = Signer::from_bytes(&[7; 32]).unwrap();
    let request = L1Request::new(action, 1).sign(&signer, Network::Testnet);
    turn.send(&request).await
}

/// One success per order or cancel.
fn accept(request: &Value) -> Answer {
    let action = &request["action"];
    let items = action["orders"].as_array().or(action["cancels"].as_array());
    let statuses = vec!["success"; items?.len()];
    let data = json!({ "statuses": statuses });
    let answer = json!({ "status": "ok", "response": { "type": "order", "data": data } });
    Some((200, answer.to_string()))
}

#[tokio::test]
async fn waiting_cancel_is_sent_before_waiting_orders() {
    let stand_in = StandIn::new(accept).await;
    let window = Duration::from_millis(300);
    // One request fits into each window.
    let client = stand_in.client(Limiter::with_times(1, window, window));
    send(&client, cancel(0)).await.unwrap();
    let (first, second, cancel) = tokio::join!(
        send(&client, place(&["1"])),
        send(&client, place(&["2"])),
        send(&client, cancel(7)),
    );
    for sent in [first, second, cancel] {
        assert_eq!(sent, Ok(vec![Status::Success]));
    }
    let requests = stand_in.requests.lock().unwrap().clone();
    let order: Vec<_> = requests[1..].iter().map(|r| &r["action"]["type"]).collect();
    assert_eq!(order, ["cancel", "order", "order"]);
    assert_eq!(requests[2]["action"]["orders"][0]["s"], "1");
}

#[tokio::test]
async fn requests_above_the_limit_wait_and_all_arrive() {
    let stand_in = StandIn::new(accept).await;
    let window = Duration::from_millis(200);
    let client = stand_in.client(Limiter::with_times(10, window, window));
    let start = tokio::time::Instant::now();
    let sends = (0..45).map(|oid| send(&client, cancel(oid)));
    let sent = futures_util::future::join_all(sends).await;
    assert!(sent.iter().all(Result::is_ok));
    // 45 requests at 10 per window have to wait for the fifth one.
    assert!(start.elapsed() >= window * 4);
    let requests = stand_in.requests.lock().unwrap().clone();
    let oids: BTreeSet<_> = requests
        .iter()
        .map(|request| request["action"]["cancels"][0]["o"].as_u64().unwrap())
        .collect();
    assert_eq!((requests.len(), oids.len()), (45, 45));
}

#[tokio::test]
async fn recorded_failures_are_told_apart() {
    let failures = recording().failures;
    let answers = failures.clone();
    let stand_in = StandIn::new(move |request| {
        let action = &request["action"];
        let case = match action["orders"].as_array().map(Vec::len) {
            Some(1) => "undecodable",
            Some(_) => "one of two orders",
            None if action["cancels"][0]["o"] == 1 => "cancel",
            None => "whole request",
        };
        Some(answers[case].clone())
    })
    .await;
    let client = stand_in.client(unlimited());

    // HTTP 422 with a plain text body.
    let (status, body) = failures["undecodable"].clone();
    assert_eq!(status, 422);
    assert!(serde_json::from_str::<Value>(&body).is_err());
    assert_eq!(
        send(&client, place(&["1"])).await,
        Err(SendError::Refused(ExchangeError::Http { status, body }))
    );
    // The first layer: the request as a whole.
    assert_eq!(
        send(&client, cancel(2)).await,
        Err(SendError::Refused(ExchangeError::Rejected {
            message: "Action already expired".into()
        }))
    );
    // The second layer: one item under an outer "ok".
    let statuses = send(&client, place(&["1", "2"])).await.unwrap();
    assert!(matches!(
        &statuses[..],
        [Status::Resting { .. }, Status::Error(message)]
            if message.starts_with("Order must have minimum value of $10.")
    ));
    let statuses = send(&client, cancel(1)).await.unwrap();
    assert!(matches!(&statuses[..], [Status::Error(message)]
        if message.starts_with("Order was never placed, already canceled, or filled.")));
}

#[tokio::test]
async fn outcome_is_unknown_after_a_server_error_or_no_answer() {
    let page = "<html><body><h1>502 Bad Gateway</h1></body></html>";
    let answers: [(Answer, &str); 4] = [
        (Some((502, page.into())), "HTTP 502"),
        (Some((200, "null".into())), "unknown answer"),
        (Some((200, page.into())), "unknown answer"),
        (None, "connection closed"),
    ];
    for (answer, reason) in answers {
        let stand_in = StandIn::new(move |_| answer.clone()).await;
        match send(&stand_in.client(unlimited()), cancel(1)).await {
            Err(SendError::Unknown(message)) => {
                assert!(message.contains(reason), "{message}");
            }
            other => panic!("{reason}: {other:?}"),
        }
        assert_eq!(stand_in.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn nothing_was_sent_without_a_connection() {
    let mut stand_in = StandIn::new(accept).await;
    // Nothing listens on this port.
    stand_in.url = "http://127.0.0.1:1".into();
    let sent = send(&stand_in.client(unlimited()), cancel(1)).await;
    assert!(matches!(sent, Err(SendError::NotSent(_))), "{sent:?}");
}

#[tokio::test]
async fn question_is_asked_again_after_429() {
    let asked = AtomicU32::new(0);
    // Both answers are what testnet sends.
    let stand_in = StandIn::new(move |_| {
        Some(match asked.fetch_add(1, Ordering::Relaxed) {
            0 => (429, "null".into()),
            _ => (200, r#"{"status":"unknownOid"}"#.into()),
        })
    })
    .await;
    let pause = Duration::from_millis(100);
    let client = stand_in.client(Limiter::with_times(100, pause, pause));
    let start = tokio::time::Instant::now();
    let order = client.order_status(USER, OidOrCloid::Oid(1)).await;
    assert_eq!(order, Ok(None));
    assert!(start.elapsed() >= pause);
}

#[tokio::test]
async fn finds_out_what_became_of_an_order() {
    // Recorded on testnet.
    let answer = r#"{"status":"order","order":{"order":{"coin":"BTC","side":"B","limitPx":"50422.0","sz":"0.0","oid":67837137700,"timestamp":1798262497018,"triggerCondition":"N/A","isTrigger":false,"triggerPx":"0.0","children":[],"isPositionTpsl":false,"reduceOnly":false,"orderType":"Limit","origSz":"0.012","tif":"Ioc","cloid":"0x04040404040404040404040404040404"},"status":"filled","statusTimestamp":1798262497018}}"#;
    let stand_in = StandIn::new(move |_| Some((200, answer.into()))).await;
    let client = stand_in.client(unlimited());
    let Some(wanted) = cloid(4) else { return };
    let order = client.order_status(USER, OidOrCloid::Cloid(wanted)).await;
    let order = order.unwrap().unwrap();
    assert_eq!(
        (order.update.status, order.update.cloid),
        (Some(OrderStatus::Filled), cloid(4))
    );
    let request = stand_in.requests.lock().unwrap()[0].clone();
    assert_eq!(
        request,
        json!({ "type": "orderStatus", "user": USER, "oid": wanted })
    );
}

#[tokio::test]
async fn the_book_and_a_stale_status_can_disagree_about_the_remaining_size() {
    let stand_in = StandIn::new(|request| {
        let body = match request["type"].as_str()? {
            "openOrders" => r#"[{"coin":"ETH","side":"B","limitPx":"1500","sz":"0.04","oid":123,"cloid":"0x11111111111111111111111111111111"},{"coin":"ETH","side":"A","limitPx":"1260","sz":"0","oid":124,"cloid":"0x22222222222222222222222222222222"}]"#,
            "orderStatus" => r#"{"status":"order","order":{"order":{"coin":"ETH","side":"B","limitPx":"1500","sz":"0.1","origSz":"0.1","oid":123,"cloid":"0x11111111111111111111111111111111"},"status":"open","statusTimestamp":1234}}"#,
            _ => panic!("unexpected request {request}"),
        };
        Some((200, body.into()))
    }).await;
    let client = stand_in.client(unlimited());
    let book = client.open_orders(USER).await.unwrap();
    let state = client
        .order_status(USER, OidOrCloid::Oid(123))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(book[0].order_id, state.update.order_id);
    assert_eq!(book[0].remaining_size.to_string(), "0.04");
    assert_eq!(book[1].remaining_size.to_string(), "0");
    assert_eq!(state.original_size.to_string(), "0.1");
}

#[tokio::test]
async fn terminal_details_survive_the_status_lookup() {
    for (detail, status) in [
        ("reduceOnlyCanceled", OrderStatus::Canceled),
        ("selfTradeCanceled", OrderStatus::Canceled),
        ("minTradeNtlRejected", OrderStatus::Rejected),
    ] {
        let stand_in = StandIn::new(move |_| Some((200, json!({
            "status":"order", "order": {
                "order":{"coin":"ETH","side":"B","limitPx":"1500","sz":"0.1","origSz":"0.1","oid":123},
                "status":detail, "statusTimestamp":1234
            }
        }).to_string()))).await;
        let client = stand_in.client(unlimited());
        let state = client
            .order_status(USER, OidOrCloid::Oid(123))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.update.status, Some(status));
        assert_eq!(state.update.detail, detail);
    }
}

/// 1300 payments, of which the server returns at most 500 at a time.
#[tokio::test]
async fn funding_is_read_page_by_page() {
    let payment = |index: u64| {
        json!({
            "time": 1_798_693_200_010 + index / 3,
            "hash": "0x0000000000000000000000000000000000000000000000000000000000000000",
            "delta": {
                "type": "funding",
                "coin": index.to_string(),
                "usdc": "-0.021325",
                "szi": "2.07",
                "fundingRate": "0.0001678163",
                "nSamples": null,
            },
        })
    };
    let stand_in = StandIn::new(move |request| {
        assert_eq!(request["type"], "userFunding");
        let start = request["startTime"].as_u64().unwrap();
        let from_start = (0..1300).map(payment);
        let page: Vec<_> = from_start
            .filter(|payment| payment["time"].as_u64().unwrap() >= start)
            .take(500)
            .collect();
        Some((200, serde_json::to_string(&page).unwrap()))
    })
    .await;
    let client = stand_in.client(unlimited());
    let payments = client.funding_since(USER, 1_798_693_200_000).await.unwrap();
    let expected = Funding {
        market: "0".into(),
        amount: "-0.021325".parse().unwrap(),
        position_size: "2.07".parse().unwrap(),
        rate: "0.0001678163".parse().unwrap(),
        time: 1_798_693_200_010,
    };
    assert_eq!(payments[0], expected);
    let markets: BTreeSet<_> = payments.into_iter().map(|payment| payment.market).collect();
    assert_eq!(markets.len(), 1300);
}
