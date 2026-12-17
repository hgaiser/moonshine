//! The session's sound for every guest's encoder.
//!
//! The PulseAudio server mixes the session's sound once and hands each frame to the owner's
//! encoder. Before it does, it gives a copy to each guest's encoder through the tee. A guest whose
//! encoder is behind misses the frame, as the owner's would; nobody waits for it.

use std::sync::{Arc, Mutex};

use crossbeam_channel::{Receiver, Sender, TrySendError};

use super::pulse_server::AudioFrame;

/// How many frames a guest's encoder may have waiting.
const DEPTH: usize = 3;

/// Copies frames to the guests' encoders.
#[derive(Clone, Default)]
pub(crate) struct AudioTee {
	outputs: Arc<Mutex<Vec<Output>>>,
}

struct Output {
	frame_tx: Sender<AudioFrame>,
	/// Frames the guest's encoder is done with, to copy the next ones into.
	recycle_rx: Receiver<AudioFrame>,
}

impl AudioTee {
	/// A new output, for a guest's encoder: the frames, and where it returns them.
	pub(crate) fn add(&self) -> (Receiver<AudioFrame>, Sender<AudioFrame>) {
		let (frame_tx, frame_rx) = crossbeam_channel::bounded(DEPTH);
		let (recycle_tx, recycle_rx) = crossbeam_channel::bounded(DEPTH);
		self.lock().push(Output { frame_tx, recycle_rx });
		(frame_rx, recycle_tx)
	}

	/// Give a copy of `frame` to every output. An output whose encoder stopped goes.
	pub(crate) fn copy(&self, frame: &AudioFrame) {
		let mut outputs = self.lock();
		if outputs.is_empty() {
			return;
		}
		outputs.retain(|output| {
			let mut copy = output.recycle_rx.try_recv().unwrap_or(AudioFrame {
				buf: Vec::new(),
				capture_ts_ms: 0,
			});
			copy.buf.clear();
			copy.buf.extend_from_slice(&frame.buf);
			copy.capture_ts_ms = frame.capture_ts_ms;
			match output.frame_tx.try_send(copy) {
				Ok(()) | Err(TrySendError::Full(_)) => true,
				Err(TrySendError::Disconnected(_)) => false,
			}
		});
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Output>> {
		self.outputs.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn frame(value: f32) -> AudioFrame {
		AudioFrame {
			buf: vec![value; 4],
			capture_ts_ms: 9,
		}
	}

	#[test]
	fn every_output_gets_a_copy() {
		let tee = AudioTee::default();
		let (a, _a_recycle) = tee.add();
		let (b, _b_recycle) = tee.add();
		tee.copy(&frame(0.5));
		for output in [a, b] {
			let copy = output.try_recv().unwrap();
			assert_eq!(copy.buf, vec![0.5; 4]);
			assert_eq!(copy.capture_ts_ms, 9);
		}
	}

	#[test]
	fn a_slow_output_misses_frames_without_blocking() {
		let tee = AudioTee::default();
		let (slow, _recycle) = tee.add();
		for value in 0..(DEPTH + 2) {
			tee.copy(&frame(value as f32));
		}
		assert_eq!(slow.len(), DEPTH);
		assert_eq!(slow.try_recv().unwrap().buf[0], 0.0);
	}

	#[test]
	fn a_returned_frame_is_used_again() {
		let tee = AudioTee::default();
		let (output, recycle) = tee.add();
		tee.copy(&frame(1.0));
		let used = output.try_recv().unwrap();
		let pointer = used.buf.as_ptr();
		recycle.send(used).unwrap();
		tee.copy(&frame(2.0));
		let again = output.try_recv().unwrap();
		assert_eq!(again.buf.as_ptr(), pointer);
		assert_eq!(again.buf, vec![2.0; 4]);
	}

	#[test]
	fn a_stopped_output_goes() {
		let tee = AudioTee::default();
		let (output, recycle) = tee.add();
		drop((output, recycle));
		tee.copy(&frame(1.0));
		assert!(tee.lock().is_empty());
	}
}
