//! Unix-socket client for the privileged `z13helperd` system daemon.

mod client;

pub use client::{Client, Subscription};
pub use z13helper_core::DaemonError;
pub use z13helper_core::protocol::ClientId;
