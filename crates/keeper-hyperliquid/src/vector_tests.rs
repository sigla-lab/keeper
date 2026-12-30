//! Compares this crate with two other implementations. Each case is built here
//! from the same meaning, not decoded from the vector, and has to give the same
//! msgpack bytes, action hash, signature and JSON. See `vectors/` for how the
//! files were made.
use crate::{
    Action, Address, Builder, Cancel, CancelByCloid, Cloid, Grouping, HexBytes, L1Request, Modify,
    Network, OidOrCloid, Order, OrderType, Signer, Tif, Tpsl, Twap, TwapBounds, TwapTrigger,
    UserAction, UserRequest, WireDecimal,
    sign::{address_of, eip712_digest, keccak, l1_digest, l1_hash, msgpack},
};
use k256::ecdsa::{RecoveryId, Signature, VerifyingKey};
use serde_json::{Value, json};
use std::{collections::BTreeMap, str::FromStr};

const NONCE: u64 = 1_700_000_000_000;
const EXPIRES: u64 = 1_700_000_060_000;
const BIG_OID: u64 = 5_000_000_000;

/// The public test key of the official Python SDK.
fn signer() -> Signer {
    let key: HexBytes<32> =
        parse("0x0123456789012345678901234567890123456789012345678901234567890123");
    Signer::from_bytes(&key.0).unwrap()
}

fn parse<T: FromStr<Err: std::fmt::Debug>>(text: &str) -> T {
    text.parse().unwrap()
}

fn vault() -> Address {
    parse("0x1719884EB866cb12b2287399b15f7db5e7d775ea")
}

fn builder() -> Address {
    parse("0xABCDEFabcdefABCDEFabcdefABCDEFabcdef0123")
}

fn agent() -> Address {
    parse("0x5e9ee1089755c3435139848e47e6635505d5a13a")
}

fn cloid() -> Cloid {
    parse("0x1234567890abcdef1234567890abcdef")
}

fn limit() -> Order {
    Order {
        asset: 4,
        is_buy: true,
        price: parse("1670.1"),
        size: parse("0.0147"),
        reduce_only: false,
        order_type: OrderType::Limit { tif: Tif::Gtc },
        cloid: None,
    }
}

fn limit_at(price: &str, tif: Tif) -> Order {
    Order {
        price: parse(price),
        order_type: OrderType::Limit { tif },
        ..limit()
    }
}

fn exit(tpsl: Tpsl, trigger_price: &str, is_market: bool) -> Order {
    Order {
        is_buy: false,
        reduce_only: true,
        order_type: OrderType::Trigger {
            is_market,
            trigger_price: parse(trigger_price),
            tpsl,
        },
        ..limit()
    }
}

fn orders(orders: Vec<Order>) -> Action {
    Action::Order {
        orders,
        grouping: Grouping::Na,
        builder: None,
    }
}

fn with_builder(order: Order) -> Action {
    Action::Order {
        orders: vec![order],
        grouping: Grouping::Na,
        builder: Some(Builder {
            address: builder(),
            fee: 50,
        }),
    }
}

fn cancel(ids: &[(u32, u64)], fast: bool) -> Action {
    Action::Cancel {
        cancels: ids
            .iter()
            .map(|&(asset, oid)| Cancel { asset, oid })
            .collect(),
        fast,
    }
}

fn cancel_by_cloid(fast: bool) -> Action {
    Action::CancelByCloid {
        cancels: vec![CancelByCloid {
            asset: 4,
            cloid: cloid(),
        }],
        fast,
    }
}

fn moved() -> Modify {
    Modify {
        oid: OidOrCloid::Oid(BIG_OID),
        order: limit_at("1660", Tif::Gtc),
    }
}

fn modify(modify: Modify, always_place: bool) -> Action {
    Action::Modify {
        modify,
        always_place,
    }
}

fn twap(size: &str, minutes: u32, randomize: bool, bounds: Option<TwapBounds>) -> Action {
    Action::TwapOrder {
        twap: Twap {
            asset: 4,
            is_buy: true,
            size: parse(size),
            reduce_only: false,
            minutes,
            randomize,
        },
        bounds,
    }
}

fn leverage(is_cross: bool, leverage: u32) -> Action {
    Action::UpdateLeverage {
        asset: 4,
        is_cross,
        leverage,
    }
}

fn margin(amount: i64) -> Action {
    Action::UpdateIsolatedMargin {
        asset: 4,
        is_buy: true,
        amount,
    }
}

fn plain_cases() -> Vec<(&'static str, Action)> {
    let with_cloid = Order {
        cloid: Some(cloid()),
        ..limit()
    };
    let stop_price: Option<WireDecimal> = Some(parse("5704"));
    let trigger = Some(TwapTrigger {
        price: parse("3803"),
        above: true,
    });
    vec![
        ("limit_gtc", orders(vec![limit()])),
        ("limit_alo", orders(vec![limit_at("1670.1", Tif::Alo)])),
        (
            "limit_trailing_zeros",
            orders(vec![Order {
                size: parse("100.0"),
                ..limit_at("1670.1000", Tif::Gtc)
            }]),
        ),
        (
            "limit_min_decimals",
            orders(vec![Order {
                size: parse("12345678"),
                ..limit_at("0.00001231", Tif::Gtc)
            }]),
        ),
        (
            "limit_sell_reduce_only",
            orders(vec![Order {
                is_buy: false,
                reduce_only: true,
                ..limit()
            }]),
        ),
        ("market_ioc", orders(vec![limit_at("1753.6", Tif::Ioc)])),
        (
            "market_frontend",
            orders(vec![limit_at("1753.6", Tif::FrontendMarket)]),
        ),
        ("limit_cloid", orders(vec![with_cloid.clone()])),
        ("limit_builder", with_builder(limit())),
        (
            "limit_spot_asset",
            orders(vec![Order {
                asset: 10_107,
                ..limit()
            }]),
        ),
        (
            "limit_hip3_asset",
            orders(vec![Order {
                asset: 110_003,
                ..limit()
            }]),
        ),
        (
            "trigger_sl_market",
            orders(vec![exit(Tpsl::Sl, "1500.50", true)]),
        ),
        (
            "bracket_normal_tpsl",
            Action::Order {
                orders: vec![
                    limit(),
                    exit(Tpsl::Tp, "1900", false),
                    exit(Tpsl::Sl, "1500", true),
                ],
                grouping: Grouping::NormalTpsl,
                builder: None,
            },
        ),
        ("batch_20", orders(vec![limit(); 20])),
        ("cancel", cancel(&[(4, 123_456)], false)),
        ("cancel_big_oid", cancel(&[(4, BIG_OID), (0, 1)], false)),
        ("cancel_fast", cancel(&[(4, 123_456)], true)),
        ("cancel_by_cloid", cancel_by_cloid(false)),
        ("cancel_by_cloid_fast", cancel_by_cloid(true)),
        ("modify_oid", modify(moved(), false)),
        (
            "modify_cloid",
            modify(
                Modify {
                    oid: OidOrCloid::Cloid(cloid()),
                    order: Order {
                        price: parse("1660"),
                        ..with_cloid
                    },
                },
                false,
            ),
        ),
        ("modify_always_place", modify(moved(), true)),
        (
            "batch_modify",
            Action::BatchModify {
                modifies: vec![moved()],
                always_place: false,
            },
        ),
        (
            "batch_modify_always_place",
            Action::BatchModify {
                modifies: vec![moved()],
                always_place: true,
            },
        ),
        ("leverage_isolated", leverage(false, 3)),
        ("leverage_cross", leverage(true, 20)),
        ("margin_add", margin(1_000_000)),
        ("margin_remove", margin(-1_000_000)),
        ("twap_order", twap("0.0500", 30, true, None)),
        (
            "twap_trigger",
            twap(
                "0.0579",
                10_080,
                false,
                Some(TwapBounds {
                    trigger,
                    stop_price,
                }),
            ),
        ),
        (
            "twap_bound_only",
            twap(
                "0.0579",
                30,
                false,
                Some(TwapBounds {
                    trigger: None,
                    stop_price,
                }),
            ),
        ),
        (
            "twap_cancel",
            Action::TwapCancel {
                asset: 4,
                twap_id: 17_147,
            },
        ),
        (
            "schedule_cancel",
            Action::ScheduleCancel {
                time: Some(EXPIRES),
            },
        ),
        (
            "schedule_cancel_clear",
            Action::ScheduleCancel { time: None },
        ),
        ("noop", Action::Noop),
    ]
}

fn l1_cases() -> BTreeMap<&'static str, L1Request> {
    let mut cases: BTreeMap<_, _> = plain_cases()
        .into_iter()
        .map(|(name, action)| (name, L1Request::new(action, NONCE)))
        .collect();
    let mut add = |name, action, vault_address, expires_after| {
        let request = L1Request {
            action,
            nonce: NONCE,
            vault_address,
            expires_after,
        };
        cases.insert(name, request);
    };
    let everything = with_builder(Order {
        cloid: Some(cloid()),
        ..limit()
    });
    let stop = Order {
        price: parse("1350"),
        cloid: Some(parse("0xabcdef1234567890abcdef1234567890")),
        ..exit(Tpsl::Sl, "1500", true)
    };
    let builder = Some(Builder {
        address: builder(),
        fee: 50,
    });
    add(
        "position_stop",
        Action::Order {
            orders: vec![Order {
                size: parse("0"),
                ..stop.clone()
            }],
            grouping: Grouping::PositionTpsl,
            builder,
        },
        None,
        None,
    );
    add(
        "attached_stop",
        Action::Order {
            orders: vec![
                Order {
                    cloid: Some(cloid()),
                    ..limit()
                },
                stop,
            ],
            grouping: Grouping::NormalTpsl,
            builder,
        },
        None,
        Some(EXPIRES),
    );
    add("limit_expires", orders(vec![limit()]), None, Some(EXPIRES));
    add("limit_vault", orders(vec![limit()]), Some(vault()), None);
    add("limit_everything", everything, Some(vault()), Some(EXPIRES));
    add(
        "cancel_expires",
        cancel(&[(4, 123_456)], false),
        None,
        Some(EXPIRES),
    );
    cases
}

fn user_cases() -> BTreeMap<&'static str, UserRequest> {
    let one = parse("1");
    let approve = |name: Option<&str>| UserAction::ApproveAgent {
        agent: agent(),
        name: name.map(str::to_owned),
    };
    let fee = UserAction::ApproveBuilderFee {
        builder: builder(),
        max_fee_percent: parse("0.05"),
    };
    let send = UserAction::UsdSend {
        destination: agent(),
        amount: one,
    };
    let transfer = UserAction::UsdClassTransfer {
        amount: one,
        to_perp: true,
    };
    [
        (
            "approve_agent_named",
            approve(Some("keeper valid_until 1707776000000")),
        ),
        ("approve_agent_unnamed", approve(None)),
        ("approve_builder_fee", fee),
        ("usd_send", send),
        ("usd_class_transfer", transfer),
    ]
    .into_iter()
    .map(|(name, action)| {
        (
            name,
            UserRequest {
                action,
                nonce: NONCE,
            },
        )
    })
    .collect()
}

/// The Python SDK writes `r` and `s` without leading zeros.
fn pad(value: &Value) -> String {
    let digits = value.as_str().unwrap().trim_start_matches("0x");
    format!("0x{digits:0>64}")
}

fn expected_signature(row: &Value) -> Value {
    let signature = &row["signature"];
    json!({ "r": pad(&signature["r"]), "s": pad(&signature["s"]), "v": signature["v"] })
}

/// The Python SDK leaves the builder address checksummed in one user action.
fn lowercase(value: &Value) -> Value {
    serde_json::from_str(&value.to_string().to_lowercase()).unwrap()
}

/// Returns how many vectors were compared.
fn check(file: &str) -> usize {
    let rows: Vec<Value> = serde_json::from_str(file).unwrap();
    let (l1, user, signer) = (l1_cases(), user_cases(), signer());
    let mut wrong = Vec::new();
    for row in &rows {
        let name = row["name"].as_str().unwrap();
        let network = match row["network"].as_str().unwrap() {
            "Mainnet" => Network::Mainnet,
            "Testnet" => Network::Testnet,
            other => panic!("{other}"),
        };
        let mut compare = |what: &str, equal: bool| {
            if !equal {
                wrong.push(format!("{name} on {network:?}: {what}"));
            }
        };
        let signed = if let Some(request) = user.get(name) {
            let signed = request.sign(&signer, network);
            let body: Value = serde_json::from_str(signed.body()).unwrap();
            compare(
                "action",
                lowercase(&body["action"]) == lowercase(&row["action"]),
            );
            signed
        } else {
            let request = &l1[name];
            let signed = request.sign(&signer, network);
            let body: Value = serde_json::from_str(signed.body()).unwrap();
            let hash = l1_hash(
                &request.action,
                request.nonce,
                request.vault_address,
                request.expires_after,
            );
            compare(
                "msgpack",
                hex::encode(msgpack(&request.action)) == row["msgpack"],
            );
            compare("hash", HexBytes(hash).to_string() == row["hash"]);
            // As text, so that the order of the keys counts.
            let text = Value::to_string;
            compare("action", text(&body["action"]) == text(&row["action"]));
            compare(
                "vaultAddress",
                lowercase(&body["vaultAddress"]) == lowercase(&row["vaultAddress"]),
            );
            compare("expiresAfter", body["expiresAfter"] == row["expiresAfter"]);
            signed
        };
        let body: Value = serde_json::from_str(signed.body()).unwrap();
        compare("nonce", body["nonce"] == row["nonce"]);
        compare("signature", body["signature"] == expected_signature(row));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    // Every case on both networks, none twice.
    let mut seen: Vec<_> = rows
        .iter()
        .map(|row| (row["name"].to_string(), row["network"].to_string()))
        .collect();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), (l1.len() + user.len()) * 2);
    rows.len()
}

#[test]
fn matches_nktkas_sdk() {
    assert_eq!(check(include_str!("../vectors/nktkas.json")), 92);
}

#[test]
fn matches_official_python_sdk() {
    assert_eq!(check(include_str!("../vectors/python.json")), 92);
}

/// Constants from `tests/signing_test.py` of the official Python SDK. The
/// signatures are deterministic, so an equal `r` means an equal digest.
#[test]
fn matches_constants_in_official_python_tests() {
    let gtc = |extra: Value| {
        let mut order = json!({ "a": 1, "b": true, "p": "100", "s": "100", "r": false, "t": { "limit": { "tif": "Gtc" } } });
        for (key, value) in extra.as_object().unwrap() {
            order[key] = value.clone();
        }
        json!({ "type": "order", "orders": [order], "grouping": "na" })
    };
    let dummy = json!({ "type": "dummy", "num": 100_000_000_000_u64 });
    let table = [
        (
            dummy.clone(),
            None,
            "0x53749d5b30552aeb2fca34b530185976545bb22d0b3ce6f62e31be961a59298",
            "0x542af61ef1f429707e3c76c5293c80d01f74ef853e34b76efffcb57e574f9510",
        ),
        (
            dummy,
            Some(vault()),
            "0x3c548db75e479f8012acf3000ca3a6b05606bc2ec0c29c50c515066a326239",
            "0xe281d2fb5c6e25ca01601f878e4d69c965bb598b88fac58e475dd1f5e56c362b",
        ),
        (
            gtc(json!({})),
            None,
            "0xd65369825a9df5d80099e513cce430311d7d26ddf477f5b3a33d2806b100d78e",
            "0x82b2ba28e76b3d761093aaded1b1cdad4960b3af30212b343fb2e6cdfa4e3d54",
        ),
        (
            gtc(json!({ "c": "0x00000000000000000000000000000001" })),
            None,
            "0x41ae18e8239a56cacbc5dad94d45d0b747e5da11ad564077fcac71277a946e3",
            "0xeba0664bed2676fc4e5a743bf89e5c7501aa6d870bdb9446e122c9466c5cd16d",
        ),
        (
            gtc(
                json!({ "t": { "trigger": { "isMarket": true, "triggerPx": "103", "tpsl": "sl" } } }),
            ),
            None,
            "0x98343f2b5ae8e26bb2587daad3863bc70d8792b09af1841b6fdd530a2065a3f9",
            "0x971c554d917c44e0e1b6cc45d8f9404f32172a9d3b3566262347d0302896a2e4",
        ),
        (
            json!({ "type": "createSubAccount", "name": "example" }),
            None,
            "0x51096fe3239421d16b671e192f574ae24ae14329099b6db28e479b86cdd6caa7",
            "0xa699e3ed5c2b89628c746d3298b5dc1cca604694c2c855da8bb8250ec8014a5b",
        ),
        (
            json!({ "type": "subAccountTransfer", "subAccountUser": "0x1d9470d4b963f552e6f671a81619d395877bf409", "isDeposit": true, "usd": 10 }),
            None,
            "0x43592d7c6c7d816ece2e206f174be61249d651944932b13343f4d13f306ae602",
            "0xe26574013395ad55ee2f4e0575310f003c5bb3351b5425482e2969fa51543927",
        ),
        (
            json!({ "type": "scheduleCancel" }),
            None,
            "0x6cdfb286702f5917e76cd9b3b8bf678fcc49aec194c02a73e6d4f16891195df9",
            "0xc75bb195c3f6a4e06b7d395acc20bbb224f6d23ccff7c6a26d327304e6efaeed",
        ),
        (
            json!({ "type": "scheduleCancel", "time": 123_456_789 }),
            None,
            "0x609cb20c737945d070716dcc696ba030e9976fcf5edad87afa7d877493109d55",
            "0x4e4f2dbd4107c69783e251b7e1057d9f2b9d11cee213441ccfa2be63516dc5bc",
        ),
    ];
    let signer = signer();
    for (action, vault, mainnet, testnet) in table {
        let hash = l1_hash(&action, 0, vault, None);
        for (network, r) in [(Network::Mainnet, mainnet), (Network::Testnet, testnet)] {
            let signature = signer.sign(&l1_digest(hash, network));
            assert_eq!(
                signature.r.to_string(),
                pad(&r.into()),
                "{action} on {network:?}"
            );
        }
    }

    let order = orders(vec![limit_at("1670.1", Tif::Ioc)]);
    assert_eq!(
        HexBytes(l1_hash(&order, 1_677_777_606_040, None, None)).to_string(),
        "0x0fcbeda5ae3c4950a548021552a4fea2226858c4453571bf3f24ba017eac2908"
    );
}

/// A different digest recovers a different address, which is what Hyperliquid
/// then reports as not existing.
#[test]
fn signature_recovers_the_signer_only_for_the_signed_digest() {
    let signer = signer();
    let digest = eip712_digest("Example", 1, "Example(string text)", &[keccak(b"text")]);
    let signature = signer.sign(&digest);
    let recover = |digest: &[u8; 32]| {
        let bytes = [signature.r.0, signature.s.0].concat();
        let parsed = Signature::from_slice(&bytes).unwrap();
        let id = RecoveryId::from_byte(signature.v - 27).unwrap();
        address_of(&VerifyingKey::recover_from_prehash(digest, &parsed, id).unwrap())
    };
    assert_eq!(recover(&digest), signer.address());
    assert_ne!(recover(&keccak(&digest)), signer.address());
}

#[test]
fn debug_output_does_not_contain_the_key() {
    let text = format!("{:?}", signer());
    assert!(text.contains("address: 0x"), "{text}");
    assert!(!text.contains("0123456789"), "{text}");
}
