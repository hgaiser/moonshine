//! Quick Suspend: pause the running game's processes and let them go on, from the device that
//! plays (control message 0x554B) or over the native API (`session/suspend`, `session/resume`),
//! while `[stream.control] quick_suspend` is on.
//!
//! 0x554B, little-endian: version u8 (1), kind u8 (1 a client's request, 2 the host's state),
//! flags u16, request id u32, then for a request the operation u8 (1 query, 2 suspend, 3 resume),
//! and for a state the state u8, the reason u8, the count of paused processes u16 and when the
//! pause started u64 (Unix ms). The host answers a request with its id and sends a change no
//! request of that client caused with id 0. Bytes after these are ignored.

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::sync::watch;

use crate::sandbox::Suspender;

/// The control message type.
pub const MESSAGE: u16 = 0x554B;
/// `QuickSuspendVersion` in serverinfo, and the frame version.
pub const VERSION: u8 = 1;

const REQUEST: u8 = 1;
const STATE: u8 = 2;
const HEADER: usize = 8;

/// What a client asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
	Query,
	Suspend,
	Resume,
}

/// A client's request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
	pub id: u32,
	pub op: Op,
}

impl Request {
	/// A request frame, or `None` for another version, kind or operation.
	pub fn parse(body: &[u8]) -> Option<Self> {
		if body.len() < HEADER + 1 || body[0] != VERSION || body[1] != REQUEST {
			return None;
		}
		let op = match body[HEADER] {
			1 => Op::Query,
			2 => Op::Suspend,
			3 => Op::Resume,
			_ => return None,
		};
		Some(Self {
			id: u32::from_le_bytes(body[4..8].try_into().expect("four bytes")),
			op,
		})
	}
}

/// The game's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
	Unavailable = 0,
	Ready = 1,
	Suspended = 2,
	/// Not used: a resume is done at once.
	#[allow(dead_code)]
	Resuming = 3,
	Refused = 4,
}

/// Why it is unavailable or refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
	None = 0,
	GuestsActive = 6,
	NotOwner = 8,
	NoSession = 10,
	IoOrOsError = 11,
}

impl Reason {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::None => "none",
			Self::GuestsActive => "guests_active",
			Self::NotOwner => "not_owner",
			Self::NoSession => "no_session",
			Self::IoOrOsError => "io_or_os_error",
		}
	}

	fn message(self) -> Option<&'static str> {
		match self {
			Self::None => None,
			Self::GuestsActive => Some("Other devices play this game. Quick Suspend needs the game to yourself."),
			Self::NotOwner => Some("Only the device that plays the game can pause it."),
			Self::NoSession => Some("No game runs."),
			Self::IoOrOsError => Some("The PC could not pause or resume the game."),
		}
	}
}

/// The state as a client sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
	pub state: State,
	pub reason: Reason,
	pub count: u16,
	pub since_unix_ms: u64,
	/// The name of the device that paused it.
	pub by: Option<String>,
}

impl Status {
	pub fn refused(reason: Reason) -> Self {
		Self {
			state: State::Refused,
			reason,
			count: 0,
			since_unix_ms: 0,
			by: None,
		}
	}

	pub fn unavailable(reason: Reason) -> Self {
		Self {
			state: State::Unavailable,
			..Self::refused(reason)
		}
	}

	/// The host's state frame for request `id` (0 for a change).
	pub fn encode(&self, id: u32) -> Vec<u8> {
		let mut frame = vec![VERSION, STATE, 0, 0];
		frame.extend(id.to_le_bytes());
		frame.extend([self.state as u8, self.reason as u8]);
		frame.extend(self.count.to_le_bytes());
		frame.extend(self.since_unix_ms.to_le_bytes());
		frame
	}

	/// The native API's answer, for the game `app_title`.
	pub fn json(&self, app_title: Option<&str>) -> serde_json::Value {
		serde_json::json!({
			"state": self.state,
			"reason": self.reason.as_str(),
			"message": self.reason.message(),
			"app_title": app_title,
			"suspended_count": self.count,
			"suspended_since_unix_ms": (self.state == State::Suspended).then_some(self.since_unix_ms),
			"suspended_by": self.by,
		})
	}
}

/// A pause of the game.
#[derive(Clone, Debug)]
struct Paused {
	count: u16,
	since_unix_ms: u64,
	/// The device's name, when known; the session's own device otherwise.
	by: Option<String>,
}

/// The running game's Quick Suspend.
pub(crate) struct QuickSuspend {
	suspender: Suspender,
	paused: Mutex<Option<Paused>>,
	/// Counts the changes, for the clients to follow.
	changes: watch::Sender<u64>,
}

impl QuickSuspend {
	pub fn new(suspender: Suspender) -> Self {
		Self {
			suspender,
			paused: Mutex::new(None),
			changes: watch::channel(0).0,
		}
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, Option<Paused>> {
		self.paused.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
	}

	/// The changes, for a client that is told of them.
	pub fn changes(&self) -> watch::Receiver<u64> {
		self.changes.subscribe()
	}

	pub fn status(&self) -> Status {
		match self.lock().as_ref() {
			Some(paused) => Status {
				state: State::Suspended,
				reason: Reason::None,
				count: paused.count,
				since_unix_ms: paused.since_unix_ms,
				by: paused.by.clone(),
			},
			None => Status::unavailable(Reason::None).with_state(State::Ready),
		}
	}

	/// Pause the game for device `by` (`None`: the device that plays). A paused game stays paused.
	pub fn suspend(&self, by: Option<&str>) -> Status {
		{
			let mut paused = self.lock();
			if paused.is_none() {
				match self.suspender.suspend() {
					Ok(count) => {
						let since_unix_ms = SystemTime::now()
							.duration_since(UNIX_EPOCH)
							.map_or(0, |since| since.as_millis() as u64);
						tracing::info!(
							"{} paused the game ({count} processes).",
							by.unwrap_or("The device that plays")
						);
						*paused = Some(Paused {
							count: u16::try_from(count).unwrap_or(u16::MAX),
							since_unix_ms,
							by: by.map(str::to_string),
						});
						self.changes.send_modify(|changes| *changes += 1);
					},
					Err(e) => {
						tracing::warn!("Failed to pause the game: {e}");
						return Status::refused(Reason::IoOrOsError);
					},
				}
			}
		}
		self.status()
	}

	/// Let the game go on. A running game stays running.
	pub fn resume(&self, by: &str) -> Status {
		{
			let mut paused = self.lock();
			if paused.is_some() {
				if let Err(e) = self.suspender.resume() {
					tracing::warn!("Failed to resume the game: {e}");
					return Status::refused(Reason::IoOrOsError);
				}
				tracing::info!("{by} resumed the game.");
				*paused = None;
				self.changes.send_modify(|changes| *changes += 1);
			}
		}
		self.status()
	}
}

impl Status {
	fn with_state(self, state: State) -> Self {
		Self { state, ..self }
	}
}

/// Quick Suspend's messages with the client that plays.
pub(crate) struct SuspendMessages {
	quick_suspend: Arc<QuickSuspend>,
	changes: watch::Receiver<u64>,
}

impl SuspendMessages {
	pub fn new(quick_suspend: Arc<QuickSuspend>) -> Self {
		Self {
			changes: quick_suspend.changes(),
			quick_suspend,
		}
	}

	/// The game's state, when another device paused it or let it go on.
	pub fn poll(&mut self) -> Option<Vec<u8>> {
		if !self.changes.has_changed().unwrap_or(false) {
			return None;
		}
		self.changes.borrow_and_update();
		Some(self.quick_suspend.status().encode(0))
	}

	/// Do what the client asks for, and give the answer. A game that guests play is not paused.
	pub fn handle(&mut self, body: &[u8], guests: bool) -> Option<Vec<u8>> {
		let request = Request::parse(body)?;
		let status = match request.op {
			Op::Query => self.quick_suspend.status(),
			Op::Suspend if guests => Status::refused(Reason::GuestsActive),
			Op::Suspend => self.quick_suspend.suspend(None),
			Op::Resume => self.quick_suspend.resume("The device that plays"),
		};
		// Its own change is answered here, not sent again.
		self.changes.borrow_and_update();
		Some(status.encode(request.id))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn requests_and_states_on_the_wire() {
		assert_eq!(
			Request::parse(&[1, 1, 0, 0, 7, 0, 0, 0, 2, 0xAA]),
			Some(Request { id: 7, op: Op::Suspend })
		);
		assert_eq!(Request::parse(&[1, 1, 0, 0, 7, 0, 0, 0]), None);
		assert_eq!(Request::parse(&[2, 1, 0, 0, 7, 0, 0, 0, 2]), None);
		assert_eq!(Request::parse(&[1, 2, 0, 0, 7, 0, 0, 0, 2]), None);
		assert_eq!(Request::parse(&[1, 1, 0, 0, 7, 0, 0, 0, 4]), None);
		let status = Status {
			state: State::Suspended,
			reason: Reason::None,
			count: 3,
			since_unix_ms: 0x0102,
			by: None,
		};
		assert_eq!(
			status.encode(9),
			vec![1, 2, 0, 0, 9, 0, 0, 0, 2, 0, 3, 0, 2, 1, 0, 0, 0, 0, 0, 0]
		);
		assert_eq!(Status::refused(Reason::GuestsActive).encode(0)[8..10], [4, 6]);
	}

	#[test]
	fn the_json_names_the_state_and_reason() {
		let json = Status::refused(Reason::NotOwner).json(Some("Game"));
		assert_eq!(json["state"], "refused");
		assert_eq!(json["reason"], "not_owner");
		assert_eq!(json["app_title"], "Game");
		assert!(json["suspended_since_unix_ms"].is_null());
		assert!(json["message"].is_string());
	}
}
