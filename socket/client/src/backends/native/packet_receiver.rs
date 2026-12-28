use std::sync::{Arc, Mutex};

use async_channel::Receiver;

use super::addr_cell::AddrCell;
use crate::{error::NaiaClientSocketError, server_addr::ServerAddr};

/// Largest message the transport passes to this receiver.
const MAX_MESSAGE_SIZE: usize = 1500;

/// Handles receiving messages from the Server through a given Client Socket
#[derive(Clone)]
pub struct PlainPacketReceiver {
    server_addr: AddrCell,
    receiver_channel: Arc<Mutex<Receiver<Box<[u8]>>>>,
    receive_buffer: Vec<u8>,
}

impl PlainPacketReceiver {
    /// Create a new `PacketReceiver`, if supplied with the Server's address & a
    /// reference back to the parent Socket
    #[must_use]
    pub fn new(server_addr: AddrCell, receiver_channel: Receiver<Box<[u8]>>) -> Self {
        PlainPacketReceiver {
            server_addr,
            receiver_channel: Arc::new(Mutex::new(receiver_channel)),
            receive_buffer: vec![0; MAX_MESSAGE_SIZE],
        }
    }
}

impl PlainPacketReceiver {
    /// Receives a packet from the Server, or `None` if none is waiting.
    ///
    /// A closed channel means the receive task has ended: it surfaces
    /// as `Err`, never as "no packet" forever (nydus-njk).
    pub fn receive(&mut self) -> Result<Option<&[u8]>, NaiaClientSocketError> {
        let receiver = self.receiver_channel.lock().map_err(|_| {
            NaiaClientSocketError::Message("receive channel lock poisoned".to_string())
        })?;
        match receiver.try_recv() {
            Ok(bytes) => {
                let length = bytes.len();
                if length > self.receive_buffer.len() {
                    // Beyond the transport maximum: refuse the message
                    // instead of panicking on the copy.
                    return Ok(None);
                }
                self.receive_buffer[..length].clone_from_slice(&bytes);
                Ok(Some(&self.receive_buffer[..length]))
            }
            Err(async_channel::TryRecvError::Closed) => Err(NaiaClientSocketError::Message(
                "receive task ended (channel closed)".to_string(),
            )),
            Err(async_channel::TryRecvError::Empty) => Ok(None),
        }
    }

    /// Get the Server's Socket address
    #[must_use]
    pub fn server_addr(&self) -> ServerAddr {
        self.server_addr.get()
    }
}

#[cfg(test)]
mod tests {
    use futures_channel::oneshot;

    use super::*;

    fn receiver_holding(bytes: Vec<u8>) -> PlainPacketReceiver {
        let (sender, receiver) = async_channel::unbounded::<Box<[u8]>>();
        sender
            .try_send(bytes.into_boxed_slice())
            .expect("test channel is unbounded");
        let (_addr_sender, addr_receiver) = oneshot::channel();
        PlainPacketReceiver::new(AddrCell::new(addr_receiver), receiver)
    }

    /// The transport passes messages up to 1500 bytes
    /// (`webrtc-unreliable-client`'s `MESSAGE_SIZE`); a 1500-byte server
    /// message must be delivered whole, never panic the receiver.
    #[test]
    fn delivers_a_1500_byte_message_whole() {
        let mut receiver = receiver_holding(vec![7; 1500]);

        let received = receiver.receive().expect("receive does not error");
        let received: &[u8] = received.expect("the 1500-byte message is delivered");
        assert_eq!(received.len(), 1500);
        assert!(received.iter().all(|&byte| byte == 7));
    }

    /// A closed channel means the receive task has ended (panic or
    /// exit): it must surface as an error, never read as "no packet".
    #[test]
    fn closed_channel_is_an_error_not_no_packet() {
        let (sender, receiver) = async_channel::unbounded::<Box<[u8]>>();
        drop(sender);
        let (_addr_sender, addr_receiver) = oneshot::channel();
        let mut receiver =
            PlainPacketReceiver::new(AddrCell::new(addr_receiver), receiver);

        let result = receiver.receive();
        assert!(
            result.is_err(),
            "closed receive channel must error, got: {result:?}"
        );
    }

    /// A message beyond the transport maximum is refused cleanly
    /// (dropped, `Ok(None)`), never a panic.
    #[test]
    fn refuses_an_oversize_message_without_panicking() {
        let mut receiver = receiver_holding(vec![9; 1501]);

        let received = receiver
            .receive()
            .expect("receive does not error on oversize");
        assert_eq!(received, None);
    }
}
