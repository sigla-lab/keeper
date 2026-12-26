//! One client connection at the relay, as something `sigla-channel` can run on.

use keeper_protocol::sigla::keeper::relay::v1::{
    CloseCarrier, KeeperFrame, keeper_to_relay::Message,
};
use sigla_channel::carrier::BoxFuture;
use sigla_channel::limits::MAX_SECURE_CHANNEL_FRAME;
use sigla_channel::{CarrierCloser, CarrierParts, CarrierReceiver, CarrierSender, MuxError};
use tokio::sync::mpsc::{Receiver, Sender, channel, error::TrySendError};

/// How many frames of a device may wait. Its session takes them as they come, so
/// more than a few means that something is wrong.
const MAX_WAITING: usize = 64;

/// The end of a carrier that is at the relay.
pub struct Carrier {
    frames: Sender<Vec<u8>>,
    closer: CarrierCloser,
}

impl Carrier {
    /// `outgoing` goes to the relay. The other end is for the session.
    pub fn open(id: u64, outgoing: Sender<Message>) -> Result<(Self, CarrierParts), MuxError> {
        let (frames, incoming) = channel(MAX_WAITING);
        let closer = CarrierCloser::new();
        let parts = CarrierParts::new(
            MAX_SECURE_CHANNEL_FRAME,
            Box::new(Outgoing {
                id,
                outgoing,
                closer: closer.clone(),
            }),
            Box::new(Incoming {
                frames: incoming,
                closer: closer.clone(),
            }),
            closer.clone(),
        )?;
        Ok((Self { frames, closer }, parts))
    }

    /// Passes a frame on. Tells whether the carrier can still be used.
    pub fn deliver(&self, frame: Vec<u8>) -> bool {
        let reason = if frame.is_empty() || frame.len() > MAX_SECURE_CHANNEL_FRAME {
            "a frame has a length that is not allowed"
        } else {
            match self.frames.try_send(frame) {
                Ok(()) => return true,
                Err(TrySendError::Full(_)) => "too many frames are waiting",
                // The session is over and says so itself.
                Err(TrySendError::Closed(_)) => return true,
            }
        };
        self.closer.close(reason);
        false
    }
}

/// The device is gone, or the relay is.
impl Drop for Carrier {
    fn drop(&mut self) {
        self.closer.close("the connection of the device ended");
    }
}

struct Outgoing {
    id: u64,
    outgoing: Sender<Message>,
    closer: CarrierCloser,
}

impl CarrierSender for Outgoing {
    fn max_frame_size(&self) -> usize {
        MAX_SECURE_CHANNEL_FRAME
    }

    fn send(&mut self, frame: Vec<u8>) -> BoxFuture<'_, Result<(), MuxError>> {
        Box::pin(async move {
            let frame = Message::Frame(KeeperFrame {
                carrier_id: self.id,
                payload: frame,
            });
            tokio::select! {
                biased;
                reason = self.closer.closed() => Err(MuxError::SessionClosed(reason)),
                sent = self.outgoing.send(frame) => sent.map_err(|_| {
                    MuxError::SessionClosed("the connection to the relay ended".into())
                }),
            }
        })
    }
}

struct Incoming {
    frames: Receiver<Vec<u8>>,
    closer: CarrierCloser,
}

impl CarrierReceiver for Incoming {
    fn recv(&mut self) -> BoxFuture<'_, Result<Vec<u8>, MuxError>> {
        Box::pin(async move {
            tokio::select! {
                // What arrived before the end still counts.
                biased;
                Some(frame) = self.frames.recv() => Ok(frame),
                reason = self.closer.closed() => Err(MuxError::SessionClosed(reason)),
            }
        })
    }
}

pub const fn close(carrier_id: u64) -> Message {
    Message::CloseCarrier(CloseCarrier { carrier_id })
}
