//! Places a limit order that will not fill on Hyperliquid testnet, looks it up and
//! cancels it. It only ever talks to testnet.
//!
//! `HL_TESTNET_KEY` is the private key (0x and 64 hex digits) of a throwaway
//! testnet account that holds at least 12 USDC:
//!
//! ```bash
//! HL_TESTNET_KEY=... cargo run -p keeper-hyperliquid --example testnet_order
//! ```
//!
//! The account key approves a new agent key that exists only in this process and
//! expires after ten minutes. If the USDC is still in the spot balance, 12 of it
//! is moved to the perpetual balance first. `curl` does the sending, so that the
//! crate needs no HTTP client.
use keeper_hyperliquid::{
    Action, Address, CancelByCloid, Cloid, Grouping, HexBytes, L1Request, Network, Order,
    OrderType, SignedRequest, Signer, Status, Tif, UserAction, UserRequest,
};
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::{Value, json};
use std::{
    error::Error,
    fs::File,
    io::{Read, Write},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

const API: &str = "https://api.hyperliquid-testnet.xyz";
const NETWORK: Network = Network::Testnet;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn main() -> Result<()> {
    let key: HexBytes<32> = std::env::var("HL_TESTNET_KEY")
        .map_err(|_| "set HL_TESTNET_KEY to the key of a testnet account")?
        .parse()?;
    let account = Signer::from_bytes(&key.0)?;
    let agent = Signer::from_bytes(&random()?)?;
    let user = account.address();
    println!("account {user}, agent {}", agent.address());

    let name = format!("keeper-example valid_until {}", now()? + 600_000);
    let approval = UserAction::ApproveAgent {
        agent: agent.address(),
        name: Some(name),
    };
    send_user(&account, approval)?;
    println!("agent approved");

    let state = info(&json!({ "type": "clearinghouseState", "user": user }))?;
    if decimal(&state["withdrawable"])? < Decimal::from(12) {
        let transfer = UserAction::UsdClassTransfer {
            amount: "12".parse()?,
            to_perp: true,
        };
        send_user(&account, transfer)?;
        println!("moved 12 USDC from spot to perpetuals");
    }

    let order = order_that_will_not_fill()?;
    println!("placing {order:?}");
    let (asset, cloid) = (order.asset, order.cloid.ok_or("no cloid")?);
    let placed = send_l1(
        &agent,
        Action::Order {
            orders: vec![order],
            grouping: Grouping::Na,
            builder: None,
        },
    )?;
    let [Status::Resting { oid }] = placed[..] else {
        return Err(format!("not resting: {placed:?}").into());
    };
    println!("placed: order id {oid}, cloid {cloid}");
    println!("looked up: {}", order_status(user, cloid)?);

    let cancels = vec![CancelByCloid { asset, cloid }];
    let canceled = send_l1(
        &agent,
        Action::CancelByCloid {
            cancels,
            fast: false,
        },
    )?;
    println!("cancel: {canceled:?}");
    let last = order_status(user, cloid)?;
    println!("looked up: {last}");
    if canceled != [Status::Success] || last["order"]["status"] != "canceled" {
        return Err(format!("order {oid} may still be open").into());
    }
    Ok(())
}

/// Buys BTC 20% below the market for about 11 USDC; the minimum is 10. `Alo`
/// never takes liquidity.
fn order_that_will_not_fill() -> Result<Order> {
    let meta = info(&json!({ "type": "meta" }))?;
    let markets = meta["universe"].as_array().ok_or("no markets")?;
    let index = markets
        .iter()
        .position(|market| market["name"] == "BTC")
        .ok_or("no BTC market")?;
    let size_decimals = markets[index]["szDecimals"].as_u64().ok_or("szDecimals")?;
    let mid = decimal(&info(&json!({ "type": "allMids" }))?["BTC"])?;
    // Whole prices fit every tick size.
    let price = (mid * Decimal::new(8, 1)).trunc();
    let size = (Decimal::from(11) / price).round_dp_with_strategy(
        u32::try_from(size_decimals)?,
        RoundingStrategy::AwayFromZero,
    );
    let mut cloid = [0; 16];
    cloid.copy_from_slice(&random()?[..16]);
    Ok(Order {
        asset: u32::try_from(index)?,
        is_buy: true,
        price: price.try_into()?,
        size: size.try_into()?,
        reduce_only: false,
        order_type: OrderType::Limit { tif: Tif::Alo },
        cloid: Some(HexBytes(cloid)),
    })
}

fn order_status(user: Address, cloid: Cloid) -> Result<Value> {
    info(&json!({ "type": "orderStatus", "user": user, "oid": cloid }))
}

fn send_l1(signer: &Signer, action: Action) -> Result<Vec<Status>> {
    let nonce = now()?;
    let request = L1Request {
        expires_after: Some(nonce + 30_000),
        ..L1Request::new(action, nonce)
    };
    exchange(&request.sign(signer, NETWORK))
}

fn send_user(signer: &Signer, action: UserAction) -> Result<Vec<Status>> {
    let nonce = now()?;
    exchange(&UserRequest { action, nonce }.sign(signer, NETWORK))
}

fn exchange(request: &SignedRequest) -> Result<Vec<Status>> {
    let (status, body) = post("/exchange", request.body())?;
    Ok(request.read_response(status, &body)?)
}

fn info(request: &Value) -> Result<Value> {
    let (status, body) = post("/info", &request.to_string())?;
    if status != 200 {
        return Err(format!("HTTP {status}: {body}").into());
    }
    Ok(serde_json::from_str(&body)?)
}

fn post(path: &str, body: &str) -> Result<(u16, String)> {
    let mut curl = Command::new("curl")
        .args(["--silent", "--show-error", "--max-time", "20"])
        .args(["--header", "Content-Type: application/json"])
        .args(["--data-binary", "@-", "--write-out", "\n%{http_code}"])
        .arg(format!("{API}{path}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    curl.stdin
        .take()
        .ok_or("no stdin")?
        .write_all(body.as_bytes())?;
    let output = curl.wait_with_output()?;
    if !output.status.success() {
        return Err("curl failed; the request may still have arrived".into());
    }
    let text = String::from_utf8(output.stdout)?;
    let (body, status) = text.rsplit_once('\n').ok_or("no status")?;
    Ok((status.parse()?, body.to_owned()))
}

fn decimal(value: &Value) -> Result<Decimal> {
    Ok(Decimal::from_str_exact(
        value.as_str().ok_or("not a string")?,
    )?)
}

fn random() -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn now() -> Result<u64> {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH)?;
    Ok(u64::try_from(elapsed.as_millis())?)
}
