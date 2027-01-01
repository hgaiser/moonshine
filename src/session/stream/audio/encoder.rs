use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_shutdown::ShutdownManager;
use fec_rs::ReedSolomon;
use tokio::sync::mpsc;

use crate::crypto::encrypt_cbc;
use crate::session::SessionKeysReceiver;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::RtpHeader;
use crate::session::stream::StartWaiter;
use crate::session::stream::cipher::{Aead, AeadCache, TAG_SIZE, stream_nonce};

use crate::session::stream::audio::night::NightMode;

/// What a client's sound gets before it is encoded: night mode and headphone surround.
pub(crate) struct ClientMix {
	/// This client's night mode and headphone surround, and the capture's channels.
	pub night: Arc<super::StreamAudio>,
	/// The DVR's tap, which takes the encoded Opus packets of the owner's stream.
	pub dvr: Option<Arc<crate::dvr::Tap>>,
}

/// What a stream's packets hold: made for its client, and again for one that resumes.
pub(crate) struct Format {
	source: PayloadSource,
	rtp_clock: AudioRtpClock,
	encrypt: bool,
	processing: Processing,
}

/// A client's mix, with the stream's channels.
struct Processing {
	night: NightMode,
	channels: usize,
	/// Where the capture's channels are not the stream's.
	remix: Option<Remix>,
	dvr: Option<Arc<crate::dvr::Tap>>,
}

/// The capture's channels, and the switch and renderer of headphone surround.
struct Remix {
	settings: Arc<super::StreamAudio>,
	binaural: super::headphones::Binaural,
	scratch: Vec<f32>,
}

impl Processing {
	fn apply(&mut self, buf: &mut Vec<f32>) {
		if let Some(remix) = &mut self.remix {
			let capture = usize::from(remix.settings.capture_channels);
			// 7.1 capture of a stereo stream can be rendered for headphones.
			if (capture, self.channels) == (8, 2) && remix.settings.headphones.load(Ordering::Relaxed) {
				remix.binaural.render(buf, &mut remix.scratch);
			} else {
				super::headphones::remix(buf, capture, self.channels, &mut remix.scratch);
			}
			std::mem::swap(buf, &mut remix.scratch);
		}
		self.night.process(buf, self.channels);
	}
}
use crate::session::stream::audio::pcm::{AudioCodec, PcmPacketizer};
use crate::session::stream::audio::{AudioFrame, DEFAULT_CLOCK_RATE_HZ};

const NR_DATA_SHARDS: usize = 4;
const NR_PARITY_SHARDS: usize = 2;
const NR_TOTAL_SHARDS: usize = NR_DATA_SHARDS + NR_PARITY_SHARDS;
const MAX_SHARD_SIZE: usize = 2048_usize.div_ceil(16) * 16;

/// The largest audio datagram clients read (moonlight-common-c and Nightjar both read 1400 bytes).
const MAX_DATAGRAM_SIZE: usize = 1400;

/// The largest Opus packet whose datagrams stay within [`MAX_DATAGRAM_SIZE`]: a parity datagram
/// adds the RTP and FEC headers, and AES-CBC pads to whole blocks with at least one byte. Only
/// a layout whose bitrate is too high for 5 ms packets reaches it, and none of ours is.
pub(super) const MAX_OPUS_PACKET_SIZE: usize =
	(MAX_DATAGRAM_SIZE - std::mem::size_of::<RtpHeader>() - std::mem::size_of::<AudioFecHeader>()) / 16 * 16 - 1;

/// The largest Opus packet of an AEAD stream: its datagrams add the tag.
pub(super) const MAX_AEAD_OPUS_PACKET_SIZE: usize =
	MAX_DATAGRAM_SIZE - std::mem::size_of::<RtpHeader>() - std::mem::size_of::<AudioFecHeader>() - TAG_SIZE;

/// Moonlight's audio FEC reconstructs timestamps by adding the negotiated
/// packet duration (in milliseconds) for each successive RTP sequence number.
/// Using a 90 kHz clock here makes packets in the same FEC block disagree on
/// their base timestamp, preventing reliable recovery.
#[derive(Debug)]
struct AudioRtpClock {
	next_timestamp_ms: u32,
	/// The step per packet: milliseconds, or sample frames for PCM with `pcmFormat` framing.
	packet_duration_ms: u32,
}

impl AudioRtpClock {
	fn new(packet_duration_ms: u32) -> Self {
		// Match the audio clock's fallback when an unsupported duration is received.
		let packet_duration_ms = match packet_duration_ms {
			5 | 10 => packet_duration_ms,
			_ => 1000 / DEFAULT_CLOCK_RATE_HZ,
		};
		Self {
			next_timestamp_ms: 0,
			packet_duration_ms,
		}
	}

	/// The timestamp [`Self::next_timestamp`] returns next.
	fn peek(&self) -> u32 {
		self.next_timestamp_ms
	}

	/// The clock of a stream in `codec`, whose Opus packets last `packet_duration_ms`.
	fn for_codec(
		codec: AudioCodec,
		packet_duration_ms: u32,
		channels: crate::session::stream::audio::AudioChannels,
	) -> Self {
		match codec {
			AudioCodec::Opus => Self::new(packet_duration_ms),
			AudioCodec::Pcm(framing) => Self {
				next_timestamp_ms: 0,
				packet_duration_ms: framing.timestamp_step(channels),
			},
		}
	}

	fn next_timestamp(&mut self) -> u32 {
		let timestamp = self.next_timestamp_ms;
		self.next_timestamp_ms = timestamp.wrapping_add(self.packet_duration_ms);
		timestamp
	}
}

#[derive(Debug)]
#[repr(C)]
struct AudioFecHeader {
	pub shard_index: u8,
	pub payload_type: u8,
	pub base_sequence_number: u16,
	pub base_timestamp: u32,
	pub ssrc: u32,
}

/// Where the packet payloads come from: an Opus encoder or PCM, both cut into packets of a fixed
/// size, whatever the sink's frames hold.
enum PayloadSource {
	Opus {
		encoder: opus::MSEncoder,
		/// The samples of a packet, in all channels.
		packet_samples: usize,
		pending: Vec<f32>,
	},
	Pcm(PcmPacketizer),
}

impl PayloadSource {
	/// Writes the next payload into `out` and returns its size. `None` when the sink stopped.
	fn next(
		&mut self,
		frame_rx: &crossbeam_channel::Receiver<AudioFrame>,
		frame_recycle_tx: &crossbeam_channel::Sender<AudioFrame>,
		out: &mut [u8],
		processing: &mut Processing,
	) -> Option<usize> {
		loop {
			match self {
				Self::Pcm(packetizer) => {
					if let Some(size) = packetizer.next_packet(out) {
						return Some(size);
					}
				},
				Self::Opus {
					encoder,
					packet_samples,
					pending,
				} => {
					if pending.len() >= *packet_samples {
						let encoded = encoder.encode_float(&pending[..*packet_samples], out);
						pending.drain(..*packet_samples);
						match encoded {
							Ok(size) => return Some(size),
							Err(e) => {
								tracing::warn!("Failed to encode audio: {e}");
								let _ = encoder
									.reset_state()
									.map_err(|e| tracing::warn!("Failed to reset Opus encoder state: {e}"));
							},
						}
						continue;
					}
				},
			}
			let mut frame = match frame_rx.recv() {
				Ok(frame) => frame,
				Err(_) => {
					tracing::debug!("The audio clock's channel closed.");
					return None;
				},
			};
			processing.apply(&mut frame.buf);
			match self {
				Self::Opus { pending, .. } => pending.extend_from_slice(&frame.buf),
				Self::Pcm(packetizer) => packetizer.push(&frame.buf),
			}
			// Return the frame for recycling.
			let _ = frame_recycle_tx.try_send(AudioFrame {
				buf: frame.buf,
				capture_ts_ms: 0,
			});
		}
	}
}

impl Format {
	/// The format of a stream as `context` says.
	pub fn new(sample_rate: u32, context: &super::AudioStreamContext, mix: ClientMix) -> Result<Self, ()> {
		let codec = context.codec;
		let stream_config = &context.audio_config.stream_config;
		let channels = stream_config.channels as usize;
		let processing = Processing {
			remix: (usize::from(mix.night.capture_channels) != channels).then(|| Remix {
				settings: mix.night.clone(),
				binaural: Default::default(),
				scratch: Vec::new(),
			}),
			night: NightMode::new(mix.night),
			channels,
			// A PCM stream is not clipped with its sound.
			dvr: mix.dvr.filter(|_| matches!(codec, AudioCodec::Opus)),
		};
		let source = match codec {
			AudioCodec::Pcm(framing) => {
				tracing::debug!(
					"Sending {codec} audio, {} channels, {} sample frames a packet.",
					stream_config.channels,
					framing.frames_per_packet(stream_config.channels)
				);
				PayloadSource::Pcm(PcmPacketizer::new(framing, stream_config.channels))
			},
			AudioCodec::Opus => {
				tracing::debug!(
					"Creating audio encoder with sample rate {sample_rate}, {} channels ({} streams, {} coupled).",
					stream_config.channels,
					stream_config.streams,
					stream_config.coupled_streams,
				);
				let mut encoder = opus::MSEncoder::new(
					sample_rate,
					stream_config.streams,
					stream_config.coupled_streams,
					&stream_config.mapping[..channels],
					opus::Application::LowDelay,
				)
				.map_err(|e| tracing::warn!("Failed to create audio encoder: {e}"))?;
				// Moonlight expects a constant bitrate.
				encoder
					.set_vbr(false)
					.map_err(|e| tracing::warn!("Failed to disable variable bitrate: {e}"))?;
				encoder
					.set_bitrate(opus::Bitrate::Bits(stream_config.bitrate as i32))
					.map_err(|e| tracing::warn!("Failed to set audio bitrate: {e}"))?;
				PayloadSource::Opus {
					encoder,
					packet_samples: (u64::from(sample_rate) * u64::from(context.packet_us()) / 1_000_000) as usize
						* channels,
					pending: Vec::new(),
				}
			},
		};
		Ok(Self {
			source,
			rtp_clock: AudioRtpClock::for_codec(codec, context.packet_duration_ms, stream_config.channels),
			encrypt: context.encrypt_audio,
			processing,
		})
	}
}

pub(crate) struct AudioEncoder {}

impl AudioEncoder {
	/// `formats` brings the format of a client that resumes the stream.
	#[allow(clippy::too_many_arguments)]
	pub fn spawn(
		format: Format,
		formats: crossbeam_channel::Receiver<Format>,
		frame_rx: crossbeam_channel::Receiver<AudioFrame>,
		frame_recycle_tx: crossbeam_channel::Sender<AudioFrame>,
		keys_rx: SessionKeysReceiver,
		plain: Arc<AtomicBool>,
		packet_tx: mpsc::Sender<Vec<u8>>,
		stop: ShutdownManager<SessionShutdownReason>,
		start: StartWaiter,
	) -> Result<(), ()> {
		tracing::debug!("Starting audio encoder.");
		let fec_encoder = ReedSolomon::new(NR_DATA_SHARDS, NR_PARITY_SHARDS)
			.map_err(|e| tracing::warn!("Failed to create FEC encoder: {e}"))?;
		std::thread::Builder::new()
			.name("audio-encode".to_string())
			.spawn(move || {
				AudioEncoderInner { format, formats }.run(
					frame_rx,
					frame_recycle_tx,
					fec_encoder,
					keys_rx,
					plain,
					packet_tx,
					stop,
					start,
				)
			})
			.map_err(|e| tracing::error!("Failed to start audio encode thread: {e}"))?;

		Ok(())
	}
}

/// The RTP header of an audio packet.
fn audio_header(sequence_number: u16, timestamp: u32, ssrc: u32) -> [u8; 12] {
	let mut header = [0u8; 12];
	header[0] = 0x80;
	header[1] = 97;
	header[2..4].copy_from_slice(&sequence_number.to_be_bytes());
	header[4..8].copy_from_slice(&timestamp.to_be_bytes());
	header[8..12].copy_from_slice(&ssrc.to_be_bytes());
	header
}

/// The payload of an AEAD audio packet with `header`: the sealed Opus packet, then the tag. The
/// counter is the header's SSRC (the rollover count) above its sequence number.
fn seal_audio(aead: &Aead, key_id: u32, header: &[u8; 12], opus: &[u8]) -> Option<Vec<u8>> {
	let sequence_number = u16::from_be_bytes([header[2], header[3]]);
	let rollover = u32::from_be_bytes(header[8..12].try_into().ok()?);
	let counter = (u64::from(rollover) << 16) | u64::from(sequence_number);
	let mut payload = opus.to_vec();
	let tag = aead.seal(&stream_nonce(key_id, counter), header, &mut payload)?;
	payload.extend_from_slice(&tag);
	Some(payload)
}

struct AudioEncoderInner {
	format: Format,
	formats: crossbeam_channel::Receiver<Format>,
}

impl AudioEncoderInner {
	#[allow(clippy::too_many_arguments)]
	fn run(
		mut self,
		frame_rx: crossbeam_channel::Receiver<AudioFrame>,
		frame_recycle_tx: crossbeam_channel::Sender<AudioFrame>,
		mut fec_encoder: ReedSolomon,
		keys_rx: SessionKeysReceiver,
		plain: Arc<AtomicBool>,
		packet_tx: mpsc::Sender<Vec<u8>>,
		stop: ShutdownManager<SessionShutdownReason>,
		mut start: StartWaiter,
	) {
		// Trigger session shutdown when the audio encoder stops.
		let _session_stop_token = stop.trigger_shutdown_token(SessionShutdownReason::AudioEncoderStopped);
		let _delay_stop = stop.delay_shutdown_token();

		// Wait for the start signal before entering the encode loop.
		let rt = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("Failed to build tokio runtime for audio encoder");
		if !rt.block_on(start.wait(&stop)) {
			tracing::debug!("Audio encoder stopped before start signal.");
			return;
		}

		let mut sequence_number = 0u16;

		// For unknown reasons, the RS parity matrix computed by our RS implementation.
		// doesn't match the one Nvidia uses for audio data. I'm not exactly sure why,
		// but we can simply replace it with the matrix generated by OpenFEC which
		// works correctly. This is possible because the data and FEC shard count is
		// constant and known in advance.
		// Source: https://github.com/moonlight-stream/moonlight-common-c/blob/5de4a5b85a28d8d639482a1a105c3a06eb67a2fd/src/RtpAudioQueue.c#L57.
		// TODO: Find a way to fix this, it is very ugly..
		fec_encoder
			.set_parity_matrix(&[0x77, 0x40, 0x38, 0x0e, 0xc7, 0xa7, 0x0d, 0x6c])
			.expect("Moonlight audio parity matrix must match Reed-Solomon shard layout");
		let mut fec_encoder = fec_rs::ShardByShard::new(&fec_encoder);

		let mut shards = vec![vec![0u8; MAX_SHARD_SIZE]; NR_TOTAL_SHARDS];

		// These values will be used for the parity shards, but they need to be copied from the first data shard.
		let mut base_sequence_number = 0u16;
		let mut base_timestamp = 0u32;
		let mut base_ssrc = 0u32;

		// How often the sequence number wrapped: with it, the 64-bit counter of AEAD packets.
		let mut rollover = 0u32;
		let mut aead = AeadCache::new(Aead::audio);

		// A buffer for an audio sample after it has been encoded; its size caps the packet. It also
		// holds the largest PCM packet (1200 bytes).
		const { assert!(MAX_OPUS_PACKET_SIZE >= 1200) };
		let mut encoded_audio = vec![0u8; MAX_OPUS_PACKET_SIZE];

		// Pre-seed the recycling pipeline with empty frames.
		for _ in 0..3 {
			let _ = frame_recycle_tx.send(AudioFrame {
				buf: Vec::new(),
				capture_ts_ms: 0,
			});
		}

		while !stop.is_shutdown_triggered() {
			// A resuming client's format starts with a whole FEC block. The sequence number only
			// goes up, as it is part of the nonce.
			if let Ok(format) = self.formats.try_recv() {
				self.format = format;
				let partial = sequence_number as usize % NR_DATA_SHARDS;
				if partial != 0 {
					sequence_number = sequence_number.wrapping_add((NR_DATA_SHARDS - partial) as u16);
					if sequence_number == 0 {
						rollover = rollover.wrapping_add(1);
					}
					fec_encoder.reset_force();
				}
			}
			let Format {
				source,
				rtp_clock,
				encrypt,
				processing,
			} = &mut self.format;
			// Read current keys from watch channel.
			let keys = keys_rx.borrow().clone();
			// A browser gets plain Opus, over a connection that is encrypted already.
			let encrypt = *encrypt && !plain.load(Ordering::Relaxed);
			// A client that asked for AEAD audio (`x-rl-audio.aead:1`) gets it when audio is encrypted.
			let sealed = encrypt && keys.ciphers.audio_aead;
			let limit = if sealed {
				MAX_AEAD_OPUS_PACKET_SIZE
			} else {
				MAX_OPUS_PACKET_SIZE
			};

			// Timestamp advances only after a packet has been successfully encoded.
			let Some(encoded_size) = source.next(&frame_rx, &frame_recycle_tx, &mut encoded_audio[..limit], processing)
			else {
				break;
			};
			if let Some(tap) = &processing.dvr {
				tap.audio(std::time::Instant::now(), &encoded_audio[..encoded_size]);
			}

			// The header the packet will have. An AEAD packet carries the rollover count in the
			// SSRC, and authenticates the header.
			let ssrc = if sealed { rollover } else { 0 };
			let header = audio_header(sequence_number, rtp_clock.peek(), ssrc);

			// Encrypt the audio data if encryption is enabled.
			let payload = match encrypt {
				true if sealed => {
					aead.update(&keys);
					let payload = aead.get().and_then(|aead| {
						seal_audio(
							aead,
							keys.remote_input_key_id as u32,
							&header,
							&encoded_audio[..encoded_size],
						)
					});
					match payload {
						Some(payload) => payload,
						None => {
							tracing::warn!("Failed to seal audio.");
							continue;
						},
					}
				},
				true => {
					let iv = keys.remote_input_key_id as u32 + sequence_number as u32;
					let mut iv = iv.to_be_bytes().to_vec();
					iv.extend([0u8; 12]);
					match encrypt_cbc(&encoded_audio[..encoded_size], &keys.remote_input_key, &iv) {
						Ok(payload) => payload,
						Err(e) => {
							tracing::warn!("Failed to encrypt audio: {e}");
							continue;
						},
					}
				},
				false => encoded_audio[..encoded_size].to_vec(),
			};

			// Advance only when an audio packet is ready to transmit; errors must
			// not create a gap in the FEC block's inferred base timestamp.
			let timestamp = rtp_clock.next_timestamp();

			let shard = &mut shards[sequence_number as usize % NR_DATA_SHARDS];

			{
				// Set the RTP header in the memory of the shard.
				let rtp_header = unsafe { &mut *(shard.as_mut_ptr() as *mut RtpHeader) };
				rtp_header.header = 0x80u8.to_be();
				rtp_header.packet_type = 97u8.to_be();
				rtp_header.sequence_number = sequence_number.to_be();
				rtp_header.timestamp = timestamp.to_be();
				rtp_header.ssrc = ssrc.to_be();

				// For FEC, copy the sequence number and timestamp of the first of the sequence of audio packets.
				if (sequence_number as usize).is_multiple_of(NR_DATA_SHARDS) {
					// Copy some values, but note that they are big-endian (as expected by Moonlight).
					base_sequence_number = rtp_header.sequence_number;
					base_timestamp = rtp_header.timestamp;
					// A client of AEAD audio rebuilds a lost packet's header, which it authenticates,
					// with the block's SSRC.
					base_ssrc = rtp_header.ssrc;
				}
			}

			sequence_number = sequence_number.wrapping_add(1);
			if sequence_number == 0 {
				rollover = rollover.wrapping_add(1);
			}

			// Copy the payload to the shard.
			unsafe {
				std::ptr::copy_nonoverlapping(
					payload.as_ptr(),
					shard.as_mut_ptr().add(std::mem::size_of::<RtpHeader>()),
					payload.len(),
				);
			}

			// Crop the shard to the length that we want to send it.
			let data_shard_size = std::mem::size_of::<RtpHeader>() + payload.len();
			let data_shard = shard[..data_shard_size].to_vec();

			if packet_tx.blocking_send(data_shard).is_err() {
				tracing::debug!("Failed to send packet over channel, channel is likely closed.");
				break;
			}

			{
				// Create a view of just the data itself for encoding.
				let mut shards: Vec<&mut [u8]> = shards.iter_mut().map(|s| &mut s[..data_shard_size]).collect();
				if let Err(e) = fec_encoder.encode(&mut shards) {
					tracing::warn!("Failed to encode data shard in FEC block: {e}");
				}
			}

			// If the last packet, compute and send parity shards.
			if (sequence_number as usize).is_multiple_of(NR_DATA_SHARDS) {
				if fec_encoder.reset().is_err() {
					tracing::warn!("Parity is not ready, but we were expecting it to be ready.");
					fec_encoder.reset_force();
					continue;
				}

				for (shard_index, shard) in shards[NR_DATA_SHARDS..].iter_mut().enumerate() {
					{
						let rtp_header = unsafe { &mut *(shard.as_mut_ptr() as *mut RtpHeader) };
						rtp_header.sequence_number = (sequence_number + shard_index as u16).to_be();
						rtp_header.packet_type = 127u8.to_be();
						rtp_header.timestamp = 0u32.to_be();
						rtp_header.ssrc = 0u32.to_be();
					}

					// Make room for the AudioFecHeader by moving the payload back.
					unsafe {
						std::ptr::copy(
							shard.as_mut_ptr().add(std::mem::size_of::<RtpHeader>()),
							shard
								.as_mut_ptr()
								.add(std::mem::size_of::<RtpHeader>() + std::mem::size_of::<AudioFecHeader>()),
							payload.len(),
						);
					}

					{
						let fec_header = unsafe {
							&mut *(shard.as_mut_ptr().add(std::mem::size_of::<RtpHeader>()) as *mut AudioFecHeader)
						};
						fec_header.shard_index = (shard_index as u8).to_be();
						fec_header.payload_type = 97u8.to_be();
						fec_header.base_sequence_number = base_sequence_number;
						fec_header.base_timestamp = base_timestamp;
						fec_header.ssrc = base_ssrc;
					}

					let parity_shard_size =
						std::mem::size_of::<RtpHeader>() + std::mem::size_of::<AudioFecHeader>() + payload.len();
					let parity_shard = shard[..parity_shard_size].to_vec();

					if packet_tx.blocking_send(parity_shard).is_err() {
						tracing::debug!("Failed to send packet over channel, channel is likely closed.");
						break;
					}
				}
			}
		}

		tracing::debug!("Audio encoder stopped.");
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::SessionKeyData;
	use crate::session::stream::audio::AudioChannels;
	use crate::session::stream::audio::pcm::{AudioCodec, PcmFraming, PcmPacketizer};
	use crate::session::stream::cipher::{Cipher, SessionCiphers};

	#[test]
	fn aead_packets_carry_the_rollover_and_authenticate_the_header() {
		for cipher in [Cipher::Aes128Gcm, Cipher::ChaCha20Poly1305] {
			let keys = SessionKeyData {
				remote_input_key: vec![3; 16],
				remote_input_key_id: 9,
				ids: crate::session::stream::client_ids::ClientIds::generate(),
				ciphers: SessionCiphers {
					cipher,
					audio_aead: true,
				},
			};
			let aead = Aead::audio(cipher, &keys).unwrap();
			let header = audio_header(0xFFFF, 1234, 2);
			assert_eq!(header, [0x80, 97, 0xFF, 0xFF, 0, 0, 0x04, 0xD2, 0, 0, 0, 2]);
			let payload = seal_audio(&aead, 9, &header, &[5; 30]).unwrap();
			assert_eq!(payload.len(), 30 + TAG_SIZE);

			// The client opens it with the counter from the header, and the header as associated
			// data.
			let (body, tag) = payload.split_at(30);
			let nonce = stream_nonce(9, (2 << 16) | 0xFFFF);
			let mut opus = body.to_vec();
			assert!(aead.open(&nonce, &header, &mut opus, tag.try_into().unwrap()));
			assert_eq!(opus, [5; 30]);

			// A changed timestamp (as a wrong FEC rebuild would make) or SSRC fails.
			for index in [4, 11] {
				let mut other = header;
				other[index] ^= 1;
				assert!(!aead.open(&nonce, &other, &mut body.to_vec(), tag.try_into().unwrap()));
			}
		}
	}

	#[test]
	fn pcm_timestamps_step_by_the_framing() {
		let cases = [
			(PcmFraming::Milliseconds, AudioChannels::Stereo, 5),
			(PcmFraming::Milliseconds, AudioChannels::Surround51, 2),
			(PcmFraming::Milliseconds, AudioChannels::Surround71, 1),
			(PcmFraming::Milliseconds, AudioChannels::Surround714, 1),
			(PcmFraming::Frames, AudioChannels::Stereo, 300),
			(PcmFraming::Frames, AudioChannels::Surround51, 100),
			(PcmFraming::Frames, AudioChannels::Surround71, 75),
			(PcmFraming::Frames, AudioChannels::Surround714, 50),
		];
		for (framing, channels, step) in cases {
			// The Opus packet duration does not matter for PCM.
			let mut clock = AudioRtpClock::for_codec(AudioCodec::Pcm(framing), 10, channels);
			let timestamps: Vec<u32> = (0..4).map(|_| clock.next_timestamp()).collect();
			assert_eq!(timestamps, [0, step, 2 * step, 3 * step], "{framing:?} {channels}");
		}
		let mut opus = AudioRtpClock::for_codec(AudioCodec::Opus, 10, AudioChannels::Stereo);
		assert_eq!([opus.next_timestamp(), opus.next_timestamp()], [0, 10]);
	}

	#[test]
	fn pcm_payloads_come_from_several_sink_frames() {
		// 5.1 in 2 ms packets (96 sample frames) from 5 ms sink frames (240 sample frames).
		let channels = AudioChannels::Surround51;
		let mut source = PayloadSource::Pcm(PcmPacketizer::new(PcmFraming::Milliseconds, channels));
		let (frame_tx, frame_rx) = crossbeam_channel::bounded(8);
		let (recycle_tx, recycle_rx) = crossbeam_channel::bounded(8);
		for _ in 0..4 {
			frame_tx
				.send(AudioFrame {
					buf: vec![0.25; 240 * 6],
					capture_ts_ms: 0,
				})
				.unwrap();
		}
		drop(frame_tx);
		let mut out = [0u8; 1400];
		let mut sizes = Vec::new();
		let mut processing = Processing {
			night: NightMode::new(Arc::new(crate::session::stream::audio::StreamAudio::stereo(false))),
			remix: None,
			channels: 2,
			dvr: None,
		};
		while let Some(size) = source.next(&frame_rx, &recycle_tx, &mut out, &mut processing) {
			assert!(
				out[..size]
					.as_chunks::<2>()
					.0
					.iter()
					.all(|b| i16::from_le_bytes(*b) == 8192)
			);
			sizes.push(size);
		}
		// 960 sample frames make ten whole packets of 1152 bytes; the rest waits.
		assert_eq!(sizes, vec![1152; 10]);
		assert_eq!(recycle_rx.len(), 4);
	}

	#[test]
	fn timestamps_match_moonlight_audio_fec_block_layout() {
		for duration_ms in [5, 10] {
			let mut clock = AudioRtpClock::new(duration_ms);
			for block in 0..3u32 {
				let timestamps = [
					clock.next_timestamp(),
					clock.next_timestamp(),
					clock.next_timestamp(),
					clock.next_timestamp(),
				];
				let base = block * 4 * duration_ms;
				for (index, timestamp) in timestamps.into_iter().enumerate() {
					assert_eq!(timestamp, base + index as u32 * duration_ms);
					// The receiver infers a common FEC base timestamp from any
					// packet's timestamp and its index inside the four-shard block.
					assert_eq!(timestamp - index as u32 * duration_ms, base);
				}
			}
		}
	}

	#[test]
	fn timestamps_wrap_without_overflow() {
		let mut clock = AudioRtpClock {
			next_timestamp_ms: u32::MAX - 4,
			packet_duration_ms: 5,
		};
		assert_eq!(clock.next_timestamp(), u32::MAX - 4);
		assert_eq!(clock.next_timestamp(), 0);
		assert_eq!(clock.next_timestamp(), 5);
	}
}
