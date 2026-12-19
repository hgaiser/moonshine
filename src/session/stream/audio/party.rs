//! Couch Party Audio: each device that streams hears the game and the voices of the other devices'
//! microphones, in a mix of its own (`[stream.audio] party_audio`).
//!
//! Every device that streams is a member with a slot: a guest has its number in the guest list,
//! the owner [`OWNER_SLOT`]. Each microphone packet is decoded once and queued for every other
//! member. Each member's audio encoder then mixes its frame: the game at the member's game gain,
//! lowered while another member speaks when the member turned ducking on, and the voices of the
//! other members at the member's voice gain and its gain and pan for each of them. A member never
//! hears its own voice.
//!
//! Control message 0x554C, little-endian, 24 bytes: version u8 (1), opcode u8 (1 own mix, 2 a
//! slot's mix, 3 the PC's speakers, 4 the host's state), flags u16 (1 muted, 2 ducking, 4 PC
//! speakers, 8 party active), revision u32, game gain u16 (Q15, at most 1.0), voice gain u16
//! (Q15, up to about 2.0), duck depth u16 (Q15, 8192 to 32768), pan i16 (-32767 to 32767), slot
//! u32, slot count u8 and 3 reserved bytes; the state has 12 bytes after it for each slot (slot
//! u32, flags u16: 1 muted for me, 2 speaking, 4 self, 8 owner, 16 microphone active; gain u16,
//! pan i16, 2 reserved). The host answers each command with its state, and sends the state when
//! it changes.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use super::microphone::MICROPHONE_RATE;

/// The control message type.
pub const MESSAGE: u16 = 0x554C;
/// `PartyAudioVersion` in serverinfo, and the frame version.
pub const VERSION: u8 = 1;
/// The owner's slot. Guests are numbered from 1.
pub const OWNER_SLOT: u32 = 0x8000_0000;

const UNITY: u16 = 32_768;
const DUCK_OFF: u16 = 32_768;
const MIN_DUCK: u16 = 8_192;
const DUCK_SUBTLE: u16 = 16_422;
const DUCK_CLEAR: u16 = 8_231;
const MAX_PAN: i16 = 32_767;
const HEADER: usize = 24;
const SLOT_BYTES: usize = 12;
/// The most slots in one state frame.
const MAX_SLOTS: usize = 8;

const OP_OWN_MIX: u8 = 1;
const OP_SLOT: u8 = 2;
const OP_HOST_OUTPUT: u8 = 3;
const OP_STATE: u8 = 4;

const FLAG_MUTED: u16 = 1;
const FLAG_DUCKING: u16 = 2;
const FLAG_HOST_MIRROR: u16 = 4;
const FLAG_ACTIVE: u16 = 8;
const KNOWN_FLAGS: u16 = 15;

const SLOT_MUTED: u16 = 1;
const SLOT_SPEAKING: u16 = 2;
const SLOT_SELF: u16 = 4;
const SLOT_OWNER: u16 = 8;
const SLOT_MIC: u16 = 16;

/// A voice plays once this much of it waits: packets come in bursts, the encoder takes it evenly.
const PREFILL: usize = (MICROPHONE_RATE / 1000 * 40) as usize;
/// The most of a voice that waits; older audio goes.
const MAX_QUEUE: usize = (MICROPHONE_RATE / 1000 * 160) as usize;
/// A voice louder than this (RMS) speaks.
const SPEAKING_RMS: f32 = 0.02;
/// How long a voice counts as speaking after its last loud packet.
const SPEAKING_HOLD: Duration = Duration::from_millis(400);
/// How long a microphone counts as active after its last packet.
const MIC_HOLD: Duration = Duration::from_secs(1);
/// The longest Opus packet: 120 ms.
const MAX_PACKET: usize = (MICROPHONE_RATE / 1000 * 120) as usize;

/// A member's own mix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnMix {
	pub game: u16,
	pub voice: u16,
	/// How far the game goes down while another member speaks, when `ducking` is on.
	pub duck: u16,
	pub ducking: bool,
	/// The member hears no voices.
	pub muted: bool,
}

impl Default for OwnMix {
	fn default() -> Self {
		Self {
			game: UNITY,
			voice: UNITY,
			duck: DUCK_OFF,
			ducking: false,
			muted: false,
		}
	}
}

/// How a member hears another member.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotMix {
	pub muted: bool,
	pub gain: u16,
	pub pan: i16,
}

impl Default for SlotMix {
	fn default() -> Self {
		Self {
			muted: false,
			gain: UNITY,
			pan: 0,
		}
	}
}

/// A client's 0x554C command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
	OwnMix(OwnMix),
	Slot {
		slot: u32,
		mix: SlotMix,
	},
	/// Play the session's sound on the PC's speakers too (the couch mirror), or stop.
	HostOutput(bool),
}

impl Command {
	/// A command frame, or `None` for one that is not valid.
	pub fn parse(body: &[u8]) -> Option<Self> {
		if body.len() < HEADER || body[0] != VERSION || body[20] != 0 {
			return None;
		}
		let u16_at = |at: usize| u16::from_le_bytes([body[at], body[at + 1]]);
		let flags = u16_at(2);
		let game = u16_at(8);
		let voice = u16_at(10);
		let duck = u16_at(12);
		let pan = i16::from_le_bytes([body[14], body[15]]);
		let slot = u32::from_le_bytes(body[16..20].try_into().expect("four bytes"));
		if flags & !KNOWN_FLAGS != 0 || game > UNITY || !(MIN_DUCK..=DUCK_OFF).contains(&duck) || pan < -MAX_PAN {
			return None;
		}
		match body[1] {
			OP_OWN_MIX => Some(Self::OwnMix(OwnMix {
				game,
				voice,
				duck: if flags & FLAG_DUCKING != 0 { duck } else { DUCK_OFF },
				ducking: flags & FLAG_DUCKING != 0,
				muted: flags & FLAG_MUTED != 0,
			})),
			OP_SLOT => Some(Self::Slot {
				slot,
				mix: SlotMix {
					muted: flags & FLAG_MUTED != 0,
					gain: voice,
					pan,
				},
			}),
			OP_HOST_OUTPUT => Some(Self::HostOutput(flags & FLAG_HOST_MIRROR != 0)),
			_ => None,
		}
	}
}

/// A voice that waits for a member.
#[derive(Default)]
struct Queue {
	samples: VecDeque<f32>,
	/// It plays: it filled up to [`PREFILL`] and did not run dry since.
	playing: bool,
}

/// A member's microphone.
struct Voice {
	decoder: opus::Decoder,
	last_sequence: Option<u32>,
	last_packet: Instant,
	speaking_until: Instant,
}

struct Member {
	slot: u32,
	/// The device's fingerprint; `None` for the owner, whose device may change.
	fingerprint: Option<String>,
	/// It has an audio stream, so it hears the party.
	listens: bool,
	mix: OwnMix,
	overrides: HashMap<u32, SlotMix>,
	/// The other members' voices, by slot.
	queues: HashMap<u32, Queue>,
	/// The game gain of the last frame, for a smooth change.
	game_gain: f32,
	voice: Option<Voice>,
}

impl Member {
	fn speaking(&self, now: Instant) -> bool {
		self.voice.as_ref().is_some_and(|voice| now < voice.speaking_until)
	}

	fn mic_active(&self, now: Instant) -> bool {
		self.voice
			.as_ref()
			.is_some_and(|voice| now.duration_since(voice.last_packet) < MIC_HOLD)
	}
}

#[derive(Default)]
struct State {
	revision: u32,
	members: Vec<Member>,
	/// The microphones' numbers, by slot.
	microphones: HashMap<u64, u32>,
	/// The speaking and microphone flags the members were last told, to tell them of a change.
	told: Vec<(u32, bool, bool)>,
}

impl State {
	fn member(&mut self, slot: u32) -> Option<&mut Member> {
		self.members.iter_mut().find(|member| member.slot == slot)
	}

	/// The speaking and microphone flags, when they changed since the members were told.
	fn flags_changed(&mut self, now: Instant) -> bool {
		let flags: Vec<(u32, bool, bool)> = self
			.members
			.iter()
			.map(|member| (member.slot, member.speaking(now), member.mic_active(now)))
			.collect();
		if flags == self.told {
			return false;
		}
		self.told = flags;
		true
	}
}

/// The session's party.
#[derive(Clone)]
pub(crate) struct Party {
	state: Arc<Mutex<State>>,
	/// The session's sound on the PC's speakers.
	mirror: Arc<super::couch_mirror::CouchMirror>,
	/// Counts the changes members are told of.
	changes: Arc<watch::Sender<u64>>,
}

impl Default for Party {
	fn default() -> Self {
		Self {
			state: Arc::default(),
			mirror: Arc::default(),
			changes: Arc::new(watch::channel(0).0),
		}
	}
}

impl Party {
	/// A party whose owner may play the session's sound on the PC's speakers with `mirror`.
	pub fn with_mirror(mirror: super::couch_mirror::CouchMirror) -> Self {
		Self {
			mirror: Arc::new(mirror),
			..Self::default()
		}
	}

	/// Play the session's sound on the PC's speakers, or stop; only the owner may. Whether it
	/// changed.
	pub fn set_host_output(&self, slot: u32, on: bool) -> Result<bool, super::couch_mirror::Unavailable> {
		if slot != OWNER_SLOT {
			return Ok(false);
		}
		let changed = self.mirror.set(on)?;
		if changed {
			let mut state = self.lock();
			state.revision = state.revision.wrapping_add(1);
			drop(state);
			self.changed();
		}
		Ok(changed)
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, State> {
		self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
	}

	fn changed(&self) {
		self.changes.send_modify(|changes| *changes = changes.wrapping_add(1));
	}

	/// The changes, for a client that is told of them.
	pub fn changes(&self) -> watch::Receiver<u64> {
		self.changes.subscribe()
	}

	/// A member joins until the returned value is dropped. `listens`: it has an audio stream.
	pub fn join(&self, slot: u32, fingerprint: Option<String>, listens: bool) -> Membership {
		{
			let mut state = self.lock();
			state.members.retain(|member| member.slot != slot);
			state.members.push(Member {
				slot,
				fingerprint,
				listens,
				mix: OwnMix::default(),
				overrides: HashMap::new(),
				queues: HashMap::new(),
				game_gain: 1.0,
				voice: None,
			});
			// The members are told of the new one now.
			state.flags_changed(Instant::now());
		}
		self.changed();
		Membership {
			party: self.clone(),
			slot,
		}
	}

	fn leave(&self, slot: u32) {
		{
			let mut state = self.lock();
			state.members.retain(|member| member.slot != slot);
			state.microphones.retain(|_, member| *member != slot);
			for member in &mut state.members {
				member.queues.remove(&slot);
			}
			state.flags_changed(Instant::now());
		}
		self.changed();
	}

	/// Microphone `microphone` is the voice of the member in `slot`.
	pub fn attach_microphone(&self, microphone: u64, slot: u32) {
		self.lock().microphones.insert(microphone, slot);
	}

	/// An Opus packet of microphone `microphone`, numbered `sequence`.
	pub fn voice(&self, microphone: u64, sequence: u32, opus: &[u8]) {
		let now = Instant::now();
		let mut state = self.lock();
		let Some(slot) = state.microphones.get(&microphone).copied() else {
			return;
		};
		let Some(member) = state.member(slot) else {
			return;
		};
		if member.voice.is_none() {
			match opus::Decoder::new(MICROPHONE_RATE, opus::Channels::Mono) {
				Ok(decoder) => {
					member.voice = Some(Voice {
						decoder,
						last_sequence: None,
						last_packet: now,
						speaking_until: now,
					})
				},
				Err(e) => {
					tracing::warn!("Failed to make a voice decoder: {e}");
					return;
				},
			}
		}
		let voice = member.voice.as_mut().expect("made above");
		// A packet that comes after a newer one is too late to play.
		if voice
			.last_sequence
			.is_some_and(|last| (sequence.wrapping_sub(last) as i32) <= 0)
		{
			return;
		}
		voice.last_sequence = Some(sequence);
		voice.last_packet = now;
		let mut pcm = vec![0f32; MAX_PACKET];
		let Ok(decoded) = voice.decoder.decode_float(opus, &mut pcm, false) else {
			return;
		};
		pcm.truncate(decoded);
		if rms(&pcm) > SPEAKING_RMS {
			voice.speaking_until = now + SPEAKING_HOLD;
		}
		for listener in state
			.members
			.iter_mut()
			.filter(|other| other.listens && other.slot != slot)
		{
			let queue = listener.queues.entry(slot).or_default();
			queue.samples.extend(&pcm);
			let excess = queue.samples.len().saturating_sub(MAX_QUEUE);
			queue.samples.drain(..excess);
		}
		let flags_changed = state.flags_changed(now);
		drop(state);
		if flags_changed {
			self.changed();
		}
	}

	/// Mix the party into a frame of member `slot`'s stream: interleaved samples in `channels`
	/// channels, the first two front left and right.
	pub fn mix(&self, slot: u32, buf: &mut [f32], channels: usize) {
		let now = Instant::now();
		let mut state = self.lock();
		let speakers: Vec<u32> = state
			.members
			.iter()
			.filter(|member| member.slot != slot && member.speaking(now))
			.map(|member| member.slot)
			.collect();
		let flags_changed = state.flags_changed(now);
		if let Some(member) = state.member(slot) {
			mix_member(member, &speakers, buf, channels.max(1));
		}
		drop(state);
		if flags_changed {
			self.changed();
		}
	}

	/// Apply member `slot`'s command. Returns whether it changed anything.
	pub fn apply(&self, slot: u32, command: Command) -> bool {
		let changed = {
			let mut state = self.lock();
			let others: Vec<u32> = state.members.iter().map(|member| member.slot).collect();
			let Some(member) = state.member(slot) else {
				return false;
			};
			let changed = match command {
				Command::OwnMix(mix) => std::mem::replace(&mut member.mix, mix) != mix,
				Command::Slot { slot: target, mix } if target != slot && target != 0 && others.contains(&target) => {
					member.overrides.insert(target, mix) != Some(mix)
				},
				Command::Slot { .. } => false,
				Command::HostOutput(on) => {
					drop(state);
					return match self.set_host_output(slot, on) {
						Ok(changed) => changed,
						Err(reason) => {
							tracing::info!("The PC's speakers cannot play the session's sound: {}", reason.0);
							false
						},
					};
				},
			};
			if changed {
				state.revision = state.revision.wrapping_add(1);
			}
			changed
		};
		if changed {
			self.changed();
		}
		changed
	}

	/// The state frame for member `slot`, or `None` when it is not a member.
	pub fn state_frame(&self, slot: u32) -> Option<Vec<u8>> {
		let now = Instant::now();
		let state = self.lock();
		let member = state.members.iter().find(|member| member.slot == slot)?;
		let mut flags = FLAG_ACTIVE;
		if member.mix.muted {
			flags |= FLAG_MUTED;
		}
		if member.mix.ducking {
			flags |= FLAG_DUCKING;
		}
		if self.mirror.endpoint().is_some() {
			flags |= FLAG_HOST_MIRROR;
		}
		let slots: Vec<&Member> = state.members.iter().take(MAX_SLOTS).collect();
		let mut frame = Vec::with_capacity(HEADER + slots.len() * SLOT_BYTES);
		frame.extend([VERSION, OP_STATE]);
		frame.extend(flags.to_le_bytes());
		frame.extend(state.revision.to_le_bytes());
		frame.extend(member.mix.game.to_le_bytes());
		frame.extend(member.mix.voice.to_le_bytes());
		frame.extend(member.mix.duck.to_le_bytes());
		frame.extend(0i16.to_le_bytes());
		frame.extend(slot.to_le_bytes());
		frame.extend([slots.len() as u8, 0, 0, 0]);
		for other in slots {
			let mix = member.overrides.get(&other.slot).copied().unwrap_or_default();
			let mut flags = 0;
			if mix.muted && other.slot != slot {
				flags |= SLOT_MUTED;
			}
			if other.speaking(now) {
				flags |= SLOT_SPEAKING;
			}
			if other.slot == slot {
				flags |= SLOT_SELF;
			}
			if other.slot == OWNER_SLOT {
				flags |= SLOT_OWNER;
			}
			if other.mic_active(now) {
				flags |= SLOT_MIC;
			}
			frame.extend(other.slot.to_le_bytes());
			frame.extend(flags.to_le_bytes());
			frame.extend(mix.gain.to_le_bytes());
			frame.extend(mix.pan.to_le_bytes());
			frame.extend([0, 0]);
		}
		Some(frame)
	}

	/// The native API's state for member `slot` (`None`: the caller is not a member), with the
	/// devices' names from `name` (`None` for the owner).
	pub fn json(&self, slot: Option<u32>, name: impl Fn(Option<&str>) -> String) -> serde_json::Value {
		let now = Instant::now();
		let state = self.lock();
		let Some(member) = slot.and_then(|slot| state.members.iter().find(|member| member.slot == slot)) else {
			return serde_json::json!({
				"revision": state.revision,
				"active": false,
				"reason": "no_session",
				"caller_slot_id": 0,
				"caller_is_owner": false,
				"host_output": self.mirror.json(),
				"own_mix": own_mix_json(&OwnMix::default()),
				"slots": [],
			});
		};
		let slots: Vec<serde_json::Value> = state
			.members
			.iter()
			.map(|other| {
				let mix = member.overrides.get(&other.slot).copied().unwrap_or_default();
				serde_json::json!({
					"slot_id": other.slot,
					"device_name": name(other.fingerprint.as_deref()),
					"is_owner": other.slot == OWNER_SLOT,
					"is_self": other.slot == member.slot,
					"mic_active": other.mic_active(now),
					"speaking": other.speaking(now),
					"muted_for_me": mix.muted && other.slot != member.slot,
					"volume_pct": gain_to_pct(mix.gain),
					"pan": pan_to_pct(mix.pan),
				})
			})
			.collect();
		serde_json::json!({
			"revision": state.revision,
			"active": true,
			"caller_slot_id": member.slot,
			"caller_is_owner": member.slot == OWNER_SLOT,
			"host_output": self.mirror.json(),
			"own_mix": own_mix_json(&member.mix),
			"slots": slots,
		})
	}

	/// Member `slot`'s own mix, to change with the native API.
	pub fn own_mix(&self, slot: u32) -> Option<OwnMix> {
		self.lock()
			.members
			.iter()
			.find(|member| member.slot == slot)
			.map(|member| member.mix)
	}

	/// How member `slot` hears member `other`.
	pub fn slot_mix(&self, slot: u32, other: u32) -> Option<SlotMix> {
		let state = self.lock();
		let member = state.members.iter().find(|member| member.slot == slot)?;
		state
			.members
			.iter()
			.any(|member| member.slot == other)
			.then(|| member.overrides.get(&other).copied().unwrap_or_default())
	}
}

/// A member of the party, until dropped.
pub(crate) struct Membership {
	party: Party,
	slot: u32,
}

impl Drop for Membership {
	fn drop(&mut self) {
		self.party.leave(self.slot);
	}
}

/// What the encoder of a member's stream needs to mix the party in.
#[derive(Clone)]
pub(crate) struct Listener {
	pub party: Party,
	pub slot: u32,
}

impl Listener {
	pub fn mix(&self, buf: &mut [f32], channels: usize) {
		self.party.mix(self.slot, buf, channels);
	}
}

fn mix_member(member: &mut Member, speakers: &[u32], buf: &mut [f32], channels: usize) {
	let frames = buf.len() / channels;
	if frames == 0 {
		return;
	}
	let mix = member.mix;
	let ducked = mix.ducking
		&& !mix.muted
		&& speakers.iter().any(|speaker| {
			!member
				.overrides
				.get(speaker)
				.is_some_and(|override_mix| override_mix.muted)
		});
	let mut target = f32::from(mix.game) / f32::from(UNITY);
	if ducked {
		target *= f32::from(mix.duck) / f32::from(UNITY);
	}
	// The game's gain moves to its target over the frame, so a change makes no click.
	let start = member.game_gain;
	if start != 1.0 || target != 1.0 {
		for (index, frame) in buf.chunks_exact_mut(channels).enumerate() {
			let gain = start + (target - start) * (index + 1) as f32 / frames as f32;
			for sample in frame {
				*sample *= gain;
			}
		}
	}
	member.game_gain = target;

	let mut mixed = false;
	for (slot, queue) in &mut member.queues {
		let slot_mix = member.overrides.get(slot).copied().unwrap_or_default();
		if mix.muted || slot_mix.muted {
			queue.samples.clear();
			queue.playing = false;
			continue;
		}
		if !queue.playing && queue.samples.len() >= PREFILL {
			queue.playing = true;
		}
		if !queue.playing {
			continue;
		}
		let gain = f32::from(mix.voice) / f32::from(UNITY) * f32::from(slot_mix.gain) / f32::from(UNITY);
		let pan = f32::from(slot_mix.pan) / f32::from(MAX_PAN);
		let (left, right) = (gain * (1.0 - pan).min(1.0), gain * (1.0 + pan).min(1.0));
		let take = frames.min(queue.samples.len());
		for (frame, sample) in buf.chunks_exact_mut(channels).zip(queue.samples.drain(..take)) {
			if channels == 1 {
				frame[0] += sample * gain;
			} else {
				frame[0] += sample * left;
				frame[1] += sample * right;
			}
		}
		if take < frames {
			// It ran dry: it waits to fill up again.
			queue.playing = false;
		}
		mixed = true;
	}
	if mixed {
		for sample in buf.iter_mut() {
			*sample = sample.clamp(-1.0, 1.0);
		}
	}
}

fn rms(samples: &[f32]) -> f32 {
	if samples.is_empty() {
		return 0.0;
	}
	(samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32).sqrt()
}

/// A Q15 gain as a percentage (100 is 1.0).
pub fn gain_to_pct(gain: u16) -> u16 {
	((u32::from(gain) * 100 + u32::from(UNITY / 2)) / u32::from(UNITY)).min(200) as u16
}

/// A percentage as a Q15 gain.
pub fn pct_to_gain(pct: u16) -> u16 {
	((u32::from(pct) * u32::from(UNITY) + 50) / 100).min(u32::from(u16::MAX)) as u16
}

/// A Q15 pan as a percentage (-100 left, 100 right).
pub fn pan_to_pct(pan: i16) -> i16 {
	let pan = i32::from(pan.clamp(-MAX_PAN, MAX_PAN));
	let half = i32::from(MAX_PAN) / 2;
	let pct = if pan >= 0 {
		(pan * 100 + half) / i32::from(MAX_PAN)
	} else {
		(pan * 100 - half) / i32::from(MAX_PAN)
	};
	pct.clamp(-100, 100) as i16
}

/// A percentage as a Q15 pan.
pub fn pct_to_pan(pct: i16) -> i16 {
	let pct = i32::from(pct.clamp(-100, 100));
	let pan = if pct >= 0 {
		(pct * i32::from(MAX_PAN) + 50) / 100
	} else {
		(pct * i32::from(MAX_PAN) - 50) / 100
	};
	pan.clamp(-i32::from(MAX_PAN), i32::from(MAX_PAN)) as i16
}

/// The native API's name for a ducking depth.
pub fn ducking_name(mix: &OwnMix) -> &'static str {
	match (mix.ducking, mix.duck) {
		(false, _) => "off",
		(true, duck) if duck >= 24_595 => "off",
		(true, duck) if duck >= 12_326 => "subtle",
		_ => "clear",
	}
}

/// The ducking depth of a native API name: `None` for one it does not know.
pub fn ducking_depth(name: &str) -> Option<Option<u16>> {
	match name {
		"off" => Some(None),
		"subtle" => Some(Some(DUCK_SUBTLE)),
		"clear" => Some(Some(DUCK_CLEAR)),
		_ => None,
	}
}

fn own_mix_json(mix: &OwnMix) -> serde_json::Value {
	serde_json::json!({
		"game_volume_pct": gain_to_pct(mix.game).min(100),
		"voice_volume_pct": gain_to_pct(mix.voice),
		"ducking": ducking_name(mix),
		"muted": mix.muted,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	fn command(opcode: u8, flags: u16, game: u16, voice: u16, duck: u16, pan: i16, slot: u32) -> Vec<u8> {
		let mut frame = vec![VERSION, opcode];
		frame.extend(flags.to_le_bytes());
		frame.extend(7u32.to_le_bytes());
		frame.extend(game.to_le_bytes());
		frame.extend(voice.to_le_bytes());
		frame.extend(duck.to_le_bytes());
		frame.extend(pan.to_le_bytes());
		frame.extend(slot.to_le_bytes());
		frame.extend([0; 4]);
		frame
	}

	#[test]
	fn commands_parse_and_bad_ones_do_not() {
		assert_eq!(
			Command::parse(&command(1, FLAG_DUCKING, 16_384, 65_535, DUCK_SUBTLE, 0, 0)),
			Some(Command::OwnMix(OwnMix {
				game: 16_384,
				voice: 65_535,
				duck: DUCK_SUBTLE,
				ducking: true,
				muted: false,
			}))
		);
		// Without ducking, the depth is off.
		assert!(matches!(
			Command::parse(&command(1, FLAG_MUTED, UNITY, UNITY, DUCK_CLEAR, 0, 0)),
			Some(Command::OwnMix(OwnMix {
				duck: DUCK_OFF,
				muted: true,
				..
			}))
		));
		assert_eq!(
			Command::parse(&command(2, FLAG_MUTED, UNITY, 1000, DUCK_OFF, -32_767, 3)),
			Some(Command::Slot {
				slot: 3,
				mix: SlotMix {
					muted: true,
					gain: 1000,
					pan: -32_767,
				},
			})
		);
		assert_eq!(
			Command::parse(&command(3, FLAG_HOST_MIRROR, UNITY, UNITY, DUCK_OFF, 0, 0)),
			Some(Command::HostOutput(true))
		);
		assert_eq!(
			Command::parse(&command(3, 0, UNITY, UNITY, DUCK_OFF, 0, 0)),
			Some(Command::HostOutput(false))
		);
		assert_eq!(Command::parse(&command(4, 0, UNITY, UNITY, DUCK_OFF, 0, 0)), None);
		assert_eq!(Command::parse(&command(1, 16, UNITY, UNITY, DUCK_OFF, 0, 0)), None);
		assert_eq!(Command::parse(&command(1, 0, UNITY + 1, UNITY, DUCK_OFF, 0, 0)), None);
		assert_eq!(Command::parse(&command(1, 0, UNITY, UNITY, MIN_DUCK - 1, 0, 0)), None);
		assert_eq!(
			Command::parse(&command(2, 0, UNITY, UNITY, DUCK_OFF, i16::MIN, 3)),
			None
		);
		assert_eq!(Command::parse(&command(1, 0, UNITY, UNITY, DUCK_OFF, 0, 0)[..23]), None);
	}

	#[test]
	fn percentages_round_trip() {
		assert_eq!(pct_to_gain(100), UNITY);
		assert_eq!(pct_to_gain(200), u16::MAX);
		assert_eq!(gain_to_pct(u16::MAX), 200);
		assert_eq!(gain_to_pct(pct_to_gain(37)), 37);
		assert_eq!(pct_to_pan(-100), -MAX_PAN);
		assert_eq!(pan_to_pct(pct_to_pan(-35)), -35);
		assert_eq!(pan_to_pct(pct_to_pan(50)), 50);
		let mut mix = OwnMix::default();
		assert_eq!(ducking_name(&mix), "off");
		mix.ducking = true;
		mix.duck = DUCK_SUBTLE;
		assert_eq!(ducking_name(&mix), "subtle");
		mix.duck = DUCK_CLEAR;
		assert_eq!(ducking_name(&mix), "clear");
	}

	/// A member with a voice that spoke just now, queued for the others.
	fn speak(party: &Party, slot: u32, samples: &[f32]) {
		let mut state = party.lock();
		let now = Instant::now();
		let member = state.member(slot).unwrap();
		member.voice = Some(Voice {
			decoder: opus::Decoder::new(MICROPHONE_RATE, opus::Channels::Mono).unwrap(),
			last_sequence: None,
			last_packet: now,
			speaking_until: now + SPEAKING_HOLD,
		});
		for listener in state.members.iter_mut().filter(|other| other.slot != slot) {
			listener.queues.entry(slot).or_default().samples.extend(samples);
		}
	}

	#[test]
	fn each_member_hears_the_others_in_its_own_mix() {
		let party = Party::default();
		let _owner = party.join(OWNER_SLOT, None, true);
		let _guest = party.join(1, Some("tv".into()), true);
		speak(&party, 1, &vec![0.5; PREFILL]);

		// The owner hears the guest, panned right, on the game.
		assert!(party.apply(
			OWNER_SLOT,
			Command::Slot {
				slot: 1,
				mix: SlotMix {
					muted: false,
					gain: UNITY,
					pan: MAX_PAN,
				},
			}
		));
		let mut frame = vec![0.1f32; 8];
		party.mix(OWNER_SLOT, &mut frame, 2);
		assert_eq!(frame[0], 0.1);
		assert!((frame[1] - 0.6).abs() < 1e-6);

		// The guest does not hear itself.
		let mut frame = vec![0.1f32; 8];
		party.mix(1, &mut frame, 2);
		assert_eq!(frame, vec![0.1f32; 8]);

		// A member that mutes the party hears only the game, at its game volume.
		party.apply(
			OWNER_SLOT,
			Command::OwnMix(OwnMix {
				game: UNITY / 2,
				muted: true,
				..OwnMix::default()
			}),
		);
		let mut frame = vec![0.4f32; 4];
		party.mix(OWNER_SLOT, &mut frame, 2); // The gain moves over this frame.
		let mut frame = vec![0.4f32; 4];
		party.mix(OWNER_SLOT, &mut frame, 2);
		assert_eq!(frame, vec![0.2f32; 4]);
	}

	#[test]
	fn the_game_ducks_while_another_member_speaks() {
		let party = Party::default();
		let _owner = party.join(OWNER_SLOT, None, true);
		let _guest = party.join(1, Some("tv".into()), true);
		party.apply(
			OWNER_SLOT,
			Command::OwnMix(OwnMix {
				duck: DUCK_OFF / 2,
				ducking: true,
				..OwnMix::default()
			}),
		);
		speak(&party, 1, &[]);
		for _ in 0..2 {
			let mut frame = vec![0.8f32; 4];
			party.mix(OWNER_SLOT, &mut frame, 2);
		}
		let mut frame = vec![0.8f32; 4];
		party.mix(OWNER_SLOT, &mut frame, 2);
		assert_eq!(frame, vec![0.4f32; 4]);
		// Not when the speaker is muted for it.
		party.apply(
			OWNER_SLOT,
			Command::Slot {
				slot: 1,
				mix: SlotMix {
					muted: true,
					..SlotMix::default()
				},
			},
		);
		party.mix(OWNER_SLOT, &mut [0.8f32; 4], 2);
		let mut frame = vec![0.8f32; 4];
		party.mix(OWNER_SLOT, &mut frame, 2);
		assert_eq!(frame, vec![0.8f32; 4]);
	}

	#[test]
	fn a_voice_waits_to_fill_up_and_waits_again_when_it_runs_dry() {
		let party = Party::default();
		let _owner = party.join(OWNER_SLOT, None, true);
		let _guest = party.join(1, None, true);
		speak(&party, 1, &vec![0.5; PREFILL - 1]);
		let mut frame = vec![0.0f32; 2];
		party.mix(OWNER_SLOT, &mut frame, 1);
		assert_eq!(frame, vec![0.0; 2]);
		speak(&party, 1, &[0.5; 3]);
		let mut frame = vec![0.0f32; PREFILL + 4];
		party.mix(OWNER_SLOT, &mut frame, 1);
		assert_eq!(frame[PREFILL + 1], 0.5);
		assert_eq!(&frame[PREFILL + 2..], &[0.0; 2]);
		speak(&party, 1, &[0.5; 10]);
		let mut frame = vec![0.0f32; 4];
		party.mix(OWNER_SLOT, &mut frame, 1);
		assert_eq!(frame, vec![0.0; 4]);
	}

	#[test]
	fn the_state_frame_describes_the_members_for_each() {
		let party = Party::default();
		let _owner = party.join(OWNER_SLOT, None, true);
		let guest = party.join(2, Some("tv".into()), true);
		party.apply(
			2,
			Command::Slot {
				slot: OWNER_SLOT,
				mix: SlotMix {
					muted: true,
					gain: 1234,
					pan: -5,
				},
			},
		);
		let frame = party.state_frame(2).unwrap();
		assert_eq!(frame.len(), HEADER + 2 * SLOT_BYTES);
		assert_eq!(&frame[..2], &[VERSION, OP_STATE]);
		assert_eq!(u16::from_le_bytes([frame[2], frame[3]]), FLAG_ACTIVE);
		assert_eq!(u32::from_le_bytes(frame[4..8].try_into().unwrap()), 1);
		assert_eq!(u32::from_le_bytes(frame[16..20].try_into().unwrap()), 2);
		assert_eq!(frame[20], 2);
		let owner = &frame[HEADER..HEADER + SLOT_BYTES];
		assert_eq!(u32::from_le_bytes(owner[..4].try_into().unwrap()), OWNER_SLOT);
		assert_eq!(u16::from_le_bytes([owner[4], owner[5]]), SLOT_MUTED | SLOT_OWNER);
		assert_eq!(u16::from_le_bytes([owner[6], owner[7]]), 1234);
		assert_eq!(i16::from_le_bytes([owner[8], owner[9]]), -5);
		let own = &frame[HEADER + SLOT_BYTES..];
		assert_eq!(u16::from_le_bytes([own[4], own[5]]), SLOT_SELF);

		// A member's own slot and unknown slots take no override.
		assert!(!party.apply(
			2,
			Command::Slot {
				slot: 2,
				mix: SlotMix::default()
			}
		));
		assert!(!party.apply(
			2,
			Command::Slot {
				slot: 9,
				mix: SlotMix::default()
			}
		));
		drop(guest);
		assert!(party.state_frame(2).is_none());
		assert_eq!(party.state_frame(OWNER_SLOT).unwrap()[20], 1);
	}

	#[test]
	fn the_json_is_rubylights() {
		let party = Party::default();
		let _owner = party.join(OWNER_SLOT, None, true);
		let _guest = party.join(1, Some("tv".into()), true);
		let json = party.json(Some(1), |fingerprint| fingerprint.unwrap_or("PC owner").to_string());
		assert_eq!(json["active"], true);
		assert_eq!(json["caller_slot_id"], 1);
		assert_eq!(json["caller_is_owner"], false);
		assert_eq!(json["own_mix"]["ducking"], "off");
		assert_eq!(json["slots"][0]["device_name"], "PC owner");
		assert_eq!(json["slots"][0]["is_owner"], true);
		assert_eq!(json["slots"][1]["is_self"], true);
		assert_eq!(json["host_output"]["configurable"], false);
		let json = party.json(None, |_| String::new());
		assert_eq!(json["active"], false);
		assert_eq!(json["reason"], "no_session");
	}
}
