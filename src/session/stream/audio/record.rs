use byteorder::{BigEndian as BE, ByteOrder as _, LittleEndian as LE};
use dasp_sample::{I24, Sample as _};
use pulseaudio::protocol as pulse;
use rubato::Resampler;
use rubato::audioadapter_buffers::direct::InterleavedSlice;

use super::microphone::MICROPHONE_RATE;

/// Highest stream sample rate PulseAudio allows (`PA_RATE_MAX`).
const MAX_STREAM_RATE: u32 = 48_000 * 8;

/// Mono samples from the microphone (f32, 48 kHz) go in; bytes in the format, rate and channel
/// count of an app's record stream come out.
pub(crate) struct RecordBuffer {
	spec: pulse::SampleSpec,
	resampler: Option<Resample>,
	bytes: Vec<u8>,
}

struct Resample {
	resampler: Box<rubato::Async<f32>>,
	/// How many microphone frames go in per call: the frames of one clock tick.
	input_frames: usize,
	input: Vec<f32>,
	output: Vec<f32>,
}

impl RecordBuffer {
	/// A buffer for a stream with `spec`, that gets `tick_frames` microphone frames at a time.
	///
	/// Fails for a spec that it cannot produce, so that the app gets an error instead of the
	/// audio thread.
	pub fn new(spec: pulse::SampleSpec, tick_frames: usize) -> Result<Self, String> {
		if spec.channels == 0 || spec.channels > pulse::sample_spec::MAX_CHANNELS {
			return Err(format!("unsupported channel count {}", spec.channels));
		}
		let resampler = if spec.sample_rate == MICROPHONE_RATE {
			None
		} else {
			if spec.sample_rate == 0 || spec.sample_rate > MAX_STREAM_RATE {
				return Err(format!("unsupported sample rate {} Hz", spec.sample_rate));
			}
			let resampler = rubato::Async::<f32>::new_sinc(
				spec.sample_rate as f64 / MICROPHONE_RATE as f64,
				1.0,
				&rubato::SincInterpolationParameters::default(),
				tick_frames,
				1,
				rubato::FixedAsync::Input,
			)
			.map_err(|e| format!("cannot resample {MICROPHONE_RATE} Hz to {} Hz: {e}", spec.sample_rate))?;
			Some(Resample {
				output: vec![0.0; resampler.output_frames_max()],
				input: vec![0.0; tick_frames],
				input_frames: tick_frames,
				resampler: Box::new(resampler),
			})
		};

		Ok(Self {
			spec,
			resampler,
			bytes: Vec::new(),
		})
	}

	pub fn spec(&self) -> pulse::SampleSpec {
		self.spec
	}

	/// Add one clock tick of microphone samples, multiplied by `gain`.
	pub fn push(&mut self, mono: &[f32], gain: f32) {
		let Some(resample) = &mut self.resampler else {
			write_frames(self.spec, mono, gain, &mut self.bytes);
			return;
		};

		if mono.len() != resample.input_frames {
			// The tick size never changes; a different one is a bug, not worth a panic.
			tracing::warn!(
				"Expected {} microphone frames, got {}; dropped them.",
				resample.input_frames,
				mono.len()
			);
			return;
		}
		resample.input.copy_from_slice(mono);
		let input = InterleavedSlice::new_mut(resample.input.as_mut_slice(), 1, resample.input_frames).unwrap();
		let frames = resample.output.len();
		let mut output = InterleavedSlice::new_mut(resample.output.as_mut_slice(), 1, frames).unwrap();
		match resample.resampler.process_into_buffer(&input, &mut output, None) {
			Ok((_, written)) => write_frames(self.spec, &resample.output[..written], gain, &mut self.bytes),
			Err(e) => tracing::error!("Failed to resample the microphone: {e}"),
		}
	}

	/// Bytes that wait to go to the app.
	pub fn len(&self) -> usize {
		self.bytes.len()
	}

	/// Take the first `n` bytes.
	pub fn take(&mut self, n: usize) -> Vec<u8> {
		let rest = self.bytes.split_off(n.min(self.bytes.len()));
		std::mem::replace(&mut self.bytes, rest)
	}

	/// Drop what waits to go to the app.
	pub fn clear(&mut self) {
		self.bytes.clear();
		if let Some(resample) = &mut self.resampler {
			resample.resampler.reset();
		}
	}
}

/// Append `mono` as frames of `spec`: each sample in every channel.
fn write_frames(spec: pulse::SampleSpec, mono: &[f32], gain: f32, out: &mut Vec<u8>) {
	let sample_size = spec.format.bytes_per_sample();
	let start = out.len();
	out.resize(start + mono.len() * spec.channels as usize * sample_size, 0);
	let mut chunks = out[start..].chunks_exact_mut(sample_size);
	for &sample in mono {
		let sample = (sample * gain).clamp(-1.0, 1.0);
		for _ in 0..spec.channels {
			write_sample(spec.format, sample, chunks.next().unwrap());
		}
	}
}

fn write_sample(format: pulse::SampleFormat, sample: f32, out: &mut [u8]) {
	match format {
		pulse::SampleFormat::Float32Le => LE::write_f32(out, sample),
		pulse::SampleFormat::Float32Be => BE::write_f32(out, sample),
		pulse::SampleFormat::S16Le => LE::write_i16(out, i16::from_sample(sample)),
		pulse::SampleFormat::S16Be => BE::write_i16(out, i16::from_sample(sample)),
		pulse::SampleFormat::U8 => out[0] = u8::from_sample(sample),
		pulse::SampleFormat::S32Le => LE::write_i32(out, i32::from_sample(sample)),
		pulse::SampleFormat::S32Be => BE::write_i32(out, i32::from_sample(sample)),
		pulse::SampleFormat::S24Le => LE::write_i24(out, I24::from_sample(sample).inner()),
		pulse::SampleFormat::S24Be => BE::write_i24(out, I24::from_sample(sample).inner()),
		_ => unreachable!("unsupported sample format {format:?}"),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn spec(format: pulse::SampleFormat, channels: u8, sample_rate: u32) -> pulse::SampleSpec {
		pulse::SampleSpec {
			format,
			channels,
			sample_rate,
		}
	}

	#[test]
	fn mono_goes_to_every_channel() {
		let mut buffer = RecordBuffer::new(spec(pulse::SampleFormat::S16Le, 2, 48_000), 4).unwrap();
		buffer.push(&[0.5, -0.5, 0.0, 1.0], 1.0);
		let bytes = buffer.take(usize::MAX);
		let samples: Vec<i16> = bytes.as_chunks::<2>().0.iter().map(|b| LE::read_i16(b)).collect();
		assert_eq!(samples, [16384, 16384, -16384, -16384, 0, 0, 32767, 32767]);
	}

	#[test]
	fn gain_scales_and_clamps() {
		let mut buffer = RecordBuffer::new(spec(pulse::SampleFormat::Float32Le, 1, 48_000), 2).unwrap();
		buffer.push(&[0.25, 0.9], 2.0);
		let samples: Vec<f32> = buffer
			.take(usize::MAX)
			.as_chunks::<4>()
			.0
			.iter()
			.map(|b| LE::read_f32(b))
			.collect();
		assert_eq!(samples, [0.5, 1.0]);
	}

	#[test]
	fn take_keeps_the_rest() {
		let mut buffer = RecordBuffer::new(spec(pulse::SampleFormat::U8, 1, 48_000), 3).unwrap();
		buffer.push(&[0.0, 0.0, 0.0], 1.0);
		assert_eq!(buffer.take(2).len(), 2);
		assert_eq!(buffer.len(), 1);
	}

	#[test]
	fn resampling_produces_the_stream_rate() {
		let tick = 240;
		let mut buffer = RecordBuffer::new(spec(pulse::SampleFormat::Float32Le, 1, 16_000), tick).unwrap();
		let ticks = 200;
		for _ in 0..ticks {
			buffer.push(&vec![0.1; tick], 1.0);
		}
		// One second of microphone audio is one second at 16 kHz, less the filter's delay.
		let frames = buffer.len() / 4;
		assert!((15_500..=16_000).contains(&frames), "{frames} frames");
	}

	#[test]
	fn unusable_specs_are_rejected() {
		assert!(RecordBuffer::new(spec(pulse::SampleFormat::S16Le, 0, 48_000), 240).is_err());
		assert!(RecordBuffer::new(spec(pulse::SampleFormat::S16Le, 1, 0), 240).is_err());
		assert!(RecordBuffer::new(spec(pulse::SampleFormat::S16Le, 1, 1_000_000), 240).is_err());
	}
}
