//! How commands get to the engine, which lives in a loop on one thread.

use keeper_engine::{Command, Verdict};
use tokio::sync::{mpsc, oneshot};

/// A command, and who waits for what becomes of it.
pub struct Order {
    pub command: Command,
    /// `None` if the engine could not do it.
    pub answer: oneshot::Sender<Option<Verdict>>,
}

/// Gives commands to a [`Live`](crate::Live) from any thread.
#[derive(Clone)]
pub struct Remote(mpsc::UnboundedSender<Order>);

/// The other end, for [`Live::new`](crate::Live::new).
pub struct Commands(pub(crate) mpsc::UnboundedReceiver<Order>);

/// Commands may be given from now on. They are carried out once there is a
/// [`Live`](crate::Live), also while that waits for Hyperliquid.
#[must_use]
pub fn remote() -> (Remote, Commands) {
    // Whoever gives a command waits for the answer, so there are never many.
    let (sender, receiver) = mpsc::unbounded_channel();
    (Remote(sender), Commands(receiver))
}

impl Remote {
    /// Has a command carried out. That happens even if nobody waits for this any
    /// more. `None` if it could not be done: nothing has changed then.
    pub async fn obey(&self, command: Command) -> Option<Verdict> {
        let (answer, verdict) = oneshot::channel();
        self.0.send(Order { command, answer }).ok()?;
        verdict.await.ok()?
    }
}
