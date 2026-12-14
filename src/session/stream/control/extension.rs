//! The control messages of the protocol extensions (see [`crate::extensions`]): those a client
//! sends, which [`Extensions::handle`] takes, and those the host sends, as
//! [`FeedbackCommand::Extension`].

use tokio::sync::mpsc;

use super::FeedbackCommand;

/// Handles the extension messages of one client's control stream.
pub(crate) struct Extensions {
	/// Messages to the client.
	#[allow(dead_code)]
	feedback_tx: mpsc::Sender<FeedbackCommand>,
}

impl Extensions {
	pub fn new(feedback_tx: mpsc::Sender<FeedbackCommand>) -> Self {
		Self { feedback_tx }
	}

	/// Handles a message of type `kind` with the bytes after its type and length.
	pub fn handle(&mut self, kind: u16, body: &[u8]) {
		tracing::trace!("Ignoring control message 0x{kind:04x} of {} bytes.", body.len());
	}
}
