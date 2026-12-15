//! Lossless PCM audio for Nightjar clients, and the choice of the audio codec at ANNOUNCE.
//!
//! The host offers PCM beside Opus (`AudioCodecs` 3 in `/serverinfo`, `a=x-rl-audio.codecs:3` in
//! DESCRIBE), and 48 kHz 16-bit as its largest PCM format (`AudioHiResPcmVersion` 1,
//! `a=x-rl-audio.pcmFormats:48000,16`). A client picks PCM with `x-rl-audio.codec:2`. PCM packets
//! are 48 kHz s16le, interleaved in the sink's channel order (Moonlight's order), on RTP payload
//! type 97 with the same audio FEC and encryption as Opus. Two framings exist:
//!
//! - without `x-rl-audio.pcmFormat` (the usual case): 5 ms a packet for stereo, 2 ms for 5.1 and
//!   1 ms for 7.1 and 7.1.4. The RTP timestamp steps by these milliseconds, as for Opus.
//! - with `x-rl-audio.pcmFormat:48000,16`: as many sample frames as 1200 bytes hold (300 for
//!   stereo, 100 for 5.1, 75 for 7.1, 50 for 7.1.4). The RTP timestamp steps by that number of
//!   sample frames.
//!
//! The client does not wait for an answer to its choice, so a PCM format the host does not send
//! fails the ANNOUNCE: any other answer would be played at the wrong rate or depth.

use std::fmt;

use super::{AudioChannels, AudioConfig};

/// Bits of `AudioCodecs` and `x-rl-audio.codecs`.
const CODEC_OPUS: u8 = 1;
const CODEC_PCM: u8 = 2;

/// The codecs the host offers: Opus and PCM. Not AC3 or E-AC3.
pub(crate) const OFFERED_CODECS: u8 = CODEC_OPUS | CODEC_PCM;

/// The largest (and only) PCM format the host offers, as `rate,bits`.
pub(crate) const OFFERED_PCM_FORMAT: &str = "48000,16";

/// The version of `AudioHiResPcmVersion`.
pub(crate) const HIRES_PCM_VERSION: u8 = 1;

/// ANNOUNCE attributes.
pub(crate) const CODEC_ATTRIBUTE: &str = "x-rl-audio.codec";
pub(crate) const PCM_FORMAT_ATTRIBUTE: &str = "x-rl-audio.pcmFormat";
pub(crate) const REDUNDANCY_ATTRIBUTE: &str = "x-rl-audio.redundancy";

/// The most sample bytes a PCM packet carries.
const MAX_PCM_PAYLOAD: usize = 1200;

/// PCM sample rate.
const PCM_RATE: u32 = 48_000;

/// How PCM samples are cut into packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PcmFraming {
	/// A whole number of milliseconds per packet; the timestamp counts milliseconds.
	Milliseconds,
	/// As many sample frames as [`MAX_PCM_PAYLOAD`] holds; the timestamp counts sample frames.
	Frames,
}

impl PcmFraming {
	/// Sample frames (one sample per channel) in each packet.
	pub fn frames_per_packet(self, channels: AudioChannels) -> usize {
		let channels = channels as usize;
		match self {
			Self::Milliseconds => {
				let ms = match channels {
					2 => 5,
					6 => 2,
					_ => 1,
				};
				PCM_RATE as usize / 1000 * ms
			},
			Self::Frames => MAX_PCM_PAYLOAD / (channels * 2),
		}
	}

	/// Sample bytes in each packet.
	pub fn payload_bytes(self, channels: AudioChannels) -> usize {
		self.frames_per_packet(channels) * channels as usize * 2
	}

	/// How much the RTP timestamp grows from one packet to the next.
	pub fn timestamp_step(self, channels: AudioChannels) -> u32 {
		let frames = self.frames_per_packet(channels) as u32;
		match self {
			Self::Milliseconds => frames * 1000 / PCM_RATE,
			Self::Frames => frames,
		}
	}

	/// The audio in each packet, in microseconds (rounded).
	pub fn packet_us(self, channels: AudioChannels) -> u32 {
		let frames = self.frames_per_packet(channels) as u64;
		((frames * 1_000_000 + u64::from(PCM_RATE) / 2) / u64::from(PCM_RATE)) as u32
	}
}

/// The codec of a stream's audio.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioCodec {
	#[default]
	Opus,
	Pcm(PcmFraming),
}

impl fmt::Display for AudioCodec {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Opus => f.write_str("Opus"),
			Self::Pcm(PcmFraming::Milliseconds) => f.write_str("PCM 48 kHz 16-bit"),
			Self::Pcm(PcmFraming::Frames) => f.write_str("PCM 48 kHz 16-bit (pcmFormat framing)"),
		}
	}
}

impl AudioCodec {
	/// The audio's bitrate before packet overhead and FEC, in bits per second.
	pub fn bitrate(self, config: &AudioConfig) -> u32 {
		match self {
			Self::Opus => config.stream_config.bitrate,
			Self::Pcm(_) => PCM_RATE * 16 * config.channels as u32,
		}
	}
}

/// What a client asked for in its ANNOUNCE.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioChoice {
	pub codec: AudioCodec,
	/// The client takes repeated audio packets as recovery (`x-rl-audio.redundancy:1`).
	pub redundancy: bool,
}

/// Reads the client's audio choice from the ANNOUNCE attributes `x-rl-audio.codec`,
/// `x-rl-audio.pcmFormat` and `x-rl-audio.redundancy` (`None` when absent). A codec or PCM format
/// the host did not offer is an error.
pub fn negotiate(
	codec: Option<&str>,
	pcm_format: Option<&str>,
	redundancy: Option<&str>,
) -> Result<AudioChoice, String> {
	let redundancy = redundancy.is_some_and(|value| value.trim() == "1");
	let codec = match codec.map(str::trim) {
		None | Some("0") => AudioCodec::Opus,
		Some(value) => match value.parse::<u8>() {
			Ok(CODEC_OPUS) => AudioCodec::Opus,
			Ok(CODEC_PCM) => match pcm_format.map(str::trim) {
				None => AudioCodec::Pcm(PcmFraming::Milliseconds),
				Some(OFFERED_PCM_FORMAT) => AudioCodec::Pcm(PcmFraming::Frames),
				Some(format) => {
					return Err(format!(
						"the client asks for PCM format {format:?}, but the host sends {OFFERED_PCM_FORMAT} only"
					));
				},
			},
			_ => {
				return Err(format!(
					"the client asks for audio codec {value:?}, which is not offered"
				));
			},
		},
	};
	Ok(AudioChoice { codec, redundancy })
}

/// One sample as s16, the inverse of the sink's s16 to float conversion (divide by 32768), so
/// 16-bit input comes out unchanged.
fn to_s16(sample: f32) -> i16 {
	(sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

/// Cuts the sink's float frames into PCM packet payloads of a fixed size.
pub(crate) struct PcmPacketizer {
	/// Samples (all channels) in a packet.
	packet_samples: usize,
	/// Converted samples that do not fill a packet yet.
	pending: Vec<i16>,
}

impl PcmPacketizer {
	pub fn new(framing: PcmFraming, channels: AudioChannels) -> Self {
		let packet_samples = framing.frames_per_packet(channels) * channels as usize;
		Self {
			packet_samples,
			pending: Vec::with_capacity(packet_samples * 4),
		}
	}

	/// Adds interleaved float samples.
	pub fn push(&mut self, samples: &[f32]) {
		self.pending.extend(samples.iter().copied().map(to_s16));
	}

	/// Writes the next whole packet's s16le samples to `out` and returns their size, or `None`
	/// when the samples do not fill a packet yet.
	pub fn next_packet(&mut self, out: &mut [u8]) -> Option<usize> {
		if self.pending.len() < self.packet_samples {
			return None;
		}
		let bytes = self.packet_samples * 2;
		for (chunk, sample) in out[..bytes].as_chunks_mut::<2>().0.iter_mut().zip(&self.pending) {
			chunk.copy_from_slice(&sample.to_le_bytes());
		}
		self.pending.drain(..self.packet_samples);
		Some(bytes)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const LAYOUTS: [AudioChannels; 4] = [
		AudioChannels::Stereo,
		AudioChannels::Surround51,
		AudioChannels::Surround71,
		AudioChannels::Surround714,
	];

	#[test]
	fn announce_picks_opus_unless_pcm_is_asked_for() {
		let opus = AudioChoice::default();
		assert_eq!(negotiate(None, None, None), Ok(opus));
		assert_eq!(negotiate(Some("0"), None, None), Ok(opus));
		assert_eq!(negotiate(Some(" 1 "), None, None), Ok(opus));
		// A PCM format without PCM changes nothing.
		assert_eq!(negotiate(Some("1"), Some("44100,16"), None), Ok(opus));
		assert_eq!(
			negotiate(Some("2"), None, Some("1")),
			Ok(AudioChoice {
				codec: AudioCodec::Pcm(PcmFraming::Milliseconds),
				redundancy: true
			})
		);
		assert_eq!(
			negotiate(Some("2"), Some(" 48000,16 "), Some("0")),
			Ok(AudioChoice {
				codec: AudioCodec::Pcm(PcmFraming::Frames),
				redundancy: false
			})
		);
		// Redundancy also goes with Opus.
		assert!(negotiate(None, None, Some(" 1")).unwrap().redundancy);
		for value in ["", "0", "2", "true", "01"] {
			assert!(!negotiate(None, None, Some(value)).unwrap().redundancy, "{value}");
		}
	}

	#[test]
	fn announce_refuses_what_is_not_offered() {
		// AC3, E-AC3 and unknown codecs.
		for codec in ["4", "8", "3", "x", "256"] {
			assert!(negotiate(Some(codec), None, None).is_err(), "{codec}");
		}
		// Other rates and depths, though `48000,16` covers lower rates in the client's eyes.
		for format in ["44100,16", "48000,24", "96000,24", "48000", ""] {
			assert!(negotiate(Some("2"), Some(format), None).is_err(), "{format}");
		}
	}

	#[test]
	fn millisecond_packets_match_the_layouts() {
		let expected = [(2, 240, 960, 5), (6, 96, 1152, 2), (8, 48, 768, 1), (12, 48, 1152, 1)];
		for (channels, (count, frames, bytes, step)) in LAYOUTS.into_iter().zip(expected) {
			let framing = PcmFraming::Milliseconds;
			assert_eq!(channels as usize, count);
			assert_eq!(framing.frames_per_packet(channels), frames);
			assert_eq!(framing.payload_bytes(channels), bytes);
			assert!(bytes <= MAX_PCM_PAYLOAD);
			assert_eq!(framing.timestamp_step(channels), step);
			assert_eq!(framing.packet_us(channels), step * 1000);
		}
	}

	#[test]
	fn frame_packets_fill_1200_bytes() {
		let expected = [(300, 6250), (100, 2083), (75, 1563), (50, 1042)];
		for (channels, (frames, us)) in LAYOUTS.into_iter().zip(expected) {
			let framing = PcmFraming::Frames;
			assert_eq!(framing.frames_per_packet(channels), frames);
			assert_eq!(framing.payload_bytes(channels), 1200);
			assert_eq!(framing.timestamp_step(channels), frames as u32);
			assert_eq!(framing.packet_us(channels), us);
		}
	}

	#[test]
	fn pcm_bitrate_is_the_sample_rate() {
		let stereo = AudioConfig::from_channels(AudioChannels::Stereo, 3, true);
		assert_eq!(AudioCodec::Pcm(PcmFraming::Milliseconds).bitrate(&stereo), 1_536_000);
		assert_eq!(AudioCodec::Opus.bitrate(&stereo), 512_000);
	}

	#[test]
	fn samples_round_trip_and_clip() {
		for value in [i16::MIN, -12345, -1, 0, 1, 777, i16::MAX] {
			assert_eq!(to_s16(f32::from(value) / 32768.0), value);
		}
		assert_eq!(to_s16(1.5), i16::MAX);
		assert_eq!(to_s16(-1.5), i16::MIN);
		assert_eq!(to_s16(f32::NAN), 0);
	}

	#[test]
	fn packets_are_cut_across_sink_frames() {
		// Stereo with 300-frame packets from 240-frame (5 ms) sink frames.
		let mut packetizer = PcmPacketizer::new(PcmFraming::Frames, AudioChannels::Stereo);
		let mut out = [0u8; 1500];
		let mut next = 0i32;
		let mut packets = Vec::new();
		for _ in 0..5 {
			let frame: Vec<f32> = (0..480)
				.map(|_| {
					next += 1;
					next as f32 / 32768.0
				})
				.collect();
			packetizer.push(&frame);
			while let Some(size) = packetizer.next_packet(&mut out) {
				packets.push(out[..size].to_vec());
			}
		}
		// 1200 sink frames make four packets.
		assert_eq!(packets.len(), 4);
		let samples: Vec<i16> = packets
			.concat()
			.as_chunks::<2>()
			.0
			.iter()
			.map(|b| i16::from_le_bytes(*b))
			.collect();
		assert_eq!(samples, (1..=2400).map(|v| v as i16).collect::<Vec<_>>());
		assert!(packetizer.next_packet(&mut out).is_none());
	}
}
