use std::{error::Error, fmt, net::SocketAddr};

/// An Error type specifically related to the Naia Server Socket
/// This is under construction and needs to be cleaned up
#[derive(Debug)]
pub enum NaiaServerSocketError {
    /// A wrapped error from another library/codebase
    Wrapped(Box<dyn Error + Send + Sync>),
    /// An error indicating an inability to send to the given address
    SendError(SocketAddr),
}

impl NaiaServerSocketError {
    /// The socket's receive task has ended (its channel closed): the
    /// task died or exited, so no further packets can arrive. Receivers
    /// surface this as an error instead of reading "no packets"
    /// forever (nydus-njk).
    #[must_use]
    pub fn receiver_closed() -> Self {
        NaiaServerSocketError::Wrapped(Box::new(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "socket receive task ended (channel closed)",
        )))
    }
}

impl fmt::Display for NaiaServerSocketError {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        match self {
            NaiaServerSocketError::Wrapped(boxed_err) => fmt::Display::fmt(boxed_err.as_ref(), f),
            NaiaServerSocketError::SendError(addr) => fmt::Display::fmt(&addr, f),
        }
    }
}

impl Error for NaiaServerSocketError {}
