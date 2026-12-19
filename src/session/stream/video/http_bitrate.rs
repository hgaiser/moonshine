//! The bitrate as Rubylight's HTTP side shows and sets it: `RustHostEncoderBitrateKbps` and
//! `RustHostInitialEncoderBitrateKbps` in `/serverinfo`, and `GET /bitrate?bitrate=<kb/s>`.
//!
//! The rate controller lives in the control stream's loop, so a request goes there and its
//! answer comes back; the loop keeps the bitrate the stream runs at up to date for `/serverinfo`.
//! The unit is the client's, as for control message 0x553C.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, oneshot};

/// A bitrate the client asks for, and where the bitrate it got goes.
pub(crate) struct BitrateRequest {
	pub kbps: u32,
	pub reply: oneshot::Sender<u32>,
}

/// The stream's side of the HTTP bitrate: shared by the stream's handles.
#[derive(Clone)]
pub(crate) struct HttpBitrate {
	requests: mpsc::UnboundedSender<BitrateRequest>,
	receiver: Arc<Mutex<Option<mpsc::UnboundedReceiver<BitrateRequest>>>>,
	/// The bitrate the stream runs at, in kb/s (0 before the control stream knows it).
	current: Arc<AtomicU32>,
	/// The bitrate of the launch, in kb/s.
	initial: Arc<AtomicU32>,
}

impl HttpBitrate {
	pub fn new() -> Self {
		let (requests, receiver) = mpsc::unbounded_channel();
		Self {
			requests,
			receiver: Arc::new(Mutex::new(Some(receiver))),
			current: Default::default(),
			initial: Default::default(),
		}
	}

	/// The requests, for the control stream's loop; `None` once taken.
	pub fn take_requests(&self) -> Option<mpsc::UnboundedReceiver<BitrateRequest>> {
		self.receiver
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.take()
	}

	/// The loop's view of the bitrate: the launch's and the current one.
	pub fn set(&self, initial_kbps: u32, current_kbps: u32) {
		self.initial.store(initial_kbps, Ordering::Relaxed);
		self.current.store(current_kbps, Ordering::Relaxed);
	}

	/// The current bitrate and the launch's, in kb/s.
	pub fn kbps(&self) -> (u32, u32) {
		(
			self.current.load(Ordering::Relaxed),
			self.initial.load(Ordering::Relaxed),
		)
	}

	/// Ask for a bitrate. The answer is the bitrate set, or `None` when the stream has stopped.
	pub async fn request(&self, kbps: u32) -> Option<u32> {
		let (reply, answer) = oneshot::channel();
		self.requests.send(BitrateRequest { kbps, reply }).ok()?;
		answer.await.ok()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn a_request_reaches_the_loop_and_its_answer_comes_back() {
		let bitrate = HttpBitrate::new();
		let mut requests = bitrate.take_requests().expect("requests");
		assert!(bitrate.take_requests().is_none());
		let loop_side = tokio::spawn(async move {
			let request = requests.recv().await.expect("request");
			let _ = request.reply.send(request.kbps / 2);
		});
		assert_eq!(bitrate.request(20_000).await, Some(10_000));
		loop_side.await.unwrap();
		// The loop is gone: no answer.
		assert_eq!(bitrate.request(20_000).await, None);
		bitrate.set(50_000, 40_000);
		assert_eq!(bitrate.kbps(), (40_000, 50_000));
	}
}
