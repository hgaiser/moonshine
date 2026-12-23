//! Where each picture's time goes on the host (control message 0x5536), and the clock of the
//! pictures' RTP timestamps (0x5537), for a client that places the host's work on its own clock.
//!
//! The client asks for the times with version u8 (1), flags u8 (bit 0: on), what it needs for a
//! slower game u8 (2: the picture again, see [`super::pipeline`]) and a reserved u8. The host then
//! reports each new picture after its last packet left: version u8 (1), count u8, the size of the
//! second part's entries u8 (16) and a reserved u8, then `count` times the frame number, the time
//! from capture to the last packet, to the encoder and in the encoder, and of the sending (five
//! u32, in microseconds), then `count` times the capture time (u64) and the shares of the time to
//! the encoder: until the pipeline had the picture, and the rest (two u32).
//!
//! A clock probe has version u8 (1), three reserved bytes, a serial u32 and the client's time u64.
//! The answer repeats them, then has the host's times of its arrival and of the answer (two u64).
//! Host times are microseconds since the stream's first picture, on which the RTP timestamps (90
//! kHz) count too. All little-endian.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// Control message type of the request and the reports.
pub const HOST_TIMING_MESSAGE: u16 = 0x5536;
/// Control message type of the clock probes and their answers.
pub const CLOCK_SYNC_MESSAGE: u16 = 0x5537;

const VERSION: u8 = 1;
/// The most pictures in a report, so that it stays one packet.
const MAX_RECORDS: usize = 17;
/// The pictures that make a report without a wait.
const FULL_REPORT: usize = 12;
/// How long a picture waits for others to go in one report.
const REPORT_AFTER: Duration = Duration::from_millis(100);
/// The size of an entry of a report's second part.
const EXTRA_BYTES: u8 = 16;

/// What the client asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Request {
	/// Reports of the pictures' times.
	pub reports: bool,
	/// The last picture of a slower game again on each beat of the stream without a new one.
	pub repeats: bool,
}

impl Request {
	pub fn parse(body: &[u8]) -> Option<Self> {
		let [VERSION, flags, slower_games, _, ..] = body else {
			return None;
		};
		Some(Self {
			reports: flags & 1 != 0,
			repeats: *slower_games == 2,
		})
	}
}

/// The times of one picture until it was encoded; the sender adds its own.
#[derive(Clone, Copy, Debug)]
pub struct Encoded {
	/// The frame number in the packets.
	pub frame: u32,
	pub captured_at: Instant,
	/// From the capture until the pipeline had it.
	pub capture: Duration,
	/// From the capture until the encoder had it.
	pub queue: Duration,
	/// In the encoder.
	pub encode: Duration,
}

/// A picture whose last packet left.
#[derive(Clone, Copy, Debug)]
struct Sent {
	encoded: Encoded,
	at: Instant,
	send: Duration,
	total: Duration,
}

/// The times of one stream's pictures, which the pipeline and the sender fill in and the control
/// stream reports.
#[derive(Debug, Default)]
pub struct HostTiming {
	/// When the stream's first picture was captured.
	epoch: OnceLock<Instant>,
	reports: AtomicBool,
	repeats: AtomicBool,
	sent: Mutex<VecDeque<Sent>>,
}

impl HostTiming {
	/// The start of the RTP clock: the capture of the first picture, `captured_at` if this is it.
	pub fn epoch(&self, captured_at: Instant) -> Instant {
		*self.epoch.get_or_init(|| captured_at)
	}

	pub fn request(&self, request: Request) {
		self.reports.store(request.reports, Ordering::Relaxed);
		self.repeats.store(request.repeats, Ordering::Relaxed);
		if !request.reports {
			self.lock().clear();
		}
	}

	/// Whether the client wants reports.
	pub fn reports(&self) -> bool {
		self.reports.load(Ordering::Relaxed)
	}

	/// Whether the client wants a slower game's pictures again.
	pub fn repeats(&self) -> bool {
		self.repeats.load(Ordering::Relaxed)
	}

	/// A picture's packets went to the socket from `started` to `ended`.
	pub fn sent(&self, encoded: Encoded, started: Instant, ended: Instant) {
		if !self.reports() {
			return;
		}
		let mut sent = self.lock();
		// Without a control stream that takes them, only the newest are worth keeping.
		if sent.len() == MAX_RECORDS {
			sent.pop_front();
		}
		sent.push_back(Sent {
			encoded,
			at: ended,
			send: ended.saturating_duration_since(started),
			total: ended.saturating_duration_since(encoded.captured_at),
		});
	}

	/// The report of the pictures sent since the last one, when it is due.
	pub fn report(&self, now: Instant) -> Option<Vec<u8>> {
		let epoch = *self.epoch.get()?;
		let sent: Vec<Sent> = {
			let mut sent = self.lock();
			let waited = now.saturating_duration_since(sent.front()?.at);
			if sent.len() < FULL_REPORT && waited < REPORT_AFTER {
				return None;
			}
			sent.drain(..).collect()
		};
		let us = |time: Duration| u32::try_from(time.as_micros()).unwrap_or(u32::MAX);
		let mut body = vec![VERSION, sent.len() as u8, EXTRA_BYTES, 0];
		for picture in &sent {
			let Encoded {
				frame, queue, encode, ..
			} = picture.encoded;
			for word in [frame, us(picture.total), us(queue), us(encode), us(picture.send)] {
				body.extend(word.to_le_bytes());
			}
		}
		for Sent { encoded, .. } in &sent {
			let (capture, queue) = (us(encoded.capture), us(encoded.queue));
			body.extend(micros(epoch, encoded.captured_at).to_le_bytes());
			body.extend(capture.to_le_bytes());
			body.extend(queue.saturating_sub(capture).to_le_bytes());
		}
		Some(body)
	}

	/// The answer to a clock probe that came at `received`. None before the first picture, when
	/// the clock does not run yet.
	pub fn clock_reply(&self, probe: &[u8], received: Instant) -> Option<Vec<u8>> {
		let epoch = *self.epoch.get()?;
		if probe.len() < 16 || probe[0] != VERSION {
			return None;
		}
		let mut body = vec![VERSION, 0, 0, 0];
		body.extend(&probe[4..16]);
		body.extend(micros(epoch, received).to_le_bytes());
		body.extend(micros(epoch, Instant::now()).to_le_bytes());
		Some(body)
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<Sent>> {
		self.sent.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

fn micros(epoch: Instant, at: Instant) -> u64 {
	at.saturating_duration_since(epoch).as_micros() as u64
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_request_says_what_the_client_wants() {
		let request = |reports, repeats| Some(Request { reports, repeats });
		assert_eq!(Request::parse(&[1, 1, 0, 0]), request(true, false));
		assert_eq!(Request::parse(&[1, 0, 2, 0]), request(false, true));
		assert_eq!(Request::parse(&[1, 1, 1, 0, 9]), request(true, false));
		assert_eq!(Request::parse(&[2, 1, 0, 0]), None);
		assert_eq!(Request::parse(&[1, 1, 0]), None);
	}

	#[test]
	fn a_report_has_each_pictures_times_once() {
		let timing = HostTiming::default();
		let start = Instant::now();
		let ms = Duration::from_millis;
		let picture = |frame: u32| Encoded {
			frame,
			captured_at: start + ms(100),
			capture: ms(1),
			queue: ms(3),
			encode: ms(4),
		};
		timing.epoch(start);
		timing.sent(picture(1), start, start);
		let later = start + ms(210);
		assert_eq!(timing.report(later), None, "nobody asked");
		timing.request(Request {
			reports: true,
			repeats: false,
		});
		timing.sent(picture(7), start + ms(108), start + ms(110));
		assert_eq!(timing.report(start + ms(200)), None, "it waits for more");
		let body = timing.report(later).unwrap();
		assert_eq!(body[..4], [1, 1, 16, 0]);
		let word = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().unwrap());
		assert_eq!([4, 8, 12, 16, 20].map(word), [7, 10_000, 3000, 4000, 2000]);
		assert_eq!(body[24..32], 100_000u64.to_le_bytes());
		assert_eq!([32, 36].map(word), [1000, 2000]);
		assert_eq!(body.len(), 40);
		assert_eq!(timing.report(later), None);
		for frame in 0..40 {
			timing.sent(picture(frame), start, start);
		}
		let body = timing.report(start).unwrap();
		assert_eq!(usize::from(body[1]), MAX_RECORDS);
		assert_eq!(body[4..8], 23u32.to_le_bytes(), "the newest stay");
		assert_eq!(body.len(), 4 + MAX_RECORDS * 36);
	}

	#[test]
	fn the_clock_runs_from_the_first_picture() {
		let timing = HostTiming::default();
		let now = Instant::now();
		let mut probe = vec![1, 0, 0, 0, 5, 0, 0, 0];
		probe.extend(1234u64.to_le_bytes());
		assert_eq!(timing.clock_reply(&probe, now), None);
		timing.epoch(now);
		assert_eq!(timing.epoch(now + Duration::from_secs(1)), now);
		let reply = timing.clock_reply(&probe, now + Duration::from_micros(250)).unwrap();
		assert_eq!(reply.len(), 32);
		assert_eq!(reply[..16], probe[..]);
		assert_eq!(reply[16..24], 250u64.to_le_bytes());
		assert_eq!(timing.clock_reply(&probe[..15], now), None);
	}
}
