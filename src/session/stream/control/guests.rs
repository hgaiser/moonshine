//! Guests on the control stream: devices that stream beside the owner.
//!
//! A guest connects to the session's control port with the connect data of its own IDs. Its
//! messages are sealed with its own keys, and they drive its own encoder: key frame requests,
//! reference frame invalidations and acknowledgements, and its start. Its input does not reach
//! the session yet.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;

use crate::session::SessionKeysReceiver;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::StartSignal;
use crate::session::stream::video::VideoStreamHandle;

/// What the control stream needs of a guest's streams.
pub(crate) struct GuestLink {
	/// The guest's keys and IDs.
	pub keys_rx: SessionKeysReceiver,
	pub video: VideoStreamHandle,
	/// Starts the guest's audio encoder and sender.
	pub audio_start: StartSignal,
	/// Ends the guest's streams.
	pub stop: ShutdownManager<SessionShutdownReason>,
	/// The guest's device, for the log.
	pub name: String,
}

impl GuestLink {
	/// End the guest's streams.
	pub(crate) fn end(&self, reason: SessionShutdownReason) {
		let _ = self.stop.trigger_shutdown(reason);
	}
}

/// The guests whose streams run, which the control stream may let in.
#[derive(Clone, Default)]
pub(crate) struct GuestLinks {
	links: Arc<Mutex<Vec<Arc<GuestLink>>>>,
	/// Whether the owner's device is connected to the control stream. Another device that resumes
	/// then joins as a guest; otherwise it takes the session over.
	owner_connected: Arc<AtomicBool>,
}

impl GuestLinks {
	pub(crate) fn owner_connected(&self) -> bool {
		self.owner_connected.load(Ordering::Relaxed)
	}

	pub(crate) fn set_owner_connected(&self, connected: bool) {
		self.owner_connected.store(connected, Ordering::Relaxed);
	}

	pub(crate) fn add(&self, link: Arc<GuestLink>) {
		let mut links = self.lock();
		links.retain(|link| !link.stop.is_shutdown_triggered());
		links.push(link);
	}

	/// The guest whose connect carries `data`.
	pub(crate) fn find(&self, data: u32) -> Option<Arc<GuestLink>> {
		self.lock()
			.iter()
			.find(|link| !link.stop.is_shutdown_triggered() && link.keys_rx.borrow().ids.connect_data == data)
			.cloned()
	}

	/// End every guest's streams.
	pub(crate) fn end_all(&self, reason: SessionShutdownReason) {
		for link in self.lock().drain(..) {
			link.end(reason);
		}
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Arc<GuestLink>>> {
		self.links.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
	}
}

/// A guest connected to the control stream.
pub(crate) struct ConnectedGuest {
	pub link: Arc<GuestLink>,
	/// The sequence number of the next message to the guest.
	pub sequence_number: u32,
	/// When the guest was heard from last.
	pub last_seen: Instant,
	/// Whether the guest's streams were started.
	pub started: bool,
}

impl ConnectedGuest {
	pub(crate) fn new(link: Arc<GuestLink>) -> Self {
		Self {
			link,
			sequence_number: 0,
			last_seen: Instant::now(),
			started: false,
		}
	}
}

/// The connected guests, by their ENet peer.
pub(crate) type ConnectedGuests = HashMap<tokio_enet::PeerId, ConnectedGuest>;

/// The guests not heard from for `timeout`.
pub(crate) fn silent(guests: &ConnectedGuests, timeout: Duration) -> Vec<tokio_enet::PeerId> {
	guests
		.iter()
		.filter(|(_, guest)| guest.last_seen.elapsed() > timeout || guest.link.stop.is_shutdown_triggered())
		.map(|(peer, _)| *peer)
		.collect()
}
