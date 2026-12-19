//! The guests of the running game, as the device that plays manages them: who may join, who
//! waits for an answer, and who may not come back.
//!
//! Another paired device that resumes the game while the owner's device streams joins it. What
//! happens then follows [`GuestJoin`]: with `off` it streams beside the owner with its own
//! permissions, as a second device of the same person; with `allow` it joins as a guest at once;
//! with `ask` its `/resume` waits up to [`ASK_FOR`] for the owner to let it in. A guest keeps its
//! place when its connection drops, so it comes back without a new question, until the owner
//! kicks it, its time ends or the game ends.
//!
//! The words of the refusals and endings are those Nightjar knows (see [`refusal`]): it stops
//! retrying when it reads one.

use std::collections::HashSet;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::sync::oneshot;

use crate::session::stream::control::{GuestJoin, GuestPermission};

/// At most this many guests play beside the owner, those waiting for an answer included.
pub(crate) const MAX_GUESTS: usize = 4;

/// How long a join waits for the owner's answer.
pub(crate) const ASK_FOR: Duration = Duration::from_secs(45);

/// The shortest and the longest time a guest can be let in for, in seconds.
pub(crate) const SECONDS: std::ops::RangeInclusive<u64> = 300..=604_800;

/// What a device that joins and a guest whose place ends are told.
pub(crate) mod refusal {
	pub(crate) const FULL: &str = "This game has as many guests as it takes";
	pub(crate) const DENIED: &str = "The player did not let you join";
	pub(crate) const NO_ANSWER: &str = "Nobody answered your request to join";
	pub(crate) const GAME_ENDED_FIRST: &str = "The game ended before you could join";
	pub(crate) const REVOKED: &str = "The player does not let you join this game";
	pub(crate) const KICKED: &str = "The player removed you from the game";
	pub(crate) const EXPIRED: &str = "Your time as a guest in this game ended";
	pub(crate) const GAME_OVER: &str = "The game you joined ended";
}

impl GuestPermission {
	pub(crate) fn as_str(self) -> &'static str {
		match self {
			Self::View => "view",
			Self::Controller => "controller",
			Self::ControllerKeyboardMouse => "controller-keyboard-mouse",
		}
	}

	pub(crate) fn parse(text: &str) -> Option<Self> {
		[Self::View, Self::Controller, Self::ControllerKeyboardMouse]
			.into_iter()
			.find(|permission| permission.as_str() == text)
	}
}

/// A guest the owner let in: its place lasts until the owner kicks it, its time ends or the game
/// ends, also while its device is away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Place {
	pub id: u32,
	pub fingerprint: String,
	pub name: String,
	pub permission: GuestPermission,
	pub since: SystemTime,
	pub expires: Option<SystemTime>,
}

/// A device that waits for the owner's answer.
struct Waiting {
	id: u32,
	fingerprint: String,
	name: String,
	deadline: Instant,
	answer: oneshot::Sender<Answer>,
}

/// The owner's answer to a join.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Answer {
	LetIn,
	/// Refused, with what the device is told.
	Refused(&'static str),
}

/// What becomes of a device that joins.
#[derive(Debug)]
pub(crate) enum Admission {
	/// It joins now, as number `id`: as a guest with `permission`, or without one (`off`) with
	/// its own permissions.
	Join {
		id: u32,
		permission: Option<GuestPermission>,
	},
	/// It waits for the owner's answer.
	Wait { id: u32, answer: oneshot::Receiver<Answer> },
	/// It may not join, and is told this.
	Refused(&'static str),
}

/// Why an action on the list fails.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ListError {
	/// No guest or waiting device has that number.
	NotFound,
	/// The request asks for something the list does not take.
	Invalid(&'static str),
}

/// A waiting device, as the list shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct WaitingView {
	pub id: u32,
	pub name: String,
	pub seconds_left: u64,
}

/// A guest, as the list shows it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub(crate) struct GuestView {
	pub id: u32,
	pub name: String,
	pub permission: &'static str,
	/// Whether its stream runs now.
	pub streaming: bool,
	/// Unix seconds it was let in, and its time ends (none lasts until the game ends).
	pub since: u64,
	pub expires: Option<u64>,
}

/// `GET /api/native/v1/session/guests`, and the answer of every action, as Nightjar reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct GuestsView {
	pub policy: &'static str,
	pub default_permission: &'static str,
	/// Whether the caller may answer joins and manage the guests: the owner's device.
	pub manage: bool,
	/// The caller's own number, when it is a guest.
	pub you: Option<u32>,
	/// The name of the owner's device, while a game runs.
	pub owner: Option<String>,
	pub max_guests: u32,
	/// Changes with every change to the rest.
	pub version: u64,
	/// The guest that holds the pointer; none while the owner holds it.
	pub keyboard_mouse: Option<u32>,
	pub guests: Vec<GuestView>,
	pub waiting: Vec<WaitingView>,
}

impl GuestsView {
	#[allow(clippy::too_many_arguments)]
	pub(crate) fn new(
		policy: GuestJoin,
		default_permission: GuestPermission,
		manage: bool,
		you: Option<u32>,
		owner: Option<String>,
		keyboard_mouse: Option<u32>,
		guests: Vec<GuestView>,
		waiting: Vec<WaitingView>,
	) -> Self {
		use std::hash::{Hash, Hasher};
		let mut hasher = std::hash::DefaultHasher::new();
		(
			policy.as_str(),
			default_permission.as_str(),
			&owner,
			keyboard_mouse,
			&guests,
		)
			.hash(&mut hasher);
		for waiting in &waiting {
			(waiting.id, &waiting.name).hash(&mut hasher);
		}
		Self {
			policy: policy.as_str(),
			default_permission: default_permission.as_str(),
			manage,
			you,
			owner,
			max_guests: MAX_GUESTS as u32,
			version: hasher.finish(),
			keyboard_mouse,
			guests,
			waiting,
		}
	}
}

/// What the owner does with the guest list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
	Approve {
		id: u32,
		permission: Option<GuestPermission>,
		seconds: Option<u64>,
	},
	Deny(u32),
	Kick(u32),
	Revoke(u32),
	Permission {
		id: u32,
		permission: GuestPermission,
	},
	/// Give the pointer to a guest, or back to the owner.
	KeyboardMouse(Option<u32>),
}

/// Why an action fails.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ActionError {
	/// No game runs.
	NoGame,
	/// The caller is not the owner's device.
	NotOwner,
	NotFound,
	Invalid(&'static str),
}

impl From<ListError> for ActionError {
	fn from(error: ListError) -> Self {
		match error {
			ListError::NotFound => Self::NotFound,
			ListError::Invalid(why) => Self::Invalid(why),
		}
	}
}

/// The guests of the running game.
#[derive(Default)]
pub(crate) struct GuestList {
	/// The last number given out; numbers are not given again while the manager runs.
	last_id: u32,
	places: Vec<Place>,
	waiting: Vec<Waiting>,
	/// Devices the owner does not let join this game.
	blocked: HashSet<String>,
}

impl GuestList {
	/// Device `fingerprint`, named `name`, joins the running game under `policy`; a guest that
	/// nobody chose a permission for gets `permission`.
	pub(crate) fn admit(
		&mut self,
		policy: GuestJoin,
		fingerprint: &str,
		name: &str,
		permission: GuestPermission,
		now: SystemTime,
	) -> Admission {
		self.waiting.retain(|waiting| !waiting.answer.is_closed());
		if policy == GuestJoin::Off {
			return Admission::Join {
				id: self.next_id(),
				permission: None,
			};
		}
		if self.blocked.contains(fingerprint) {
			return Admission::Refused(refusal::REVOKED);
		}
		if let Some(place) = self.places.iter().find(|place| place.fingerprint == fingerprint) {
			return Admission::Join {
				id: place.id,
				permission: Some(place.permission),
			};
		}
		// A device that asks again replaces its own question.
		let asked_before = self
			.waiting
			.iter()
			.position(|waiting| waiting.fingerprint == fingerprint);
		let asked_before = asked_before.map(|index| self.waiting.remove(index));
		if self.places.len() + self.waiting.len() >= MAX_GUESTS {
			return Admission::Refused(refusal::FULL);
		}
		let id = asked_before
			.as_ref()
			.map_or_else(|| self.next_id(), |waiting| waiting.id);
		if policy == GuestJoin::Allow {
			self.places.push(Place {
				id,
				fingerprint: fingerprint.to_string(),
				name: name.to_string(),
				permission,
				since: now,
				expires: None,
			});
			return Admission::Join {
				id,
				permission: Some(permission),
			};
		}
		let (answer, answered) = oneshot::channel();
		self.waiting.push(Waiting {
			id,
			fingerprint: fingerprint.to_string(),
			name: name.to_string(),
			deadline: Instant::now() + ASK_FOR,
			answer,
		});
		Admission::Wait { id, answer: answered }
	}

	/// Whether the owner refuses device `fingerprint` until the game ends.
	pub(crate) fn is_blocked(&self, fingerprint: &str) -> bool {
		self.blocked.contains(fingerprint)
	}

	/// Nobody answered device `id` in time: it no longer waits. Whether it still waited.
	pub(crate) fn give_up(&mut self, id: u32) -> bool {
		let before = self.waiting.len();
		self.waiting.retain(|waiting| waiting.id != id);
		self.waiting.len() != before
	}

	/// Let waiting device `id` in, with `permission` for `seconds` (until the game ends without).
	pub(crate) fn approve(
		&mut self,
		id: u32,
		permission: GuestPermission,
		seconds: Option<u64>,
		now: SystemTime,
	) -> Result<&Place, ListError> {
		if seconds.is_some_and(|seconds| !SECONDS.contains(&seconds)) {
			return Err(ListError::Invalid("A guest's time is 300 to 604800 seconds."));
		}
		let index = self
			.waiting
			.iter()
			.position(|waiting| waiting.id == id)
			.ok_or(ListError::NotFound)?;
		let waiting = self.waiting.remove(index);
		self.places.push(Place {
			id,
			fingerprint: waiting.fingerprint,
			name: waiting.name,
			permission,
			since: now,
			expires: seconds.map(|seconds| now + Duration::from_secs(seconds)),
		});
		// A device that gave up already finds its place when it comes back.
		let _ = waiting.answer.send(Answer::LetIn);
		Ok(self.places.last().expect("just pushed"))
	}

	/// Refuse waiting device `id`.
	pub(crate) fn deny(&mut self, id: u32) -> Result<(), ListError> {
		let index = self
			.waiting
			.iter()
			.position(|waiting| waiting.id == id)
			.ok_or(ListError::NotFound)?;
		let _ = self.waiting.remove(index).answer.send(Answer::Refused(refusal::DENIED));
		Ok(())
	}

	/// End guest `id`'s place; its device may ask again.
	pub(crate) fn kick(&mut self, id: u32) -> Result<Place, ListError> {
		let index = self
			.places
			.iter()
			.position(|place| place.id == id)
			.ok_or(ListError::NotFound)?;
		Ok(self.places.remove(index))
	}

	/// End guest or waiting device `id`'s place or question, and refuse its device until the
	/// game ends. Returns the device's fingerprint.
	pub(crate) fn revoke(&mut self, id: u32) -> Result<String, ListError> {
		let fingerprint = if let Ok(place) = self.kick(id) {
			place.fingerprint
		} else {
			let index = self
				.waiting
				.iter()
				.position(|waiting| waiting.id == id)
				.ok_or(ListError::NotFound)?;
			let waiting = self.waiting.remove(index);
			let _ = waiting.answer.send(Answer::Refused(refusal::REVOKED));
			waiting.fingerprint
		};
		self.blocked.insert(fingerprint.clone());
		Ok(fingerprint)
	}

	/// Change what guest `id` may do. Returns its place.
	pub(crate) fn set_permission(&mut self, id: u32, permission: GuestPermission) -> Result<&Place, ListError> {
		let place = self
			.places
			.iter_mut()
			.find(|place| place.id == id)
			.ok_or(ListError::NotFound)?;
		place.permission = permission;
		Ok(place)
	}

	pub(crate) fn place(&self, id: u32) -> Option<&Place> {
		self.places.iter().find(|place| place.id == id)
	}

	pub(crate) fn places(&self) -> &[Place] {
		&self.places
	}

	/// The devices that wait for an answer, and how long each still waits.
	pub(crate) fn waiting(&self) -> Vec<WaitingView> {
		let now = Instant::now();
		self.waiting
			.iter()
			.filter(|waiting| !waiting.answer.is_closed())
			.map(|waiting| WaitingView {
				id: waiting.id,
				name: waiting.name.clone(),
				seconds_left: waiting.deadline.saturating_duration_since(now).as_secs(),
			})
			.collect()
	}

	/// End the places whose time ended at `now`, and return them.
	pub(crate) fn expire(&mut self, now: SystemTime) -> Vec<Place> {
		let (ended, kept) = std::mem::take(&mut self.places)
			.into_iter()
			.partition(|place| place.expires.is_some_and(|expires| expires <= now));
		self.places = kept;
		ended
	}

	/// The game ended: every waiting device is told, and the list empties. Returns the
	/// fingerprints of the guests that had a place.
	pub(crate) fn end_game(&mut self) -> Vec<String> {
		for waiting in self.waiting.drain(..) {
			let _ = waiting.answer.send(Answer::Refused(refusal::GAME_ENDED_FIRST));
		}
		self.blocked.clear();
		self.places.drain(..).map(|place| place.fingerprint).collect()
	}

	pub(crate) fn next_id(&mut self) -> u32 {
		self.last_id = self.last_id.wrapping_add(1).max(1);
		self.last_id
	}
}

/// Seconds since the Unix epoch.
pub(crate) fn unix_seconds(time: SystemTime) -> u64 {
	time.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
	use super::*;

	const DEFAULT: GuestPermission = GuestPermission::Controller;

	fn admit(list: &mut GuestList, policy: GuestJoin, fingerprint: &str) -> Admission {
		list.admit(policy, fingerprint, fingerprint, DEFAULT, SystemTime::now())
	}

	#[test]
	fn off_joins_with_the_devices_own_permissions_and_no_place() {
		let mut list = GuestList::default();
		let Admission::Join { id, permission } = admit(&mut list, GuestJoin::Off, "a") else {
			panic!("off joins");
		};
		assert_eq!((id, permission), (1, None));
		assert!(list.places().is_empty());
		let Admission::Join { id, .. } = admit(&mut list, GuestJoin::Off, "a") else {
			panic!("off joins");
		};
		assert_eq!(id, 2);
	}

	#[test]
	fn allow_gives_a_place_that_holds_its_number() {
		let mut list = GuestList::default();
		let Admission::Join { id, permission } = admit(&mut list, GuestJoin::Allow, "a") else {
			panic!("allow joins");
		};
		assert_eq!(permission, Some(DEFAULT));
		// The device comes back: the same number, without a question, also under ask.
		let Admission::Join { id: again, .. } = admit(&mut list, GuestJoin::Ask, "a") else {
			panic!("a place lets in");
		};
		assert_eq!(again, id);
		assert_eq!(list.places().len(), 1);
	}

	#[test]
	fn ask_waits_for_the_answer() {
		let mut list = GuestList::default();
		let Admission::Wait { id, mut answer } = admit(&mut list, GuestJoin::Ask, "a") else {
			panic!("ask waits");
		};
		assert_eq!(list.waiting().len(), 1);
		assert!(list.waiting()[0].seconds_left > 40);
		let place = list
			.approve(id, GuestPermission::View, Some(3600), SystemTime::now())
			.unwrap();
		assert_eq!((place.id, place.permission), (id, GuestPermission::View));
		assert!(place.expires.is_some());
		assert_eq!(answer.try_recv().unwrap(), Answer::LetIn);
		assert!(list.waiting().is_empty());
		assert!(matches!(
			admit(&mut list, GuestJoin::Ask, "a"),
			Admission::Join {
				permission: Some(GuestPermission::View),
				..
			}
		));
	}

	#[test]
	fn a_denied_or_unanswered_join_leaves_no_place() {
		let mut list = GuestList::default();
		let Admission::Wait { id, mut answer } = admit(&mut list, GuestJoin::Ask, "a") else {
			panic!("ask waits");
		};
		list.deny(id).unwrap();
		assert_eq!(answer.try_recv().unwrap(), Answer::Refused(refusal::DENIED));
		assert_eq!(list.deny(id), Err(ListError::NotFound));
		let Admission::Wait { id, .. } = admit(&mut list, GuestJoin::Ask, "a") else {
			panic!("ask waits");
		};
		assert!(list.give_up(id));
		assert!(!list.give_up(id));
		assert!(list.places().is_empty() && list.waiting().is_empty());
	}

	#[test]
	fn a_device_that_asks_again_keeps_its_number_and_one_question() {
		let mut list = GuestList::default();
		let Admission::Wait { id, answer: _first } = admit(&mut list, GuestJoin::Ask, "a") else {
			panic!("ask waits");
		};
		let Admission::Wait {
			id: again,
			answer: _second,
		} = admit(&mut list, GuestJoin::Ask, "a")
		else {
			panic!("ask waits");
		};
		assert_eq!(again, id);
		assert_eq!(list.waiting().len(), 1);
		// A device that stopped waiting (its request closed) leaves no question.
		drop(_second);
		assert!(list.waiting().is_empty());
	}

	#[test]
	fn the_game_takes_four_guests() {
		let mut list = GuestList::default();
		let _waits = (0..2)
			.map(|n| admit(&mut list, GuestJoin::Ask, &format!("w{n}")))
			.collect::<Vec<_>>();
		for n in 0..2 {
			assert!(matches!(
				admit(&mut list, GuestJoin::Allow, &format!("p{n}")),
				Admission::Join { .. }
			));
		}
		assert!(matches!(
			admit(&mut list, GuestJoin::Allow, "late"),
			Admission::Refused(refusal::FULL)
		));
		// A guest with a place still comes back.
		assert!(matches!(
			admit(&mut list, GuestJoin::Allow, "p0"),
			Admission::Join { .. }
		));
		// Off has no guests to count.
		assert!(matches!(
			admit(&mut list, GuestJoin::Off, "late"),
			Admission::Join { permission: None, .. }
		));
	}

	#[test]
	fn a_kicked_guest_asks_again_and_a_revoked_one_cannot() {
		let mut list = GuestList::default();
		let Admission::Join { id, .. } = admit(&mut list, GuestJoin::Allow, "a") else {
			panic!("allow joins");
		};
		assert_eq!(list.kick(id).unwrap().fingerprint, "a");
		assert_eq!(list.kick(id), Err(ListError::NotFound));
		assert!(matches!(admit(&mut list, GuestJoin::Ask, "a"), Admission::Wait { .. }));
		let Admission::Wait { id, mut answer } = admit(&mut list, GuestJoin::Ask, "a") else {
			panic!("ask waits");
		};
		assert_eq!(list.revoke(id).unwrap(), "a");
		assert_eq!(answer.try_recv().unwrap(), Answer::Refused(refusal::REVOKED));
		assert!(matches!(
			admit(&mut list, GuestJoin::Allow, "a"),
			Admission::Refused(refusal::REVOKED)
		));
		assert!(list.is_blocked("a"));
		// Until the game ends.
		assert!(list.end_game().is_empty());
		assert!(matches!(
			admit(&mut list, GuestJoin::Allow, "a"),
			Admission::Join { .. }
		));
	}

	#[test]
	fn a_place_ends_with_its_time() {
		let mut list = GuestList::default();
		let start = SystemTime::now();
		let Admission::Wait { id, .. } = admit(&mut list, GuestJoin::Ask, "a") else {
			panic!("ask waits");
		};
		list.approve(id, DEFAULT, Some(300), start).unwrap();
		assert!(list.expire(start + Duration::from_secs(299)).is_empty());
		assert_eq!(list.expire(start + Duration::from_secs(300))[0].id, id);
		assert!(list.place(id).is_none());
		assert_eq!(
			list.approve(id, DEFAULT, Some(299), start).unwrap_err(),
			ListError::Invalid("A guest's time is 300 to 604800 seconds.")
		);
	}

	#[test]
	fn the_end_of_the_game_answers_who_waits() {
		let mut list = GuestList::default();
		let Admission::Wait { mut answer, .. } = admit(&mut list, GuestJoin::Ask, "w") else {
			panic!("ask waits");
		};
		admit(&mut list, GuestJoin::Allow, "p");
		assert_eq!(list.end_game(), vec!["p".to_string()]);
		assert_eq!(answer.try_recv().unwrap(), Answer::Refused(refusal::GAME_ENDED_FIRST));
		assert!(list.places().is_empty() && list.waiting().is_empty());
	}

	#[test]
	fn the_policy_and_permissions_read_as_nightjar_writes_them() {
		for permission in [
			GuestPermission::View,
			GuestPermission::Controller,
			GuestPermission::ControllerKeyboardMouse,
		] {
			assert_eq!(GuestPermission::parse(permission.as_str()), Some(permission));
		}
		assert_eq!(GuestPermission::parse("keyboard"), None);
		#[derive(serde::Deserialize)]
		struct Setting {
			guest_join: GuestJoin,
		}
		let read = |value: &str| toml::from_str::<Setting>(&format!("guest_join = \"{value}\"")).map(|s| s.guest_join);
		assert_eq!(read("ask").unwrap(), GuestJoin::Ask);
		assert_eq!(read("allow").unwrap().as_str(), "allow");
		assert!(read("yes").is_err());
		assert_eq!(GuestJoin::default(), GuestJoin::Off);
	}
}
