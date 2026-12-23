//! The beats of the stream that a slower game leaves empty.
//!
//! A game that runs steadily at a half, a third or a quarter of the stream's rate looks uneven on
//! a display that takes one picture per refresh from a queue: the queue runs dry between two
//! pictures. A client with such a display asks for the last picture again on each beat between.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The new pictures that show how a game runs.
const PICTURES: usize = 12;

/// The most beats from one picture to the next: a quarter of the stream's rate.
const MAX_BEATS: u32 = 4;

/// Finds a slower game's rhythm, and says when its last picture is due again.
pub(super) struct SlowGame {
	/// The time from one beat of the stream to the next.
	beat: Duration,
	/// When the last new pictures were captured.
	pictures: VecDeque<Instant>,
	/// When the pipeline had the last one.
	received_at: Option<Instant>,
	/// How often the last one was sent again.
	repeated: u32,
	/// The beats from one picture to the next, for a steady slower game.
	beats: Option<u32>,
}

impl SlowGame {
	pub fn new(beat: Duration) -> Self {
		Self {
			beat,
			pictures: VecDeque::with_capacity(PICTURES),
			received_at: None,
			repeated: 0,
			beats: None,
		}
	}

	/// A new picture, captured at `captured_at`, came at `now`.
	pub fn picture(&mut self, captured_at: Instant, now: Instant) {
		if self.pictures.len() == PICTURES {
			self.pictures.pop_front();
		}
		self.pictures.push_back(captured_at);
		self.received_at = Some(now);
		self.repeated = 0;
		self.beats = self.rhythm();
	}

	/// The beats between two pictures, when that is steady and more than one.
	fn rhythm(&self) -> Option<u32> {
		if self.pictures.len() < PICTURES {
			return None;
		}
		let in_beats =
			|from: &Instant, to: &Instant| to.saturating_duration_since(*from).as_secs_f64() / self.beat.as_secs_f64();
		let average = in_beats(self.pictures.front()?, self.pictures.back()?) / (PICTURES - 1) as f64;
		let beats = average.round();
		// Within 4 % of the rate, and none half a beat off.
		let steady = (average - beats).abs() <= 0.04 * beats
			&& self
				.pictures
				.iter()
				.zip(self.pictures.iter().skip(1))
				.all(|(one, next)| (in_beats(one, next) - beats).abs() < 0.5);
		(steady && (2.0..=f64::from(MAX_BEATS)).contains(&beats)).then_some(beats as u32)
	}

	/// When the last picture is due again.
	pub fn due(&self) -> Option<Instant> {
		self.beats.filter(|beats| self.repeated + 1 < *beats)?;
		Some(self.received_at? + self.beat * (self.repeated + 1))
	}

	/// The last picture is sent again now: the time it stands for.
	pub fn repeat(&mut self) -> Option<Instant> {
		self.repeated += 1;
		Some(*self.pictures.back()? + self.beat * self.repeated)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const BEAT: Duration = Duration::from_micros(16_667);

	/// How often each new picture is sent again, for pictures at `times`, in beats.
	fn repeats(times: impl IntoIterator<Item = f64>) -> Vec<u32> {
		let start = Instant::now();
		let mut game = SlowGame::new(BEAT);
		let mut counts = Vec::new();
		let times: Vec<Instant> = times.into_iter().map(|at| start + BEAT.mul_f64(at)).collect();
		for (index, &at) in times.iter().enumerate() {
			let received = at + Duration::from_millis(1);
			game.picture(at, received);
			let next = times.get(index + 1).copied().unwrap_or(at + BEAT * 100);
			let mut count = 0;
			while let Some(due) = game.due().filter(|due| *due < next) {
				count += 1;
				assert_eq!(due, received + BEAT * count);
				assert_eq!(game.repeat(), Some(at + BEAT * count));
			}
			counts.push(count);
		}
		counts
	}

	#[test]
	fn a_steady_slower_game_fills_every_beat() {
		for (beats, expected) in [(1, 0), (2, 1), (3, 2), (4, 3), (5, 0)] {
			let counts = repeats((0..30).map(|i| f64::from(i * beats)));
			assert_eq!(
				counts[..PICTURES - 1],
				[0; PICTURES - 1],
				"{beats}: it learns the rhythm first"
			);
			assert!(
				counts[PICTURES - 1..].iter().all(|count| *count == expected),
				"{beats}: {counts:?}"
			);
		}
	}

	#[test]
	fn small_jitter_is_steady() {
		let counts = repeats((0..30).map(|i| f64::from(i * 2) + f64::from(i % 3) * 0.1));
		assert_eq!(counts[29], 1);
	}

	#[test]
	fn an_uneven_game_gets_no_repeats() {
		// Between the rates.
		assert_eq!(repeats((0..40).map(|i| f64::from(i) * 1.5))[39], 0);
		// 2 and 4 beats by turns: 3 on average.
		assert_eq!(repeats((0..40).map(|i| f64::from(i * 3 + i % 2)))[39], 0);
	}

	#[test]
	fn a_game_that_stops_is_repeated_up_to_its_next_beat_only() {
		let start = Instant::now();
		let mut game = SlowGame::new(BEAT);
		assert_eq!(game.due(), None);
		for i in 0..20 {
			game.picture(start + BEAT * i * 2, start + BEAT * i * 2);
		}
		assert!(game.due().is_some());
		game.repeat();
		assert_eq!(game.due(), None);
	}
}
