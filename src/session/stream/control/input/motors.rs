//! Ordinary rumble from a DualSense's haptics, for a client that cannot play the waveform.
//!
//! The waveform drives two voice coils, which follow any vibration. Other pads have two motors that
//! only know a strength: a heavy one for low frequencies and a light one for high frequencies. So
//! the waveform is split by frequency, and the strength of each part goes to its motor.

use super::pad_sound::Frame;

const SAMPLE_RATE: f32 = 48_000.0;

/// The frames that one strength is for: 20 ms. A shorter window does not hold a whole wave of the
/// usual 40 to 80 Hz, and the strength would jump up and down.
const WINDOW: usize = 960;

/// Below this is the heavy motor's part, in Hz.
const CROSSOVER: f32 = 120.0;

/// Below this is nothing that one can feel, in Hz: a waveform that rests off zero does not rumble.
const FLOOR: f32 = 10.0;

/// With this, a shot in Cyberpunk 2077 starts about as strong as the ordinary rumble that the game sends
/// to a pad without haptics. It lasts longer, as the waveform does.
const GAIN: f32 = 1.0;

/// What remains of a strength in the next window: a motor needs a moment to start for a short click.
const RELEASE: f32 = 0.6;

/// The steps between off and full: a client gets a message for each change.
const STEPS: f32 = 15.0;

/// The steps that a strength must change by, so that it does not go back and forth between two.
const DEAD_BAND: f32 = 0.8;

/// The strengths of the heavy and the light motor.
pub(super) type Strengths = [u16; 2];

/// A filter that keeps what is below a frequency.
#[derive(Clone, Copy, Default)]
struct LowPass(f32);

impl LowPass {
	fn next(&mut self, sample: f32, frequency: f32) -> f32 {
		self.0 += (sample - self.0) * (std::f32::consts::TAU * frequency / SAMPLE_RATE);
		self.0
	}
}

/// One coil's filters, and the energy of its two parts in this window.
#[derive(Clone, Copy, Default)]
struct Coil {
	floor: LowPass,
	crossover: LowPass,
	energy: [f32; 2],
}

#[derive(Default)]
pub(super) struct Motors {
	coils: [Coil; 2],
	frames: usize,
	levels: [f32; 2],
	/// The strengths, in steps.
	steps: [f32; 2],
}

impl Motors {
	/// Takes what the game plays, and gives the motors' strengths when a window is full.
	pub fn play(&mut self, frames: &[Frame]) -> Option<Strengths> {
		let mut strengths = None;
		for frame in frames {
			for (coil, sample) in self.coils.iter_mut().zip(frame) {
				let sample = f32::from(*sample) / 32768.0;
				let sample = sample - coil.floor.next(sample, FLOOR);
				let low = coil.crossover.next(sample, CROSSOVER);
				for (energy, part) in coil.energy.iter_mut().zip([low, sample - low]) {
					*energy += part * part;
				}
			}
			self.frames += 1;
			if self.frames == WINDOW {
				strengths = Some(self.end_window());
			}
		}
		strengths
	}

	fn end_window(&mut self) -> Strengths {
		self.frames = 0;
		let [left, right] = self.coils.each_mut().map(|coil| std::mem::take(&mut coil.energy));
		std::array::from_fn(|motor| {
			// The peak of a sine with this energy. An effect on one side is as strong as on both.
			let peak = (2.0 * left[motor].max(right[motor]) / WINDOW as f32).sqrt();
			let level = (peak * GAIN).min(1.0).max(self.levels[motor] * RELEASE);
			self.levels[motor] = level;
			let step = level * STEPS;
			if (step - self.steps[motor]).abs() > DEAD_BAND {
				self.steps[motor] = step.round();
			}
			(self.steps[motor] / STEPS * f32::from(u16::MAX)) as u16
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// 100 ms of a sine on the coils that `sides` has.
	fn sine(frequency: f32, amplitude: f32, sides: [f32; 2]) -> Vec<Frame> {
		(0..4800)
			.map(|i| {
				let sample = (i as f32 / SAMPLE_RATE * frequency * std::f32::consts::TAU).sin() * amplitude;
				sides.map(|side| (sample * side * 32767.0) as i16)
			})
			.collect()
	}

	#[test]
	fn the_frequency_picks_the_motor() {
		let [heavy, light] = Motors::default().play(&sine(40.0, 0.4, [1.0, 1.0])).unwrap();
		assert!(heavy > 20_000 && light < heavy / 2, "{heavy} {light}");
		let [heavy, light] = Motors::default().play(&sine(400.0, 0.4, [1.0, 1.0])).unwrap();
		assert!(light > 20_000 && heavy < light / 2, "{heavy} {light}");
	}

	#[test]
	fn one_side_is_as_strong_as_both() {
		let both = Motors::default().play(&sine(150.0, 0.3, [1.0, 1.0]));
		assert_eq!(Motors::default().play(&sine(150.0, 0.3, [0.0, 1.0])), both);
		assert_eq!(Motors::default().play(&sine(150.0, 0.3, [1.0, 0.0])), both);
	}

	#[test]
	fn a_steady_waveform_gives_a_steady_strength() {
		let mut motors = Motors::default();
		let wave = sine(70.0, 0.25, [1.0, 1.0]);
		let strengths: Vec<_> = wave
			.chunks(WINDOW)
			.filter_map(|part| motors.play(part))
			.skip(1)
			.collect();
		assert_eq!(strengths.len(), 4);
		assert!(strengths.iter().all(|now| *now == strengths[0]), "{strengths:?}");
	}

	#[test]
	fn silence_stops_the_motors() {
		let mut motors = Motors::default();
		assert_eq!(motors.play(&[[0, 0]; WINDOW - 1]), None);
		assert_eq!(motors.play(&[[0, 0]]), Some([0, 0]));
		motors.play(&sine(100.0, 1.0, [1.0, 1.0]));
		assert_ne!(motors.play(&[[0, 0]; WINDOW]), Some([0, 0]));
		assert_eq!(motors.play(&[[0, 0]; WINDOW * 9]), Some([0, 0]));
		// Neither does a waveform that rests off zero.
		motors.play(&[[8000, 8000]; WINDOW * 15]);
		assert_eq!(motors.play(&[[8000, 8000]; WINDOW]), Some([0, 0]));
	}
}
