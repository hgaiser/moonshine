//! One capture for every encoder of a session.
//!
//! The compositor hands its frames to one receiver. The encode loop that asks first reads it, and
//! the hub keeps the frame for the other loops until each took it, or a newer frame replaces it.
//! So each loop sees a mailbox of depth 1, as the compositor's own: a slow encoder skips frames
//! and never holds back a fast one. With one loop, the frame goes from the compositor to it
//! without another thread in between, as without the hub. A frame goes back to the compositor's
//! pool once every loop has let it go.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ferriscope::RecvTimeoutError;

use crate::session::compositor::CompositorFrames;

/// Where the hub reads its frames: the compositor, or a test's channel.
pub(crate) trait FrameSource: Send + Sync + 'static {
	type Frame: Send + Sync + 'static;

	/// Whether frames can come: the compositor was launched.
	fn launched(&self) -> bool;

	/// The next frame, waiting at most `timeout`.
	fn recv_timeout(&self, timeout: Duration) -> Result<Self::Frame, RecvTimeoutError>;
}

impl FrameSource for CompositorFrames {
	type Frame = ferriscope::Frame;

	fn launched(&self) -> bool {
		self.get().is_some()
	}

	fn recv_timeout(&self, timeout: Duration) -> Result<Self::Frame, RecvTimeoutError> {
		match self.get() {
			Some(frames) => frames.recv_timeout(timeout),
			None => Err(RecvTimeoutError::Disconnected),
		}
	}
}

/// The compositor's hub.
pub(crate) type FrameHub = Hub<CompositorFrames>;

/// Shares a source's frames among its subscribers.
pub(crate) struct Hub<S: FrameSource> {
	inner: Arc<HubInner<S>>,
}

impl<S: FrameSource> Clone for Hub<S> {
	fn clone(&self) -> Self {
		Self {
			inner: self.inner.clone(),
		}
	}
}

struct HubInner<S: FrameSource> {
	frames: S,
	state: Mutex<HubState<S::Frame>>,
	/// Wakes the subscribers that wait while another reads the source.
	changed: Condvar,
}

struct HubState<F> {
	/// The newest frame, until every subscriber took it.
	latest: Option<Arc<F>>,
	/// Counts the frames read; a subscriber has taken those up to the one it saw last.
	generation: u64,
	/// The subscribers that did not take the newest frame yet.
	not_taken: usize,
	/// The subscribers.
	subscribers: usize,
	/// A subscriber reads the source now; the others wait for its frame.
	reading: bool,
	/// The source stopped: no frame comes any more.
	closed: bool,
}

/// One encode loop's frames.
pub(crate) struct Subscription<S: FrameSource> {
	hub: Arc<HubInner<S>>,
	/// The generation of the frame this subscriber took last.
	seen: u64,
}

impl<S: FrameSource> Hub<S> {
	pub(crate) fn new(frames: S) -> Self {
		Self {
			inner: Arc::new(HubInner {
				frames,
				state: Mutex::new(HubState {
					latest: None,
					generation: 0,
					not_taken: 0,
					subscribers: 0,
					reading: false,
					closed: false,
				}),
				changed: Condvar::new(),
			}),
		}
	}

	/// The frames from now on, for one encode loop. The compositor must be launched.
	pub(crate) fn subscribe(&self) -> Result<Subscription<S>, String> {
		if !self.inner.frames.launched() {
			return Err("The compositor was not launched".to_string());
		}
		let mut state = lock(&self.inner.state);
		state.subscribers += 1;
		Ok(Subscription {
			hub: self.inner.clone(),
			seen: state.generation,
		})
	}
}

impl<S: FrameSource> Subscription<S> {
	/// The newest frame that this subscriber did not take, waiting at most `timeout` for one.
	pub(crate) fn recv_timeout(&mut self, timeout: Duration) -> Result<Arc<S::Frame>, RecvTimeoutError> {
		let deadline = Instant::now().checked_add(timeout);
		let remaining = || match deadline {
			Some(deadline) => deadline.saturating_duration_since(Instant::now()),
			None => Duration::MAX,
		};
		let hub = &*self.hub;
		let mut state = lock(&hub.state);
		loop {
			if state.generation > self.seen
				&& let Some(frame) = &state.latest
			{
				let frame = frame.clone();
				self.seen = state.generation;
				state.not_taken = state.not_taken.saturating_sub(1);
				if state.not_taken == 0 {
					// Everyone has it: the hub does not hold the slot any longer.
					state.latest = None;
				}
				return Ok(frame);
			}
			if state.closed {
				return Err(RecvTimeoutError::Disconnected);
			}
			let wait = remaining();
			if wait.is_zero() {
				return Err(RecvTimeoutError::Timeout);
			}
			if state.reading {
				// Another subscriber reads the source: its frame is ours too.
				state = hub
					.changed
					.wait_timeout(state, wait)
					.unwrap_or_else(|poisoned| poisoned.into_inner())
					.0;
				continue;
			}
			state.reading = true;
			drop(state);
			let read = hub.frames.recv_timeout(wait);
			state = lock(&hub.state);
			state.reading = false;
			match read {
				Ok(frame) => {
					state.generation += 1;
					state.not_taken = state.subscribers;
					// A frame that a slow subscriber did not take goes; it skips to this one.
					state.latest = Some(Arc::new(frame));
				},
				Err(RecvTimeoutError::Timeout) => {},
				Err(RecvTimeoutError::Disconnected) => {
					state.closed = true;
					state.latest = None;
				},
			}
			// The waiting subscribers take the frame, or one of them reads next.
			hub.changed.notify_all();
		}
	}
}

impl<S: FrameSource> Drop for Subscription<S> {
	fn drop(&mut self) {
		let mut state = lock(&self.hub.state);
		state.subscribers -= 1;
		if state.generation > self.seen && state.latest.is_some() {
			// This subscriber will not take the newest frame.
			state.not_taken = state.not_taken.saturating_sub(1);
			if state.not_taken == 0 {
				state.latest = None;
			}
		}
	}
}

/// A poisoned lock still holds valid state: a panic elsewhere is no reason to stop the stream.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
	use std::sync::mpsc;

	use super::*;

	/// Frames from a test: numbers through a channel.
	struct Numbers(Mutex<mpsc::Receiver<u32>>);

	impl FrameSource for Numbers {
		type Frame = u32;

		fn launched(&self) -> bool {
			true
		}

		fn recv_timeout(&self, timeout: Duration) -> Result<u32, RecvTimeoutError> {
			lock(&self.0).recv_timeout(timeout).map_err(|e| match e {
				mpsc::RecvTimeoutError::Timeout => RecvTimeoutError::Timeout,
				mpsc::RecvTimeoutError::Disconnected => RecvTimeoutError::Disconnected,
			})
		}
	}

	fn hub() -> (mpsc::Sender<u32>, Hub<Numbers>) {
		let (tx, rx) = mpsc::channel();
		(tx, Hub::new(Numbers(Mutex::new(rx))))
	}

	const WAIT: Duration = Duration::from_secs(2);
	const SHORT: Duration = Duration::from_millis(50);

	#[test]
	fn every_subscriber_gets_the_same_frame() {
		let (tx, hub) = hub();
		let mut a = hub.subscribe().unwrap();
		let mut b = hub.subscribe().unwrap();
		tx.send(1).unwrap();
		let from_a = a.recv_timeout(WAIT).unwrap();
		let from_b = b.recv_timeout(WAIT).unwrap();
		assert_eq!(*from_a, 1);
		assert!(Arc::ptr_eq(&from_a, &from_b));
	}

	#[test]
	fn a_slow_subscriber_gets_only_the_newest_frame() {
		let (tx, hub) = hub();
		let mut fast = hub.subscribe().unwrap();
		let mut slow = hub.subscribe().unwrap();
		for frame in 1..=3 {
			tx.send(frame).unwrap();
			assert_eq!(*fast.recv_timeout(WAIT).unwrap(), frame);
		}
		assert_eq!(*slow.recv_timeout(WAIT).unwrap(), 3);
		assert_eq!(slow.recv_timeout(SHORT), Err(RecvTimeoutError::Timeout));
	}

	#[test]
	fn the_hub_lets_a_frame_go_once_every_subscriber_took_it() {
		let (tx, hub) = hub();
		let mut a = hub.subscribe().unwrap();
		let mut b = hub.subscribe().unwrap();
		tx.send(7).unwrap();
		let held = a.recv_timeout(WAIT).unwrap();
		// The hub keeps it for b.
		assert_eq!(Arc::strong_count(&held), 2);
		let also = b.recv_timeout(WAIT).unwrap();
		assert_eq!(Arc::strong_count(&held), 2);
		drop(also);
		assert_eq!(Arc::strong_count(&held), 1);
	}

	#[test]
	fn a_subscriber_that_leaves_lets_its_frame_go() {
		let (tx, hub) = hub();
		let mut a = hub.subscribe().unwrap();
		let b = hub.subscribe().unwrap();
		tx.send(7).unwrap();
		let held = a.recv_timeout(WAIT).unwrap();
		drop(b);
		assert_eq!(Arc::strong_count(&held), 1);
	}

	#[test]
	fn one_subscriber_owns_its_frame_alone() {
		let (tx, hub) = hub();
		let mut a = hub.subscribe().unwrap();
		tx.send(1).unwrap();
		let frame = a.recv_timeout(WAIT).unwrap();
		assert_eq!(Arc::strong_count(&frame), 1);
	}

	#[test]
	fn subscribers_learn_that_the_source_stopped() {
		let (tx, hub) = hub();
		let mut a = hub.subscribe().unwrap();
		let mut b = hub.subscribe().unwrap();
		drop(tx);
		assert_eq!(a.recv_timeout(WAIT), Err(RecvTimeoutError::Disconnected));
		assert_eq!(b.recv_timeout(WAIT), Err(RecvTimeoutError::Disconnected));
	}

	#[test]
	fn a_late_subscriber_gets_frames_from_then_on() {
		let (tx, hub) = hub();
		let mut a = hub.subscribe().unwrap();
		tx.send(1).unwrap();
		tx.send(2).unwrap();
		assert_eq!(*a.recv_timeout(WAIT).unwrap(), 1);
		let mut b = hub.subscribe().unwrap();
		// Frame 1 was read before b came; 2 is still in the source.
		assert_eq!(*b.recv_timeout(WAIT).unwrap(), 2);
		assert_eq!(*a.recv_timeout(WAIT).unwrap(), 2);
	}

	#[test]
	fn a_waiting_subscriber_gets_the_frame_another_read() {
		let (tx, hub) = hub();
		let mut a = hub.subscribe().unwrap();
		let mut b = hub.subscribe().unwrap();
		let reader = std::thread::spawn(move || *a.recv_timeout(WAIT).unwrap());
		let waiter = std::thread::spawn(move || *b.recv_timeout(WAIT).unwrap());
		std::thread::sleep(SHORT);
		tx.send(5).unwrap();
		assert_eq!(reader.join().unwrap(), 5);
		assert_eq!(waiter.join().unwrap(), 5);
	}
}
