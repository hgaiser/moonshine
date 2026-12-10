//! Optional Tailscale listening for Moonshine.
//!
//! An opt-in, experimental way for Moonshine to accept connections over a
//! tailnet using an embedded tailscale-rs node (tsnet style, no system
//! `tailscaled`).
//!
//! [`Tailnet::start`] joins the tailnet in the background, once per process.
//! The socket types here are drop-in replacements for Tokio's that also serve
//! the tailnet while the node runs: [`Listener`] accepts on both stacks, and
//! [`UdpSocket`] receives on both and replies on the side each peer used. Code
//! that binds sockets changes a type, not its signatures.
//!
//! Without the `tailscale` feature the node reports
//! [`TailnetStatus::Unsupported`] and the sockets are plain native sockets.

pub mod config;
#[cfg(feature = "tailscale")]
mod device;
mod net;
mod tailnet;

pub use config::TailscaleConfig;
pub use net::{Listener, TcpStream, UdpSocket};
pub use tailnet::{Tailnet, TailnetStatus};
