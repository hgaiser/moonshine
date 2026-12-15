//! GF(2^16) video FEC for Nightjar clients that ask for it (`x-rl-video[0].fecGf16:1`).
//!
//! Moonlight's FEC works on bytes (GF(2^8)), so a block has at most 255 shards and a frame at
//! most four blocks. This code (Leopard Reed-Solomon over 16-bit symbols, the
//! `reed-solomon-simd` crate) takes blocks of up to 8192 data shards, and up to 16 blocks.
//!
//! Every packet of a frame has the bit [`MULTI_FEC_FLAG`] in its multi-FEC flags and an 8-byte
//! block header after the video header (little-endian: shard index, data shards and parity
//! shards of the block as u16, block index and block count as u8); the shard follows. Parity
//! covers only the shards. The frame (frame header, then the frame) is cut into equal shards of
//! an even size, the last one padded with zeros; the frame header's last payload length says how
//! much of the last data shard is the frame's.

/// The multi-FEC flags bit of a GF(2^16) packet.
pub(crate) const MULTI_FEC_FLAG: u8 = 0x20;
/// The size of the block header.
pub(crate) const BLOCK_HEADER_SIZE: usize = 8;
/// The most data shards in a block.
const MAX_BLOCK_DATA_SHARDS: usize = 8192;
/// The most blocks in a frame.
const MAX_BLOCKS: usize = 16;

/// Where a packet's shard sits in its frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BlockHeader {
	pub shard_index: u16,
	pub data_shards: u16,
	pub parity_shards: u16,
	pub block_index: u8,
	pub block_count: u8,
}

impl BlockHeader {
	pub fn encode(&self) -> [u8; BLOCK_HEADER_SIZE] {
		let mut out = [0; BLOCK_HEADER_SIZE];
		out[0..2].copy_from_slice(&self.shard_index.to_le_bytes());
		out[2..4].copy_from_slice(&self.data_shards.to_le_bytes());
		out[4..6].copy_from_slice(&self.parity_shards.to_le_bytes());
		out[6] = self.block_index;
		out[7] = self.block_count;
		out
	}
}

/// The shard size for a packet of `shard_payload` bytes after the video header: the block header
/// takes 8 bytes, and the code needs an even size. `None` when too small.
pub(crate) fn shard_size(shard_payload: usize) -> Option<usize> {
	let size = shard_payload.checked_sub(BLOCK_HEADER_SIZE)? & !1;
	(size > 0).then_some(size)
}

/// The most bytes (frame header included) a frame can have.
pub(crate) fn frame_capacity(shard_payload: usize) -> usize {
	shard_size(shard_payload).map_or(0, |size| MAX_BLOCKS * MAX_BLOCK_DATA_SHARDS * size)
}

/// A frame's blocks: for each, the first data shard, the data shards and the parity shards.
/// `None` when the frame needs more than the blocks allow.
pub(crate) fn blocks(
	data_shards: usize,
	fec_percentage: u8,
	minimum_parity: u32,
) -> Option<Vec<(usize, usize, usize)>> {
	let count = data_shards.div_ceil(MAX_BLOCK_DATA_SHARDS).max(1);
	if count > MAX_BLOCKS {
		return None;
	}
	// Even blocks, so that each has the same protection.
	let (each, larger) = (data_shards / count, data_shards % count);
	let percentage = usize::from(fec_percentage.min(100));
	let mut blocks = Vec::with_capacity(count);
	let mut start = 0;
	for index in 0..count {
		let data = each + usize::from(index < larger);
		let parity = (data * percentage).div_ceil(100).max(minimum_parity as usize).min(data);
		blocks.push((start, data, parity));
		start += data;
	}
	Some(blocks)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_header_is_little_endian() {
		let header = BlockHeader {
			shard_index: 700,
			data_shards: 600,
			parity_shards: 120,
			block_index: 4,
			block_count: 6,
		};
		assert_eq!(header.encode(), [0xBC, 0x02, 0x58, 0x02, 0x78, 0x00, 4, 6]);
	}

	#[test]
	fn shards_are_even_and_leave_room_for_the_header() {
		// Moonlight's 1392-byte packets carry 1376 bytes after the video header.
		assert_eq!(shard_size(1376), Some(1368));
		assert_eq!(shard_size(1377), Some(1368));
		assert_eq!(shard_size(9), None);
		assert_eq!(frame_capacity(1376), 16 * 8192 * 1368);
	}

	#[test]
	fn a_large_frame_takes_even_blocks() {
		let large = blocks(20_000, 20, 2).unwrap();
		assert_eq!(large, vec![(0, 6667, 1334), (6667, 6667, 1334), (13334, 6666, 1334)]);
		assert_eq!(blocks(1, 20, 2).unwrap(), vec![(0, 1, 1)]);
		assert_eq!(blocks(10, 0, 0).unwrap(), vec![(0, 10, 0)]);
		assert!(blocks(16 * 8192, 20, 0).is_some());
		assert!(blocks(16 * 8192 + 1, 20, 0).is_none());
	}
}
