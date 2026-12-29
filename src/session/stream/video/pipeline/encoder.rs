//! The pipeline's encoder: a video codec's [`Encoder`], or PyroWave for the browser.
//!
//! PyroWave is intra-only: every frame stands alone, so it has no IDR frames and no reference
//! frames to invalidate. A client that lost a frame asks for a key frame anyway; on a static
//! screen no new frame comes, so the last frame is sent again instead (as the video codecs
//! encode their last frame again). Its encoder takes no new source or colour once made, so it is
//! made again when a frame's format or colour changes.

use std::time::{Duration, Instant};

use pixelforge::pyrowave::{PyroWaveChroma, PyroWaveColor, PyroWaveConfig, PyroWaveEncoder, PyroWavePlaneFormat};
use pixelforge::{
	ColorRange, Conversion, EncodeFuture, Encoder, Frame, PixelForgeError, RateControl, Source, StreamColor,
	VideoContext,
};

/// The encoder of a stream.
// One per stream, so the size of its variants does not matter.
#[allow(clippy::large_enum_variant)]
pub(super) enum StreamEncoder {
	Video(Encoder),
	PyroWave(PyroWaveStream),
}

impl StreamEncoder {
	/// The stream colour that frames are encoded to now.
	pub fn color(&self) -> StreamColor {
		match self {
			Self::Video(encoder) => encoder.config().color,
			Self::PyroWave(stream) => stream.color,
		}
	}

	/// Tell the encoder what the next frames are, and what the stream says about them.
	pub fn reconfigure(&mut self, source: Source, color: StreamColor) -> Result<(), PixelForgeError> {
		match self {
			Self::Video(encoder) => encoder.reconfigure(source, color),
			Self::PyroWave(stream) => {
				stream.source = source;
				stream.color = color;
				Ok(())
			},
		}
	}

	/// How the video encoder converts the frames, for the log. `None` for PyroWave, whose
	/// encoder always converts with pixelforge's colour converter.
	pub fn conversion(&self) -> Option<Conversion> {
		match self {
			Self::Video(encoder) => Some(encoder.conversion()),
			Self::PyroWave(_) => None,
		}
	}

	/// Set the bitrate, in bits per second, from the next frame on. A video encoder keeps its rate
	/// control mode and goes on without a key frame; its peak cannot go over the one it was made
	/// with. PyroWave's encoder is made again with the new frame budget.
	pub fn set_bitrate(&mut self, bitrate: u32) -> Result<(), PixelForgeError> {
		match self {
			Self::Video(encoder) => {
				let rate_control = match encoder.config().rate_control {
					RateControl::Vbr { .. } => RateControl::Vbr {
						target: bitrate,
						max: bitrate,
					},
					_ => RateControl::Cbr { bitrate },
				};
				encoder.set_rate_control(rate_control)
			},
			Self::PyroWave(stream) => {
				stream.budget.share = PyroWaveConfig::new(stream.width, stream.height, stream.chroma)
					.with_bit_rate(u64::from(bitrate), stream.fps)
					.max_frame_bytes;
				stream.encoder = None;
				Ok(())
			},
		}
	}

	/// Budget each frame from the next one on for `fps_millihz` frames a second, with a buffer of
	/// one frame. PyroWave keeps its budget: the browser's frames come at the stream's rate.
	pub fn set_frame_rate(&mut self, fps_millihz: u32) -> Result<(), PixelForgeError> {
		match self {
			Self::Video(encoder) => encoder.set_frame_rate(fps_millihz, 1000, 1_000_000 / fps_millihz.max(1)),
			Self::PyroWave(_) => Ok(()),
		}
	}

	/// Make the next frame a key frame. PyroWave frames all are.
	pub fn request_idr(&mut self) {
		if let Self::Video(encoder) = self {
			encoder.request_idr();
		}
	}

	/// Stop predicting from the frames from `first_lost_display_order`. False when the next frame
	/// must be a key frame instead. PyroWave predicts from nothing.
	pub fn invalidate_reference_frames(&mut self, first_lost_display_order: u64) -> bool {
		match self {
			Self::Video(encoder) => encoder.invalidate_reference_frames(first_lost_display_order),
			Self::PyroWave(_) => true,
		}
	}

	/// The client decoded the frame shown at `display_order`, whose packet asked for an
	/// acknowledgement. PyroWave keeps no references.
	pub fn acknowledge_reference(&mut self, display_order: u64) {
		if let Self::Video(encoder) = self {
			encoder.acknowledge_reference(display_order);
		}
	}

	/// Encode a frame.
	pub fn submit(&mut self, frame: Frame) -> Result<PendingPacket, PixelForgeError> {
		match self {
			Self::Video(encoder) => encoder.submit(frame).map(PendingPacket::Video),
			Self::PyroWave(stream) => stream.submit(frame),
		}
	}

	/// Encode the last frame again (PyroWave: send it again), for a client that waits for a key
	/// frame when no new frame comes.
	pub fn repeat(&mut self) -> Result<PendingPacket, PixelForgeError> {
		match self {
			Self::Video(encoder) => encoder.repeat().map(PendingPacket::Video),
			Self::PyroWave(stream) => {
				let data = stream
					.last
					.clone()
					.ok_or_else(|| PixelForgeError::InvalidInput("no frame was encoded yet".to_string()))?;
				Ok(PendingPacket::Ready(Box::new(EncodedPacket {
					data,
					key_frame: true,
					recovery_frame: false,
					long_term: false,
					gpu_time: None,
					wall_latency: Duration::ZERO,
				})))
			},
		}
	}

	/// Wait for the frames submitted so far.
	pub fn flush(&mut self) -> Result<(), PixelForgeError> {
		match self {
			Self::Video(encoder) => encoder.flush(),
			// PyroWave's submit waits for its frame.
			Self::PyroWave(_) => Ok(()),
		}
	}
}

/// A frame on its way out of the encoder.
pub(super) enum PendingPacket {
	/// A video codec's, which its readback thread completes.
	Video(EncodeFuture),
	/// PyroWave's, encoded already.
	Ready(Box<EncodedPacket>),
}

impl PendingPacket {
	/// The encoded frame, once it is.
	pub async fn resolve(self) -> Result<EncodedPacket, PixelForgeError> {
		match self {
			Self::Video(future) => {
				let packet = future.await?;
				Ok(EncodedPacket {
					key_frame: packet.is_key_frame(),
					recovery_frame: packet.is_recovery_frame,
					long_term: packet.asks_acknowledgement,
					gpu_time: packet.stats.gpu_time_ns.map(Duration::from_nanos),
					wall_latency: Duration::from_nanos(packet.stats.wall_latency_ns),
					data: packet.data,
				})
			},
			Self::Ready(packet) => Ok(*packet),
		}
	}
}

/// An encoded frame.
pub(super) struct EncodedPacket {
	pub data: Vec<u8>,
	pub key_frame: bool,
	pub recovery_frame: bool,
	/// A long-term reference: the client acknowledges it once it decoded it.
	pub long_term: bool,
	/// The encode's time on the GPU, where the encoder measures it.
	pub gpu_time: Option<Duration>,
	/// From the submit to the encoded frame.
	pub wall_latency: Duration,
}

/// The most bytes of a PyroWave frame.
struct FrameBudget {
	/// Its share of the bitrate.
	share: usize,
	/// What a frame may have, whatever the bitrate.
	limit: usize,
}

impl FrameBudget {
	fn bytes(&self) -> usize {
		self.share.min(self.limit)
	}
}

/// A PyroWave stream's encoder, made for the frames' source and colour as they come.
pub(super) struct PyroWaveStream {
	context: VideoContext,
	width: u32,
	height: u32,
	chroma: PyroWaveChroma,
	/// 16-bit planes, for an HDR session, whose HDR frames need them.
	wide: bool,
	budget: FrameBudget,
	/// The frame rate the frame budget is for.
	fps: f64,
	/// What the next frames are, and the stream colour to encode them to.
	source: Source,
	color: StreamColor,
	/// The encoder, and the source and colour it was made for.
	encoder: Option<(Source, StreamColor, PyroWaveEncoder)>,
	/// The last frame, to send again.
	last: Option<Vec<u8>>,
}

impl PyroWaveStream {
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		context: VideoContext,
		width: u32,
		height: u32,
		chroma: PyroWaveChroma,
		wide: bool,
		bitrate: u64,
		fps: u32,
		source: Source,
		color: StreamColor,
	) -> Self {
		Self {
			context,
			width,
			height,
			chroma,
			wide,
			// Every frame gets its share of the bitrate: PyroWave has no frames that cost more.
			budget: FrameBudget {
				share: PyroWaveConfig::new(width, height, chroma)
					.with_bit_rate(bitrate, f64::from(fps))
					.max_frame_bytes,
				limit: usize::MAX,
			},
			fps: f64::from(fps),
			source,
			color,
			encoder: None,
			last: None,
		}
	}

	/// Keep every frame within `bytes`, such as what a client's packets can carry. A higher limit
	/// than before gives the frames their share of the bitrate back.
	pub fn limit_frame_bytes(&mut self, bytes: usize) {
		let before = self.budget.bytes();
		self.budget.limit = bytes;
		if self.budget.bytes() != before {
			self.encoder = None;
		}
	}

	/// The encoder for the current source and colour, made again when they changed.
	fn encoder(&mut self) -> Result<&mut PyroWaveEncoder, PixelForgeError> {
		let current = self
			.encoder
			.as_ref()
			.is_some_and(|(source, color, _)| *source == self.source && *color == self.color);
		if !current {
			let started = Instant::now();
			let config = PyroWaveConfig::new(self.width, self.height, self.chroma)
				.with_source(self.source)
				.with_color(pyrowave_color(self.color))
				.with_input_format(if self.wide {
					PyroWavePlaneFormat::Unorm16
				} else {
					PyroWavePlaneFormat::Unorm8
				})
				.with_max_frame_bytes(self.budget.bytes());
			self.encoder = None;
			let encoder = PyroWaveEncoder::new(self.context.clone(), config)?;
			tracing::debug!(
				"Made a PyroWave encoder for {:?} as {:?} in {:.1} ms",
				self.source,
				self.color,
				started.elapsed().as_secs_f64() * 1000.0
			);
			self.encoder = Some((self.source, self.color, encoder));
		}
		Ok(&mut self.encoder.as_mut().expect("made above").2)
	}

	fn submit(&mut self, frame: Frame) -> Result<PendingPacket, PixelForgeError> {
		let encoder = self.encoder()?;
		let started = Instant::now();
		let data = encoder.submit(frame)?.into_data();
		let wall_latency = started.elapsed();
		self.last = Some(data.clone());
		Ok(PendingPacket::Ready(Box::new(EncodedPacket {
			data,
			key_frame: true,
			recovery_frame: false,
			long_term: false,
			gpu_time: None,
			wall_latency,
		})))
	}
}

/// What a PyroWave frame header says for a stream colour. pixelforge marks the chroma siting of
/// the 4:2:0 frames it converts itself.
fn pyrowave_color(color: StreamColor) -> PyroWaveColor {
	let (base, range) = match color {
		// The header has no BT.601 bit, so PyroWave stays BT.709.
		StreamColor::Sdr { range } | StreamColor::Sdr601 { range } => (PyroWaveColor::SDR, range),
		StreamColor::Hdr10 { range } => (PyroWaveColor::HDR10, range),
		// The header has no HLG bit; the client knows it from the format it asked for.
		StreamColor::Hlg { range } => (PyroWaveColor::HLG, range),
		// Only YUV sources have other descriptions, and the compositor's frames are RGB.
		StreamColor::Other(_) => (PyroWaveColor::SDR, ColorRange::Full),
	};
	PyroWaveColor {
		limited_range: range == ColorRange::Limited,
		..base
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn stream_colors_map_to_frame_headers() {
		let sdr = pyrowave_color(StreamColor::Sdr {
			range: ColorRange::Limited,
		});
		assert!(sdr.limited_range && !sdr.pq_transfer && !sdr.bt2020_matrix);
		let hdr = pyrowave_color(StreamColor::Hdr10 {
			range: ColorRange::Full,
		});
		assert!(!hdr.limited_range && hdr.pq_transfer && hdr.bt2020_matrix && hdr.bt2020_primaries);
		let hlg = pyrowave_color(StreamColor::Hlg {
			range: ColorRange::Limited,
		});
		assert!(hlg.limited_range && hlg.hlg_transfer && !hlg.pq_transfer && hlg.bt2020_matrix);
	}

	#[test]
	fn a_higher_limit_gives_frames_their_share_back() {
		let mut budget = FrameBudget {
			share: 1000,
			limit: usize::MAX,
		};
		assert_eq!(budget.bytes(), 1000);
		budget.limit = 600;
		assert_eq!(budget.bytes(), 600);
		budget.limit = 800;
		assert_eq!(budget.bytes(), 800);
		budget.limit = 2000;
		assert_eq!(budget.bytes(), 1000);
	}
}
