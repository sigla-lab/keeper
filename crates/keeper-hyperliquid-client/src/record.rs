//! Records `testdata/` from Hyperliquid testnet. It never talks to mainnet.
//!
//! `HL_TESTNET_KEY` is the private key (0x and 64 hex digits) of a throwaway
//! testnet account with at least 40 USDC in its perpetual balance:
//!
//! ```bash
//! HL_TESTNET_KEY=... cargo test -p keeper-hyperliquid-client record -- --ignored
//! ```
//!
//! The account trades with a second one that exists only in this process. The
//! connection is cut in the middle and trading goes on without it.
use crate::transport::{Socket, Transport};
use keeper_hyperliquid::{
    Action, Cancel, CancelByCloid, Cloid, Grouping, HexBytes, L1Request, Network, Order, OrderType,
    Signer, Status, Tif, Twap, UserAction, UserRequest, WireDecimal,
};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{Read, Write},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::{Instant, sleep, timeout_at};

const NETWORK: Network = Network::Testnet;
const API: &str = "https://api.hyperliquid-testnet.xyz";
/// BTC on testnet.
const ASSET: u32 = 3;

struct Recorder {
    transport: Transport,
    file: File,
    connection: u32,
    last_nonce: u64,
}

fn now() -> u64 {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    elapsed.as_millis().try_into().unwrap()
}

fn cloid(number: u8) -> Cloid {
    HexBytes([number; 16])
}

fn order(is_buy: bool, price: Decimal, size: &str, tif: Tif, number: u8) -> Order {
    Order {
        asset: ASSET,
        is_buy,
        price: price.trunc().try_into().unwrap(),
        size: size.parse().unwrap(),
        reduce_only: false,
        order_type: OrderType::Limit { tif },
        cloid: Some(cloid(number)),
    }
}

fn orders(orders: Vec<Order>) -> Action {
    Action::Order {
        orders,
        grouping: Grouping::Na,
        builder: None,
    }
}

fn cancel(numbers: &[u8]) -> Action {
    let cancels = numbers.iter().map(|number| CancelByCloid {
        asset: ASSET,
        cloid: cloid(*number),
    });
    Action::CancelByCloid {
        cancels: cancels.collect(),
        fast: false,
    }
}

impl Recorder {
    fn write(&mut self, line: &Value) {
        writeln!(self.file, "{line}").unwrap();
    }

    fn nonce(&mut self) -> u64 {
        self.last_nonce = now().max(self.last_nonce + 1);
        self.last_nonce
    }

    async fn act(&mut self, signer: &Signer, action: Action) -> Vec<Status> {
        let request = L1Request::new(action, self.nonce()).sign(signer, NETWORK);
        let (status, body) = self
            .transport
            .post("/exchange", request.body().into())
            .await
            .unwrap();
        println!("{body}");
        request.read_response(status, &body).unwrap()
    }

    /// Keeps the answer to an action that is supposed to fail.
    async fn fail(&mut self, case: &str, body: String) {
        let (status, body) = self.transport.post("/exchange", body).await.unwrap();
        println!("{case}: {status} {body}");
        self.write(&json!({ "case": case, "status": status, "body": body }));
    }

    async fn info(&mut self, request: Value) -> Value {
        let (status, body) = self
            .transport
            .post("/info", request.to_string())
            .await
            .unwrap();
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    async fn best_prices(&mut self) -> (Decimal, Decimal) {
        let book = json!({ "type": "l2Book", "coin": "BTC" });
        let book = self.info(book).await;
        let price = |side: usize| {
            let price = book["levels"][side][0]["px"].as_str().unwrap();
            Decimal::from_str_exact(price).unwrap()
        };
        (price(0), price(1))
    }

    /// Returns whether the message answers a subscription.
    fn keep(&mut self, message: String) -> bool {
        let is_answer = message.contains("subscriptionResponse");
        let line = json!({ "connection": self.connection, "message": message });
        self.write(&line);
        is_answer
    }

    async fn listen(&mut self, socket: &mut Socket, duration: Duration) {
        let end = Instant::now() + duration;
        while let Ok(message) = timeout_at(end, socket.next()).await {
            self.keep(message.unwrap());
        }
    }

    /// Does what a feed does: subscribes one by one, then reads the history.
    async fn connect(&mut self, user: &Signer, start: u64) -> Socket {
        self.connection += 1;
        let user = user.address();
        let mut socket = self.transport.websocket().await.unwrap();
        for subscription in [
            json!({ "type": "userFills", "user": user }),
            json!({ "type": "userTwapSliceFills", "user": user }),
            json!({ "type": "orderUpdates", "user": user }),
            json!({ "type": "candle", "coin": "BTC", "interval": "1m" }),
        ] {
            let request = json!({ "method": "subscribe", "subscription": subscription });
            socket.send(request.to_string()).await.unwrap();
            while !self.keep(socket.next().await.unwrap()) {}
        }
        let candles = json!({ "coin": "BTC", "interval": "1m", "startTime": start });
        for request in [
            json!({ "type": "userFillsByTime", "user": user, "startTime": start }),
            json!({ "type": "userTwapSliceFillsByTime", "user": user, "startTime": start }),
            json!({ "type": "historicalOrders", "user": user }),
            json!({ "type": "candleSnapshot", "req": candles }),
        ] {
            let kind = request["type"].clone();
            let answer = self.info(request).await;
            let line = json!({ "connection": self.connection, "read": kind, "answer": answer });
            self.write(&line);
        }
        socket
    }
}

#[tokio::test]
#[ignore = "trades on testnet"]
async fn record() {
    let key = std::env::var("HL_TESTNET_KEY").expect("set HL_TESTNET_KEY");
    let key: HexBytes<32> = key.parse().unwrap();
    let user = Signer::from_bytes(&key.0).unwrap();
    let mut random = [0; 32];
    File::open("/dev/urandom")
        .unwrap()
        .read_exact(&mut random)
        .unwrap();
    let other = Signer::from_bytes(&random).unwrap();
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/testnet.jsonl");
    let unfinished = format!("{path}.part");
    let mut testnet = Recorder {
        transport: Transport::new(API).unwrap(),
        file: File::create(&unfinished).unwrap(),
        connection: 0,
        last_nonce: 0,
    };
    let start = now();
    testnet.write(&json!({ "start": start }));

    let send = UserRequest {
        action: UserAction::UsdSend {
            destination: other.address(),
            amount: "12".parse().unwrap(),
        },
        nonce: testnet.nonce(),
    };
    let send = send.sign(&user, NETWORK).body().to_owned();
    println!("{:?}", testnet.transport.post("/exchange", send).await);

    let (_, ask) = testnet.best_prices().await;
    let (far_below, below, above) = (
        ask * Decimal::new(8, 1),
        ask * Decimal::new(97, 2),
        ask * Decimal::new(103, 2),
    );

    let mut socket = testnet.connect(&user, start).await;
    let pause = Duration::from_secs(2);
    let resting = order(true, far_below, "0.0003", Tif::Alo, 1);
    testnet.act(&user, orders(vec![resting])).await;
    let buy = order(true, above, "0.01", Tif::Ioc, 2);
    testnet.act(&user, orders(vec![buy])).await;
    testnet.listen(&mut socket, pause).await;
    let twap = Twap {
        asset: ASSET,
        is_buy: false,
        size: "0.005".parse::<WireDecimal>().unwrap(),
        reduce_only: true,
        minutes: 5,
        randomize: false,
    };
    let twap = Action::TwapOrder { twap, bounds: None };
    let twap = testnet.act(&user, twap).await;
    let [Status::TwapRunning { twap_id }] = twap[..] else {
        panic!("{twap:?}");
    };
    // Within the spread, so that the other account meets this order, unless
    // somebody else is faster. Then record again.
    let (bid, ask) = testnet.best_prices().await;
    let offer = (bid + ask) / Decimal::TWO;
    let sell = order(false, offer, "0.0006", Tif::Alo, 3);
    testnet.act(&user, orders(vec![sell])).await;
    let half = order(true, offer, "0.0003", Tif::Ioc, 101);
    testnet.act(&other, orders(vec![half])).await;
    testnet.listen(&mut socket, Duration::from_secs(8)).await;
    drop(socket);
    testnet.write(&json!({ "connection": 1, "cut": true }));

    let half = order(true, offer, "0.0003", Tif::Ioc, 102);
    testnet.act(&other, orders(vec![half])).await;
    let sell = order(false, below, "0.0005", Tif::Ioc, 4);
    testnet.act(&user, orders(vec![sell])).await;
    testnet.act(&user, cancel(&[1])).await;
    let resting = order(true, far_below, "0.0003", Tif::Alo, 5);
    testnet.act(&user, orders(vec![resting])).await;
    sleep(Duration::from_secs(70)).await;
    let stop = Action::TwapCancel {
        asset: ASSET,
        twap_id,
    };
    testnet.act(&user, stop).await;

    let mut socket = testnet.connect(&user, start).await;
    let sell = order(false, below, "0.0005", Tif::Ioc, 6);
    testnet.act(&user, orders(vec![sell])).await;
    testnet.act(&user, cancel(&[5])).await;
    testnet.listen(&mut socket, pause).await;

    let resting = order(true, far_below, "0.0003", Tif::Alo, 7);
    let price = resting.price.to_string();
    let request = L1Request::new(orders(vec![resting]), testnet.nonce()).sign(&user, NETWORK);
    let (exact, trailing_zero) = (format!("{price:?}"), format!("\"{price}.0\""));
    let body = request.body().replace(&exact, &trailing_zero);
    testnet.fail("undecodable", body).await;
    let expired = L1Request {
        expires_after: Some(start),
        ..L1Request::new(cancel(&[7]), testnet.nonce())
    };
    let body = expired.sign(&user, NETWORK).body().to_owned();
    testnet.fail("whole request", body).await;
    let cancels = vec![Cancel {
        asset: ASSET,
        oid: 1,
    }];
    let resting = order(true, far_below, "0.0003", Tif::Alo, 8);
    let too_small = order(true, far_below, "0.00001", Tif::Alo, 9);
    for (case, action) in [
        ("one of two orders", orders(vec![resting, too_small])),
        (
            "cancel",
            Action::Cancel {
                cancels,
                fast: false,
            },
        ),
    ] {
        let request = L1Request::new(action, testnet.nonce()).sign(&user, NETWORK);
        testnet.fail(case, request.body().into()).await;
    }

    testnet.act(&user, cancel(&[8])).await;
    let mut close = order(false, below, "0.01", Tif::Ioc, 10);
    close.reduce_only = true;
    testnet.act(&user, orders(vec![close])).await;
    let mut close = order(false, below, "0.01", Tif::Ioc, 103);
    close.reduce_only = true;
    testnet.act(&other, orders(vec![close])).await;
    for signer in [&user, &other] {
        let state = json!({ "type": "clearinghouseState", "user": signer.address() });
        let state = testnet.info(state).await;
        println!("{}: {state}", signer.address());
    }
    let left = testnet
        .info(json!({ "type": "clearinghouseState", "user": other.address() }))
        .await["withdrawable"]
        .clone();
    let send = UserRequest {
        action: UserAction::UsdSend {
            destination: user.address(),
            // The transfer itself costs nothing between existing accounts.
            amount: left.as_str().unwrap().parse().unwrap(),
        },
        nonce: testnet.nonce(),
    };
    let send = send.sign(&other, NETWORK).body().to_owned();
    println!("{:?}", testnet.transport.post("/exchange", send).await);
    std::fs::rename(unfinished, path).unwrap();
}
