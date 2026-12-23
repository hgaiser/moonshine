//! Input that survives packet loss (`rlInputRepeat=1`, control message 0x5554).
//!
//! A client's clicks, keys and buttons ("transitions") are numbered for each ENet channel. Each
//! arrives twice: as a reliable control message, and in the direct datagrams the client sends
//! beside ENet, which repeat every transition the host has not confirmed. Whichever comes first
//! counts. Stick and pointer positions ("states") come in the datagrams, with the count of
//! transitions before them, so that an old position never undoes a newer release. Relative mouse
//! motion comes as a running total.
//!
//! A direct datagram shares the control port with ENet and starts with a magic no ENet peer has:
//! the magic `0F FE 49 4E`, version 1, flags (bit 1: this format), two zero bytes, the session
//! tag (8 bytes), its number (u32) and a GCM tag, then the ciphertext. Its key and its session
//! tag come from the launch key. Numbers are little-endian.
//!
//! The plaintext is the count of transitions (u8), then the transitions, then the states. An
//! entry is its length without this byte, the channel, a u32 (a transition's number from 1, or
//! the transitions before a state), a flag byte (bit 0: the mouse total follows as two i32; bits
//! 1 to 7: a state's report, the same in each repeat of it), and the stock input packet.
//!
//! The control message is version 1 and a kind: 1 is a transition's entry, from the client; 2 is
//! two zero bytes and the number of the last datagram the host took completely, to the client.

use std::time::{Duration, Instant};

use aes::Aes128;
use aes::cipher::{Array, BlockCipherEncrypt, KeyInit as _};
use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce, Tag};

/// The control message with a transition or a confirmation.
pub const INPUT_REPEAT_MESSAGE: u16 = 0x5554;

/// `InputRepeatVersion` in `/serverinfo`.
pub const INPUT_REPEAT_VERSION: u8 = 1;

/// The magic every direct datagram starts with.
const MAGIC: [u8; 4] = [0x0F, 0xFE, 0x49, 0x4E];
const VERSION: u8 = 1;
/// The datagram's flags: its plaintext has the format above. The only kind the host offers.
const FLAG_REPEAT: u8 = 1 << 1;
/// The part before the GCM tag, which the tag covers too.
const CLEAR_BYTES: usize = 20;
const HEADER_BYTES: usize = CLEAR_BYTES + 16;
const MAX_PLAINTEXT_BYTES: usize = 1024;

/// ENet channels a client may use.
const CHANNELS: usize = 0x30;
/// The longest state whose repeats are recognized.
const MAX_STATE_BYTES: usize = 48;
/// The most moves one mouse total becomes: one that is further ahead is not a hand's.
const MAX_MOVES: usize = 8;

const KIND_TRANSITION: u8 = 1;
const KIND_CONFIRMATION: u8 = 2;

/// How long the confirmation of repeats and states waits for the next datagram's.
const CONFIRM_DELAY: Duration = Duration::from_millis(4);

/// Whether a datagram on the control port is direct input rather than ENet's.
pub fn is_direct_input(datagram: &[u8]) -> bool {
	datagram.starts_with(&MAGIC)
}

/// The keys of one launch key.
struct Keys {
	launch_key: Vec<u8>,
	cipher: Aes128Gcm,
	session_tag: [u8; 8],
}

impl Keys {
	fn derive(launch_key: &[u8]) -> Option<Self> {
		let launch: [u8; 16] = launch_key.try_into().ok()?;
		let aes = Aes128::new(&Array::from(launch));
		let block = |label: [u8; 16]| {
			let mut block = Array::from(label);
			aes.encrypt_block(&mut block);
			<[u8; 16]>::from(block)
		};
		let key = block(*b"RLDINPUT-KEY-v1\0");
		let tag = block(*b"RLDINPUT-TAG-v1\0");
		Some(Self {
			launch_key: launch_key.to_vec(),
			cipher: Aes128Gcm::new_from_slice(&key).ok()?,
			session_tag: tag[..8].try_into().expect("eight bytes"),
		})
	}

	/// The number of a well-formed datagram of this session.
	fn number(&self, datagram: &[u8]) -> Option<u32> {
		let size = datagram.len().checked_sub(HEADER_BYTES)?;
		if !(1..=MAX_PLAINTEXT_BYTES).contains(&size)
			|| !is_direct_input(datagram)
			|| datagram[4..8] != [VERSION, FLAG_REPEAT, 0, 0]
			|| datagram[8..16] != self.session_tag
		{
			return None;
		}
		Some(u32_at(datagram, 16))
	}

	/// The plaintext of a datagram that [`Self::number`] took, when its tag verifies.
	fn open(&self, datagram: &[u8]) -> Option<Vec<u8>> {
		let mut nonce = [0u8; 12];
		nonce[..2].copy_from_slice(&MAGIC[2..]);
		nonce[2..4].copy_from_slice(&datagram[4..6]);
		nonce[4..8].copy_from_slice(&datagram[16..20]);
		let mut plaintext = datagram[HEADER_BYTES..].to_vec();
		self.cipher
			.decrypt_in_place_detached(
				Nonce::from_slice(&nonce),
				&datagram[..CLEAR_BYTES],
				&mut plaintext,
				Tag::from_slice(&datagram[CLEAR_BYTES..HEADER_BYTES]),
			)
			.ok()?;
		Some(plaintext)
	}
}

/// The datagram numbers seen under one launch key: the highest, and which of the 64 up to it.
#[derive(Default)]
struct Seen {
	highest: u32,
	/// Bit n: `highest - n` was seen, or is refused.
	recent: u64,
}

impl Seen {
	fn is_new(&self, number: u32) -> bool {
		if number > self.highest {
			return true;
		}
		let age = self.highest - number;
		number != 0 && age < 64 && self.recent & (1 << age) == 0
	}

	fn note(&mut self, number: u32) {
		if number > self.highest {
			let ahead = number - self.highest;
			self.recent = self.recent.checked_shl(ahead).unwrap_or(0) | 1;
			self.highest = number;
		} else if self.highest - number < 64 {
			self.recent |= 1 << (self.highest - number);
		}
	}

	/// Refuse everything up to the highest number.
	fn close(&mut self) {
		self.recent = u64::MAX;
	}
}

/// A transition or a state.
struct Entry<'a> {
	channel: usize,
	number: u32,
	report: u8,
	total: Option<[i32; 2]>,
	/// The input packet; empty for a state that is the mouse total alone.
	packet: &'a [u8],
}

impl<'a> Entry<'a> {
	/// Takes the first entry off `bytes`; `None` when it is malformed.
	fn take(bytes: &mut &'a [u8], transition: bool) -> Option<Self> {
		let (&length, rest) = bytes.split_first()?;
		let (entry, rest) = rest.split_at_checked(usize::from(length))?;
		let (fields, mut packet) = entry.split_at_checked(6)?;
		*bytes = rest;
		let total = if fields[5] & 1 != 0 {
			let (total, after) = packet.split_at_checked(8)?;
			packet = after;
			Some([u32_at(total, 0) as i32, u32_at(total, 4) as i32])
		} else {
			None
		};
		let entry = Self {
			channel: usize::from(fields[0]),
			number: u32_at(fields, 1),
			report: fields[5] >> 1,
			total,
			packet,
		};
		let valid = if transition {
			entry.number != 0 && entry.report == 0 && !packet.is_empty()
		} else {
			total.is_some() || !packet.is_empty()
		};
		(valid && entry.channel < CHANNELS).then_some(entry)
	}
}

/// What a state is the position of. A newer one of the same thing replaces it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Subject {
	Pointer,
	Pad(u8),
	/// A pad's motion sensor.
	Sensor(u8, u8),
	/// A finger on a pad's touchpad.
	Finger(u8, u8),
	Unknown,
}

impl Subject {
	fn of(packet: &[u8]) -> Self {
		// The stock packet: its length (u32, big-endian), its type, then its fields.
		let Some(fields) = packet.get(8..) else {
			return Self::Unknown;
		};
		match (u32_at(packet, 4), fields) {
			(0x0000_0005, _) => Self::Pointer,
			(0x0000_000C, [_, _, pad @ 0..16, 0, ..]) => Self::Pad(*pad),
			(0x5500_0006, [pad @ 0..16, kind @ (1 | 2), ..]) => Self::Sensor(*pad, *kind),
			(0x5500_0005, [pad @ 0..16, _, _, touchpad, finger, _, _, _, ..]) => {
				Self::Finger(*pad, (touchpad & 1) << 1 | (finger & 1))
			},
			_ => Self::Unknown,
		}
	}
}

/// How soon the client should hear what the host took.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Confirm {
	/// Only sensor readings came, which are not repeated.
	Never,
	Soon,
	Now,
}

/// What one control connection sent.
struct Connection {
	/// The transitions applied on each channel.
	applied: [u32; CHANNELS],
	/// The newest datagram.
	newest: u32,
	/// The newest datagram with a reading of each sensor.
	sensors: [[u32; 2]; 16],
	/// The last report applied of each other state.
	states: Vec<(Subject, u8, Vec<u8>)>,
	/// The mouse total applied.
	total: [i32; 2],
	/// The newest datagram taken completely, and the one the client was told.
	complete: u32,
	confirmed: u32,
	/// A transition was applied that no datagram's confirmation covers yet.
	unconfirmed: bool,
	/// When to confirm.
	confirm_at: Option<Instant>,
}

impl Default for Connection {
	fn default() -> Self {
		Self {
			applied: [0; CHANNELS],
			newest: 0,
			sensors: [[0; 2]; 16],
			states: Vec::new(),
			total: [0; 2],
			complete: 0,
			confirmed: 0,
			unconfirmed: false,
			confirm_at: None,
		}
	}
}

impl Connection {
	/// Takes the plaintext of the datagram `number` and adds what it brings to `events`. `None`,
	/// with nothing applied, when any of it is malformed.
	fn datagram(&mut self, number: u32, plaintext: &[u8], events: &mut Vec<Vec<u8>>) -> Option<Confirm> {
		let (&count, mut rest) = plaintext.split_first()?;
		let mut transitions = Vec::with_capacity(usize::from(count));
		for _ in 0..count {
			transitions.push(Entry::take(&mut rest, true)?);
		}
		let mut states = Vec::new();
		while !rest.is_empty() {
			states.push(Entry::take(&mut rest, false)?);
		}

		// Every datagram has all the states the client still repeats, so one that was overtaken
		// has no state worth applying. A sensor's reading is sent once, and has its own order.
		let newest = number > self.newest;
		self.newest = self.newest.max(number);
		let mut complete = true;
		for entry in &transitions {
			let applied = self.applied[entry.channel];
			if entry.number == applied.wrapping_add(1) {
				self.transition(entry, events);
			} else if entry.number > applied {
				// The client could not repeat one before it: that one comes over ENet.
				complete = false;
			}
		}

		let mut confirm = if transitions.is_empty() {
			Confirm::Never
		} else {
			Confirm::Soon
		};
		for entry in &states {
			let applied = self.applied[entry.channel];
			let subject = Subject::of(entry.packet);
			if let Subject::Sensor(pad, kind) = subject {
				let last = &mut self.sensors[usize::from(pad)][usize::from(kind - 1)];
				if number > *last && entry.number == applied {
					*last = number;
					push_packet(entry.packet, events);
				}
				continue;
			}
			confirm = confirm.max(Confirm::Soon);
			complete &= entry.number <= applied;
			if !newest || entry.number != applied {
				continue;
			}
			if let Some(total) = entry.total {
				self.move_to(total, events);
			}
			if !entry.packet.is_empty() && self.is_new_report(subject, entry) {
				push_packet(entry.packet, events);
			}
		}

		if complete && newest {
			self.complete = number;
		}
		if !transitions.is_empty() && std::mem::take(&mut self.unconfirmed) {
			confirm = Confirm::Now;
		}
		Some(confirm)
	}

	/// Takes the control message with a transition, unless a datagram brought it before. ENet
	/// leaves none out, so one further ahead means that the client did not number those between.
	fn message(&mut self, body: &[u8], events: &mut Vec<Vec<u8>>) -> Option<()> {
		let mut entry = body.strip_prefix(&[VERSION, KIND_TRANSITION])?;
		let entry = Entry::take(&mut entry, true)?;
		if entry.number > self.applied[entry.channel] {
			self.transition(&entry, events);
		}
		Some(())
	}

	fn transition(&mut self, entry: &Entry<'_>, events: &mut Vec<Vec<u8>>) {
		self.applied[entry.channel] = entry.number;
		self.unconfirmed = true;
		if let Some(total) = entry.total {
			self.move_to(total, events);
		}
		push_packet(entry.packet, events);
	}

	/// Moves the mouse by what its total gained.
	fn move_to(&mut self, total: [i32; 2], events: &mut Vec<Vec<u8>>) {
		let mut left = [0, 1].map(|axis| total[axis].wrapping_sub(self.total[axis]));
		self.total = total;
		for _ in 0..MAX_MOVES {
			if left == [0, 0] {
				break;
			}
			// The stock relative move, which has 16 bits for each axis.
			let mut event = vec![7, 0, 0, 0];
			for axis in &mut left {
				let step = (*axis).clamp(i32::from(i16::MIN), i32::from(i16::MAX));
				*axis -= step;
				event.extend((step as i16).to_be_bytes());
			}
			events.push(event);
		}
	}

	/// Whether a state's report was not applied yet; notes it. The packet is compared as well,
	/// since reports count to 127 and start again.
	fn is_new_report(&mut self, subject: Subject, entry: &Entry<'_>) -> bool {
		if entry.report == 0 || subject == Subject::Unknown || entry.packet.len() > MAX_STATE_BYTES {
			return true;
		}
		let Some((_, report, packet)) = self.states.iter_mut().find(|(known, ..)| *known == subject) else {
			self.states.push((subject, entry.report, entry.packet.to_vec()));
			return true;
		};
		if *report == entry.report && packet == entry.packet {
			return false;
		}
		*report = entry.report;
		packet.clear();
		packet.extend(entry.packet);
		true
	}
}

/// The repeated input of one client.
#[derive(Default)]
pub(crate) struct RepeatInput {
	keys: Option<Keys>,
	/// Lives as long as the launch key: the client's numbers go on over a new connection.
	seen: Seen,
	connection: Connection,
}

impl RepeatInput {
	/// The client connected anew: it counts its transitions from the start again. A datagram of
	/// the connection before that still arrives is dropped.
	pub fn connected(&mut self) {
		self.connection = Connection::default();
		self.seen.close();
	}

	/// Whether a direct datagram names the session of `launch_key`.
	pub fn is_from(&mut self, launch_key: &[u8], datagram: &[u8]) -> bool {
		if self.keys.as_ref().is_none_or(|keys| keys.launch_key != launch_key) {
			// The counts belong to the connection, whose messages may come before a datagram.
			self.keys = Keys::derive(launch_key);
			self.seen = Seen::default();
		}
		self.keys.as_ref().is_some_and(|keys| keys.number(datagram).is_some())
	}

	/// The input events a direct datagram brings, in order, each from its type on. None for a
	/// datagram that is not authentic or came before.
	pub fn datagram(&mut self, launch_key: &[u8], datagram: &[u8], now: Instant) -> Vec<Vec<u8>> {
		let mut events = Vec::new();
		if !self.is_from(launch_key, datagram) {
			return events;
		}
		let Some(keys) = self.keys.as_ref() else {
			return events;
		};
		let Some(number) = keys.number(datagram).filter(|number| self.seen.is_new(*number)) else {
			return events;
		};
		let Some(plaintext) = keys.open(datagram) else {
			tracing::debug!("Dropping a direct input datagram that does not verify.");
			return events;
		};
		self.seen.note(number);
		let connection = &mut self.connection;
		let at = match connection.datagram(number, &plaintext, &mut events) {
			None => {
				tracing::debug!("Dropping a malformed direct input datagram.");
				return events;
			},
			Some(Confirm::Never) => return events,
			Some(Confirm::Soon) => now + CONFIRM_DELAY,
			Some(Confirm::Now) => now,
		};
		connection.confirm_at = Some(connection.confirm_at.map_or(at, |due| due.min(at)));
		events
	}

	/// The input events the control message `body` brings.
	pub fn message(&mut self, body: &[u8]) -> Vec<Vec<u8>> {
		let mut events = Vec::new();
		if self.connection.message(body, &mut events).is_none() {
			tracing::debug!("Dropping a malformed input message of {} bytes.", body.len());
		}
		events
	}

	/// When [`Self::confirmation`] has something to say.
	pub fn confirm_at(&self) -> Option<Instant> {
		self.connection.confirm_at
	}

	/// The confirmation that is due, as the body of a control message.
	pub fn confirmation(&mut self, now: Instant) -> Option<Vec<u8>> {
		let connection = &mut self.connection;
		connection.confirm_at.take_if(|due| *due <= now)?;
		if connection.complete <= connection.confirmed {
			return None;
		}
		connection.confirmed = connection.complete;
		let mut body = vec![VERSION, KIND_CONFIRMATION, 0, 0];
		body.extend(connection.complete.to_le_bytes());
		Some(body)
	}
}

/// Adds a stock input packet without its length, which must be right.
fn push_packet(packet: &[u8], events: &mut Vec<Vec<u8>>) {
	match packet.split_first_chunk::<4>() {
		Some((length, event)) if u32::from_be_bytes(*length) as usize == event.len() => events.push(event.to_vec()),
		_ => tracing::debug!(
			"Dropping an input packet of {} bytes with a wrong length.",
			packet.len()
		),
	}
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
	u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The launch key of the fixtures.
	const LAUNCH_KEY: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

	/// What Nightjar's own sender wrote for a short scripted session: `m_*` are control messages,
	/// `d*` direct datagrams, each named by its number, and `n*` those of a second connection.
	///
	/// A presses (d1) and lets go (d2) of the key A, the mouse moves by 40000,-3 (d3), then
	/// clicks, with the pad's button byte at 9 and a gyro reading (d4). d5 repeats it all, d6 has
	/// the pad at 10, d7 a pad transition to 0. The host confirms d7. d8 has a gyro reading. Then
	/// a long text goes over ENet alone and a short one after it (d9).
	fn fixture(name: &str) -> Vec<u8> {
		let text = include_str!("repeat_input_fixtures.txt")
			.lines()
			.find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
			.unwrap_or_else(|| panic!("no fixture {name}"));
		(0..text.len())
			.step_by(2)
			.map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
			.collect()
	}

	struct Host {
		input: RepeatInput,
		now: Instant,
	}

	impl Host {
		fn new() -> Self {
			let mut input = RepeatInput::default();
			input.connected();
			Self {
				input,
				now: Instant::now(),
			}
		}

		/// Takes a fixture by the way it came, and names the events it brought.
		fn take(&mut self, name: &str) -> Vec<String> {
			let bytes = fixture(name);
			let events = if is_direct_input(&bytes) {
				self.input.datagram(&LAUNCH_KEY, &bytes, self.now)
			} else {
				self.input.message(&bytes)
			};
			events.iter().map(|event| describe(event)).collect()
		}

		/// The datagram confirmed `after` a moment.
		fn confirmed(&mut self, after: Duration) -> Option<u32> {
			let body = self.input.confirmation(self.now + after)?;
			assert_eq!(body.len(), 8);
			assert_eq!(body[..4], [1, 2, 0, 0]);
			Some(u32_at(&body, 4))
		}
	}

	fn describe(event: &[u8]) -> String {
		let fields = &event[4..];
		match u32_at(event, 0) {
			3 => format!("down {:x}", fields[1]),
			4 => format!("up {:x}", fields[1]),
			7 => format!(
				"move {},{}",
				i16::from_be_bytes([fields[0], fields[1]]),
				i16::from_be_bytes([fields[2], fields[3]])
			),
			8 => "click".to_string(),
			0xC => format!("pad {}", fields[8]),
			0x17 => format!("text {}", fields.len()),
			0x5500_0006 => format!("gyro {}", fields[4]),
			other => panic!("unexpected event {other:x}"),
		}
	}

	const NONE: [&str; 0] = [];

	#[test]
	fn each_transition_is_applied_once_by_whichever_way_is_first() {
		let mut host = Host::new();
		assert_eq!(host.take("m_key_down"), ["down 41"]);
		assert_eq!(host.take("d1"), NONE);
		assert_eq!(host.take("d2"), ["up 41"]);
		assert_eq!(host.take("m_key_up"), NONE);
		// The same datagram again is a replay.
		assert_eq!(host.take("d2"), NONE);
	}

	#[test]
	fn a_later_datagram_brings_what_lost_ones_had() {
		let mut host = Host::new();
		assert_eq!(
			host.take("d5"),
			["down 41", "up 41", "move 32767,-3", "move 7233,0", "click", "pad 9"]
		);
		// The gyro reading is sent once, in d4, and is still the newest.
		assert_eq!(host.take("d4"), ["gyro 1"]);
		assert_eq!(host.take("d6"), ["pad 10"]);
	}

	#[test]
	fn an_old_state_does_not_undo_a_transition() {
		let mut host = Host::new();
		host.take("d5");
		assert_eq!(host.take("m_pad"), ["pad 0"]);
		// d6 was sent before the transition.
		assert_eq!(host.take("d6"), NONE);
		assert_eq!(host.take("d7"), NONE);
	}

	#[test]
	fn a_repeated_state_and_mouse_total_are_applied_once() {
		let mut host = Host::new();
		assert_eq!(host.take("d3"), ["down 41", "up 41", "move 32767,-3", "move 7233,0"]);
		assert_eq!(host.take("d4"), ["click", "gyro 1", "pad 9"]);
		assert_eq!(host.take("d5"), NONE);
	}

	#[test]
	fn a_gap_waits_for_the_control_message() {
		let mut host = Host::new();
		host.take("d7");
		assert_eq!(host.confirmed(Duration::ZERO), Some(7));
		assert_eq!(host.take("d9"), NONE);
		assert_eq!(host.confirmed(Duration::from_secs(1)), None);
		assert_eq!(host.take("m_text"), ["text 60"]);
		assert_eq!(host.take("m_text2"), ["text 1"]);
	}

	#[test]
	fn the_confirmation_names_the_newest_datagram() {
		let mut host = Host::new();
		host.take("d2");
		// New transitions are confirmed at once, repeats a little later.
		assert_eq!(host.confirmed(Duration::ZERO), Some(2));
		host.take("d3");
		assert_eq!(host.confirmed(Duration::ZERO), None);
		assert_eq!(host.confirmed(CONFIRM_DELAY), Some(3));
		host.take("d7");
		assert_eq!(host.confirmed(Duration::ZERO), Some(7));
		// A sensor's reading alone needs none.
		assert_eq!(host.take("d8"), ["gyro 2"]);
		assert_eq!(host.input.confirm_at(), None);

		let mut other = Host::new();
		other.input.connection.complete = 8;
		other.input.connection.confirm_at = Some(other.now);
		assert_eq!(other.input.confirmation(other.now), Some(fixture("confirmed8")));
	}

	#[test]
	fn a_new_connection_counts_from_the_start() {
		let mut host = Host::new();
		host.take("d5");
		host.input.connected();
		// Datagrams of the first connection, new or not.
		assert_eq!(host.take("d5"), NONE);
		assert_eq!(host.take("d4"), NONE);
		assert_eq!(host.take("n10"), ["down 42"]);
		assert_eq!(host.take("n_key_down"), NONE);
	}

	#[test]
	fn only_authentic_datagrams_count() {
		let mut host = Host::new();
		let whole = fixture("d5");
		for at in [5, 10, 17, 25, whole.len() - 1] {
			let mut changed = whole.clone();
			changed[at] ^= 1;
			assert!(host.input.datagram(&LAUNCH_KEY, &changed, host.now).is_empty(), "{at}");
		}
		for length in 0..whole.len() {
			assert!(host.input.datagram(&LAUNCH_KEY, &whole[..length], host.now).is_empty());
		}
		assert!(!host.input.is_from(&[9; 16], &whole));
		assert_eq!(host.take("d5").len(), 6);
	}

	#[test]
	fn a_malformed_body_changes_nothing() {
		let mut connection = Connection::default();
		let mut events = Vec::new();
		// A valid transition, then a state cut short.
		let mut body = vec![1];
		body.extend(&fixture("m_key_down")[2..]);
		body.extend([20, 2, 0]);
		assert_eq!(connection.datagram(1, &body, &mut events), None);
		assert!(events.is_empty());
		assert_eq!(connection.applied, [0; CHANNELS]);
		// A channel past the last, a transition numbered 0.
		for (at, value) in [(3, 0x30), (4, 0)] {
			let mut message = fixture("m_key_down");
			message[at] = value;
			assert_eq!(connection.message(&message, &mut events), None);
		}
		assert!(events.is_empty());
	}
}
