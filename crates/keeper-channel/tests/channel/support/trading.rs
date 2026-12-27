//! A deployment of DCA that trades at the simulated exchange.

use std::sync::{Arc, LazyLock};

use keeper_channel::{StatusFeed, of_engine};
use keeper_engine::replay::Input;
use keeper_engine::simulation::{Fees, SimulatedVenue, Simulation};
use keeper_engine::{
    Engine, Envelope, Hash, Limits, Origin, Package, Store, Strategy, StrategyHost, StrategyVersion,
};
use keeper_events::{
    Candle, CandleInterval, Decimal, EventPayload, MarketClass, MarketInfo, Timestamp,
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
}

impl Trading {
    pub fn start() -> Self {
        Self::on(Store::in_memory().unwrap())
    }

    pub fn on(store: Store) -> Self {
        let markets = markets();
        let envelope = Envelope {
            strategy: StrategyVersion::of(&DCA),
            markets: vec!["BTC".into()],
            allocated_usdc: "100.50".parse().unwrap(),
            max_leverage: 1,
            max_open_orders: 1,
            max_drawdown_percent: Decimal::from(30),
            params_hash: Hash::of(PARAMS.as_bytes()),
        };
        let mut engine = Engine::open(store).unwrap();
        let (strategy, venue) = (
            DCA.clone(),
            SimulatedVenue::new(markets.clone(), Fees::default()),
        );
        engine
            .start(
                Origin::Phone,
                ID,
                START,
                strategy,
                envelope,
                PARAMS,
                markets,
                vec![],
            )
            .unwrap();
        Self {
            feed: StatusFeed::new(of_engine(&engine, START).unwrap()),
            simulation: Simulation::new(engine, venue, START),
            minutes: 0,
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

    pub fn publish(&self) {
        self.feed.publish(self.status());
    }

    /// What a device should know now.
    pub fn status(&self) -> StatusSnapshot {
        of_engine(&self.simulation.engine, self.simulation.now()).unwrap()
    }
}
