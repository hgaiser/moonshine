//! The client's microphone, for the apps in the session.
//!
//! The client sends Opus packets (mono, 48 kHz), each with a sequence number. The audio clock
//! decodes them and keeps the audio in a small jitter buffer; each clock tick takes one tick of it
//! (silence when there is none) and gives it to the session's microphone source. Whether an app records
//! goes back to the client, so that it opens the microphone only then.

use std::collections::VecDeque;

use tokio::sync::watch;

/// The microphone's sample rate. Opus decodes at any rate; this is the source's.
pub(crate) const MICROPHONE_RATE: u32 = 48_000;

/// Packets that wait for the pulse thread. It takes them every clock tick (5 or 10 ms).
const PACKET_QUEUE: usize = 64;

/// The audio the jitter buffer keeps, before it plays: enough for packets that arrive late.
const JITTER_TARGET: usize = (MICROPHONE_RATE / 1000 * 40) as usize;

/// When the buffer holds more than this (the client's clock is faster, or packets came in a
/// burst), it drops the oldest audio, down to the target.
const JITTER_MAX: usize = JITTER_TARGET * 3;

/// The longest Opus packet: 120 ms.
const MAX_PACKET_FRAMES: usize = (MICROPHONE_RATE / 1000 * 120) as usize;

/// Lost packets that are concealed. After a longer gap, the decoder starts again.
const MAX_CONCEALED: u32 = 5;

/// A packet this far behind the next expected one is late: it is dropped. One further behind
/// means that the client started again (a new connection).
const MAX_LATE: u32 = 16;

/// An Opus packet from the client.
#[derive(Debug)]
pub(crate) struct MicrophonePacket {
	pub sequence: u32,
	pub data: Vec<u8>,
}

/// The session's side of the microphone: where the client's packets go, and whether an app
/// records.
#[derive(Clone)]
pub(crate) struct MicrophoneHandle {
	packets: crossbeam_channel::Sender<MicrophonePacket>,
	wanted: watch::Receiver<Option<String>>,
}

impl MicrophoneHandle {
	/// Give a packet to the pulse thread. Drops it when the thread is behind.
	pub fn send(&self, packet: MicrophonePacket) {
		let _ = self.packets.try_send(packet);
	}

	/// The name of an app that records, or `None` when no app records.
	pub fn wanted(&self) -> watch::Receiver<Option<String>> {
		self.wanted.clone()
	}
}

/// The pulse thread's side of the microphone.
pub(crate) struct Microphone {
	packets: crossbeam_channel::Receiver<MicrophonePacket>,
	wanted: watch::Sender<Option<String>>,
	decoder: Decoder,
	jitter: JitterBuffer,
}

impl Microphone {
	pub fn new() -> (Self, MicrophoneHandle) {
		let (packets_tx, packets) = crossbeam_channel::bounded(PACKET_QUEUE);
		let (wanted, wanted_rx) = watch::channel(None);
		(
			Self {
				packets,
				wanted,
				decoder: Decoder::new(),
				jitter: JitterBuffer::new(JITTER_TARGET, JITTER_MAX),
			},
			MicrophoneHandle {
				packets: packets_tx,
				wanted: wanted_rx,
			},
		)
	}

	/// Decode the packets that arrived, then fill `out` with the next mono samples.
	pub fn read(&mut self, out: &mut [f32]) {
		while let Ok(packet) = self.packets.try_recv() {
			self.decoder.decode(&packet, &mut self.jitter);
		}
		self.jitter.read(out);
	}

	/// Tell the client whether an app records (with its name). Never blocks.
	pub fn set_wanted(&mut self, wanted: Option<String>) {
		let changed = self.wanted.send_if_modified(|current| {
			if *current == wanted {
				return false;
			}
			*current = wanted.clone();
			true
		});
		if !changed {
			return;
		}
		match &wanted {
			Some(app) => tracing::info!("An application ({app}) records from the microphone."),
			None => {
				tracing::info!("No application records from the microphone any more.");
				self.log_stats();
			},
		}
	}

	fn log_stats(&mut self) {
		let stats = std::mem::take(&mut self.decoder.stats);
		if stats.received > 0 {
			tracing::info!(
				"Microphone packets: {} received, {} lost (concealed), {} late, {} restarts.",
				stats.received,
				stats.lost,
				stats.late,
				stats.restarts
			);
		}
	}
}

impl Drop for Microphone {
	fn drop(&mut self) {
		self.log_stats();
	}
}

/// Opus decoding, with concealment of lost packets.
struct Decoder {
	decoder: Option<opus::Decoder>,
	next_sequence: Option<u32>,
	/// Frames of the last packet: the length that a lost packet is concealed with.
	last_frames: usize,
	scratch: Vec<f32>,
	failed: bool,
	stats: DecoderStats,
}

/// What happened to the client's packets, for the log.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct DecoderStats {
	received: u64,
	lost: u64,
	late: u64,
	restarts: u64,
}

impl Decoder {
	fn new() -> Self {
		Self {
			decoder: None,
			next_sequence: None,
			last_frames: 0,
			scratch: vec![0.0; MAX_PACKET_FRAMES],
			failed: false,
			stats: DecoderStats::default(),
		}
	}

	fn decode(&mut self, packet: &MicrophonePacket, out: &mut JitterBuffer) {
		let gap = self
			.next_sequence
			.map(|next| packet.sequence.wrapping_sub(next))
			.unwrap_or(0);
		self.stats.received += 1;
		let late = gap > u32::MAX - MAX_LATE;
		if late {
			self.stats.late += 1;
			return;
		}
		if gap > MAX_CONCEALED || self.decoder.is_none() {
			// The first packet, a long gap or a client that started again.
			if self.next_sequence.is_some() {
				self.stats.restarts += 1;
			}
			self.reset();
		}
		let Some(decoder) = &mut self.decoder else { return };

		if self.next_sequence.is_some() && gap > 0 && self.last_frames > 0 {
			self.stats.lost += u64::from(gap);
			// Conceal the lost packets. The last one comes from this packet's in-band FEC, when
			// it has it.
			for lost in 0..gap {
				let fec = lost == gap - 1;
				let input: &[u8] = if fec { &packet.data } else { &[] };
				match decoder.decode_float(input, &mut self.scratch[..self.last_frames], fec) {
					Ok(frames) => out.write(&self.scratch[..frames]),
					Err(e) => tracing::debug!("Failed to conceal a lost microphone packet: {e}"),
				}
			}
		}

		match decoder.decode_float(&packet.data, &mut self.scratch, false) {
			Ok(frames) => {
				self.last_frames = frames;
				out.write(&self.scratch[..frames]);
			},
			Err(e) => {
				if !self.failed {
					self.failed = true;
					tracing::warn!("Failed to decode a microphone packet: {e}");
				}
			},
		}
		self.next_sequence = Some(packet.sequence.wrapping_add(1));
	}

	fn reset(&mut self) {
		self.last_frames = 0;
		self.next_sequence = None;
		self.decoder = match opus::Decoder::new(MICROPHONE_RATE, opus::Channels::Mono) {
			Ok(decoder) => Some(decoder),
			Err(e) => {
				if !self.failed {
					self.failed = true;
					tracing::error!("Failed to create the microphone decoder: {e}");
				}
				None
			},
		};
	}
}

/// A buffer between the network and the audio clock. It waits until it holds `target` samples,
/// then plays; when it runs empty it plays silence and waits again, and when it holds more than
/// `max` it drops the oldest samples, down to `target`. This keeps the delay small when the two
/// clocks drift apart.
struct JitterBuffer {
	samples: VecDeque<f32>,
	target: usize,
	max: usize,
	playing: bool,
}

impl JitterBuffer {
	fn new(target: usize, max: usize) -> Self {
		Self {
			samples: VecDeque::with_capacity(max + MAX_PACKET_FRAMES),
			target,
			max,
			playing: false,
		}
	}

	fn write(&mut self, samples: &[f32]) {
		self.samples.extend(samples);
		if self.samples.len() > self.max {
			let drop = self.samples.len() - self.target;
			self.samples.drain(..drop);
		}
	}

	fn read(&mut self, out: &mut [f32]) {
		if !self.playing && self.samples.len() >= self.target {
			self.playing = true;
		}
		if !self.playing || self.samples.len() < out.len() {
			self.playing = false;
			out.fill(0.0);
			return;
		}
		let len = out.len();
		for (out, sample) in out.iter_mut().zip(self.samples.drain(..len)) {
			*out = sample;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn jitter_buffer_waits_for_the_target() {
		let mut buffer = JitterBuffer::new(4, 12);
		let mut out = [1.0; 2];
		buffer.write(&[0.5; 3]);
		buffer.read(&mut out);
		assert_eq!(out, [0.0; 2]);
		buffer.write(&[0.5]);
		buffer.read(&mut out);
		assert_eq!(out, [0.5; 2]);
		// Below the target, it keeps playing until it runs empty.
		buffer.read(&mut out);
		assert_eq!(out, [0.5; 2]);
		buffer.read(&mut out);
		assert_eq!(out, [0.0; 2]);
	}

	#[test]
	fn jitter_buffer_drops_the_oldest_when_full() {
		let mut buffer = JitterBuffer::new(2, 4);
		buffer.write(&[1.0, 2.0, 3.0, 4.0, 5.0]);
		let mut out = [0.0; 2];
		buffer.read(&mut out);
		assert_eq!(out, [4.0, 5.0]);
	}

	fn packets(count: usize) -> Vec<Vec<u8>> {
		let mut encoder = opus::Encoder::new(MICROPHONE_RATE, opus::Channels::Mono, opus::Application::Voip).unwrap();
		(0..count)
			.map(|i| {
				let pcm: Vec<f32> = (0..480).map(|n| 0.5 * ((i * 480 + n) as f32 * 0.05).sin()).collect();
				encoder.encode_vec_float(&pcm, 1000).unwrap()
			})
			.collect()
	}

	fn decoded(sequences: &[u32], data: &[Vec<u8>]) -> usize {
		let mut decoder = Decoder::new();
		let mut buffer = JitterBuffer::new(0, 1_000_000);
		for (&sequence, data) in sequences.iter().zip(data) {
			decoder.decode(
				&MicrophonePacket {
					sequence,
					data: data.clone(),
				},
				&mut buffer,
			);
		}
		buffer.samples.len()
	}

	#[test]
	fn lost_packets_are_concealed() {
		let data = packets(4);
		assert_eq!(decoded(&[0, 1, 2, 3], &data), 4 * 480);
		// Packets 2 and 3 were lost: the decoder fills their time.
		assert_eq!(decoded(&[0, 1, 4, 5], &data), 6 * 480);
	}

	#[test]
	fn late_packets_are_dropped() {
		let data = packets(4);
		assert_eq!(decoded(&[0, 2, 1, 3], &data), 4 * 480);
	}

	#[test]
	fn a_new_client_starts_again() {
		let data = packets(4);
		// A jump far ahead, or far back, is a new start: no concealment.
		assert_eq!(decoded(&[0, 1, 1000, 1001], &data), 4 * 480);
		assert_eq!(decoded(&[500, 501, 0, 1], &data), 4 * 480);
	}
}
