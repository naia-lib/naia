use std::net::SocketAddr;

use smol::channel::Receiver;

use super::error::NaiaServerSocketError;

/// Used to receive Auth messages from the Server Socket
#[derive(Clone)]
pub struct AuthReceiver {
    #[expect(
        clippy::type_complexity,
        reason = "the channel carries an address, payload and transport error as one typed event"
    )]
    channel_receiver: Receiver<Result<(SocketAddr, Box<[u8]>), NaiaServerSocketError>>,
    last_payload: Option<Box<[u8]>>,
}

impl AuthReceiver {
    /// Creates a new `AuthReceiver`
    #[expect(
        clippy::type_complexity,
        reason = "the channel carries an address, payload and transport error as one typed event"
    )]
    #[must_use]
    pub fn new(
        channel_receiver: Receiver<Result<(SocketAddr, Box<[u8]>), NaiaServerSocketError>>,
    ) -> Self {
        Self {
            channel_receiver,
            last_payload: None,
        }
    }

    /// Receives an Auth message from the Server Socket
    ///
    /// A closed channel means the auth task has ended, and a transport
    /// error item means the receive failed: both surface as `Err` (the
    /// drain loop in `main_server` branches on it so a dead auth
    /// channel cannot trap it, and cannot read as "no auths" forever)
    /// (nydus-njk). Only an empty channel reads as `Ok(None)`.
    pub fn receive(&mut self) -> Result<Option<(SocketAddr, &[u8])>, NaiaServerSocketError> {
        match self.channel_receiver.try_recv() {
            Ok(Ok((address, payload))) => {
                Ok(Some((address, self.last_payload.insert(payload))))
            }
            Ok(Err(error)) => Err(error),
            Err(smol::channel::TryRecvError::Closed) => {
                Err(NaiaServerSocketError::receiver_closed())
            }
            Err(smol::channel::TryRecvError::Empty) => Ok(None),
        }
    }
}
