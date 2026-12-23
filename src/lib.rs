// TODO: Remove this when a proper error type is implemented for all functions that return `Result<(), ()>`.
#![allow(clippy::result_unit_err)]

pub mod app_scanner;
pub mod clients;
pub mod config;
pub(crate) mod crypto;
pub mod discovery;
pub mod dvr;
pub mod extensions;
pub mod gpu;
pub mod hardware_metrics;
pub mod healthcheck;
pub mod network_link;
pub mod one_time_pin;
pub mod pake;
pub mod power;
pub mod rtsp;
pub mod sandbox;
pub mod server_commands;
pub mod session;
pub(crate) mod state;
pub mod stats_socket;
pub mod tls;
#[cfg(feature = "ui")]
pub mod ui;
pub mod usb;
pub mod webserver;

/// Reasons for initiating a global shutdown. The number is the process's exit code.
///
/// Used as the type parameter for `ShutdownManager<ShutdownReason>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownReason {
	/// Application quit signal (Ctrl+C or SIGTERM).
	AppQuit = 0,
	/// HTTP webserver is shutting down.
	HttpShutdown = 2,
	/// HTTPS webserver is shutting down.
	HttpsShutdown = 3,
	/// RTSP server is shutting down.
	RtspShutdown = 4,
	/// Session manager guard token (trigger_shutdown_token, not a shutdown trigger).
	SessionManagerShutdown = 5,
}
