//! Starts DCA on Hyperliquid testnet and lets its first order arrive after its
//! `expiresAfter`, to see that Hyperliquid refuses it and that the ledger takes this
//! for the end of the order. It only ever talks to testnet.
//!
//! ```text
//! testnet_expired_order <key file> <package directory> <coin>
//! ```
//!
//! The key file is that of `testnet_account`. The account needs 13 USDC on the
//! perpetual side and nothing in the market. The agent is one of its own, in the
//! login keychain under a service name for tests, and is deleted at the end.
use keeper_agent_key::AgentKeyStore;
use keeper_engine::{
    Engine, Envelope, Hash, Limits, Origin, Package, Store, StrategyHost, StrategyVersion,
};
use keeper_events::EventPayload;
use keeper_hyperliquid::{Action, HexBytes, Network, Signer, UserAction, UserRequest};
use keeper_hyperliquid_client::{Client, Config};
use keeper_live::{Hyperliquid, Live, NewDeployment, remote};
use serde_json::json;
use std::{
    error::Error,
    fs,
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const NETWORK: Network = Network::Testnet;
const ID: &str = "expired";

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [file, package, coin] = &args[..] else {
        return Err("usage: testnet_expired_order <key file> <package> <coin>".into());
    };
    let key: HexBytes<32> = fs::read_to_string(file)?.trim().parse()?;
    let account = Signer::from_bytes(&key.0)?;
    let keys = AgentKeyStore::with_service(&format!("pro.sigla.keeperd.test-{}", now()))?;
    let result = run(&account, &keys, Path::new(package), coin).await;
    keys.destroy_all()?;
    result
}

async fn run(account: &Signer, keys: &AgentKeyStore, package: &Path, coin: &str) -> Result<()> {
    let client = Client::new(&Config::new(NETWORK))?;
    let agent = keys.open(keys.create()?, NETWORK)?;
    let nonce = now();
    let approval = UserRequest {
        action: UserAction::ApproveAgent {
            agent: agent.address(),
            name: Some(format!("keeper-test valid_until {}", nonce + 600_000)),
        },
        nonce,
    };
    let turn = client.turn(&Action::Noop).await;
    turn.send(&approval.sign(account, NETWORK)).await?;

    let package = Package::read(package)?;
    let strategy = Arc::new(StrategyHost::new(Limits::LIVE)?.compile(&package)?);
    let params = json!({
        "market": coin,
        "amount_per_purchase": "12",
        "total_amount": "12",
        "interval": 60,
    });
    let params = package.manifest.complete_params(&params.to_string())?;
    let envelope = Envelope {
        strategy: StrategyVersion::of(&strategy),
        markets: vec![coin.into()],
        allocated_usdc: "13".parse()?,
        max_leverage: 1,
        max_open_orders: 1,
        max_drawdown_percent: "30".parse()?,
        params_hash: Hash::of(params.as_bytes()),
    };

    let engine = Engine::open(Store::in_memory()?)?;
    let exchange = Hyperliquid::new(client, account.address(), agent);
    let report = Box::new(|line: &str| println!("{line}"));
    let mut live = Live::new(engine, exchange, remote().1, report).await?;
    live.start(
        Origin::CommandLine,
        NewDeployment {
            id: ID.into(),
            strategy,
            envelope,
            params,
        },
    )
    .await?;

    let end = Instant::now() + Duration::from_secs(400);
    while Instant::now() < end {
        live.step().await?;
        let log = live.engine().store().log(ID, 0)?;
        for entry in log {
            let EventPayload::IntentResult(result) = &entry.event.payload else {
                continue;
            };
            // Its own order comes next, and is too late when it arrives.
            live.set_opening_lifetime(0);
            if result.key.as_str().starts_with("buy-") {
                println!("the strategy was told: {result:?}");
                let ledger = live.engine().ledger(ID).ok_or("no ledger")?;
                println!("open orders: {}", ledger.open_orders().count());
                println!("position: {}", ledger.markets()[coin].holding.size);
                println!("unresolved: {}", live.engine().unresolved()?.len());
                return Ok(());
            }
        }
    }
    Err("there was no order in time".into())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| {
            u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
        })
}
