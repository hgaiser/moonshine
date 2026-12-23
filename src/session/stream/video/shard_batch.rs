/// A batch of equal-sized network shards stored in a single contiguous buffer.
///
/// Replaces `Vec<Vec<u8>>` to avoid one heap allocation per shard
/// (~50–100 per frame). All shards are packed into a single `Vec<u8>`
/// and accessed via `chunks_exact(shard_size)`.
pub(crate) struct ShardBatch {
	/// Contiguous buffer holding `shard_count * shard_size` bytes.
	data: Vec<u8>,
	/// Size of each shard in bytes.
	shard_size: usize,
}

impl ShardBatch {
	/// Allocate zeroed slots for all data and parity shards in a frame.
	pub fn new(shard_count: usize, shard_size: usize) -> Self {
		Self {
			data: vec![0; shard_count * shard_size],
			shard_size,
		}
	}

	#[cfg(test)]
	pub fn empty() -> Self {
		Self::new(0, 0)
	}

	/// Raw contiguous buffer for GSO sends.
	pub fn as_bytes(&self) -> &[u8] {
		&self.data
	}

	/// Size of each individual shard.
	pub fn shard_size(&self) -> usize {
		self.shard_size
	}

	/// Number of shards in this batch.
	pub fn shard_count(&self) -> usize {
		self.data.len().checked_div(self.shard_size).unwrap_or(0)
	}

	/// Borrow one FEC block, including its parity slots, with block-local indices.
	pub fn block_mut(&mut self, offset: usize, count: usize, prefix_size: usize) -> ShardBuf<'_> {
		let stride = self.shard_size;
		ShardBuf {
			data: &mut self.data[offset * stride..(offset + count) * stride],
			stride,
			prefix_size,
		}
	}
}

/// A mutable view of equal-sized shards backed by a contiguous buffer.
///
/// Used during packetization to build data shards and run FEC encoding.
///
/// Each shard slot in the buffer has the layout:
///   `[prefix (prefix_size bytes)] [data (data_size bytes)]`
///
/// The prefix region is reserved for per-shard metadata (e.g. encryption
/// headers) and is **not** included in FEC encoding.
pub(crate) struct ShardBuf<'a> {
	data: &'a mut [u8],
	/// Total bytes per shard slot (prefix_size + data_size).
	stride: usize,
	/// Bytes reserved before each shard for per-shard metadata.
	prefix_size: usize,
}

impl ShardBuf<'_> {
	/// Returns a mutable reference to the data portion of the shard at the
	/// given index (excludes prefix).
	pub fn shard_mut(&mut self, index: usize) -> &mut [u8] {
		let start = index * self.stride;
		&mut self.data[start + self.prefix_size..start + self.stride]
	}

	/// Returns a mutable reference to the prefix portion of the shard.
	pub fn prefix_mut(&mut self, index: usize) -> &mut [u8] {
		let start = index * self.stride;
		&mut self.data[start..start + self.prefix_size]
	}

	/// FEC covers the shard data only, excluding any encryption prefix.
	pub fn as_fec_slices(&mut self) -> Vec<&mut [u8]> {
		self.data
			.chunks_exact_mut(self.stride)
			.map(|slot| &mut slot[self.prefix_size..])
			.collect()
	}
}
