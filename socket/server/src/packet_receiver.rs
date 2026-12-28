use std::{net::SocketAddr, sync::Arc};

use smol::channel::Receiver;

use naia_socket_shared::LinkConditionerConfig;

use super::{
    conditioned_packet_receiver::ConditionedPacketReceiver, error::NaiaServerSocketError,
    shutdown::ShutdownSignal,
};

/// Used to receive packets from the Server Socket.
///
/// A single concrete type covering both the plain and link-conditioned
/// variants: `Socket::listen*` picks one at runtime based on `SocketConfig`.
#[derive(Clone)]
pub enum PacketReceiver {
    /// Receives packets as they arrive
    Plain(PlainPacketReceiver),
    /// Receives packets through a link conditioner (latency/jitter/loss sim)
    Conditioned(ConditionedPacketReceiver),
}

impl PacketReceiver {
    /// Receives a packet from the Server Socket
    pub fn receive(&mut self) -> Result<Option<(SocketAddr, &[u8])>, NaiaServerSocketError> {
        match self {
            PacketReceiver::Plain(receiver) => receiver.receive(),
            PacketReceiver::Conditioned(receiver) => receiver.receive(),
        }
    }

    /// Creates a `PacketReceiver`, conditioned or not depending on the config
    #[expect(
        clippy::type_complexity,
        reason = "the channel carries an address, payload and transport error as one typed event"
    )]
    #[must_use]
    pub fn new(
        channel_receiver: Receiver<Result<(SocketAddr, Box<[u8]>), NaiaServerSocketError>>,
        conditioner_config: &Option<LinkConditionerConfig>,
    ) -> Self {
        match conditioner_config {
            Some(config) => PacketReceiver::Conditioned(ConditionedPacketReceiver::new(
                channel_receiver,
                config,
            )),
            None => PacketReceiver::Plain(PlainPacketReceiver::new(channel_receiver)),
        }
    }

    /// Attaches the shutdown trigger of the listen that created this handle.
    pub(crate) fn with_shutdown(mut self, shutdown: &Arc<ShutdownSignal>) -> Self {
        match &mut self {
            PacketReceiver::Plain(receiver) => {
                receiver.shutdown = Some(shutdown.clone());
            }
            PacketReceiver::Conditioned(receiver) => {
                receiver.shutdown = Some(shutdown.clone());
            }
        }
        self
    }
}

/// Used to receive packets from the Server Socket
#[derive(Clone)]
pub struct PlainPacketReceiver {
    #[expect(
        clippy::type_complexity,
        reason = "the channel carries an address, payload and transport error as one typed event"
    )]
    channel_receiver: Receiver<Result<(SocketAddr, Box<[u8]>), NaiaServerSocketError>>,
    last_payload: Option<Box<[u8]>>,
    // Shared shutdown trigger for the listen that created this handle: the
    // last handle drop ends the background tasks (naia-lib/naia#92).
    // Retained, never read.
    shutdown: Option<Arc<ShutdownSignal>>,
}

impl PlainPacketReceiver {
    /// Creates a new `PlainPacketReceiver`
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
            shutdown: None,
        }
    }

    /// Receives a packet from the Server Socket
    ///
    /// A closed channel means the receive task has ended, and a
    /// transport error item means the receive failed: both surface as
    /// `Err` (callers branch on it so a dead channel cannot trap a
    /// drain loop, and cannot read as "no packets" forever)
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

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use smol::channel;

    use super::*;

    fn addr() -> SocketAddr {
        "127.0.0.1:7777".parse().expect("test address parses")
    }

    /// A closed channel means the receive task has ended (panic or
    /// exit): it must surface as an error, never read as "no packets".
    #[test]
    fn closed_channel_is_an_error_not_no_packet() {
        let (sender, receiver) = channel::unbounded();
        drop(sender);
        let mut packet_receiver = PlainPacketReceiver::new(receiver);

        let result = packet_receiver.receive();
        assert!(
            result.is_err(),
            "closed receive channel must error, got: {result:?}"
        );
    }

    /// A transport error item on the channel must propagate, not be
    /// swallowed as "no packet".
    #[test]
    fn error_item_propagates() {
        let (sender, receiver) = channel::unbounded();
        sender
            .try_send(Err(NaiaServerSocketError::SendError(addr())))
            .expect("test channel is unbounded");
        let mut packet_receiver = PlainPacketReceiver::new(receiver);

        let result = packet_receiver.receive();
        assert!(
            result.is_err(),
            "error item must propagate, got: {result:?}"
        );
    }
}
