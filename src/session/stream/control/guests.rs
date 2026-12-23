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
use tokio::sync::{mpsc, watch};

use super::FeedbackCommand;
use super::input::InputHandler;
use crate::clients::Permissions;
use crate::session::stream::video::pipeline_rates;

use crate::session::SessionKeysReceiver;
use crate::session::compositor::frame::HdrModeState;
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
/// What a joining device streams.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum GuestMedia {
	/// Picture, sound, input and microphone, as the owner's device does.
	#[default]
	Full,
	/// Input and the microphone, without picture or sound (`input_only=1`).
	InputOnly,
	/// Only the microphone (`input_only=1&rlMicOnly=1`).
	MicOnly,
}

impl GuestMedia {
	/// From a launch or resume request's parameters.
	pub(crate) fn of(input_only: bool, mic_only: bool) -> Self {
		match (input_only, mic_only) {
			(true, true) => Self::MicOnly,
			(true, false) => Self::InputOnly,
			_ => Self::Full,
		}
	}
}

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
	/// What the guest streams.
	pub media: GuestMedia,
	/// The guest's number among the session's microphones, when the session takes them.
	pub microphone: Option<u64>,
	/// The certificate fingerprint of the guest's device.
	pub fingerprint: String,
	/// It is the owner's device's second screen, not a guest's stream.
	pub second_screen: bool,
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
	/// The fingerprints of the devices that joined the game as guests.
	joined: Arc<Mutex<std::collections::HashSet<String>>>,
}

impl GuestLinks {
	pub(crate) fn owner_connected(&self) -> bool {
		self.owner_connected.load(Ordering::Relaxed)
	}

	pub(crate) fn set_owner_connected(&self, connected: bool) {
		self.owner_connected.store(connected, Ordering::Relaxed);
	}

	pub(crate) fn add(&self, link: Arc<GuestLink>) {
		// The owner's second screen is no guest.
		if !link.second_screen {
			self.joined
				.lock()
				.unwrap_or_else(|poisoned| poisoned.into_inner())
				.insert(link.fingerprint.clone());
		}
		let mut links = self.lock();
		links.retain(|link| !link.stop.is_shutdown_triggered());
		links.push(link);
	}

	/// The guest numbered `id` in the guest list, while its streams run.
	/// The guest of a device, while its streams run.
	pub(crate) fn by_fingerprint(&self, fingerprint: &str) -> Option<Arc<GuestLink>> {
		self.lock()
			.iter()
			.find(|link| !link.stop.is_shutdown_triggered() && !link.second_screen && link.fingerprint == fingerprint)
			.cloned()
	}

	/// The second screen of the device of `fingerprint`, while its streams run.
	pub(crate) fn second_screen_of(&self, fingerprint: &str) -> Option<Arc<GuestLink>> {
		self.lock()
			.iter()
			.find(|link| !link.stop.is_shutdown_triggered() && link.second_screen && link.fingerprint == fingerprint)
			.cloned()
	}

	/// Whether a device joined the game as a guest, whether or not its streams still run.
	pub(crate) fn joined(&self, fingerprint: &str) -> bool {
		self.joined
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.contains(fingerprint)
	}

	/// Whether a guest's streams run.
	pub(crate) fn any(&self) -> bool {
		self.lock().iter().any(|link| !link.stop.is_shutdown_triggered())
	}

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
	/// Its stream's HDR mode and metadata.
	pub hdr_mode: Option<watch::Receiver<HdrModeState>>,
	/// Its stream's bitrate.
	pub rate: super::guest_rate::GuestRate,
	/// Its input that it repeats until it is confirmed.
	pub repeat_input: super::repeat_input::RepeatInput,
	/// The reports of its stream's frame rates, once it asked for them.
	pub pipeline_rates: Option<pipeline_rates::RateReports>,
}

impl ConnectedGuest {
	pub(crate) fn new(link: Arc<GuestLink>) -> Self {
		let (feedback_tx, feedback_rx) = mpsc::channel(64);
		let hdr_mode = link.video.guest_hdr_mode();
		let rate = super::guest_rate::GuestRate::new(link.video.clone(), feedback_tx.clone());
		Self {
			link,
			hdr_mode,
			rate,
			repeat_input: Default::default(),
			pipeline_rates: None,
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

/// Seconds the session waits for the owner's device while a guest streams, as Rubylight's grace.
pub(crate) const OWNER_AWAY: u64 = 2 * 60 * 60;

/// Why the session stops for want of clients.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Alone {
	/// Nobody was there for the stream timeout.
	NoClient,
	/// Guests streamed, but the owner's device was away longer than the session waits for it.
	OwnerAway,
}

/// Whether the session stops, from how long the owner's device (`owner_quiet`) and the guests
/// (`guests_quiet`) were quiet. Guests keep the session for the owner up to `owner_away`; the
/// stream timeout always counts.
pub(crate) fn alone(
	owner_quiet: Duration,
	guests_quiet: Duration,
	timeout: Duration,
	owner_away: Duration,
) -> Option<Alone> {
	if owner_quiet <= timeout {
		None
	} else if guests_quiet > timeout {
		Some(Alone::NoClient)
	} else if owner_quiet > owner_away.max(timeout) {
		Some(Alone::OwnerAway)
	} else {
		None
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::{Alone, GuestPermission, alone};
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

	#[test]
	fn guests_keep_the_session_for_the_owner_for_a_time() {
		let s = Duration::from_secs;
		let (timeout, away) = (s(60), s(7200));
		// The owner is there.
		assert_eq!(alone(s(10), Duration::MAX, timeout, away), None);
		// The owner left and nobody else streams.
		assert_eq!(alone(s(61), Duration::MAX, timeout, away), Some(Alone::NoClient));
		// A guest streams: the session waits for the owner.
		assert_eq!(alone(s(3600), s(0), timeout, away), None);
		// The last guest left a moment ago: the stream timeout counts from then.
		assert_eq!(alone(s(3600), s(30), timeout, away), None);
		assert_eq!(alone(s(3600), s(61), timeout, away), Some(Alone::NoClient));
		// The owner stayed away too long.
		assert_eq!(alone(s(7201), s(0), timeout, away), Some(Alone::OwnerAway));
		// 0: guests do not keep the session.
		assert_eq!(alone(s(61), s(0), timeout, s(0)), Some(Alone::OwnerAway));
		assert_eq!(alone(s(59), s(0), timeout, s(0)), None);
	}
}
