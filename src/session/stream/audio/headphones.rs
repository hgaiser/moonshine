//! Headphone surround: the session's 7.1 sound, as two ears would hear eight speakers around
//! them, for a client that listens in stereo on headphones. Without it, the 7.1 sound is mixed
//! down to stereo the usual way.
//!
//! Each speaker reaches each ear after a delay and at a level that depend on its angle: the far
//! ear hears it later (the time sound takes around the head, by Woodworth's formula), quieter,
//! and with fewer high tones (the head's shadow). The speakers behind lose some high tones at
//! both ears, as the outer ear shades sound from behind. The channel order is the sink's:
//! front left, front right, centre, LFE, rear left, rear right, side left, side right.

/// The sample rate of the session's sound.
const RATE: f32 = 48_000.0;
/// The head's radius, in metres, and the speed of sound.
const HEAD_RADIUS: f32 = 0.0875;
const SPEED_OF_SOUND: f32 = 343.0;
/// The longest delay, in samples, with room.
const DELAY_LINE: usize = 64;

/// A speaker: its angle (degrees, positive to the right; `None` for the LFE) and level.
const SPEAKERS: [(Option<f32>, f32); 8] = [
	(Some(-30.0), 1.0),
	(Some(30.0), 1.0),
	(Some(0.0), 0.707),
	(None, 0.5),
	(Some(-135.0), 0.707),
	(Some(135.0), 0.707),
	(Some(-90.0), 0.707),
	(Some(90.0), 0.707),
];

/// The output's level, so the eight speakers together seldom clip.
const OUTPUT_GAIN: f32 = 0.6;

/// One speaker's way to one ear.
#[derive(Clone, Copy)]
struct Path {
	delay: usize,
	gain: f32,
	/// The one-pole low-pass's coefficient (1: no filter).
	alpha: f32,
	state: f32,
}

impl Path {
	fn new(delay: usize, gain: f32, cutoff_hz: f32) -> Self {
		let alpha = if cutoff_hz >= RATE / 2.0 {
			1.0
		} else {
			1.0 - (-2.0 * std::f32::consts::PI * cutoff_hz / RATE).exp()
		};
		Self {
			delay,
			gain,
			alpha,
			state: 0.0,
		}
	}

	fn run(&mut self, input: f32) -> f32 {
		self.state += self.alpha * (input - self.state);
		self.state * self.gain
	}
}

/// The binaural render of one stream: the speakers' recent samples and the ways to the ears.
pub(crate) struct Binaural {
	/// Each speaker's last samples, newest at `at`.
	history: [[f32; DELAY_LINE]; 8],
	at: usize,
	/// [speaker][ear: 0 left, 1 right].
	paths: [[Path; 2]; 8],
}

impl Default for Binaural {
	fn default() -> Self {
		let paths = SPEAKERS.map(|(angle, level)| {
			let Some(angle) = angle else {
				return [Path::new(0, level, RATE); 2];
			};
			let radians = angle.to_radians();
			let lateral = radians.sin();
			let side = lateral.abs();
			// Woodworth: the far ear's extra way around the head.
			let delay = (RATE * HEAD_RADIUS / SPEED_OF_SOUND * (side.asin() + side)).round() as usize;
			// The outer ear shades sound from behind.
			let behind = if radians.cos() < 0.0 { 7_000.0 } else { RATE };
			let near = Path::new(0, level * (1.0 + 0.15 * side), behind);
			let far = Path::new(
				delay.min(DELAY_LINE - 1),
				level * (1.0 - 0.45 * side),
				// A speaker straight ahead or behind reaches both ears alike.
				if side < 0.01 {
					behind
				} else {
					(20_000.0 - 17_000.0 * side).min(behind)
				},
			);
			if lateral < 0.0 { [near, far] } else { [far, near] }
		});
		Self {
			history: [[0.0; DELAY_LINE]; 8],
			at: 0,
			paths,
		}
	}
}

impl Binaural {
	/// Render 8-channel `input` into stereo `output` (interleaved), frame by frame.
	pub fn render(&mut self, input: &[f32], output: &mut Vec<f32>) {
		output.clear();
		for frame in input.as_chunks::<8>().0 {
			self.at = (self.at + 1) % DELAY_LINE;
			let mut ears = [0.0f32; 2];
			for (speaker, &sample) in frame.iter().enumerate() {
				self.history[speaker][self.at] = sample;
				for (ear, value) in ears.iter_mut().enumerate() {
					let path = &mut self.paths[speaker][ear];
					let delayed = self.history[speaker][(self.at + DELAY_LINE - path.delay) % DELAY_LINE];
					*value += path.run(delayed);
				}
			}
			output.extend(ears.map(|ear| (ear * OUTPUT_GAIN).clamp(-1.0, 1.0)));
		}
	}
}

/// How loud channel `from` of a capture of `capture` channels is in channel `to` of a stream of
/// `stream` channels. The layouts share their first channels; a speaker that the stream does not
/// have goes to the nearest ones it has, and one that the capture does not have stays silent.
fn gain(from: usize, to: usize, stream: usize) -> f32 {
	const SHARED: f32 = 0.707;
	if from < stream {
		return if from == to { 1.0 } else { 0.0 };
	}
	let side = from % 2;
	match from {
		// The centre, in stereo; the bass is left out there.
		2 if to < 2 => SHARED,
		2 | 3 => 0.0,
		// The sides and the speakers above go to the rear, or to the front in stereo.
		_ if stream == 2 && to == side => SHARED,
		6 | 7 | 10 | 11 if stream > 2 && to == 4 + side => SHARED,
		8 | 9 if stream > 2 && to == side => SHARED,
		_ => 0.0,
	}
}

/// Mix `input` in `capture` channels to `output` in `stream` channels.
pub(crate) fn remix(input: &[f32], capture: usize, stream: usize, output: &mut Vec<f32>) {
	output.clear();
	for frame in input.chunks_exact(capture) {
		output.extend((0..stream).map(|to| {
			(frame.iter().enumerate())
				.map(|(from, sample)| sample * gain(from, to, stream))
				.sum::<f32>()
				.clamp(-1.0, 1.0)
		}));
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn every_layout_mixes_to_every_other() {
		for capture in [2, 6, 8, 12] {
			for stream in [2, 6, 8, 12] {
				let mut out = Vec::new();
				let input: Vec<f32> = (0..capture).map(|c| 0.01 * (c + 1) as f32).collect();
				remix(&input, capture, stream, &mut out);
				assert_eq!(out.len(), stream);
				if stream >= capture {
					assert_eq!(out[..capture], input);
					assert!(out[capture..].iter().all(|s| *s == 0.0));
				}
				// Nothing but the bass is lost.
				for speaker in (0..capture).filter(|c| *c != 3) {
					let mut one = vec![0.0; capture];
					one[speaker] = 0.5;
					remix(&one, capture, stream, &mut out);
					assert!(out.iter().any(|s| *s > 0.3), "{speaker}: {capture} to {stream}");
				}
			}
		}
	}

	/// A 1 kHz tone on `speaker` alone, for a tenth of a second.
	fn tone_on(speaker: usize) -> Vec<f32> {
		(0..4800)
			.flat_map(|n| {
				let mut frame = [0.0f32; 8];
				frame[speaker] = 0.5 * (n as f32 * 2.0 * std::f32::consts::PI * 1000.0 / RATE).sin();
				frame
			})
			.collect()
	}

	fn energy(stereo: &[f32], ear: usize) -> f32 {
		stereo.iter().skip(ear).step_by(2).map(|sample| sample * sample).sum()
	}

	/// The first sample at which `ear` hears anything.
	fn onset(stereo: &[f32], ear: usize) -> usize {
		stereo
			.iter()
			.skip(ear)
			.step_by(2)
			.position(|sample| sample.abs() > 1e-6)
			.unwrap()
	}

	#[test]
	fn a_side_speaker_reaches_its_ear_first_and_louder() {
		let mut out = Vec::new();
		Binaural::default().render(&tone_on(6), &mut out);
		assert_eq!(out.len(), 9600);
		assert!(energy(&out, 0) > 2.0 * energy(&out, 1));
		assert!(energy(&out, 1) > 0.0);
		// The far ear hears it about 0.65 ms later.
		let lag = onset(&out, 1) - onset(&out, 0);
		assert!((28..=34).contains(&lag), "{lag}");
		// The usual downmix puts it on the left alone.
		remix(&tone_on(6), 8, 2, &mut out);
		assert_eq!(energy(&out, 1), 0.0);
	}

	#[test]
	fn the_centre_is_in_the_middle_and_the_rear_is_duller() {
		let mut out = Vec::new();
		Binaural::default().render(&tone_on(2), &mut out);
		assert!((energy(&out, 0) - energy(&out, 1)).abs() < 1e-3);
		let mut front = Vec::new();
		let mut rear = Vec::new();
		Binaural::default().render(&tone_on(0), &mut front);
		let mut high = |speaker| {
			// A 12 kHz tone: the rear speaker's is quieter at the near ear.
			let input: Vec<f32> = (0..4800)
				.flat_map(|n| {
					let mut frame = [0.0f32; 8];
					frame[speaker] = 0.5 * (n as f32 * 2.0 * std::f32::consts::PI * 12_000.0 / RATE).sin();
					frame
				})
				.collect();
			Binaural::default().render(&input, &mut rear);
			energy(&rear, 0)
		};
		let (front_high, rear_high) = (high(0), high(4));
		assert!(rear_high < 0.5 * front_high, "{rear_high} {front_high}");
	}
}
