//! The smallest strategy: keeps its state as it is and never wants anything.

use keeper_strategy_sdk::strategy::{Event, Guest, Output, Setup};

struct Empty;

impl Guest for Empty {
    fn init(_setup: Setup) -> Result<(), String> {
        Ok(())
    }

    fn evaluate(state: Vec<u8>, _event: Event) -> Result<Output, String> {
        Ok(Output {
            state,
            intents: Vec::new(),
            control: None,
            view: None,
        })
    }
}

keeper_strategy_sdk::export!(Empty);
