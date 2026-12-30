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

pub use bindings::export;
pub use bindings::exports;
pub use bindings::exports::sigla::strategy::strategy;
#[doc(hidden)]
pub use component::{evaluate, read_params};
pub use market::{ceil_price, floor_price, floor_size};
pub use rust_decimal::Decimal;
/// For fields of [`Strategy::Params`] and [`Strategy::State`]:
/// `#[serde(with = "keeper_strategy_sdk::decimal_text")]`.
pub use rust_decimal::serde::str as decimal_text;

use serde::{Serialize, de::DeserializeOwned};
use strategy::{Event, Intent, LogEntry, LogLevel, Notification};

/// What a strategy returns alongside its state.
#[derive(Default)]
pub struct Effects {
    pub intents: Vec<Intent>,
    pub control: Option<strategy::Control>,
    pub view: Option<String>,
}

/// A strategy: a function from its state and an event to a new state and effects.
pub trait Strategy {
    /// The parameters of the manifest. The engine has checked them against it.
    type Params: DeserializeOwned;
    /// Everything the strategy remembers from one event to the next. A new
    /// deployment starts with the default.
    type State: Default + Serialize + DeserializeOwned;

    /// Refuses parameters that are fine one by one but not together, which the
    /// manifest cannot express. A deployment with them is never made.
    fn check(_params: &Self::Params) -> Result<(), String> {
        Ok(())
    }

    /// Changes the state and sets the effects. After an error, both are as if
    /// the event had never happened.
    fn evaluate(
        params: &Self::Params,
        state: &mut Self::State,
        event: &Event,
        effects: &mut Effects,
    ) -> Result<(), String>;
}

/// Makes a [`Strategy`] the strategy of this component. Once per crate.
#[macro_export]
macro_rules! strategy {
    ($strategy:ty) => {
        const _: () = {
            struct Component;

            static PARAMS: ::std::sync::OnceLock<<$strategy as $crate::Strategy>::Params> =
                ::std::sync::OnceLock::new();

            impl $crate::strategy::Guest for Component {
                fn init(setup: $crate::strategy::Setup) -> Result<(), String> {
                    let params = $crate::read_params::<$strategy>(&setup)?;
                    PARAMS
                        .set(params)
                        .map_err(|_| "init was called twice".to_owned())
                }

                fn evaluate(
                    state: Vec<u8>,
                    event: $crate::strategy::Event,
                ) -> Result<$crate::strategy::Output, String> {
                    let params = PARAMS.get().ok_or("init was not called")?;
                    $crate::evaluate::<$strategy>(params, &state, &event)
                }
            }

            $crate::export!(Component);
        };
    };
}

/// Reads a number of an event. Never rounds.
pub fn decimal(text: &str) -> Result<Decimal, String> {
    Decimal::from_str_exact(text).map_err(|error| format!("{text:?}: {error}"))
}

/// Writes a number for an intent.
#[must_use]
pub fn decimal_to_text(value: Decimal) -> String {
    value.normalize().to_string()
}

#[must_use]
pub fn info(message: impl Into<String>) -> Intent {
    log(LogLevel::Info, message)
}

#[must_use]
pub fn warn(message: impl Into<String>) -> Intent {
    log(LogLevel::Warn, message)
}

fn log(level: LogLevel, message: impl Into<String>) -> Intent {
    Intent::Log(LogEntry {
        level,
        message: message.into(),
    })
}

#[must_use]
pub fn notify(title: impl Into<String>, body: impl Into<String>) -> Intent {
    Intent::Notify(Notification {
        title: title.into(),
        body: body.into(),
    })
}
