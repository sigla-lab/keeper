//! A deployment of DCA that trades at the simulated exchange.

use std::sync::{Arc, LazyLock};

use keeper_channel::{StatusFeed, of_engine};
use keeper_engine::replay::Input;
use keeper_engine::simulation::{Fees, SimulatedVenue, Simulation};
use keeper_engine::{
    Circumstances, Engine, Envelope, Hash, Instruction, Limits, Obstacle, Origin, Package, Store,
    Strategy, StrategyHost, StrategyVersion, Verdict,
};
use keeper_events::{
    Candle, CandleInterval, Decimal, EventPayload, MarketClass, MarketInfo, Position, Timestamp,
};
use keeper_protocol::sigla::keeper::status::v1::StatusSnapshot;
use keeper_strategy_build::{Source, component};

pub const ID: &str = "27a9997721aa170df6f38add8c64ea8c";
pub const START: Timestamp = 1_798_329_600_000;
/// Four purchases of 25 USDC, one a minute.
pub const PARAMS: &str = r#"{"market":"BTC","amount_per_purchase":"25","total_amount":"100","interval":60,"max_slippage":"0.5"}"#;

static DCA: LazyLock<Arc<Strategy>> = LazyLock::new(|| {
    let manifest = include_str!("../../../../../strategies/dca/manifest.json");
    let component = component(Source::Package("keeper-strategy-dca")).unwrap();
    let package = Package::new(manifest, component).unwrap();
    let host = StrategyHost::new(Limits::LIVE).unwrap();
    Arc::new(host.compile(&package).unwrap())
});

pub fn markets() -> Vec<MarketInfo> {
    vec![MarketInfo {
        market: "BTC".into(),
        class: MarketClass::Perp,
        size_decimals: 5,
        max_leverage: Some(40),
        mark_price: Some(Decimal::from(50_000)),
    }]
}

pub struct Trading {
    pub simulation: Simulation,
    pub feed: StatusFeed,
    minutes: u64,
    /// What the user has bought without Keeper.
    pub by_hand: Decimal,
    pub obstacle: Option<Obstacle>,
}

impl Trading {
    pub fn start() -> Self {
        Self::on(Store::in_memory().unwrap())
    }

    pub fn on(store: Store) -> Self {
        Self::with_strategy(store, DCA.clone(), PARAMS)
    }

    pub fn with_script(script: &str) -> Self {
        let manifest = serde_json::json!({
            "manifest_version": 1,
            "id": "puppet",
            "version": "0.1.0",
            "publisher": "test",
            "title": "Puppet",
            "description": "Follows a script.",
            "interface": "sigla:strategy@0.2.0",
            "resume_after_position_change": false,
            "markets": [{
                "market": { "param": "market" },
                "channels": [{ "type": "candle", "interval": "1m" }]
            }],
            "intents": ["place-order"],
            "params": [
                { "name": "market", "type": "market", "title": "Market" },
                {
                    "name": "script",
                    "type": "choice",
                    "title": "Script",
                    "options": [{ "value": script, "title": "The only one" }]
                }
            ],
            "backtest": { "fidelity": "none" },
            "builder_fee": { "tier": "standard" }
        });
        let params = serde_json::json!({ "market": "BTC", "script": script }).to_string();
        let bytes = component(Source::Example {
            package: "keeper-strategy-sdk",
            name: "puppet",
        })
        .unwrap();
        let package = Package::new(&manifest.to_string(), bytes).unwrap();
        let host = StrategyHost::new(Limits::LIVE).unwrap();
        let strategy = Arc::new(host.compile(&package).unwrap());
        Self::with_strategy(Store::in_memory().unwrap(), strategy, &params)
    }

    fn with_strategy(store: Store, strategy: Arc<Strategy>, params: &str) -> Self {
        let envelope = Envelope {
            strategy: StrategyVersion::of(&strategy),
            markets: vec!["BTC".into()],
            allocated_usdc: "100.50".parse().unwrap(),
            max_leverage: 1,
            max_open_orders: 1,
            max_drawdown_percent: Decimal::from(30),
            params_hash: Hash::of(params.as_bytes()),
        };
        let mut trading = Self::idle(store);
        trading
            .simulation
            .engine
            .start(
                Origin::Phone,
                ID,
                START,
                strategy,
                envelope,
                params,
                markets(),
                vec![],
            )
            .unwrap();
        trading.publish();
        trading
    }

    /// Without a deployment. A phone can start one.
    pub fn idle(store: Store) -> Self {
        let mut engine = Engine::open(store).unwrap();
        engine.install(DCA.clone());
        let venue = SimulatedVenue::new(markets(), Fees::default());
        Self {
            feed: StatusFeed::new(of_engine(&engine, START).unwrap()),
            simulation: Simulation::new(engine, venue, START),
            minutes: 0,
            by_hand: Decimal::ZERO,
            obstacle: None,
        }
    }

    /// Lets a minute pass in which the price is 50,000.
    pub fn minute(&mut self) {
        let open_time = START + self.minutes * 60_000;
        self.minutes += 1;
        let price = Decimal::from(50_000);
        let candle = Candle {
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
        };
        let input = Input::Event {
            time: candle.close_time,
            payload: EventPayload::CandleClosed(candle),
        };
        self.simulation.input(ID, input).unwrap();
        self.publish();
    }

    /// What Keeper does with an instruction, with the simulated exchange in the place of
    /// Hyperliquid.
    pub fn obey(&mut self, instruction: &Instruction) -> Option<Verdict> {
        let now = self.simulation.now();
        let engine = &mut self.simulation.engine;
        let verdict = match instruction {
            Instruction::Tighten(command) => engine.obey(now, command).ok(),
            Instruction::Loosen(command) => {
                let size = self.simulation.venue.position("BTC") + self.by_hand;
                let positions = (!size.is_zero()).then(|| Position {
                    market: "BTC".into(),
                    size,
                    entry_price: Decimal::from(50_000),
                });
                let circumstances = Circumstances {
                    markets: markets(),
                    positions: positions.into_iter().collect(),
                    obstacle: self.obstacle,
                };
                let result = engine.loosen(now, command, circumstances);
                result.ok().map(|(verdict, _)| verdict)
            }
        };
        self.simulation.exchange().unwrap();
        self.publish();
        verdict
    }

    pub fn publish(&self) {
        self.feed.publish(self.status());
    }

    /// What a device should know now.
    pub fn status(&self) -> StatusSnapshot {
        of_engine(&self.simulation.engine, self.simulation.now()).unwrap()
    }
}
