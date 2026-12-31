//! What a strategy author builds on.
//!
//! Implement [`Strategy`] and hand the type to [`strategy!`]:
//!
//! ```
//! use keeper_strategy_sdk::{Effects, Strategy, info, strategy};
//! use keeper_strategy_sdk::strategy::{Event, EventPayload};
//!
//! struct Counter;
//!
//! #[derive(serde::Deserialize)]
//! struct Params {
//!     greeting: String,
//! }
//!
//! impl Strategy for Counter {
//!     type Params = Params;
//!     type State = u64;
//!
//!     fn evaluate(
//!         params: &Params,
//!         candles: &mut u64,
//!         event: &Event,
//!         effects: &mut Effects,
//!     ) -> Result<(), String> {
//!         if let EventPayload::CandleClosed(_) = event.payload {
//!             *candles += 1;
//!             effects.intents.push(info(format!("{}, candle {candles}", params.greeting)));
//!         }
//!         Ok(())
//!     }
//! }
//!
//! strategy!(Counter);
//! ```
//!
//! What events and intents mean is in `protocol/wit/README.md`.
//!
//! The same input has to give the same output. A strategy has no clock and no
//! randomness to begin with; what is left to avoid is the iteration order of
//! `HashMap`. Use `BTreeMap`.

mod component;
mod market;

mod bindings {
    wit_bindgen::generate!({
        path: "../../protocol/wit",
        world: "strategy-component",
        pub_export_macro: true,
        default_bindings_module: "keeper_strategy_sdk",
    });
}

include!("shared.rs");
