//! PyroWave record framing for native clients (`x-ss-video[0].pyrowaveFeatures:1`).
//!
//! A PyroWave frame is a sequence header (8 bytes) and blocks. With record framing the client
//! decodes the blocks it received when packets were lost: after a gap it skips bytes until a
//! packet marked as one that starts with a block (bit 0x80 of the packet's multiFecFlags). So
//! blocks should start packets. A block that would end just past a packet's end, while little of
//! the packet is left, starts the next packet instead, and a padding record (the word
//! `0xFFFFFFFF`, then the count of words after the 8 bytes) fills the rest. Larger blocks run on
//! into the next packet, which then has no mark.
//!
//! The packets carry the stream: the 8-byte frame header, the capture time if the client asked
//! for it (8 bytes), then the frame.

/// The word that starts a padding record.
const PADDING: u32 = u32::MAX;
/// A block header with this bit is an extended header of 8 bytes.
const EXTENDED: u32 = 0x8000_0000;
/// A packet's rest is padded only when it is at most this share of the packet (1/8): more would
/// waste too much of the bitrate.
const PADDING_SHARE: usize = 8;

/// A frame laid out for record framing.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RecordFrame {
	/// The frame with padding records.
	pub data: Vec<u8>,
	/// For each packet, whether it starts with a block.
	pub record_starts: Vec<bool>,
}

/// The size in bytes of the block or extended header at the start of `rest`.
fn block_size(rest: &[u8]) -> Option<usize> {
	let word = u32::from_le_bytes(rest.get(..4)?.try_into().ok()?);
	let size = if word & EXTENDED != 0 {
		8
	} else {
		((word >> 16) & 0xfff) as usize * 4
	};
	(size >= 8 && size <= rest.len()).then_some(size)
}

/// Lays out `frame` for packets with `payload` bytes each after the packet header, with `header`
/// bytes in front of the frame in the first packet. `None` when the frame is malformed.
pub(crate) fn lay_out(frame: &[u8], payload: usize, header: usize) -> Option<RecordFrame> {
	if frame.len() < 8 || payload < 16 {
		return None;
	}
	let mut data = Vec::with_capacity(frame.len() + frame.len() / PADDING_SHARE + payload);
	let mut starts = Vec::new();
	data.extend_from_slice(&frame[..8]);
	// Alignment needs whole words; otherwise the blocks just follow each other.
	let align = payload.is_multiple_of(4);
	let mut at = 8;
	while at < frame.len() {
		let size = block_size(&frame[at..])?;
		let position = header + data.len();
		let left = payload - position % payload;
		if align && size > left && size <= payload && left >= 8 && left <= payload / PADDING_SHARE {
			data.extend(PADDING.to_le_bytes());
			data.extend((((left - 8) / 4) as u32).to_le_bytes());
			data.resize(data.len() + left - 8, 0);
		}
		let position = header + data.len();
		if position.is_multiple_of(payload) {
			let packet = position / payload;
			starts.resize(packet + 1, false);
			starts[packet] = true;
		}
		data.extend_from_slice(&frame[at..at + size]);
		at += size;
	}
	starts.resize((header + data.len()).div_ceil(payload), false);
	Some(RecordFrame {
		data,
		record_starts: starts,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A block of `words` words (header included) with index `index`.
	fn block(words: usize, index: u32) -> Vec<u8> {
		let mut block = vec![0xaa; words * 4];
		block[..4].copy_from_slice(&((words as u32) << 16).to_le_bytes());
		block[4..8].copy_from_slice(&(index << 8).to_le_bytes());
		block
	}

	fn frame(blocks: &[usize]) -> Vec<u8> {
		let mut frame = vec![0u8; 8];
		frame[..4].copy_from_slice(&EXTENDED.to_le_bytes());
		for (index, &words) in blocks.iter().enumerate() {
			frame.extend(block(words, index as u32));
		}
		frame
	}

	/// The blocks of a laid-out frame, padding left out, as (offset in the stream, words).
	fn records(data: &[u8]) -> Vec<(usize, usize)> {
		records_after(data, 8)
	}

	/// The same, with `header` bytes in front of the frame.
	fn records_after(data: &[u8], header: usize) -> Vec<(usize, usize)> {
		let mut found = Vec::new();
		let mut at = 8;
		while at < data.len() {
			let word = u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
			let next = u32::from_le_bytes(data[at + 4..at + 8].try_into().unwrap());
			if word == PADDING {
				at += 8 + next as usize * 4;
				continue;
			}
			let words = ((word >> 16) & 0xfff) as usize;
			found.push((header + at, words));
			at += words * 4;
		}
		found
	}

	#[test]
	fn small_blocks_follow_each_other() {
		let frame = frame(&[10, 10, 10]);
		let laid = lay_out(&frame, 1376, 8).unwrap();
		assert_eq!(laid.data, frame);
		assert_eq!(laid.record_starts, vec![false]);
	}

	#[test]
	fn a_block_that_would_end_just_past_a_packet_starts_the_next() {
		// 16 bytes of headers, then 330 words (1320 bytes) end at 1336: 40 bytes are left, and a
		// block of 20 words does not fit.
		let frame = frame(&[330, 20, 5]);
		let laid = lay_out(&frame, 1376, 8).unwrap();
		assert_eq!(records(&laid.data), vec![(16, 330), (1376, 20), (1456, 5)]);
		assert_eq!(laid.record_starts, vec![false, true]);
		assert_eq!(laid.data.len(), frame.len() + 40);
	}

	#[test]
	fn a_capture_time_moves_the_packet_ends() {
		// 24 bytes of headers, then 328 words (1312 bytes) end at 1336: 40 bytes are left.
		let frame = frame(&[328, 20, 5]);
		let laid = lay_out(&frame, 1376, 16).unwrap();
		assert_eq!(records_after(&laid.data, 16), vec![(24, 328), (1376, 20), (1456, 5)]);
		assert_eq!(laid.record_starts, vec![false, true]);
	}

	#[test]
	fn a_block_that_leaves_much_of_a_packet_runs_on() {
		// 1376 - 16 - 400 = 960 bytes are left, more than an eighth: the block runs on.
		let frame = frame(&[100, 300]);
		let laid = lay_out(&frame, 1376, 8).unwrap();
		assert_eq!(laid.data, frame);
		assert_eq!(laid.record_starts, vec![false, false]);
	}

	#[test]
	fn a_block_larger_than_a_packet_runs_on() {
		let frame = frame(&[340, 1000, 4]);
		let laid = lay_out(&frame, 1376, 8).unwrap();
		assert_eq!(laid.data, frame);
		assert_eq!(laid.record_starts.len(), (8 + laid.data.len()).div_ceil(1376));
	}

	#[test]
	fn a_block_exactly_at_a_packet_start_is_marked() {
		// 16 + 340 * 4 = 1376.
		let frame = frame(&[340, 5]);
		let laid = lay_out(&frame, 1376, 8).unwrap();
		assert_eq!(laid.data, frame);
		assert_eq!(laid.record_starts, vec![false, true]);
	}

	#[test]
	fn packets_that_are_no_whole_words_are_not_aligned() {
		let frame = frame(&[330, 20]);
		assert_eq!(lay_out(&frame, 1377, 8).unwrap().data, frame);
	}

	#[test]
	fn malformed_frames_are_refused() {
		let mut frame = frame(&[10]);
		frame.truncate(20);
		assert_eq!(lay_out(&frame, 1376, 8), None);
		assert_eq!(lay_out(&[0; 4], 1376, 8), None);
	}
}
