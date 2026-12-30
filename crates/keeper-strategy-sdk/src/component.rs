//! What stands between a [`Strategy`] and the interface.

use crate::strategy::{Event, Output, Setup};
use crate::{Effects, Strategy};

pub fn read_params<S: Strategy>(setup: &Setup) -> Result<S::Params, String> {
    if setup.script.is_some() {
        return Err("this strategy does not run scripts".into());
    }
    let params =
        serde_json::from_str(&setup.params).map_err(|error| format!("parameters: {error}"))?;
    S::check(&params)?;
    Ok(params)
}

/// The state is kept as JSON: a person can read it in the log, and a struct
/// always gives the same bytes.
pub fn evaluate<S: Strategy>(
    params: &S::Params,
    state: &[u8],
    event: &Event,
) -> Result<Output, String> {
    let mut state = if state.is_empty() {
        S::State::default()
    } else {
        serde_json::from_slice(state).map_err(|error| format!("state: {error}"))?
    };
    let mut effects = Effects::default();
    S::evaluate(params, &mut state, event, &mut effects)?;
    Ok(Output {
        state: serde_json::to_vec(&state).map_err(|error| format!("state: {error}"))?,
        intents: effects.intents,
        control: effects.control,
        view: effects.view,
    })
}
