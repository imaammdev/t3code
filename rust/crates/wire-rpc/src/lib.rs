//! Server side of the RPC protocol the web, desktop and mobile clients speak over a WebSocket:
//! Effect RPC with its JSON serialization. The crate knows nothing about HTTP or about any
//! particular method; a transport hands it frames and a [`Router`] supplies the methods.

mod connection;
pub mod message;
mod router;

pub use connection::{Frame, Options, serve};
pub use router::{Call, Failure, Router, StreamItem, UnaryResult};
