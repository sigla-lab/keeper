//! The strategy host: runs a strategy component in a sandbox that has no way
//! out, on a budget.
//!
//! Every evaluation gets a new instance, so a strategy can carry nothing over
//! except its state. That is what makes recovery from the log exact.

mod limiter;
mod wit;

use std::fmt;

use keeper_events::{Event, EventPayload, Intent};
use serde::{Deserialize, Serialize};
use wasmtime::component::{Component, Linker};
use wasmtime::{Config, Engine, Store, Trap};

use crate::manifest::{Declared, Manifest};
use crate::package::{Hash, Package};
use limiter::Limiter;
use wit::StrategyComponentPre;
use wit::recovery::RecoveringStrategyComponentPre;

/// What one evaluation may use up: creating the instance, `init` and `evaluate`
/// together.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Bounds the time. Counted per instruction, and per byte for instructions
    /// that copy memory, so it is the same on every machine.
    pub fuel: u64,
    /// Bounds the sandbox's memory, in bytes.
    pub memory: usize,
    /// Bounds the state and the intents that come out, in bytes. All of it goes
    /// into the log.
    pub output: usize,
}

impl Limits {
    /// Interim values from the mid-run report of the wasmtime soak in SIG-351.
    /// To be reviewed when that run is finished.
    ///
    /// The fuel is meant to stop an endless loop, not to ration a strategy: the
    /// toy grid strategy of that run used about 160,000 per evaluation, and
    /// `strategies/dca` stays below 1,000,000 (its test checks this). It also
    /// has to cover copying the state in and out.
    pub const LIVE: Self = Self {
        fuel: 50_000_000,
        memory: 64 << 20,
        // Not from SIG-351. States are expected to stay far below 1 MiB.
        output: 4 << 20,
    };

    /// For evaluations the log already says succeeded. They end by themselves,
    /// and judging them again could contradict the log.
    const NONE: Self = Self {
        fuel: u64::MAX,
        memory: usize::MAX,
        output: usize::MAX,
    };
}

/// Why an evaluation counts for nothing. Part of the event log: a replay takes
/// it from there and does not judge again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub kind: FailureKind,
    /// For people.
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailureKind {
    OutOfFuel,
    OutOfMemory,
    /// The component crashed.
    Trap,
    /// `init` or `evaluate` returned an error.
    Error,
    /// The output breaks a rule of the interface.
    InvalidOutput,
}

impl Failure {
    fn new(kind: FailureKind, message: impl fmt::Display) -> Self {
        // The strategy has a say in some messages. It does not get to fill the
        // log with them.
        let message = message.to_string().chars().take(1000).collect();
        Self { kind, message }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// A strategy's request about its own deployment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Control {
    Pause(String),
    End { close_position: bool },
}

/// What a successful evaluation gives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Output {
    pub state: Vec<u8>,
    pub intents: Vec<Intent>,
    pub control: Option<Control>,
    pub view: Option<String>,
}

/// The sandbox itself does not work, for example because the machine is out of
/// memory. This says nothing about the strategy and never goes into the log.
#[derive(Debug)]
pub struct HostError(wasmtime::Error);

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the strategy sandbox does not work: {:#}", self.0)
    }
}

impl std::error::Error for HostError {}

/// The bytes are not a component that this host can run.
#[derive(Debug)]
pub struct InvalidComponent(wasmtime::Error);

impl fmt::Display for InvalidComponent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not a strategy component: {:#}", self.0)
    }
}

impl std::error::Error for InvalidComponent {}

/// Compiles strategies. One per process is enough.
pub struct StrategyHost {
    engine: Engine,
    limits: Limits,
}

impl StrategyHost {
    /// Give it [`Limits::LIVE`] unless there is a reason not to.
    pub fn new(limits: Limits) -> Result<Self, HostError> {
        let mut config = Config::new();
        config
            .wasm_component_model(true)
            .consume_fuel(true)
            // On by default, and then the fuel it takes to create an instance
            // depends on the page size of the machine.
            .memory_init_cow(false)
            // The two places where WebAssembly leaves the result open.
            .cranelift_nan_canonicalization(true)
            .relaxed_simd_deterministic(true)
            // Strategies have no use for it, and with it a table can be asked to
            // grow by so much that the limiter is not consulted.
            .wasm_memory64(false);
        Ok(Self {
            engine: Engine::new(&config).map_err(HostError)?,
            limits,
        })
    }

    /// Compiles a package. This can take seconds on a busy machine, so a new
    /// version of a strategy has to be compiled before the old one is stopped.
    pub fn compile(&self, package: &Package) -> Result<Strategy, InvalidComponent> {
        let compile = || {
            let component = Component::new(&self.engine, &package.component)?;
            // The linker stays empty: a component that imports anything at all,
            // such as a clock, is refused here.
            let linker = Linker::new(&self.engine);
            let pre = linker.instantiate_pre(&component)?;
            let export = component.get_export_index(None, "sigla:recovery/recovery@0.1.0");
            if export.is_some() != package.manifest.recovery {
                return Err(wasmtime::Error::msg(
                    "recovery export does not match the manifest",
                ));
            }
            let recovery = package
                .manifest
                .recovery
                .then(|| RecoveringStrategyComponentPre::new(pre.clone()))
                .transpose()?;
            Ok((StrategyComponentPre::new(pre)?, recovery))
        };
        let (component, recovery) = compile().map_err(InvalidComponent)?;
        Ok(Strategy {
            manifest: package.manifest.clone(),
            manifest_text: package.manifest_text.clone(),
            manifest_hash: package.manifest_hash,
            component_hash: package.component_hash,
            component,
            recovery,
            limits: self.limits,
        })
    }
}

/// A strategy that is ready to run.
pub struct Strategy {
    pub(crate) manifest: Manifest,
    manifest_text: String,
    pub(crate) manifest_hash: Hash,
    pub(crate) component_hash: Hash,
    component: StrategyComponentPre<Limiter>,
    recovery: Option<RecoveringStrategyComponentPre<Limiter>>,
    limits: Limits,
}

impl Strategy {
    #[must_use]
    pub const fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// The manifest as it is in the package.
    #[must_use]
    pub fn manifest_text(&self) -> &str {
        &self.manifest_text
    }

    /// Runs `init` alone, to find out whether the strategy accepts the
    /// parameters.
    pub(crate) fn check(&self, params: &str) -> Result<Result<(), Failure>, HostError> {
        let mut run = Run::new(self, self.limits);
        let result = run.init(params).map(|_| ());
        run.finish(result)
    }

    /// `(state, event) -> (new state, intents)`, in a new instance.
    pub(crate) fn evaluate(
        &self,
        params: &str,
        declared: &Declared,
        state: &[u8],
        event: &Event,
    ) -> Result<Result<Output, Failure>, HostError> {
        self.run(params, declared, state, event, self.limits)
    }

    /// The same for an event whose evaluation is known to have succeeded.
    pub(crate) fn evaluate_again(
        &self,
        params: &str,
        declared: &Declared,
        state: &[u8],
        event: &Event,
    ) -> Result<Result<Output, Failure>, HostError> {
        self.run(params, declared, state, event, Limits::NONE)
    }

    fn run(
        &self,
        params: &str,
        declared: &Declared,
        state: &[u8],
        event: &Event,
        limits: Limits,
    ) -> Result<Result<Output, Failure>, HostError> {
        let mut run = Run::new(self, limits);
        let result = run.evaluate(params, state, event).and_then(|output| {
            let intents = wit::intents(output.intents, declared, event.time)
                .map_err(|reason| Stopped::Failed(FailureKind::InvalidOutput, reason))?;
            Ok(Output {
                state: output.state,
                intents,
                control: match output.control {
                    Some(wit::Control::Pause(reason))
                        if reason.is_empty() || reason.len() > 256 =>
                    {
                        return Err(Stopped::Failed(
                            FailureKind::InvalidOutput,
                            "a pause reason needs 1 to 256 bytes".into(),
                        ));
                    }
                    Some(wit::Control::Pause(reason)) => Some(Control::Pause(reason)),
                    Some(wit::Control::End(close_position)) => {
                        Some(Control::End { close_position })
                    }
                    None => None,
                },
                view: output.view.filter(|text| {
                    text.len() <= 16 * 1024
                        && serde_json::from_str::<serde_json::Value>(text).is_ok()
                }),
            })
        });
        run.finish(result)
    }
}

/// Why a call did not come back with a result.
enum Stopped {
    Failed(FailureKind, String),
    Broke(wasmtime::Error),
}

/// One instance from its creation to its end.
struct Run<'a> {
    strategy: &'a Strategy,
    store: Store<Limiter>,
}

impl<'a> Run<'a> {
    fn new(strategy: &'a Strategy, limits: Limits) -> Self {
        let engine = strategy.component.engine();
        let mut store = Store::new(engine, Limiter::new(limits.memory));
        store.limiter(|limiter| limiter);
        store
            .set_fuel(limits.fuel)
            .expect("the engine was configured to count fuel");
        store.set_hostcall_fuel(limits.output);
        Self { strategy, store }
    }

    fn init(&mut self, params: &str) -> Result<wit::StrategyComponent, Stopped> {
        let instance = self
            .strategy
            .component
            .instantiate(&mut self.store)
            .map_err(|error| match error.downcast_ref::<Trap>() {
                Some(_) => trapped(&error),
                None => Stopped::Broke(error),
            })?;
        let setup = wit::Setup {
            params: params.to_owned(),
            script: None,
        };
        instance
            .sigla_strategy_strategy()
            .call_init(&mut self.store, &setup)
            .map_err(|error| trapped(&error))?
            .map_err(|message| Stopped::Failed(FailureKind::Error, message))?;
        Ok(instance)
    }

    fn evaluate(
        &mut self,
        params: &str,
        state: &[u8],
        event: &Event,
    ) -> Result<wit::Output, Stopped> {
        if let EventPayload::Reconciled { markets, armed } = &event.payload {
            let component = self.strategy.recovery.as_ref().ok_or_else(|| {
                Stopped::Failed(FailureKind::Error, "missing recovery export".into())
            })?;
            let instance = component.instantiate(&mut self.store).map_err(|error| {
                match error.downcast_ref::<Trap>() {
                    Some(_) => trapped(&error),
                    None => Stopped::Broke(error),
                }
            })?;
            let setup = wit::recovery::exports::sigla::strategy::strategy::Setup {
                params: params.to_owned(),
                script: None,
            };
            instance
                .sigla_strategy_strategy()
                .call_init(&mut self.store, &setup)
                .map_err(|error| trapped(&error))?
                .map_err(|message| Stopped::Failed(FailureKind::Error, message))?;
            let markets: Vec<_> = markets.iter().map(wit::market_info).collect();
            let armed: Vec<_> = armed.iter().map(ToString::to_string).collect();
            return instance
                .sigla_recovery_recovery()
                .call_reconcile(&mut self.store, state, event.time, &markets, &armed)
                .map_err(|error| trapped(&error))?
                .map_err(|message| Stopped::Failed(FailureKind::Error, message));
        }
        self.init(params)?
            .sigla_strategy_strategy()
            .call_evaluate(&mut self.store, state, &wit::event(event))
            .map_err(|error| trapped(&error))?
            .map_err(|message| Stopped::Failed(FailureKind::Error, message))
    }

    /// Sorts out whose fault it was.
    fn finish<T>(self, result: Result<T, Stopped>) -> Result<Result<T, Failure>, HostError> {
        let stopped = match result {
            Ok(value) => return Ok(Ok(value)),
            Err(stopped) => stopped,
        };
        let limiter = self.store.into_data();
        if let Some(error) = limiter.machine_failed {
            return Err(HostError(error));
        }
        if limiter.exceeded {
            return Ok(Err(Failure::new(
                FailureKind::OutOfMemory,
                "the strategy used more memory than it may",
            )));
        }
        match stopped {
            Stopped::Failed(kind, message) => Ok(Err(Failure::new(kind, message))),
            Stopped::Broke(error) => Err(HostError(error)),
        }
    }
}

fn trapped(error: &wasmtime::Error) -> Stopped {
    match error.downcast_ref::<Trap>() {
        Some(Trap::OutOfFuel) => Stopped::Failed(
            FailureKind::OutOfFuel,
            "the strategy took longer than it may".into(),
        ),
        Some(trap) => Stopped::Failed(FailureKind::Trap, trap.to_string()),
        // The component returned something that cannot be read, such as text
        // that is not UTF-8 or a list outside its memory.
        None => Stopped::Failed(FailureKind::Trap, format!("{error:#}")),
    }
}
