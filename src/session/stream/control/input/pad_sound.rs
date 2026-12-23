//! The sound of a DualSense that the client has on USB or Bluetooth: the actuators' waveform, the
//! pad's speaker (or headset) and its microphone.
//!
//! A game plays them in one of two ways, and both end here:
//!
//! - on the pad's sound card, which each such pad gets in the session's PipeWire
//!   ([`crate::session::stream::audio::pipewire::pad_card`]);
//! - in the output reports that Bluetooth pads take ([`super::virtual_pad`]), as GE-Proton does
//!   for a pad without a sound card.
//!
//! The client gets message [`HAPTICS_MESSAGE`] for the actuators, in blocks of 1 ms so that an
//! effect does not wait for its block to fill, and [`SPEAKER_MESSAGE`] for the speaker, each with a
//! 12-byte header and 16-bit stereo samples at 48 kHz. Its microphone comes in the same form
//! ([`MICROPHONE_MESSAGE`]), in blocks of 5 ms. A silent stream sends nothing, so that the pad goes
//! back to its ordinary rumble.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::session::stream::audio::pipewire::SampleRing;
use crate::session::stream::control::FeedbackCommand;

/// The capability of a client's pad that plays the actuators' waveform.
pub(crate) const HAPTICS_CAPABILITY: u16 = 0x8000;

pub(crate) const HAPTICS_MESSAGE: u16 = 0x5601;
pub(crate) const SPEAKER_MESSAGE: u16 = 0x5533;
pub(crate) const MICROPHONE_MESSAGE: u16 = 0x5534;
/// What the client's pad has open (operation 1), the pad's volumes (2), and the host's answer to
/// the former (3).
pub(crate) const AUDIO_CONTROL_MESSAGE: u16 = 0x5535;

/// The client's flags in [`AUDIO_CONTROL_MESSAGE`]: it plays the speaker, it records.
const PLAYS: u8 = 1;
const RECORDS: u8 = 2;

/// Stereo frames in a block of the microphone.
pub(crate) const BLOCK: usize = 240;

/// Stereo frames in a block for the actuators: 1 ms.
pub(crate) const HAPTICS_BLOCK: usize = 48;

/// Stereo frames in a block for the speaker: 2.5 ms. ENet does not split these messages, and
/// Moonlight's packets have at most 900 bytes: 5 ms do not fit.
const SPEAKER_BLOCK: usize = 120;

const HEADER_BYTES: usize = 12;

/// The frames of silence that end a stream, before it stops sending: 20 ms.
const SILENT_FRAMES: usize = 960;

/// How long after its last sound a pad's stream counts as open.
const PLAYING_HOLDS: Duration = Duration::from_millis(200);

/// When a game last played on a pad that its client plays, silence too: milliseconds from
/// [`START`], and 0 for never.
static PLAYED_AT: AtomicU64 = AtomicU64::new(0);
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

fn now_ms() -> u64 {
	START.elapsed().as_millis() as u64 + 1
}

/// Whether a game has the sound of a client's pad open. The control stream then sends more often, so
/// that also the first block after silence goes out at once.
pub(crate) fn is_playing() -> bool {
	let at = PLAYED_AT.load(Ordering::Relaxed);
	at != 0 && now_ms().saturating_sub(at) < PLAYING_HOLDS.as_millis() as u64
}

/// How long the client's report of its pad holds. It sends one each second.
const STATUS_HOLDS: Duration = Duration::from_secs(4);

/// Where the pads' sound cards go, and whether they have a microphone.
#[derive(Clone, Debug)]
pub(crate) struct PadSoundConfig {
	/// The session's PipeWire.
	pub socket: PathBuf,
	pub microphone: bool,
}

/// One frame of a stream: left and right.
pub(crate) type Frame = [i16; 2];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stream {
	Haptics,
	Speaker,
}

/// The state of a stream to the client.
#[derive(Default)]
struct Blocks {
	sequence: u32,
	pending: Vec<Frame>,
	/// Frames of silence since the last sound.
	silent: usize,
}

impl Blocks {
	/// Adds frames, and gives the bodies of the messages that are full, of `size` frames each.
	fn push(&mut self, pad: u16, size: usize, frames: &[Frame]) -> Vec<Vec<u8>> {
		self.pending.extend_from_slice(frames);
		let mut bodies = Vec::new();
		let whole = self.pending.len() / size * size;
		for block in self.pending[..whole].chunks_exact(size) {
			self.silent = match block.iter().all(|frame| *frame == [0, 0]) {
				true => self.silent.saturating_add(size),
				false => 0,
			};
			if self.silent > SILENT_FRAMES {
				continue;
			}
			let mut body = Vec::with_capacity(HEADER_BYTES + size * 4);
			// Version 1, and format 1: 48 kHz, 16-bit, stereo.
			body.extend([1, 1]);
			body.extend(pad.to_le_bytes());
			body.extend(self.sequence.to_le_bytes());
			body.extend((size as u16).to_le_bytes());
			body.extend([0, 0]);
			body.extend(block.as_flattened().iter().flat_map(|sample| sample.to_le_bytes()));
			self.sequence = self.sequence.wrapping_add(1);
			bodies.push(body);
		}
		self.pending.drain(..whole);
		bodies
	}
}

/// The sound of one of the client's pads.
pub(crate) struct PadSound {
	/// The client's number for the pad.
	pad: u16,
	/// The client's pad plays the actuators' waveform now.
	haptics: AtomicBool,
	microphone_offered: bool,
	feedback: mpsc::Sender<FeedbackCommand>,
	/// The streams of the actuators and the speaker.
	streams: [Mutex<Blocks>; 2],
	/// What the client's pad has open, and when it said so.
	status: Mutex<(u8, Option<Instant>)>,
	microphone: Mutex<SampleRing>,
}

impl PadSound {
	pub fn new(pad: u16, microphone: bool, feedback: mpsc::Sender<FeedbackCommand>) -> Self {
		Self {
			pad,
			haptics: AtomicBool::new(false),
			microphone_offered: microphone,
			feedback,
			streams: Default::default(),
			status: Default::default(),
			microphone: Mutex::new(SampleRing::new(2, BLOCK * 2, BLOCK * 6)),
		}
	}

	/// Whether the client's pad plays the actuators' waveform.
	pub fn set_haptics(&self, plays: bool) {
		self.haptics.store(plays, Ordering::Relaxed);
	}

	/// Whether the card has a microphone.
	pub fn has_microphone(&self) -> bool {
		self.microphone_offered
	}

	/// The game plays `frames` on `stream`.
	pub fn play(&self, stream: Stream, frames: &[Frame]) {
		let (kind, size, wanted) = match stream {
			Stream::Haptics => (HAPTICS_MESSAGE, HAPTICS_BLOCK, self.haptics.load(Ordering::Relaxed)),
			Stream::Speaker => (SPEAKER_MESSAGE, SPEAKER_BLOCK, self.has_open(PLAYS)),
		};
		if !wanted {
			return;
		}
		PLAYED_AT.store(now_ms(), Ordering::Relaxed);
		for body in lock(&self.streams[stream as usize]).push(self.pad, size, frames) {
			// Late sound is worth nothing: it is dropped when the messages wait.
			let _ = self.feedback.try_send(FeedbackCommand::Extension { kind, body });
		}
	}

	/// The game set the pad's volumes, sound route or microphone light: the two flag bytes of its
	/// output report, then the headphone, speaker and microphone volumes, the route, the light and
	/// the mute bits.
	pub fn control(&self, fields: [u8; 8]) {
		if !self.has_open(PLAYS | RECORDS) {
			return;
		}
		let mut body = vec![1, 2];
		body.extend(self.pad.to_le_bytes());
		body.extend(fields);
		let _ = self.feedback.try_send(FeedbackCommand::Extension {
			kind: AUDIO_CONTROL_MESSAGE,
			body,
		});
	}

	/// The client's report of what its pad has open. The host answers what it takes.
	pub fn set_status(&self, flags: u8) {
		let before = std::mem::replace(&mut *lock(&self.status), (flags, Some(Instant::now())));
		let accepted = PLAYS | if self.microphone_offered { flags & RECORDS } else { 0 };
		if before.0 != flags || before.1.is_none() {
			tracing::debug!(
				"Pad {}: the client has sound {flags:#x}, accepted {accepted:#x}.",
				self.pad
			);
		}
		let mut body = vec![1, 3];
		body.extend(self.pad.to_le_bytes());
		body.extend([accepted, 0, 0, 0]);
		let _ = self.feedback.try_send(FeedbackCommand::Extension {
			kind: AUDIO_CONTROL_MESSAGE,
			body,
		});
	}

	/// The pad's microphone, from the client.
	pub fn record(&self, samples: &[f32]) {
		if self.microphone_offered {
			lock(&self.microphone).push(samples);
		}
	}

	/// Fills `out` with the pad's microphone, for the game.
	pub fn read_microphone(&self, out: &mut [f32]) {
		lock(&self.microphone).pop(out);
	}

	fn has_open(&self, flags: u8) -> bool {
		let (open, at) = *lock(&self.status);
		open & flags != 0 && at.is_some_and(|at| at.elapsed() < STATUS_HOLDS)
	}
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What a client says about a pad's sound.
#[derive(Debug, PartialEq)]
pub(crate) enum PadSoundMessage {
	Status { pad: u8, flags: u8 },
	Microphone { pad: u8, samples: Vec<f32> },
}

impl PadSoundMessage {
	pub fn parse(kind: u16, body: &[u8]) -> Option<Self> {
		let pad = u8::try_from(u16::from_le_bytes([*body.get(2)?, *body.get(3)?]))
			.ok()
			.filter(|pad| *pad < 16)?;
		match (kind, body) {
			(AUDIO_CONTROL_MESSAGE, [1, 1, _, _, flags @ 0..16, 0, 0, 0]) => Some(Self::Status { pad, flags: *flags }),
			(MICROPHONE_MESSAGE, [1, 1, _, _, _, _, _, _, low, high, 0, 0, samples @ ..]) => {
				let frames = usize::from(u16::from_le_bytes([*low, *high]));
				let valid = (1..=BLOCK).contains(&frames) && samples.len() == frames * 4;
				valid.then(|| Self::Microphone {
					pad,
					samples: (samples.as_chunks::<2>().0.iter())
						.map(|sample| f32::from(i16::from_le_bytes(*sample)) / 32768.0)
						.collect(),
				})
			},
			_ => None,
		}
	}

	pub fn pad(&self) -> u8 {
		match self {
			Self::Status { pad, .. } | Self::Microphone { pad, .. } => *pad,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn next(receiver: &mut mpsc::Receiver<FeedbackCommand>) -> Option<(u16, Vec<u8>)> {
		match receiver.try_recv().ok()? {
			FeedbackCommand::Extension { kind, body } => Some((kind, body)),
			other => panic!("{other:?}"),
		}
	}

	#[test]
	fn sound_goes_out_in_blocks_and_silence_ends_it() {
		let (sender, mut receiver) = mpsc::channel(64);
		let sound = PadSound::new(3, false, sender);
		sound.play(Stream::Haptics, &[[258, -1]; 240]);
		assert!(next(&mut receiver).is_none());
		sound.set_haptics(true);
		sound.play(Stream::Haptics, &[[258, -1]; 60]);
		let (kind, body) = next(&mut receiver).unwrap();
		assert_eq!((kind, body.len()), (0x5601, 204));
		assert_eq!(body[..16], [1, 1, 3, 0, 0, 0, 0, 0, 48, 0, 0, 0, 2, 1, 0xff, 0xff]);
		assert!(next(&mut receiver).is_none());
		sound.play(Stream::Haptics, &[[0, 0]; 36]);
		assert_eq!(next(&mut receiver).unwrap().1[4], 1);
		// 20 ms of silence end the stream.
		sound.play(Stream::Haptics, &[[0, 0]; 48 * 50]);
		assert_eq!(std::iter::from_fn(|| next(&mut receiver)).count(), 20);
		assert!(is_playing());
	}

	#[test]
	fn the_speaker_plays_while_the_client_has_it_open() {
		let (sender, mut receiver) = mpsc::channel(64);
		let sound = PadSound::new(1, true, sender);
		sound.play(Stream::Speaker, &[[1, 1]; 240]);
		sound.play(Stream::Haptics, &[[1, 1]; 240]);
		assert!(next(&mut receiver).is_none());
		sound.set_status(3);
		assert_eq!(next(&mut receiver), Some((0x5535, vec![1, 3, 1, 0, 3, 0, 0, 0])));
		sound.play(Stream::Speaker, &[[1, 1]; 240]);
		for _ in 0..2 {
			let (kind, body) = next(&mut receiver).unwrap();
			assert_eq!((kind, body.len()), (0x5533, 492));
		}
		sound.control([0x20, 0, 0, 100, 0, 0, 0, 0]);
		assert_eq!(
			next(&mut receiver),
			Some((0x5535, vec![1, 2, 1, 0, 0x20, 0, 0, 100, 0, 0, 0, 0]))
		);
	}

	#[test]
	fn the_clients_messages_are_checked() {
		let status = PadSoundMessage::parse(0x5535, &[1, 1, 2, 0, 5, 0, 0, 0]);
		assert_eq!(status, Some(PadSoundMessage::Status { pad: 2, flags: 5 }));
		assert_eq!(PadSoundMessage::parse(0x5535, &[1, 1, 16, 0, 5, 0, 0, 0]), None);
		assert_eq!(PadSoundMessage::parse(0x5535, &[1, 1, 2, 0, 16, 0, 0, 0]), None);
		let microphone = [1, 1, 2, 0, 9, 0, 0, 0, 1, 0, 0, 0, 0, 0x40, 0, 0xc0];
		assert_eq!(
			PadSoundMessage::parse(0x5534, &microphone),
			Some(PadSoundMessage::Microphone {
				pad: 2,
				samples: vec![0.5, -0.5]
			})
		);
		assert_eq!(PadSoundMessage::parse(0x5534, &microphone[..15]), None);
	}
}
