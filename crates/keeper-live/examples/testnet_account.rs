//! The user's side of a run on Hyperliquid testnet: a throwaway account that
//! approves the agent and the builder fee, trades by hand and gives its money
//! back. `keeperd` can do none of this, because it never has the account's key.
//!
//! It only ever talks to testnet. The key is in a file that `new` makes and only
//! its owner can read; it is never printed.
//!
//! ```text
//! testnet_account <key file> new                  prints the address
//! testnet_account <key file> to-perp <USDC>       from the spot balance
//! testnet_account <key file> to-spot <USDC>
//! testnet_account <key file> approve <agent> <builder>
//! testnet_account <key file> leverage <coin> <n> <cross|isolated>
//! testnet_account <key file> trade <coin> <size>  at the market; negative to sell
//! testnet_account <key file> rest <coin>          a buy order that will not fill
//! testnet_account <key file> cancel <coin>        every open order
//! testnet_account <key file> state
//! testnet_account <key file> probe                what the documentation leaves open
//! testnet_account <key file> send <address> <USDC>  from the perpetual balance
//! ```
use keeper_events::Side;
use keeper_hyperliquid::{
    Action, Address, Builder, Cancel, CancelByCloid, Cloid, Grouping, HexBytes, L1Request, Modify,
    Network, OidOrCloid, Order, OrderType, Signer, Status, Tif, UserAction, UserRequest,
    WireDecimal,
};
use keeper_hyperliquid_client::{Client, Config, Event, FeedConfig, Market, SendError};
use rust_decimal::{Decimal, RoundingStrategy};
use std::{
    error::Error,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::sleep;

const NETWORK: Network = Network::Testnet;
/// The name of Keeper's agent.
const AGENT_NAME: &str = "sigla-keeperd";

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let [file, command @ ..] = &args[..] else {
        return Err("usage: testnet_account <key file> <command>".into());
    };
    if command == ["new"] {
        let key = HexBytes(random::<32>()?);
        let mut options = OpenOptions::new();
        let mut file = options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(file)?;
        file.write_all(key.to_string().as_bytes())?;
        println!("{}", Signer::from_bytes(&key.0)?.address());
        return Ok(());
    }
    let key: HexBytes<32> = fs::read_to_string(file)?.trim().parse()?;
    let account = Account {
        signer: Signer::from_bytes(&key.0)?,
        client: Client::new(&Config::new(NETWORK))?,
    };
    match command {
        ["to-perp", amount] => account.transfer(amount, true).await,
        ["to-spot", amount] => account.transfer(amount, false).await,
        ["approve", agent, builder] => account.approve(agent.parse()?, builder.parse()?).await,
        ["leverage", coin, value, mode @ ("cross" | "isolated")] => {
            let action = Action::UpdateLeverage {
                asset: account.market(coin).await?.asset,
                is_cross: *mode == "cross",
                leverage: value.parse()?,
            };
            println!("{:?}", account.send(action, now(), None).await);
            Ok(())
        }
        ["trade", coin, size] => account.trade(coin, size.parse()?).await,
        ["rest", coin] => {
            let order = account.resting_order(coin).await?;
            println!("{:?}", account.send(place(order, None), now(), None).await);
            Ok(())
        }
        ["cancel", coin] => account.cancel(coin).await,
        ["state"] => account.state().await,
        ["probe"] => account.probe().await,
        ["probe-modify"] => account.probe_modify().await,
        ["send", destination, amount] => {
            let action = UserAction::UsdSend {
                destination: destination.parse()?,
                amount: amount.parse()?,
            };
            account.send_user(action).await
        }
        _ => Err("unknown command".into()),
    }
}

struct Account {
    signer: Signer,
    client: Client,
}

type Answer = std::result::Result<Vec<Status>, SendError>;

impl Account {
    fn user(&self) -> Address {
        self.signer.address()
    }

    async fn send(&self, action: Action, nonce: u64, expires_after: Option<u64>) -> Answer {
        self.send_as(&self.signer, action, nonce, expires_after)
            .await
    }

    async fn send_as(
        &self,
        signer: &Signer,
        action: Action,
        nonce: u64,
        expires_after: Option<u64>,
    ) -> Answer {
        let turn = self.client.turn(&action).await;
        let request = L1Request {
            expires_after,
            ..L1Request::new(action, nonce)
        };
        turn.send(&request.sign(signer, NETWORK)).await
    }

    async fn send_user(&self, action: UserAction) -> Result<()> {
        // It needs a place in the queue like everything else.
        let turn = self.client.turn(&Action::Noop).await;
        let request = UserRequest {
            action,
            nonce: now(),
        };
        turn.send(&request.sign(&self.signer, NETWORK)).await?;
        println!("ok");
        Ok(())
    }

    async fn transfer(&self, amount: &str, to_perp: bool) -> Result<()> {
        let amount = amount.parse()?;
        self.send_user(UserAction::UsdClassTransfer { amount, to_perp })
            .await
    }

    async fn approve(&self, agent: Address, builder: Address) -> Result<()> {
        let day = 24 * 60 * 60 * 1000;
        self.send_user(UserAction::ApproveAgent {
            agent,
            name: Some(format!("{AGENT_NAME} valid_until {}", now() + day)),
        })
        .await?;
        self.send_user(UserAction::ApproveBuilderFee {
            builder,
            max_fee_percent: "0.05".parse()?,
        })
        .await
    }

    async fn market(&self, coin: &str) -> Result<Market> {
        let markets = self.client.markets().await?;
        let found = markets.into_iter().find(|market| market.name == coin);
        Ok(found.ok_or("no such market")?)
    }

    async fn price(&self, coin: &str) -> Result<Decimal> {
        Ok(self.client.mark_price(self.user(), coin).await?)
    }

    async fn trade(&self, coin: &str, size: Decimal) -> Result<()> {
        let (market, price) = (self.market(coin).await?, self.price(coin).await?);
        let is_buy = size > Decimal::ZERO;
        let worst = price * Decimal::new(if is_buy { 103 } else { 97 }, 2);
        let order = Order {
            asset: market.asset,
            is_buy,
            price: whole(worst)?,
            size: size.abs().try_into()?,
            reduce_only: false,
            order_type: OrderType::Limit { tif: Tif::Ioc },
            cloid: None,
        };
        println!("{:?}", self.send(place(order, None), now(), None).await);
        Ok(())
    }

    /// For about 11 USDC, 20% below the market.
    async fn resting_order(&self, coin: &str) -> Result<Order> {
        let (market, price) = (self.market(coin).await?, self.price(coin).await?);
        let price = (price * Decimal::new(8, 1)).trunc();
        Ok(Order {
            asset: market.asset,
            is_buy: true,
            price: whole(price)?,
            size: (Decimal::from(11) / price)
                .round_dp_with_strategy(market.size_decimals, RoundingStrategy::AwayFromZero)
                .try_into()?,
            reduce_only: false,
            order_type: OrderType::Limit { tif: Tif::Gtc },
            cloid: Some(HexBytes(random()?)),
        })
    }

    async fn cancel(&self, coin: &str) -> Result<()> {
        let asset = self.market(coin).await?.asset;
        let open = self.client.open_orders(self.user()).await?;
        let cancels: Vec<_> = open
            .iter()
            .filter(|order| order.market == coin)
            .map(|order| Cancel {
                asset,
                oid: order.order_id,
            })
            .collect();
        if !cancels.is_empty() {
            let action = Action::Cancel {
                cancels,
                fast: false,
            };
            println!("{:?}", self.send(action, now(), None).await);
        }
        Ok(())
    }

    async fn state(&self) -> Result<()> {
        println!("user {}", self.user());
        println!("mode {:?}", self.client.funds_mode(self.user()).await?);
        println!("spot USDC {}", self.client.spot_usdc(self.user()).await?);
        println!("{:?}", self.client.account_state(self.user()).await?);
        for order in self.client.open_orders(self.user()).await? {
            println!("{order:?} {:?}", order.side == Side::Buy);
        }
        Ok(())
    }

    /// Needs 40 USDC on the perpetual side.
    async fn probe(&self) -> Result<()> {
        let agent = Signer::from_bytes(&random()?)?;
        self.send_user(UserAction::ApproveAgent {
            agent: agent.address(),
            name: Some(format!("probe valid_until {}", now() + 600_000)),
        })
        .await?;
        println!(
            "role of the agent: {:?}",
            self.client.role(agent.address()).await?
        );
        let asset = self.market("BTC").await?.asset;
        let leverage = Action::UpdateLeverage {
            asset,
            is_cross: false,
            leverage: 1,
        };
        println!(
            "leverage: {:?}",
            self.send_as(&agent, leverage, now(), None).await
        );
        println!(
            "is now: {:?}",
            self.client.leverage(self.user(), "BTC").await?
        );

        println!("\n-- nonces that are too old and too new");
        let day = 24 * 60 * 60 * 1000;
        for nonce in [now() - 3 * day, now() + 2 * day] {
            println!(
                "{:?}",
                self.send_as(&agent, Action::Noop, nonce, None).await
            );
        }

        println!("\n-- an order that expired");
        let order = self.resting_order("BTC").await?;
        let cloid = order.cloid.ok_or("no cloid")?;
        let nonce = now();
        let sent = place(order.clone(), None);
        println!(
            "{:?}",
            self.send_as(&agent, sent, nonce, Some(nonce - 5_000)).await
        );
        self.look(cloid).await?;
        println!(
            "the nonce again, noop: {:?}",
            self.send_as(&agent, Action::Noop, nonce, None).await
        );

        println!("\n-- noop first, then an order with the same nonce");
        let order = self.resting_order("BTC").await?;
        let cloid = order.cloid.ok_or("no cloid")?;
        let nonce = now();
        println!(
            "noop: {:?}",
            self.send_as(&agent, Action::Noop, nonce, None).await
        );
        println!(
            "noop again: {:?}",
            self.send_as(&agent, Action::Noop, nonce, None).await
        );
        println!(
            "order: {:?}",
            self.send_as(&agent, place(order, None), nonce, None).await
        );
        self.look(cloid).await?;

        println!("\n-- an order first, then noop with the same nonce");
        let order = self.resting_order("BTC").await?;
        let cloid = order.cloid.ok_or("no cloid")?;
        let nonce = now();
        println!(
            "order: {:?}",
            self.send_as(&agent, place(order.clone(), None), nonce, None)
                .await
        );
        println!(
            "noop: {:?}",
            self.send_as(&agent, Action::Noop, nonce, None).await
        );
        self.look(cloid).await?;
        println!("open: {:?}", self.client.open_orders(self.user()).await?);
        println!(
            "the same cloid again: {:?}",
            self.send_as(&agent, place(order.clone(), None), now(), None)
                .await
        );

        println!("\n-- modified, looked up by the same cloid");
        let changed = Order {
            price: whole(Decimal::from(order.price) - Decimal::from(100))?,
            ..order.clone()
        };
        let modify = Action::Modify {
            modify: Modify {
                oid: OidOrCloid::Cloid(cloid),
                order: changed,
            },
            always_place: false,
        };
        println!("{:?}", self.send_as(&agent, modify, now(), None).await);
        self.look(cloid).await?;
        println!(
            "leverage with an open order: {:?}",
            self.send_as(
                &agent,
                Action::UpdateLeverage {
                    asset,
                    is_cross: false,
                    leverage: 2
                },
                now(),
                None
            )
            .await
        );
        println!(
            "back: {:?}",
            self.send_as(
                &agent,
                Action::UpdateLeverage {
                    asset,
                    is_cross: false,
                    leverage: 1
                },
                now(),
                None
            )
            .await
        );
        let cancel = || Action::CancelByCloid {
            cancels: vec![CancelByCloid { asset, cloid }],
            fast: false,
        };
        println!(
            "cancel: {:?}",
            self.send_as(&agent, cancel(), now(), None).await
        );
        println!(
            "cancel again: {:?}",
            self.send_as(&agent, cancel(), now(), None).await
        );
        self.look(cloid).await?;

        println!("\n-- orders that are refused");
        let refused = |change: fn(&mut Order)| {
            let mut order = order.clone();
            order.cloid = Some(HexBytes(random().unwrap_or_default()));
            change(&mut order);
            order
        };
        let cases: [(&str, Order); 4] = [
            (
                "nothing to match",
                refused(|order| order.order_type = OrderType::Limit { tif: Tif::Ioc }),
            ),
            (
                "too small",
                refused(|order| order.size = "0.00001".parse().unwrap_or(order.size)),
            ),
            (
                "too large",
                refused(|order| order.size = "1".parse().unwrap_or(order.size)),
            ),
            ("reduce-only", refused(|order| order.reduce_only = true)),
        ];
        for (name, order) in cases {
            let cloid = order.cloid.ok_or("no cloid")?;
            println!(
                "{name}: {:?}",
                self.send_as(&agent, place(order, None), now(), None).await
            );
            self.look(cloid).await?;
        }
        let builder = Builder {
            address: HexBytes([0xbb; 20]),
            fee: 50,
        };
        let order = refused(|_| {});
        let cloid = order.cloid.ok_or("no cloid")?;
        println!(
            "a builder without approval: {:?}",
            self.send_as(&agent, place(order, Some(builder)), now(), None)
                .await
        );
        self.look(cloid).await
    }

    /// What becomes of the client order id when an order is modified.
    async fn probe_modify(&self) -> Result<()> {
        let mut feed = self.client.feed(FeedConfig {
            user: self.user(),
            since: now(),
            candles: vec![],
            prices: vec!["BTC".into()],
        });
        let watch = async {
            while let Some(event) = feed.next().await {
                if !matches!(event, Event::MarkPrice { .. }) {
                    println!("  feed: {event:?}");
                }
            }
            Ok(())
        };
        let work = async {
            sleep(Duration::from_secs(3)).await;
            let order = self.resting_order("BTC").await?;
            let cloid = order.cloid.ok_or("no cloid")?;
            println!(
                "{:?}",
                self.send(place(order.clone(), None), now(), None).await
            );
            sleep(Duration::from_secs(2)).await;
            let changed = Order {
                price: whole(Decimal::from(order.price) - Decimal::from(100))?,
                ..order.clone()
            };
            let modify = Action::Modify {
                modify: Modify {
                    oid: OidOrCloid::Cloid(cloid),
                    order: changed,
                },
                always_place: false,
            };
            println!("modify: {:?}", self.send(modify, now(), None).await);
            for _ in 0..4 {
                self.look(cloid).await?;
            }
            self.cancel("BTC").await?;
            self.look(cloid).await
        };
        tokio::select! {
            result = work => result,
            result = watch => result,
        }
    }

    async fn look(&self, cloid: Cloid) -> Result<()> {
        sleep(Duration::from_secs(2)).await;
        let state = self
            .client
            .order_status(self.user(), OidOrCloid::Cloid(cloid))
            .await?;
        println!("  looked up: {state:?}");
        Ok(())
    }
}

fn place(order: Order, builder: Option<Builder>) -> Action {
    Action::Order {
        orders: vec![order],
        grouping: Grouping::Na,
        builder,
    }
}

/// Whole prices fit every tick size.
fn whole(price: Decimal) -> Result<WireDecimal> {
    Ok(price.trunc().try_into()?)
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)?;
    Ok(bytes)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| {
            u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
        })
}
