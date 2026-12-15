//! The control messages of the protocol extensions (see [`crate::extensions`]): those a client
//! sends, which [`Extensions::handle`] takes, and those the host sends, as
//! [`FeedbackCommand::Extension`].

use tokio::sync::mpsc;

use super::FeedbackCommand;
use crate::session::stream::video::VideoStreamHandle;
use crate::session::stream::video::rate::{RATE_CHANGE_MESSAGE, RateRequest};

/// Handles the extension messages of one client's control stream.
pub(crate) struct Extensions {
	/// Messages to the client.
	feedback_tx: mpsc::Sender<FeedbackCommand>,
	/// The stream's video, for rate changes.
	video: VideoStreamHandle,
}

impl Extensions {
	pub fn new(feedback_tx: mpsc::Sender<FeedbackCommand>, video: VideoStreamHandle) -> Self {
		Self { feedback_tx, video }
	}

	/// Handles a message of type `kind` with the bytes after its type and length.
	pub fn handle(&mut self, kind: u16, body: &[u8]) {
		match kind {
			RATE_CHANGE_MESSAGE => self.change_rate(body),
			_ => tracing::trace!("Ignoring control message 0x{kind:04x} of {} bytes.", body.len()),
		}
	}

	/// A request to change the bitrate or frame rate. The encode loop applies it between frames;
	/// its answer goes back to the client then.
	fn change_rate(&self, body: &[u8]) {
		let Some(request) = RateRequest::parse(body) else {
			tracing::debug!("Ignoring a malformed rate change of {} bytes.", body.len());
			return;
		};
		tracing::debug!("Client asks for a rate change: {request:?}");
		let answer = self.video.change_rate(request);
		let feedback_tx = self.feedback_tx.clone();
		tokio::spawn(async move {
			if let Ok(result) = answer.await {
				let _ = feedback_tx
					.send(FeedbackCommand::Extension {
						kind: RATE_CHANGE_MESSAGE,
						body: result.encode(request.serial),
					})
					.await;
			}
		});
	}
}
