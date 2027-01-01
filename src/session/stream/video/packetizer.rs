use fec_rs::ReedSolomon;
use std::collections::{HashMap, hash_map::Entry};
use std::time::Instant;

use crate::session::SessionKeysReceiver;
use crate::session::stream::cipher::{Aead, Cipher};

use crate::session::stream::video::gf16;
use crate::session::stream::video::shard_batch::{ShardBatch, ShardBuf};

/// Maximum allowed number of shards in the encoder (data + parity).
pub(crate) const MAX_SHARDS: usize = 255;

pub(crate) const NV_VIDEO_PACKET_SIZE: usize = 16;
/// The multiFecFlags of every packet.
const MULTI_FEC_FLAGS: u8 = 0x10;
/// In multiFecFlags: a PyroWave packet starts with a block (record framing).
const RECORD_START: u8 = 0x80;
const RTP_HEADER_SIZE: usize = 12;
const PADDING_SIZE: usize = 4;
/// Byte offset where the NvVideoPacket starts within a shard.
const NV_PACKET_OFFSET: usize = RTP_HEADER_SIZE + PADDING_SIZE;
/// Byte offset where the payload starts within a shard.
const PAYLOAD_OFFSET: usize = NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE;

/// Size of the per-shard encryption prefix: iv(12) + frameNumber(4) + tag(16).
const ENC_PREFIX_SIZE: usize = 12 + 4 + 16;

/// Two-bit current and last block indices in `multiFecBlocks`.
const MAX_FEC_BLOCKS: usize = 4;
/// Ten-bit data count in `fecInfo`; zero does not represent 1024.
const MAX_DATA_SHARDS_PER_BLOCK: usize = 1023;

/// Choose the wire percentage first: Moonlight derives parity as
/// ceil(data * percentage / 100). Some counts cannot be expressed by an
/// eight-bit percentage, so the client minimum is bounded by both limits.
fn fec_parameters(data_shards: usize, percentage: u8, minimum: u32) -> (usize, usize) {
	let max_parity = MAX_SHARDS.saturating_sub(data_shards);
	let minimum = (minimum as usize).min(max_parity);
	let minimum_percentage = if minimum == 0 {
		0
	} else {
		(minimum - 1) * 100 / data_shards + 1
	};
	let max_percentage = (max_parity * 100 / data_shards).min(u8::MAX as usize);
	let percentage = (percentage as usize).max(minimum_percentage).min(max_percentage);
	((data_shards * percentage).div_ceil(100), percentage)
}

#[repr(u8)]
enum RtpFlag {
	ContainsPicData = 0x1,
	EndOfFrame = 0x2,
	StartOfFrame = 0x4,
}

/// In `extraFlags`: the frame is a long-term reference the client acknowledges with control
/// message 0x0350 once it decoded it.
pub(crate) const EXTRA_FLAG_LTR_FRAME: u8 = 0x01;

/// The frame types of the video frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
	Predicted = 1,
	Key = 2,
	/// The first frame after a reference frame invalidation: the client drops frames
	/// until it receives one.
	Recovery = 5,
}

#[derive(Debug)]
#[repr(C)]
struct VideoFrameHeader {
	header_type: u8,
	frame_processing_latency: u16,
	frame_type: u8,
	last_payload_len: u32,
}

const VIDEO_FRAME_HEADER_SIZE: usize = 8;

impl VideoFrameHeader {
	fn serialize(&self, buffer: &mut [u8]) {
		buffer[0] = self.header_type;
		buffer[1..3].copy_from_slice(&self.frame_processing_latency.to_le_bytes());
		buffer[3] = self.frame_type;
		buffer[4..8].copy_from_slice(&self.last_payload_len.to_le_bytes());
	}
}

/// Write an RTP header directly into a byte slice at offset 0.
fn write_rtp_header(buf: &mut [u8], sequence_number: u16, timestamp: u32) {
	buf[0] = 0x90;
	buf[1] = 0; // packet_type
	buf[2..4].copy_from_slice(&sequence_number.to_be_bytes());
	buf[4..8].copy_from_slice(&timestamp.to_be_bytes());
	buf[8..12].copy_from_slice(&0u32.to_be_bytes()); // ssrc
}

/// Write an NvVideoPacket directly into a byte slice.
#[allow(clippy::too_many_arguments)]
fn write_nv_video_packet(
	buf: &mut [u8],
	stream_packet_index: u32,
	frame_index: u32,
	flags: u8,
	extra_flags: u8,
	multi_fec_flags: u8,
	multi_fec_blocks: u8,
	fec_info: u32,
) {
	buf[0..4].copy_from_slice(&stream_packet_index.to_le_bytes());
	buf[4..8].copy_from_slice(&frame_index.to_le_bytes());
	buf[8] = flags;
	buf[9] = extra_flags;
	buf[10] = multi_fec_flags;
	buf[11] = multi_fec_blocks;
	buf[12..16].copy_from_slice(&fec_info.to_le_bytes());
}

/// Copy bytes from the logical [header ++ encoded_data] stream into a
/// destination slice, without materializing the concatenation.
fn copy_header_and_data(
	dst: &mut [u8],
	header: &[u8; VIDEO_FRAME_HEADER_SIZE],
	encoded_data: &[u8],
	offset: usize,
	len: usize,
) {
	let total = VIDEO_FRAME_HEADER_SIZE + encoded_data.len();
	let end = (offset + len).min(total);
	let mut written = 0;

	if offset < VIDEO_FRAME_HEADER_SIZE {
		let header_end = VIDEO_FRAME_HEADER_SIZE.min(end);
		let n = header_end - offset;
		dst[written..written + n].copy_from_slice(&header[offset..header_end]);
		written += n;
		if end > VIDEO_FRAME_HEADER_SIZE {
			let n = end - VIDEO_FRAME_HEADER_SIZE;
			dst[written..written + n].copy_from_slice(&encoded_data[..n]);
		}
	} else {
		let data_start = offset - VIDEO_FRAME_HEADER_SIZE;
		let data_end = end - VIDEO_FRAME_HEADER_SIZE;
		let n = data_end - data_start;
		dst[written..written + n].copy_from_slice(&encoded_data[data_start..data_end]);
	}
}

/// The most bytes of a frame that still get their FEC share with `packet_size` packets: four
/// blocks of data and parity. An eighth is kept free for PyroWave's padding records.
pub(crate) fn frame_capacity(packet_size: usize, fec_percentage: u8) -> usize {
	let data_shards_per_block = MAX_SHARDS * 100 / (100 + fec_percentage as usize);
	let bytes = MAX_FEC_BLOCKS * data_shards_per_block * packet_size.saturating_sub(NV_VIDEO_PACKET_SIZE);
	(bytes - bytes / 8).saturating_sub(VIDEO_FRAME_HEADER_SIZE)
}

pub(crate) struct Packetizer {
	fec_encoders: HashMap<(usize, usize), ReedSolomon>,
	/// Watch channel for encryption keys — read eagerly per `packetize()` call.
	keys_rx: SessionKeysReceiver,
	/// Whether video encryption is enabled by the client.
	encrypt: bool,
	/// The AEAD of video encryption (AES-128-GCM, or ChaCha20-Poly1305 for a client that picked
	/// it), `None` when disabled or uninitialized.
	cipher: Option<Aead>,
	/// Last seen `remote_input_key_id` — used to detect key rotation.
	last_key_id: i64,
	/// The cipher `cipher` was made for.
	last_cipher: Cipher,
	/// Monotonically increasing IV counter (one increment per encrypted shard).
	gcm_iv_counter: u64,
	/// The GF(2^16) encoder, reshaped for each block.
	gf16_encoder: Option<reed_solomon_simd::ReedSolomonEncoder>,
}

impl Packetizer {
	pub fn new(encrypt: bool, keys_rx: SessionKeysReceiver) -> Self {
		Self {
			fec_encoders: HashMap::new(),
			keys_rx,
			encrypt,
			cipher: None,
			last_key_id: i64::MIN,
			last_cipher: Cipher::default(),
			gcm_iv_counter: 0,
			gf16_encoder: None,
		}
	}

	/// Encrypt the packets from now on, or no more.
	pub fn set_encrypt(&mut self, encrypt: bool) {
		self.encrypt = encrypt;
	}

	/// Update the cipher if the encryption key has rotated.
	/// Called eagerly at the start of each `packetize()` call.
	fn maybe_update_cipher(&mut self) {
		if !self.encrypt {
			return;
		}
		let keys = &*self.keys_rx.borrow();
		let cipher = keys.ciphers.cipher;
		let new_key = keys.remote_input_key_id != self.last_key_id;
		if !new_key && cipher == self.last_cipher {
			return;
		}
		self.last_key_id = keys.remote_input_key_id;
		self.last_cipher = cipher;
		self.cipher = Aead::session(cipher, keys);
		if self.cipher.is_none() {
			tracing::error!(
				"Video encryption key must be exactly 16 bytes, got {}",
				keys.remote_input_key.len()
			);
			return;
		}
		// Only a new key starts the IV counter again: a change of cipher alone may return to a key
		// that sealed with the counter's earlier values.
		if new_key {
			self.gcm_iv_counter = 0;
		}
		tracing::debug!(
			"Video encryption cipher updated for key_id={}: {cipher:?}",
			self.last_key_id
		);
	}

	/// Pre-create FEC encoders for all possible block sizes to avoid
	/// expensive ReedSolomon matrix construction during frame processing.
	/// Frames that need more than four blocks have larger blocks with less
	/// parity, so every size that can carry parity is covered.
	pub fn warm_up(&mut self, fec_percentage: u8, minimum_fec_packets: u32) {
		for nr_data_shards in 1..MAX_SHARDS {
			let (nr_parity_shards, _) = fec_parameters(nr_data_shards, fec_percentage, minimum_fec_packets);
			if nr_parity_shards > 0 {
				let _ = self.get_fec_encoder(nr_data_shards, nr_parity_shards);
			}
		}

		tracing::debug!("FEC encoder cache warmed with {} entries.", self.fec_encoders.len());
	}

	/// Packetize an encoded frame into a batch of network-ready shards.
	///
	/// Returns a `ShardBatch` containing all data + parity shards packed
	/// contiguously in a single allocation per frame.
	#[allow(clippy::too_many_arguments)]
	pub fn packetize(
		&mut self,
		encoded_data: &[u8],
		frame_type: FrameType,
		extra_flags: u8,
		requested_packet_size: usize,
		minimum_fec_packets: u32,
		fec_percentage: u8,
		frame_number: u32,
		sequence_number: &mut u32,
		rtp_timestamp: u32,
		frame_processing_latency: u16,
		record_starts: Option<&[bool]>,
	) -> Result<ShardBatch, ()> {
		// Eagerly read current encryption key and update cipher if rotated.
		self.maybe_update_cipher();

		tracing::trace!(
			"Packetizing frame {}, size={}, type={:?}",
			frame_number,
			encoded_data.len(),
			frame_type
		);

		let requested_shard_payload_size = requested_packet_size - NV_VIDEO_PACKET_SIZE;
		let packet_data_len = VIDEO_FRAME_HEADER_SIZE + encoded_data.len();
		let last_shard_size = packet_data_len % requested_shard_payload_size;
		let last_shard_size = if last_shard_size == 0 {
			requested_shard_payload_size
		} else {
			last_shard_size
		};

		let video_frame_header = VideoFrameHeader {
			header_type: 0x01,
			frame_processing_latency,
			frame_type: frame_type as u8,
			last_payload_len: last_shard_size as u32,
		};

		let mut header_bytes = [0u8; VIDEO_FRAME_HEADER_SIZE];
		video_frame_header.serialize(&mut header_bytes);

		// The total size of a shard (RTP + padding + NvVideoPacket + payload).
		let requested_shard_size = PAYLOAD_OFFSET + requested_shard_payload_size;

		// When encryption is enabled, reserve space for the per-shard prefix.
		let prefix_size = if self.cipher.is_some() { ENC_PREFIX_SIZE } else { 0 };

		let nr_data_shards = packet_data_len.div_ceil(requested_shard_payload_size);
		assert!(nr_data_shards != 0);
		if nr_data_shards > MAX_FEC_BLOCKS * MAX_DATA_SHARDS_PER_BLOCK {
			tracing::warn!("Encoded frame {frame_number} needs {nr_data_shards} packets, exceeding the wire limit.");
			return Err(());
		}

		// As few blocks as the percentage allows, split evenly so every block
		// gets the same protection (RFC 5052, section 9.1). A frame that needs
		// more than four blocks gets four larger ones, each with the parity that
		// still fits, and none once a block is too large for any.
		let data_shards_per_block = MAX_SHARDS * 100 / (100 + fec_percentage as usize);
		let nr_blocks = nr_data_shards.div_ceil(data_shards_per_block).min(MAX_FEC_BLOCKS);
		let (shards_per_block, larger_blocks) = (nr_data_shards / nr_blocks, nr_data_shards % nr_blocks);
		// Last block occupies bits 6-7, current block bits 4-5.
		let last_block_index = (nr_blocks as u8 - 1) << 6;

		tracing::trace!("Sending {nr_blocks} blocks of video data.");

		// Count parity before allocating so each block can be written in its final position.
		let blocks = (0..nr_blocks).map(|block_index| {
			let start = block_index * shards_per_block + block_index.min(larger_blocks);
			let data = shards_per_block + usize::from(block_index < larger_blocks);
			let (parity, percentage) = fec_parameters(data, fec_percentage, minimum_fec_packets);
			(start..start + data, parity, percentage)
		});
		let total_parity: usize = blocks.clone().map(|(_, parity, _)| parity).sum();

		let t_alloc = Instant::now();
		let mut all_shards = ShardBatch::new(nr_data_shards + total_parity, prefix_size + requested_shard_size);
		let total_alloc_us = t_alloc.elapsed().as_micros();
		let mut total_data_write_us = 0u128;
		let mut total_fec_encoder_us = 0u128;
		let mut total_fec_compute_us = 0u128;
		let mut total_fec_headers_us = 0u128;

		let mut offset = 0;
		for (block_index, (data, nr_parity_shards, fec_percentage)) in blocks.enumerate() {
			let nr_data_shards = data.len();
			let total_shards = nr_data_shards + nr_parity_shards;
			let mut shard_buf = all_shards.block_mut(offset, total_shards, prefix_size);
			offset += total_shards;

			let t_fec_encoder = Instant::now();
			let encoder = if nr_parity_shards > 0 {
				Some(self.get_fec_encoder(nr_data_shards, nr_parity_shards)?)
			} else {
				None
			};
			total_fec_encoder_us += t_fec_encoder.elapsed().as_micros();

			tracing::trace!(
				"Sending block {block_index} with {nr_data_shards} data shards and {nr_parity_shards} parity shards."
			);

			let t_data_write = Instant::now();

			// Write data shards directly into the flat buffer.
			for (block_shard_index, data_shard_index) in data.enumerate() {
				let payload_start = data_shard_index * requested_shard_payload_size;
				let payload_len = requested_shard_payload_size.min(packet_data_len - payload_start);

				let shard = shard_buf.shard_mut(block_shard_index);

				// Write RTP header.
				write_rtp_header(shard, *sequence_number as u16, rtp_timestamp);

				// Padding (4 bytes of zeros) is already zeroed.

				// Write NvVideoPacket header.
				let mut flags = RtpFlag::ContainsPicData as u8;
				if block_shard_index == 0 {
					flags |= RtpFlag::StartOfFrame as u8;
				}
				if block_shard_index == nr_data_shards - 1 {
					flags |= RtpFlag::EndOfFrame as u8;
				}
				write_nv_video_packet(
					&mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE],
					*sequence_number << 8,
					frame_number,
					flags,
					extra_flags,
					// A PyroWave packet that starts with a block is marked for record framing.
					if record_starts.is_some_and(|starts| starts.get(data_shard_index) == Some(&true)) {
						MULTI_FEC_FLAGS | RECORD_START
					} else {
						MULTI_FEC_FLAGS
					},
					((block_index as u8) << 4) | last_block_index,
					(block_shard_index << 12 | nr_data_shards << 22 | fec_percentage << 4) as u32,
				);

				// Copy payload from [header ++ encoded_data].
				copy_header_and_data(
					&mut shard[PAYLOAD_OFFSET..],
					&header_bytes,
					encoded_data,
					payload_start,
					payload_len,
				);

				// Remaining bytes are already zero (padding for undersized last shard).

				*sequence_number += 1;
			}

			total_data_write_us += t_data_write.elapsed().as_micros();

			if let Some(encoder) = encoder {
				// Create FEC-compatible slice views into the flat buffer.
				let mut fec_slices = shard_buf.as_fec_slices();

				let t_fec_compute = Instant::now();

				encoder
					.encode(&mut fec_slices)
					.map_err(|e| tracing::warn!("Failed to encode packet as FEC shards: {e}"))?;

				total_fec_compute_us += t_fec_compute.elapsed().as_micros();

				let t_fec_headers = Instant::now();

				// Write headers for parity shards. FEC overwrites the entire shard
				// content, so we patch the fields Moonlight needs afterward.
				for block_shard_index in 0..nr_parity_shards {
					let shard = shard_buf.shard_mut(nr_data_shards + block_shard_index);

					write_rtp_header(shard, *sequence_number as u16, rtp_timestamp);

					// NvVideoPacket fields that Moonlight needs.
					let nv = &mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE];
					nv[4..8].copy_from_slice(&frame_number.to_le_bytes()); // frame_index
					nv[11] = ((block_index as u8) << 4) | last_block_index; // multi_fec_blocks
					let fec_info = ((nr_data_shards + block_shard_index) << 12
						| nr_data_shards << 22
						| fec_percentage << 4) as u32;
					nv[12..16].copy_from_slice(&fec_info.to_le_bytes()); // fec_info

					*sequence_number += 1;
				}

				total_fec_headers_us += t_fec_headers.elapsed().as_micros();
			}

			self.encrypt(&mut shard_buf, total_shards, frame_number)?;
		}

		tracing::trace!("Finished sending frame {frame_number}.");
		tracing::trace!(
			"Packetize breakdown: alloc_us={total_alloc_us} data_write_us={total_data_write_us} fec_encoder_us={total_fec_encoder_us} fec_compute_us={total_fec_compute_us} fec_headers_us={total_fec_headers_us}",
		);

		Ok(all_shards)
	}

	/// Packetize an encoded frame with GF(2^16) FEC (see [`gf16`]), for a client that asked for it.
	#[allow(clippy::too_many_arguments)]
	pub fn packetize_gf16(
		&mut self,
		encoded_data: &[u8],
		frame_type: FrameType,
		extra_flags: u8,
		requested_packet_size: usize,
		minimum_fec_packets: u32,
		fec_percentage: u8,
		frame_number: u32,
		sequence_number: &mut u32,
		rtp_timestamp: u32,
		frame_processing_latency: u16,
	) -> Result<ShardBatch, ()> {
		self.maybe_update_cipher();

		let shard_size = gf16::shard_size(requested_packet_size - NV_VIDEO_PACKET_SIZE).ok_or(())?;
		let frame_len = VIDEO_FRAME_HEADER_SIZE + encoded_data.len();
		let nr_data_shards = frame_len.div_ceil(shard_size);
		let Some(blocks) = gf16::blocks(nr_data_shards, fec_percentage, minimum_fec_packets) else {
			tracing::warn!("Encoded frame {frame_number} needs {nr_data_shards} packets, exceeding the wire limit.");
			return Err(());
		};
		let header = VideoFrameHeader {
			header_type: 0x01,
			frame_processing_latency,
			frame_type: frame_type as u8,
			last_payload_len: (frame_len - (nr_data_shards - 1) * shard_size) as u32,
		};
		let mut header_bytes = [0u8; VIDEO_FRAME_HEADER_SIZE];
		header.serialize(&mut header_bytes);

		let shard_offset = PAYLOAD_OFFSET + gf16::BLOCK_HEADER_SIZE;
		let packet_size = shard_offset + shard_size;
		let prefix_size = if self.cipher.is_some() { ENC_PREFIX_SIZE } else { 0 };
		let block_count = blocks.len();
		// Moonlight's 2-bit block fields cannot count 16 blocks; the block header does.
		let last_block_index = ((block_count - 1).min(3) as u8) << 6;
		let total_parity: usize = blocks.iter().map(|&(_, _, parity)| parity).sum();
		let mut all_shards = ShardBatch::new(nr_data_shards + total_parity, prefix_size + packet_size);
		let mut offset = 0;
		for (block_index, &(start, data_shards, parity_shards)) in blocks.iter().enumerate() {
			let total_shards = data_shards + parity_shards;
			let mut shard_buf = all_shards.block_mut(offset, total_shards, prefix_size);
			offset += total_shards;
			for index in 0..data_shards {
				let offset = (start + index) * shard_size;
				copy_header_and_data(
					&mut shard_buf.shard_mut(index)[shard_offset..],
					&header_bytes,
					encoded_data,
					offset,
					shard_size.min(frame_len - offset),
				);
			}
			if parity_shards > 0 {
				let failed = |e| tracing::warn!("Failed to encode GF(2^16) parity: {e}");
				let encoder = match self.gf16_encoder.as_mut() {
					Some(encoder) => {
						encoder.reset(data_shards, parity_shards, shard_size).map_err(failed)?;
						encoder
					},
					None => self.gf16_encoder.insert(
						reed_solomon_simd::ReedSolomonEncoder::new(data_shards, parity_shards, shard_size)
							.map_err(failed)?,
					),
				};
				for index in 0..data_shards {
					encoder
						.add_original_shard(&shard_buf.shard_mut(index)[shard_offset..])
						.map_err(failed)?;
				}
				let result = encoder.encode().map_err(failed)?;
				for (index, recovery) in result.recovery_iter().enumerate() {
					shard_buf.shard_mut(data_shards + index)[shard_offset..].copy_from_slice(recovery);
				}
			}
			for index in 0..total_shards {
				let shard = shard_buf.shard_mut(index);
				write_rtp_header(shard, *sequence_number as u16, rtp_timestamp);
				let mut flags = RtpFlag::ContainsPicData as u8;
				if index == 0 {
					flags |= RtpFlag::StartOfFrame as u8;
				}
				if index + 1 == data_shards {
					flags |= RtpFlag::EndOfFrame as u8;
				}
				write_nv_video_packet(
					&mut shard[NV_PACKET_OFFSET..NV_PACKET_OFFSET + NV_VIDEO_PACKET_SIZE],
					*sequence_number << 8,
					frame_number,
					flags,
					extra_flags,
					MULTI_FEC_FLAGS | gf16::MULTI_FEC_FLAG,
					((block_index.min(3) as u8) << 4) | last_block_index,
					u32::from(fec_percentage) << 4,
				);
				let block = gf16::BlockHeader {
					shard_index: index as u16,
					data_shards: data_shards as u16,
					parity_shards: parity_shards as u16,
					block_index: block_index as u8,
					block_count: block_count as u8,
				};
				shard[PAYLOAD_OFFSET..shard_offset].copy_from_slice(&block.encode());
				*sequence_number += 1;
			}
			self.encrypt(&mut shard_buf, total_shards, frame_number)?;
		}
		Ok(all_shards)
	}

	/// Encrypts each of the `count` shards of `shard_buf` in place, if video encryption is on.
	fn encrypt(&mut self, shard_buf: &mut ShardBuf, count: usize, frame_number: u32) -> Result<(), ()> {
		let Some(cipher) = &self.cipher else {
			return Ok(());
		};
		for shard_index in 0..count {
			// Build the 12-byte IV: bytes 0..8 = counter (LE), byte 11 = 'V'.
			let mut iv = [0u8; 12];
			iv[..8].copy_from_slice(&self.gcm_iv_counter.to_le_bytes());
			iv[11] = b'V';
			self.gcm_iv_counter += 1;

			// Encrypt the shard data in-place, returning a detached 16-byte tag.
			let shard_data = shard_buf.shard_mut(shard_index);
			let tag = cipher
				.seal(&iv, b"", shard_data)
				.ok_or_else(|| tracing::warn!("Failed to encrypt video shard."))?;

			// Fill the encryption prefix: iv(12) + frameNumber(4) + tag(16).
			let prefix = shard_buf.prefix_mut(shard_index);
			prefix[..12].copy_from_slice(&iv);
			prefix[12..16].copy_from_slice(&frame_number.to_le_bytes());
			prefix[16..32].copy_from_slice(&tag);
		}
		Ok(())
	}

	fn get_fec_encoder(&mut self, nr_data_shards: usize, nr_parity_shards: usize) -> Result<&mut ReedSolomon, ()> {
		Ok(match self.fec_encoders.entry((nr_data_shards, nr_parity_shards)) {
			Entry::Occupied(e) => {
				tracing::trace!("Found a FEC encoder for this combination of shards.");
				e.into_mut()
			},
			Entry::Vacant(e) => {
				tracing::trace!("No FEC encoder for this combination of shards, creating a new one.");
				let encoder = e.insert(
					ReedSolomon::new(nr_data_shards, nr_parity_shards)
						.map_err(|e| tracing::warn!("Couldn't create error correction encoder: {e}"))?,
				);
				tracing::trace!("Finished preparing FEC encoder.");

				encoder
			},
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::collections::BTreeMap;

	fn packetizer() -> Packetizer {
		let (_, keys) = tokio::sync::watch::channel(crate::session::SessionKeyData {
			remote_input_key: vec![0x42; 16],
			remote_input_key_id: 1,
			ids: crate::session::stream::client_ids::ClientIds::generate(),
			ciphers: Default::default(),
		});
		Packetizer::new(false, keys)
	}

	/// A frame that exactly fills `data_shards` packets of 80 bytes.
	fn frame(data_shards: usize) -> Vec<u8> {
		(0..data_shards * 64 - VIDEO_FRAME_HEADER_SIZE)
			.map(|index| (index % 251) as u8)
			.collect()
	}

	/// The packets of each block, data first, in block order.
	fn blocks(batch: &ShardBatch) -> Vec<Vec<&[u8]>> {
		let mut blocks = BTreeMap::<u8, Vec<&[u8]>>::new();
		for packet in batch.as_bytes().chunks_exact(batch.shard_size()) {
			blocks.entry((packet[27] >> 4) & 3).or_default().push(packet);
		}
		blocks.into_values().collect()
	}

	/// A block's data count and the parity Moonlight derives from its advertised percentage.
	fn counts(packet: &[u8]) -> (usize, usize) {
		let fec_info = u32::from_le_bytes(packet[28..32].try_into().unwrap()) as usize;
		let (data, percentage) = (fec_info >> 22, (fec_info >> 4) & 0xff);
		(data, (data * percentage).div_ceil(100))
	}

	#[test]
	fn frames_are_split_evenly_across_blocks() {
		for (shards, layout) in [
			(600, vec![(200, 40); 3]),
			(900, vec![(225, 30); 4]),
			(1009, vec![(253, 0), (252, 3), (252, 3), (252, 3)]),
			(4092, vec![(1023, 0); 4]),
		] {
			let data = frame(shards);
			let batch = packetizer()
				.packetize(&data, FrameType::Key, 0, 80, 2, 20, 1, &mut 0, 0, 0, None)
				.unwrap();
			let blocks = blocks(&batch);
			let wire: Vec<_> = blocks.iter().map(|block| counts(block[0])).collect();
			assert_eq!(wire, layout, "{shards} data packets");
			let sent: Vec<u8> = blocks
				.iter()
				.flat_map(|block| &block[..counts(block[0]).0])
				.flat_map(|packet| &packet[PAYLOAD_OFFSET..])
				.copied()
				.collect();
			assert!(sent[VIDEO_FRAME_HEADER_SIZE..] == data[..], "{shards} data packets");
		}
	}

	#[test]
	fn encrypted_blocks_match_plaintext_including_parity() {
		// Uneven blocks with different parity counts and a short final payload.
		let mut data = frame(221);
		data.pop();
		let mut encrypted = packetizer();
		encrypted.encrypt = true;
		let plain = packetizer()
			.packetize(&data, FrameType::Key, 0, 80, 2, 20, 7, &mut 0, 0, 0, None)
			.unwrap();
		let batch = encrypted
			.packetize(&data, FrameType::Key, 0, 80, 2, 20, 7, &mut 0, 0, 0, None)
			.unwrap();

		assert_eq!(plain.shard_count(), (111 + 23) + (110 + 22));
		assert_eq!(batch.shard_count(), plain.shard_count());
		assert_eq!(batch.shard_size(), ENC_PREFIX_SIZE + plain.shard_size());
		let cipher = Aead::session(Cipher::default(), &encrypted.keys_rx.borrow()).unwrap();
		let expected = plain.as_bytes().chunks_exact(plain.shard_size());
		let packets = batch.as_bytes().chunks_exact(batch.shard_size());
		for (index, (packet, expected)) in packets.zip(expected).enumerate() {
			let (prefix, ciphertext) = packet.split_at(ENC_PREFIX_SIZE);
			assert_eq!(prefix[..8], (index as u64).to_le_bytes());
			assert_eq!(prefix[12..16], 7u32.to_le_bytes());
			let mut shard = ciphertext.to_vec();
			assert!(cipher.open(
				prefix[..12].try_into().unwrap(),
				b"",
				&mut shard,
				prefix[16..].try_into().unwrap()
			));
			assert_eq!(shard, expected);
		}
	}

	#[test]
	fn gf16_blocks_follow_the_previous_blocks_parity() {
		// 8193 data shards split into 4097 + 4096, with two parity shards per block.
		let mut data = frame(8193);
		data.pop();
		let batch = packetizer()
			.packetize_gf16(&data, FrameType::Key, 0, 88, 2, 0, 7, &mut 0, 0, 0)
			.unwrap();
		assert_eq!(batch.shard_count(), 8193 + 4);
		let payload = PAYLOAD_OFFSET + gf16::BLOCK_HEADER_SIZE;
		let mut restored = Vec::new();
		for (i, packet) in batch.as_bytes().chunks_exact(batch.shard_size()).enumerate() {
			let (block, index, count) = if i < 4099 { (0, i, 4097) } else { (1, i - 4099, 4096) };
			let header = gf16::BlockHeader {
				shard_index: index as u16,
				data_shards: count,
				parity_shards: 2,
				block_index: block,
				block_count: 2,
			};
			assert_eq!(packet[PAYLOAD_OFFSET..payload], header.encode());
			if index < usize::from(count) {
				restored.extend_from_slice(&packet[payload..]);
			}
		}
		assert_eq!(&restored[VIDEO_FRAME_HEADER_SIZE..restored.len() - 1], data);
		assert_eq!(restored.last(), Some(&0));
	}

	#[test]
	fn every_packet_carries_the_frame_timestamp() {
		// Above 2^24 ticks, or about three minutes, every byte of the timestamp is in use.
		let timestamp = 0x036f_6415;
		let gf8 = packetizer()
			.packetize(&frame(600), FrameType::Key, 0, 80, 2, 20, 1, &mut 0, timestamp, 0, None)
			.unwrap();
		let gf16 = packetizer()
			.packetize_gf16(&frame(600), FrameType::Key, 0, 88, 2, 20, 1, &mut 0, timestamp, 0)
			.unwrap();
		for batch in [gf8, gf16] {
			for (index, packet) in batch.as_bytes().chunks_exact(batch.shard_size()).enumerate() {
				assert_eq!(packet[4..8], timestamp.to_be_bytes(), "packet {index}");
			}
		}
	}

	#[test]
	fn oversized_frame_does_not_consume_sequence_numbers() {
		let mut sequence = 77;
		let result = packetizer().packetize(&frame(4093), FrameType::Key, 0, 80, 2, 20, 1, &mut sequence, 0, 0, None);
		assert!(result.is_err());
		assert_eq!(sequence, 77);
	}

	#[test]
	fn parity_matches_the_advertised_percentage() {
		for (data_shards, percentage, minimum) in
			[(213, 20, 0), (1, 20, 2), (40, 0, 2), (40, 20, u32::MAX), (600, 100, 2)]
		{
			let batch = packetizer()
				.packetize(
					&frame(data_shards),
					FrameType::Key,
					0,
					80,
					minimum,
					percentage,
					1,
					&mut 0,
					0,
					0,
					None,
				)
				.unwrap();
			for block in blocks(&batch) {
				let (data, parity) = counts(block[0]);
				assert_eq!(
					block.len(),
					data + parity,
					"{data_shards} data packets, minimum {minimum}"
				);
				assert!(parity > 0, "{data_shards} data packets, minimum {minimum}");
			}
		}
	}
}
