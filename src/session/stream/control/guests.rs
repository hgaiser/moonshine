//! Guests on the control stream: devices that stream beside the owner.
//!
//! A guest connects to the session's control port with the connect data of its own IDs. Its
//! messages are sealed with its own keys, and they drive its own encoder: key frame requests,
//! reference frame invalidations and acknowledgements, and its start. Its input goes to the
//! session as its permission allows: its own gamepads, as the next players, and with
//! `controller-keyboard-mouse` the shared keyboard and the one pointer (see
//! [`super::input::pointer`]). Everything else a guest asks for is the owner's to ask.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::FeedbackCommand;
use super::input::InputHandler;
use crate::clients::Permissions;

use crate::session::SessionKeysReceiver;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::StartSignal;
use crate::session::stream::video::VideoStreamHandle;

/// What happens when another device joins the running game (`[stream.control] guest_join`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GuestJoin {
	/// It streams beside the owner with its own permissions, without a guest list.
	#[default]
	Off,
	/// It waits for the owner to let it in.
	Ask,
	/// It joins as a guest at once.
	Allow,
}

impl GuestJoin {
	pub(crate) fn as_str(self) -> &'static str {
		match self {
			Self::Off => "off",
			Self::Ask => "ask",
			Self::Allow => "allow",
		}
	}
}

/// What a guest may do in the session, besides watching.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GuestPermission {
	/// Watch and listen only.
	View,
	/// Its own controllers.
	#[default]
	Controller,
	/// Its own controllers, the shared keyboard, and the pointer when nobody else uses it.
	ControllerKeyboardMouse,
}

impl GuestPermission {
	/// The inputs this lets a guest send ([`Permissions`] bits).
	pub(crate) fn input(self) -> u32 {
		match self {
			Self::View => 0,
			Self::Controller => Permissions::CONTROLLER,
			Self::ControllerKeyboardMouse => Permissions::CONTROLLER | Permissions::KEYBOARD | Permissions::MOUSE,
		}
	}
}

/// What the control stream needs of a guest's streams.
pub(crate) struct GuestLink {
	/// The inputs its device permissions allow; its guest permission allows a part of them.
	pub device_input: u32,
	/// The guest's keys and IDs.
	pub keys_rx: SessionKeysReceiver,
	pub video: VideoStreamHandle,
	/// Starts the guest's audio encoder and sender.
	pub audio_start: StartSignal,
	/// Ends the guest's streams.
	pub stop: ShutdownManager<SessionShutdownReason>,
	/// The guest's number in the guest list.
	pub id: u32,
	/// The guest's device, for the log.
	pub name: String,
	/// Where the guest's input goes.
	pub input: InputHandler,
}

impl GuestLink {
	/// End the guest's streams, and give the pointer back to the owner.
	pub(crate) fn end(&self, reason: SessionShutdownReason) {
		self.input.leave();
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

	/// The guest numbered `id` in the guest list, while its streams run.
	pub(crate) fn by_id(&self, id: u32) -> Option<Arc<GuestLink>> {
		self.lock()
			.iter()
			.find(|link| !link.stop.is_shutdown_triggered() && link.id == id)
			.cloned()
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
	/// What its gamepads send back to it (rumble, lights, motion), and where that waits.
	pub feedback_tx: mpsc::Sender<FeedbackCommand>,
	pub feedback_rx: mpsc::Receiver<FeedbackCommand>,
}

impl ConnectedGuest {
	pub(crate) fn new(link: Arc<GuestLink>) -> Self {
		let (feedback_tx, feedback_rx) = mpsc::channel(64);
		Self {
			link,
			sequence_number: 0,
			last_seen: Instant::now(),
			started: false,
			feedback_tx,
			feedback_rx,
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

#[cfg(test)]
mod tests {
	use super::GuestPermission;
	use crate::clients::Permissions;

	#[test]
	fn a_guest_permission_reads_as_rubylight_writes_it() {
		#[derive(serde::Deserialize)]
		struct Setting {
			permission: GuestPermission,
		}
		let read = |value: &str| toml::from_str::<Setting>(&format!("permission = \"{value}\"")).map(|s| s.permission);
		assert_eq!(read("view").unwrap(), GuestPermission::View);
		assert_eq!(read("controller").unwrap(), GuestPermission::Controller);
		assert_eq!(
			read("controller-keyboard-mouse").unwrap(),
			GuestPermission::ControllerKeyboardMouse
		);
		assert!(read("keyboard").is_err());
		assert_eq!(GuestPermission::default(), GuestPermission::Controller);
		assert_eq!(GuestPermission::View.input(), 0);
		assert_eq!(GuestPermission::ControllerKeyboardMouse.input() & Permissions::TOUCH, 0);
	}
}
