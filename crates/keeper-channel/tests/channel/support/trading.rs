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
        let envelope = Envelope {
            strategy: StrategyVersion::of(&DCA),
            markets: vec!["BTC".into()],
            allocated_usdc: "100.50".parse().unwrap(),
            max_leverage: 1,
            max_open_orders: 1,
            max_drawdown_percent: Decimal::from(30),
            params_hash: Hash::of(PARAMS.as_bytes()),
        };
        let mut trading = Self::idle(store);
        trading
            .simulation
            .engine
            .start(
                Origin::Phone,
                ID,
                START,
                DCA.clone(),
                envelope,
                PARAMS,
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
