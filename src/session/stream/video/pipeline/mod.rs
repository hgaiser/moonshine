//! Video encoding and streaming pipeline.
//!
//! This module handles video encoding with pixelforge
//! and packetization for network transmission.

mod content_rate;
mod dmabuf;
mod encode_loop;
mod encoder;
mod fence;
mod hdr_dynamic;
mod hdr_sei;
mod light;
mod slow_game;

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use ash::vk;
use async_shutdown::ShutdownManager;
use tokio::sync::{broadcast, mpsc, watch};

use super::frame_hub::FrameHub;
use crate::extensions::HdrFormat;
use crate::gpu::GpuContext;
use crate::session::SessionKeysReceiver;
use crate::session::compositor::frame::{FrameColorSpace, HdrMetadata, HdrModeState};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::StartWaiter;

use crate::session::stream::control::capture_timing;
use crate::session::stream::video::gf16;
use crate::session::stream::video::host_timing::Encoded;
use crate::session::stream::video::live::LiveVideo;
use crate::session::stream::video::packetizer::{self, FrameType, NV_VIDEO_PACKET_SIZE, Packetizer};
use crate::session::stream::video::pyrowave_records;
use crate::session::stream::video::rate::{Shape, StreamChange};
use crate::session::stream::video::shard_batch::ShardBatch;
use crate::session::stream::video::{
	EncodedFrame, FrameStats, RateControlMode, ReferenceRequest, StatsSender, StreamInfo, StreamReset,
	VideoChromaSampling, VideoDynamicRange, VideoFormat, VideoSink, VideoStreamConfig, VideoStreamContext,
};

pub(crate) use dmabuf::KcmpProbe;
use encode_loop::{EncodeLoop, EncodedFrames, Requests};
use encoder::{PendingPacket, PyroWaveStream, StreamEncoder};
use hdr_dynamic::{DynamicHdr, DynamicMetadata};
use light::Light;

use pixelforge::pyrowave::PyroWaveChroma;
use pixelforge::{
	ChromaFormat, Codec, ColorRange, ColorSpec, EncodeConfig, Encoder, EncoderTuningMode, PixelForgeError, RateControl,
	RgbFormat, RgbSource, Source, StreamColor, VideoContext,
};

/// Maximum number of frames in flight (submitted to the encoder but not yet
/// taken by the network sender) before we start dropping new captures.
///
/// This is the pipeline's backpressure policy, chosen for low latency: rather
/// than block the encoding thread and let already-captured frames queue up
/// (growing end-to-end latency), when the consumer (packetize/network-send)
/// falls this far behind we *drop the new capture before encoding it* so the
/// stream stays realtime. Dropping pre-encode keeps the encoded P-frame chain
/// valid — a dropped frame never enters the encoder's reference state, unlike
/// discarding an already-encoded packet, which would break decoding until the
/// next IDR. Sized just above pixelforge's encode pipeline depth (2) to keep the
/// GPU fed plus one slot of slack, bounding added latency to ~3 frames.
///
/// This bounds queueing inside the application only. A frame leaves the count
/// when the sender takes it, before it is written to the socket, so data the
/// socket and the kernel below it still hold isn't counted here; the socket's
/// share is bounded by its send buffer (see `VideoStreamConfig::send_buffer_size`).
pub(super) const MAX_FRAMES_IN_FLIGHT: usize = 3;

/// Map a DRM fourcc format code to the corresponding pixelforge RgbFormat
/// and Vulkan import format.
fn drm_fourcc_to_input(fourcc: u32) -> (RgbFormat, vk::Format) {
	// DRM fourcc values (from drm_fourcc.h):
	// ARGB8888 = 0x34325241, XRGB8888 = 0x34325258
	// ABGR8888 = 0x34324241, XBGR8888 = 0x34324258
	// ABGR2101010 = 0x30334241, XBGR2101010 = 0x30334258
	// ARGB2101010 = 0x30335241, XRGB2101010 = 0x30335258
	// ABGR16161616F = 0x48344241, XBGR16161616F = 0x48344258
	//
	// X-variants share the same bit layout as their A-counterparts; the
	// alpha bits are simply ignored. vkd3d-proton's swapchain typically
	// allocates XBGR2101010 (XB30) for HDR — treating that as the BGRx
	// fallback (8-bit BGRA) produces rainbow corruption when 10-bit
	// packed data is read as 8-bit channels.
	match fourcc {
		0x34324241 | 0x34324258 => (RgbFormat::RGBA, vk::Format::R8G8B8A8_UNORM), // ABGR/XBGR8888
		0x30334241 | 0x30334258 => {
			(RgbFormat::ABGR2101010, vk::Format::A2B10G10R10_UNORM_PACK32) // ABGR/XBGR 2101010
		},
		0x48344241 | 0x48344258 => (RgbFormat::RGBA16F, vk::Format::R16G16B16A16_SFLOAT), // ABGR/XBGR16161616F
		_ => (RgbFormat::BGRx, vk::Format::B8G8R8A8_UNORM),                               // ARGB/XRGB8888 (fallback)
	}
}

/// The colour range a session's stream uses.
fn range(full_range: bool) -> ColorRange {
	if full_range {
		ColorRange::Full
	} else {
		ColorRange::Limited
	}
}

/// The HDR stream colour of a session: HDR10, or HLG for a client that picked it.
fn hdr_color(range: ColorRange, format: HdrFormat) -> StreamColor {
	match format {
		HdrFormat::Hlg => StreamColor::Hlg { range },
		HdrFormat::Pq | HdrFormat::DolbyVision => StreamColor::Hdr10 { range },
	}
}

/// The SDR stream colour of a session: BT.709, or BT.601 for a client that asked for it.
fn sdr_color(range: ColorRange, rec601: bool) -> StreamColor {
	if rec601 {
		StreamColor::Sdr601 { range }
	} else {
		StreamColor::Sdr { range }
	}
}

/// What a session's frames hold and what its stream says, before any frame
/// says otherwise: sRGB as BT.709 (or BT.601), or PQ as HDR10 (or HLG).
fn session_colors(
	dynamic_range: VideoDynamicRange,
	format: HdrFormat,
	full_range: bool,
	rec601: bool,
) -> (ColorSpec, StreamColor) {
	let range = range(full_range);
	match dynamic_range {
		VideoDynamicRange::Sdr => (ColorSpec::Srgb, sdr_color(range, rec601)),
		VideoDynamicRange::Hdr => (ColorSpec::Bt2020Pq, hdr_color(range, format)),
	}
}

/// What an HDR session's frame holds, and what the stream becomes for it: SDR
/// frames stay BT.709 (or BT.601), HDR frames become BT.2020+PQ (or HLG). With
/// `always_hdr`, SDR frames do too.
fn frame_colors(
	frame: FrameColorSpace,
	format: HdrFormat,
	full_range: bool,
	rec601: bool,
	always_hdr: bool,
) -> (ColorSpec, StreamColor) {
	let range = range(full_range);
	match frame {
		FrameColorSpace::Srgb if always_hdr => (ColorSpec::Srgb, hdr_color(range, format)),
		FrameColorSpace::Srgb => (ColorSpec::Srgb, sdr_color(range, rec601)),
		FrameColorSpace::Bt2020Pq => (ColorSpec::Bt2020Pq, hdr_color(range, format)),
		FrameColorSpace::ScrgbLinear => (ColorSpec::Bt709Linear, hdr_color(range, format)),
	}
}

/// What a frame of an SDR stream holds: an HDR game's frames are tone mapped.
fn sdr_source(frame: FrameColorSpace) -> ColorSpec {
	match frame {
		FrameColorSpace::Srgb => ColorSpec::Srgb,
		FrameColorSpace::Bt2020Pq => ColorSpec::Bt2020Pq,
		FrameColorSpace::ScrgbLinear => ColorSpec::Bt709Linear,
	}
}

/// Whether an HDR stream stays HDR for SDR frames: a Dolby Vision decoder needs its data with every
/// frame, and a packed 4:4:4 stream does not say what its samples are.
fn always_hdr(ctx: &VideoStreamContext) -> bool {
	ctx.hdr_format == HdrFormat::DolbyVision || ctx.packed_444
}

/// What a stream tells the screen about each of its pictures, if anything.
fn dynamic_hdr(ctx: &VideoStreamContext) -> Option<DynamicHdr> {
	match ctx.hdr_format {
		HdrFormat::DolbyVision => Some(DynamicHdr::DolbyVision),
		HdrFormat::Pq if ctx.hdr10_plus => Some(DynamicHdr::Hdr10Plus),
		_ => None,
	}
}

/// Whether the encoder currently writes an HDR stream.
fn is_hdr(encoder: &StreamEncoder) -> bool {
	matches!(encoder.color(), StreamColor::Hdr10 { .. } | StreamColor::Hlg { .. })
}

/// Whether the consumer puts HDR metadata in the encoder's key frames: a video codec's, while it
/// writes HDR10. A PyroWave frame header has no place for it, and HLG carries none.
fn injects_hdr(encoder: &StreamEncoder) -> bool {
	matches!(encoder, StreamEncoder::Video(_)) && matches!(encoder.color(), StreamColor::Hdr10 { .. })
}

pub(crate) struct VideoPipeline {}

/// A single frame's latency breakdown for periodic summary reporting.
struct LatencySample {
	channel_wait: std::time::Duration,
	import: std::time::Duration,
	convert: std::time::Duration,
	submit: std::time::Duration,
	consumer_queue: std::time::Duration,
	encode_wait: std::time::Duration,
	gpu_encode: Option<std::time::Duration>,
	bitstream_ready: Option<std::time::Duration>,
	packetize: std::time::Duration,
	send: std::time::Duration,
	total: std::time::Duration,
	encoded_bytes: usize,
	is_key_frame: bool,
}

/// Log a summary of latency statistics over a batch of samples.
///
/// `elapsed` is the wall-clock time the batch was collected over, used to
/// derive throughput (fps, bitrate).
fn log_latency_summary(client: &str, samples: &[LatencySample], elapsed: std::time::Duration) {
	let n = samples.len();
	if n == 0 {
		return;
	}

	let elapsed_s = elapsed.as_secs_f64().max(f64::EPSILON);
	let bytes_total: usize = samples.iter().map(|s| s.encoded_bytes).sum();
	let keyframes = samples.iter().filter(|s| s.is_key_frame).count();

	let mut totals: Vec<u64> = samples.iter().map(|s| s.total.as_micros() as u64).collect();
	totals.sort_unstable();

	let mut channel: Vec<u64> = samples.iter().map(|s| s.channel_wait.as_micros() as u64).collect();
	channel.sort_unstable();

	let mut imports: Vec<u64> = samples.iter().map(|s| s.import.as_micros() as u64).collect();
	imports.sort_unstable();

	let mut converts: Vec<u64> = samples.iter().map(|s| s.convert.as_micros() as u64).collect();
	converts.sort_unstable();

	let mut submits: Vec<u64> = samples.iter().map(|s| s.submit.as_micros() as u64).collect();
	submits.sort_unstable();

	let mut consumer_queues: Vec<u64> = samples.iter().map(|s| s.consumer_queue.as_micros() as u64).collect();
	consumer_queues.sort_unstable();

	let mut encode_waits: Vec<u64> = samples.iter().map(|s| s.encode_wait.as_micros() as u64).collect();
	encode_waits.sort_unstable();

	// Pixelforge reports these only when video-queue GPU timestamps are supported.
	// A missing sample must not be interpreted as zero GPU time.
	let mut gpu_encodes: Vec<u64> = samples
		.iter()
		.filter_map(|s| s.gpu_encode.map(|d| d.as_micros() as u64))
		.collect();
	gpu_encodes.sort_unstable();
	let mut bitstream_readies: Vec<u64> = samples
		.iter()
		.filter_map(|s| s.bitstream_ready.map(|d| d.as_micros() as u64))
		.collect();
	bitstream_readies.sort_unstable();

	let mut packetizes: Vec<u64> = samples.iter().map(|s| s.packetize.as_micros() as u64).collect();
	packetizes.sort_unstable();

	let mut sends: Vec<u64> = samples.iter().map(|s| s.send.as_micros() as u64).collect();
	sends.sort_unstable();

	let p50 = |v: &[u64]| v[v.len() / 2];
	let p95 = |v: &[u64]| v[(v.len() as f64 * 0.95) as usize];
	let p99 = |v: &[u64]| v[(v.len() as f64 * 0.99) as usize];
	let gpu_encode_p50_us = (!gpu_encodes.is_empty()).then(|| p50(&gpu_encodes));
	let gpu_encode_p95_us = (!gpu_encodes.is_empty()).then(|| p95(&gpu_encodes));
	let bitstream_ready_p50_us = (!bitstream_readies.is_empty()).then(|| p50(&bitstream_readies));
	let bitstream_ready_p95_us = (!bitstream_readies.is_empty()).then(|| p95(&bitstream_readies));

	tracing::debug!(
		client,
		frames = n,
		fps = (n as f64 / elapsed_s).round() as u32,
		bitrate_kbps = ((bytes_total * 8) as f64 / elapsed_s / 1000.0).round() as u64,
		keyframes,
		total_p50_us = p50(&totals),
		total_p95_us = p95(&totals),
		total_p99_us = p99(&totals),
		channel_p50_us = p50(&channel),
		channel_p95_us = p95(&channel),
		channel_p99_us = p99(&channel),
		import_p50_us = p50(&imports),
		convert_p50_us = p50(&converts),
		convert_p95_us = p95(&converts),
		convert_p99_us = p99(&converts),
		submit_p50_us = p50(&submits),
		submit_p95_us = p95(&submits),
		submit_p99_us = p99(&submits),
		consumer_queue_p50_us = p50(&consumer_queues),
		consumer_queue_p95_us = p95(&consumer_queues),
		consumer_queue_p99_us = p99(&consumer_queues),
		encode_wait_p50_us = p50(&encode_waits),
		encode_wait_p95_us = p95(&encode_waits),
		encode_wait_p99_us = p99(&encode_waits),
		gpu_timing_samples = gpu_encodes.len(),
		gpu_encode_p50_us = ?gpu_encode_p50_us,
		gpu_encode_p95_us = ?gpu_encode_p95_us,
		bitstream_ready_p50_us = ?bitstream_ready_p50_us,
		bitstream_ready_p95_us = ?bitstream_ready_p95_us,
		packetize_p50_us = p50(&packetizes),
		send_p50_us = p50(&sends),
		send_p95_us = p95(&sends),
		send_p99_us = p99(&sends),
		"Frame latency summary (μs)"
	);
}

/// Per-submitted-frame context handed to the packet consumer thread, in
/// submission order. It travels alongside that frame's [`EncodeFuture`] in a
/// single [`ConsumerMessage::Frame`], so the packet is paired with its context by
/// construction — there is no separate packet channel to keep in lockstep.
struct FrameContext {
	/// When the source frame was captured.
	created_at: std::time::Instant,
	/// The compositor's sequence number for the source frame; `None` for the
	/// IDR re-encode path, which has no captured frame.
	sequence: Option<u64>,
	/// Pre-encode latency breakdown measured on the encoding thread.
	channel_wait: std::time::Duration,
	import: std::time::Duration,
	convert: std::time::Duration,
	/// Time spent in the `submit` call.
	submit: std::time::Duration,
	/// When the submit call returned and the frame was ready for packet consumption.
	submitted_at: std::time::Instant,
	/// Whether HDR SEI metadata should be injected on key frames for this frame
	/// (true when the encoder's VUI is BT.2020+PQ).
	inject_hdr: bool,
	/// HDR mastering metadata to inject: the content's, or the fallback of the client's display.
	hdr_metadata: Option<HdrMetadata>,
	/// The color space of the captured frame; `None` for the IDR re-encode path.
	content: Option<FrameColorSpace>,
}

/// Message from the encoding thread to the packet consumer thread, in
/// submission order.
enum ConsumerMessage {
	/// A submitted frame's context together with the [`PendingPacket`] that
	/// resolves with its encoded packet. Awaiting it yields the packet
	/// for exactly this frame, so context and packet are paired by construction.
	Frame(FrameContext, PendingPacket),
	/// Reset the RTP/frame counters (client reconnect/resume), so subsequent
	/// packets restart from frame 1. Ordered with `Frame` messages so it takes
	/// effect before any frame submitted after the reset. The reset's epoch tags
	/// later packet batches so stale ones can be dropped, and its packet size is
	/// theirs.
	ResetCounters(StreamReset),
}

/// Decrements the in-flight frame counter when dropped: on an early `continue`
/// in the consumer loop, or when the network sender takes the frame's
/// [`PacketBatch`]. This is what tells the encoding thread a slot has freed up
/// so it can stop dropping new captures.
struct InFlightGuard(Arc<AtomicUsize>);

/// A packetized frame on its way to the network sender.
///
/// The batch holds its frame's in-flight slot while it waits in the send queue,
/// so a sender that stops draining (a stalled socket) fills the slots and the
/// encoding thread drops new captures instead of frames queueing up behind the
/// socket. The sender releases the slot as it takes the batch with
/// [`PacketBatch::into_parts`], before writing it to the socket, so the send
/// itself (e.g. waiting for a large keyframe to fit in the socket buffer) and
/// the data still queued in the socket afterwards don't count against the
/// limit.
pub(super) struct PacketBatch {
	epoch: u32,
	payload: BatchPayload,
	/// The times of a new picture, for a client that wants them.
	timing: Option<Encoded>,
	in_flight: InFlightGuard,
}

/// What a [`PacketBatch`] carries, for the sink that was current when the frame was encoded.
pub(super) enum BatchPayload {
	/// GameStream packets: FEC shards, encrypted when the client asked for it.
	Shards(ShardBatch),
	/// The encoded frame itself, for a sink that does its own framing (the browser).
	Encoded(EncodedFrame),
}

impl PacketBatch {
	/// Release the frame's in-flight slot and return the reset epoch the frame
	/// was packetized in (see [`ConsumerMessage::ResetCounters`]), its payload and its times.
	///
	/// The slot is released here, when the sender dequeues the batch, not when
	/// its shards are sent or leave the host.
	pub(super) fn into_parts(self) -> (u32, BatchPayload, Option<Encoded>) {
		drop(self.in_flight);
		(self.epoch, self.payload, self.timing)
	}

	/// An empty batch holding a new in-flight slot, as the encoding thread and
	/// the consumer would produce it.
	#[cfg(test)]
	pub(super) fn holding_slot(in_flight: &Arc<AtomicUsize>) -> Self {
		in_flight.fetch_add(1, Ordering::Relaxed);
		Self {
			epoch: 0,
			payload: BatchPayload::Shards(ShardBatch::empty()),
			timing: None,
			in_flight: InFlightGuard(in_flight.clone()),
		}
	}
}

impl Drop for InFlightGuard {
	fn drop(&mut self) {
		self.0.fetch_sub(1, Ordering::Relaxed);
	}
}

/// Packet consumer thread: for each submitted frame, awaits its
/// [`EncodeFuture`] to get the encoded packet, injects HDR SEI if needed,
/// packetizes and sends it over the network channel, and emits latency stats.
///
/// Running this off the encoding thread is what realizes the latency win of the
/// asynchronous encoder: a packet is resolved by pixelforge's readback thread at
/// roughly the GPU encode time and sent here immediately, rather than waiting for
/// the encoding thread's next loop iteration. Pairing is implicit — each message
/// carries both the context and the future for the same frame.
///
/// `in_flight` counts frames submitted but not yet taken by the network sender;
/// each frame's [`InFlightGuard`] decrements it when the sender takes the frame
/// (or when the frame is dropped here), which is the signal the encoding
/// thread's drop-to-catch-up gate reads.
#[allow(clippy::too_many_arguments)]
async fn run_packet_consumer(
	mut ctx_rx: mpsc::Receiver<ConsumerMessage>,
	packet_tx: mpsc::Sender<PacketBatch>,
	stats_tx: StatsSender,
	in_flight: Arc<AtomicUsize>,
	idr_tx: broadcast::Sender<()>,
	mut packetizer: Packetizer,
	mut ctx: Arc<VideoStreamContext>,
	live: Arc<LiveVideo>,
	config: VideoStreamConfig,
	sink: watch::Receiver<VideoSink>,
	light_rx: watch::Receiver<Option<Light>>,
	client: &'static str,
) {
	let mut frame_number = 0u32;
	let mut sequence_number = 0u32;
	let mut reset_epoch = 0u32;
	let mut packet_size = ctx.packet_size;
	let mut latency_samples: Vec<LatencySample> = Vec::with_capacity(512);
	let mut last_summary_time = std::time::Instant::now();
	let frame_interval_us = 1_000_000_000 / ctx.fps_millihz.max(1) as u128;
	let mut next_rtp_ticks = 0u64;
	// The HDR data of each picture, for a stream that has it.
	let mut dynamic_metadata = dynamic_hdr(&ctx).map(DynamicMetadata::new);
	// When the DVR last asked for a keyframe.
	let mut dvr_asked: Option<std::time::Instant> = None;

	// Driven by the message channel: one `Frame` per submitted frame. When the
	// encoding thread drops its sender, this loop ends after the last frame.
	while let Some(msg) = ctx_rx.recv().await {
		let (frame_context, future) = match msg {
			ConsumerMessage::ResetCounters(reset) => {
				frame_number = 0;
				sequence_number = 0;
				reset_epoch = reset.epoch;
				ctx = reset.context;
				packet_size = ctx.packet_size;
				packetizer.set_encrypt(ctx.encrypt_video);
				dynamic_metadata = dynamic_hdr(&ctx).map(DynamicMetadata::new);
				stats_tx.started(StreamInfo::from(&*ctx));
				continue;
			},
			ConsumerMessage::Frame(frame_context, future) => (frame_context, future),
		};

		// This frame is in flight until the network sender takes its batch: the
		// slot travels with the batch below, and the early `continue`s release it
		// here.
		let in_flight_slot = InFlightGuard(in_flight.clone());

		let t_wait_started = std::time::Instant::now();
		let consumer_queue_dur = t_wait_started.saturating_duration_since(frame_context.submitted_at);
		let mut packet = match future.resolve().await {
			Ok(packet) => packet,
			Err(e) => {
				// A frame whose bitstream overflowed its destination buffer was
				// truncated and is not sent. Request an IDR so the next frame is a
				// keyframe, keeping the client's reference chain decodable.
				if let PixelForgeError::BufferOverflow { written, capacity } = &e {
					tracing::warn!(
						written,
						capacity,
						"Encoded frame overflowed bitstream buffer; requesting IDR"
					);
					let _ = idr_tx.send(());
				} else {
					tracing::warn!("Failed to read back encoded frame: {e}");
				}
				continue;
			},
		};
		let t_packet_ready = std::time::Instant::now();
		let encode_wait_dur = t_packet_ready.saturating_duration_since(frame_context.submitted_at);

		// Inject HDR metadata into the bitstream on key frames, but only when
		// encoding as BT.2020+PQ. SDR frames encoded as BT.709 carry no HDR SEI.
		// Nor do the frames of a packed 4:4:4 stream: its samples are not a picture for a decoder.
		if packet.key_frame && frame_context.inject_hdr && !ctx.packed_444 {
			// The frame carries its content's metadata, or, for content that declares none (e.g.
			// scRGB swapchains), that of the client's display now, as the control stream's HDR
			// mode message does.
			let m = frame_context.hdr_metadata.unwrap_or_else(HdrMetadata::fallback);
			packet.data = hdr_sei::inject_hdr_metadata(&packet.data, &m, ctx.video_format);
		}
		if let Some(dynamic) = dynamic_metadata.as_mut().filter(|_| frame_context.inject_hdr) {
			let mastering = frame_context.hdr_metadata.unwrap_or_else(HdrMetadata::fallback);
			let light = light_rx.borrow();
			dynamic.add_to(
				&mut packet.data,
				ctx.video_format,
				light.as_ref(),
				&mastering,
				frame_context.created_at,
			);
		}

		// The DVR keeps the frame as the encoder wrote it, and asks for keyframes to start clips on.
		if let Some(tap) = &ctx.dvr
			&& tap.video(frame_context.created_at, packet.key_frame, &packet.data)
			&& dvr_asked.is_none_or(|asked| asked.elapsed() >= std::time::Duration::from_millis(500))
		{
			dvr_asked = Some(std::time::Instant::now());
			let _ = idr_tx.send(());
		}

		// GPU hardware time and submit-to-bitstream-ready wall time come from
		// pixelforge. Neither is interchangeable with the async future's wait.
		let gpu_encode = packet.gpu_time;
		let bitstream_ready = Some(packet.wall_latency);
		let encoded_bytes = packet.data.len();
		let is_key_frame = packet.key_frame;

		// Clients take the RTP timestamp (90 kHz) as the frame's presentation time.
		let epoch = live.timing.epoch(frame_context.created_at);
		let since_epoch = frame_context.created_at.duration_since(epoch);
		// A re-encoded frame is stamped when it is encoded, which can be later
		// than the capture time of a frame still in the queue.
		let rtp_ticks = ((since_epoch.as_micros() * 90_000 / 1_000_000) as u64).max(next_rtp_ticks);
		next_rtp_ticks = rtp_ticks + 1;
		let rtp_timestamp = rtp_ticks as u32;
		frame_number += 1;

		let t_start = std::time::Instant::now();
		// Capture-to-packetization latency in 100µs units, clamped to u16::MAX
		// (~6.55s). Clamp in the wider u128 *before* the cast, otherwise the
		// `as u16` would wrap for latencies > ~6.55s and report a tiny value.
		let processing_latency = t_start.duration_since(frame_context.created_at);
		let latency_100us = (processing_latency.as_micros() / 100).min(u16::MAX as u128) as u16;

		let frame_type = if is_key_frame {
			FrameType::Key
		} else if packet.recovery_frame {
			FrameType::Recovery
		} else {
			FrameType::Predicted
		};
		let extra_flags = if packet.long_term {
			packetizer::EXTRA_FLAG_LTR_FRAME
		} else {
			0
		};
		// A browser frames the stream itself, so it gets the encoded frame as it is.
		let to_browser = matches!(*sink.borrow(), VideoSink::Browser(_));
		let payload = if to_browser {
			BatchPayload::Encoded(EncodedFrame {
				data: std::mem::take(&mut packet.data),
				key_frame: is_key_frame,
				recovery: packet.recovery_frame,
				frame_number,
				captured_at: frame_context.created_at,
			})
		} else {
			// Record framing lets a native client show a PyroWave frame that lost packets.
			// The capture time goes in front of the frame, after the frame header.
			let capture_time = ctx
				.capture_timing
				.then(|| capture_timing::host_micros(frame_context.created_at));
			let header = 8 + if capture_time.is_some() { 8 } else { 0 };
			// GF(2^16) FEC rebuilds whole frames, so records are not needed with it.
			let records = (ctx.pyrowave_records && !ctx.fec_gf16 && ctx.video_format == VideoFormat::PyroWave)
				.then(|| pyrowave_records::lay_out(&packet.data, packet_size - NV_VIDEO_PACKET_SIZE, header))
				.flatten();
			if let Some(records) = &records {
				packet.data.clone_from(&records.data);
			}
			if let Some(time) = capture_time {
				packet.data.splice(0..0, time.to_le_bytes());
			}
			let shards = if ctx.fec_gf16 {
				packetizer.packetize_gf16(
					&packet.data,
					frame_type,
					extra_flags,
					packet_size,
					ctx.minimum_fec_packets,
					live.fec_percentage(),
					frame_number,
					&mut sequence_number,
					rtp_timestamp,
					latency_100us,
				)
			} else {
				packetizer.packetize(
					&packet.data,
					frame_type,
					extra_flags,
					packet_size,
					ctx.minimum_fec_packets,
					live.fec_percentage(),
					frame_number,
					&mut sequence_number,
					rtp_timestamp,
					latency_100us,
					records.as_ref().map(|records| records.record_starts.as_slice()),
				)
			};
			match shards {
				Ok(shards) => BatchPayload::Shards(shards),
				// Drop just this frame rather than tearing down the session: the
				// client sees a gap (the frame number was already consumed) and
				// requests an IDR, which recovers the stream.
				Err(()) => {
					tracing::warn!("Failed to packetize encoded frame");
					continue;
				},
			}
		};

		let t_packetized = std::time::Instant::now();

		// A closed packet channel means the network sender is gone, i.e. the
		// session is already tearing down. Stop the consumer; the encoding thread
		// then sees its `frame_ctx_tx` fail and exits too, which drops the
		// video-pipeline shutdown token and tears the session down.
		let batch = PacketBatch {
			epoch: reset_epoch,
			payload,
			// A picture that is sent again has no capture of its own.
			timing: (frame_context.sequence.is_some() && live.timing.reports()).then(|| Encoded {
				frame: frame_number,
				captured_at: frame_context.created_at,
				capture: frame_context.channel_wait,
				queue: frame_context.submitted_at.duration_since(frame_context.created_at),
				encode: encode_wait_dur,
			}),
			in_flight: in_flight_slot,
		};
		if packet_tx.send(batch).await.is_err() {
			tracing::debug!("Couldn't send packet batch, video packet channel closed.");
			break;
		}
		live.counters.sent();

		let t_sent = std::time::Instant::now();

		let packetize_dur = t_packetized - t_start;
		let send_dur = t_sent - t_packetized;
		let total = t_sent.duration_since(frame_context.created_at);

		// Warn on spike frames (total > frame interval) so they stand out.
		if config.log_frame_spikes && total.as_micros() > frame_interval_us {
			tracing::warn!(
				total_us = total.as_micros() as u64,
				channel_us = frame_context.channel_wait.as_micros() as u64,
				import_us = frame_context.import.as_micros() as u64,
				convert_us = frame_context.convert.as_micros() as u64,
				submit_us = frame_context.submit.as_micros() as u64,
				consumer_queue_us = consumer_queue_dur.as_micros() as u64,
				encode_wait_us = encode_wait_dur.as_micros() as u64,
				packetize_us = packetize_dur.as_micros() as u64,
				send_us = send_dur.as_micros() as u64,
				encoded_bytes,
				is_key_frame,
				sequence = frame_context.sequence,
				"SPIKE: frame latency exceeds {}us",
				frame_interval_us
			);
		}

		latency_samples.push(LatencySample {
			channel_wait: frame_context.channel_wait,
			import: frame_context.import,
			convert: frame_context.convert,
			submit: frame_context.submit,
			consumer_queue: consumer_queue_dur,
			encode_wait: encode_wait_dur,
			gpu_encode,
			bitstream_ready,
			packetize: packetize_dur,
			send: send_dur,
			total,
			encoded_bytes,
			is_key_frame,
		});

		stats_tx.frame(FrameStats {
			frame_number,
			captured_at: std::time::SystemTime::now() - frame_context.created_at.elapsed(),
			content: frame_context.content,
			channel_wait: frame_context.channel_wait,
			import: frame_context.import,
			convert: frame_context.convert,
			submit: frame_context.submit,
			consumer_queue: consumer_queue_dur,
			encode_wait: encode_wait_dur,
			gpu_encode,
			bitstream_ready,
			packetize: packetize_dur,
			send: send_dur,
			total,
			encoded_bytes,
			is_key_frame,
		});

		// Periodic summary every 5 seconds.
		if last_summary_time.elapsed() >= std::time::Duration::from_secs(5) && !latency_samples.is_empty() {
			log_latency_summary(client, &latency_samples, last_summary_time.elapsed());
			latency_samples.clear();
			last_summary_time = std::time::Instant::now();
		}
	}
}

impl VideoPipeline {
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		frames: FrameHub,
		gpu: GpuContext,
		config: VideoStreamConfig,
		context: VideoStreamContext,
		live: Arc<LiveVideo>,
		keys_rx: SessionKeysReceiver,
		packet_tx: mpsc::Sender<PacketBatch>,
		idr_tx: broadcast::Sender<()>,
		idr_frame_request_rx: broadcast::Receiver<()>,
		invalidate_request_rx: broadcast::Receiver<ReferenceRequest>,
		reset_request_rx: broadcast::Receiver<StreamReset>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		hdr_metadata_tx: watch::Sender<HdrModeState>,
		start: StartWaiter,
		stats_tx: StatsSender,
		sink: watch::Receiver<VideoSink>,
		rate_rx: mpsc::UnboundedReceiver<StreamChange>,
		scale_from: Option<(u32, u32)>,
	) -> Result<Self, ()> {
		tracing::debug!("Initializing video pipeline.");

		let inner = VideoPipelineInner {
			gpu,
			config,
			context: Arc::new(context),
			live,
			keys_rx,
			scale_from,
		};

		// Capture the main (multi-threaded) runtime handle so the OS-threaded
		// encoding loop can spawn the async packet consumer as a task on it. `new`
		// is called from within the session runtime, so `current()` is valid here.
		let runtime = tokio::runtime::Handle::current();

		std::thread::Builder::new()
			.name("video-pipeline".to_string())
			.spawn(move || {
				inner.run(
					runtime,
					frames,
					packet_tx,
					idr_tx,
					idr_frame_request_rx,
					invalidate_request_rx,
					reset_request_rx,
					stop_session_manager,
					hdr_metadata_tx,
					start,
					stats_tx,
					sink,
					rate_rx,
				);
			})
			.map_err(|e| tracing::error!("Failed to start video pipeline thread: {e}"))?;

		Ok(Self {})
	}
}

/// Tells statistics readers the stream ended when dropped.
struct StreamStoppedOnDrop(StatsSender);

impl Drop for StreamStoppedOnDrop {
	fn drop(&mut self) {
		self.0.stopped();
	}
}

struct VideoPipelineInner {
	gpu: GpuContext,
	config: VideoStreamConfig,
	/// The launch's. A resuming client brings its own.
	context: Arc<VideoStreamContext>,
	live: Arc<LiveVideo>,
	keys_rx: SessionKeysReceiver,
	/// For a stream at its own size (a guest's): the size the frames are expected at. The
	/// encoder then stays at the stream's size and scales every frame to it. `None` for the
	/// owner, whose encoder follows the frames' size.
	scale_from: Option<(u32, u32)>,
}

impl VideoPipelineInner {
	#[allow(clippy::too_many_arguments)]
	fn run(
		self,
		runtime: tokio::runtime::Handle,
		frames: FrameHub,
		packet_tx: mpsc::Sender<PacketBatch>,
		idr_tx: broadcast::Sender<()>,
		idr_frame_request_rx: broadcast::Receiver<()>,
		invalidate_request_rx: broadcast::Receiver<ReferenceRequest>,
		reset_request_rx: broadcast::Receiver<StreamReset>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		hdr_metadata_tx: watch::Sender<HdrModeState>,
		mut start: StartWaiter,
		stats_tx: StatsSender,
		sink: watch::Receiver<VideoSink>,
		rate_rx: mpsc::UnboundedReceiver<StreamChange>,
	) {
		tracing::debug!("Starting video pipeline.");

		// Trigger session shutdown if we exit unexpectedly.
		let _session_stop_token =
			stop_session_manager.trigger_shutdown_token(SessionShutdownReason::VideoEncoderStopped);
		let _delay_stop = stop_session_manager.delay_shutdown_token();

		// Wait for the start signal before entering the encode loop.
		let rt = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("Failed to build tokio runtime for video pipeline");
		if !rt.block_on(start.wait(&stop_session_manager)) {
			tracing::debug!("Video pipeline stopped before start signal.");
			return;
		}

		// Create the encoder.
		let (context, encoder) = match self.create_encoder() {
			Ok(result) => result,
			Err(e) => {
				tracing::error!("Failed to create video encoder: {e}");
				return;
			},
		};

		// Stats readers learn the stream's parameters before its first frame, and that it ended
		// once its last frame is sent, however the loop exits. The session doesn't finish stopping
		// until this thread is done, so the next stream starts after this one has stopped.
		stats_tx.started(StreamInfo::from(&*self.context));
		let _stopped = StreamStoppedOnDrop(stats_tx.clone());

		// Start the capture and encoding loop.
		let requests = Requests {
			key_frames: idr_frame_request_rx,
			references: invalidate_request_rx,
			resets: reset_request_rx,
			changes: rate_rx,
		};
		let (consumer, encoded) = self.spawn_consumer(&runtime, packet_tx, idr_tx, stats_tx, sink);
		let result = EncodeLoop::new(&self, context, encoder, requests, encoded, hdr_metadata_tx)
			.run(frames, &stop_session_manager);
		// The loop dropped its end: wait until the consumer sent the packets that remain. This
		// runs on a plain OS thread outside the runtime, so block on the task handle.
		if result.is_ok()
			&& let Err(e) = runtime.block_on(consumer)
		{
			tracing::warn!("Packet consumer task panicked: {e:?}");
		}
		if let Err(e) = result {
			tracing::error!("Video encoding loop failed: {e}");
		}

		tracing::debug!("Video pipeline stopped.");
	}

	/// Start the consumer, which awaits each encoded frame, packetizes it and sends it.
	///
	/// The encoder is asynchronous: each `submit()` returns a future that resolves with that
	/// frame's packet once the GPU finishes. The encoding loop hands each future with its frame's
	/// context to the consumer, in submission order, so packets go out as soon as the GPU
	/// finishes, independent of the loop's cadence.
	fn spawn_consumer(
		&self,
		runtime: &tokio::runtime::Handle,
		packet_tx: mpsc::Sender<PacketBatch>,
		idr_tx: broadcast::Sender<()>,
		stats_tx: StatsSender,
		sink: watch::Receiver<VideoSink>,
	) -> (tokio::task::JoinHandle<()>, EncodedFrames) {
		let ctx = &self.context;
		let mut packetizer = Packetizer::new(ctx.encrypt_video, self.keys_rx.clone());
		packetizer.warm_up(self.live.fec_percentage(), ctx.minimum_fec_packets);
		let in_flight = Arc::new(AtomicUsize::new(0));
		// Sized just above the gate on `in_flight`, so it never blocks the producer: that gate
		// governs admission, not the channel filling.
		let (messages, message_rx) = mpsc::channel(MAX_FRAMES_IN_FLIGHT + 2);
		let (light, light_rx) = watch::channel(None);
		let encoded = EncodedFrames {
			messages,
			in_flight: in_flight.clone(),
			send_queue: packet_tx.downgrade(),
			light,
		};
		// Pure async work with no blocking GPU calls, so it runs as a task on the main runtime.
		// Only the capture and encode loop needs a real thread, as it blocks on the frame channel
		// and the Vulkan submit path.
		let consumer = runtime.spawn(run_packet_consumer(
			message_rx,
			packet_tx,
			stats_tx,
			in_flight,
			idr_tx,
			packetizer,
			ctx.clone(),
			self.live.clone(),
			self.config.clone(),
			sink,
			light_rx,
			if self.scale_from.is_some() { "guest" } else { "owner" },
		));
		(consumer, encoded)
	}

	fn create_encoder(&self) -> Result<(VideoContext, StreamEncoder), String> {
		// A new video context (its own device) on the process-wide instance (see
		// `crate::gpu`).
		let context = self
			.gpu
			.video_context()
			.map_err(|e| format!("Failed to create video context: {e}"))?;
		let encoder = self.new_encoder(
			&self.context,
			context.clone(),
			Shape::of(&self.context),
			self.scale_from,
		)?;
		Ok((context, encoder))
	}

	/// The frames as the encoder sees them: in `format`, holding `color`, and, for a stream
	/// that scales, of `size`.
	fn rgb_source(&self, format: RgbFormat, color: ColorSpec, size: Option<(u32, u32)>) -> RgbSource {
		let rgb = RgbSource::new(format, color);
		match (self.scale_from, size) {
			(Some(_), Some((width, height))) => rgb.with_size(width, height),
			_ => rgb,
		}
	}

	/// An encoder for a stream of `shape` as `ctx` says, at its bitrate, for frames of
	/// `source_size` when it scales. It is made for the
	/// highest bitrate the client may set, as its bitrate can never go over that one.
	fn new_encoder(
		&self,
		ctx: &VideoStreamContext,
		context: VideoContext,
		shape: Shape,
		source_size: Option<(u32, u32)>,
	) -> Result<StreamEncoder, String> {
		// Convert our video format to pixelforge's codec.
		let codec = match ctx.video_format {
			VideoFormat::H264 => Codec::H264,
			VideoFormat::Hevc => Codec::H265,
			VideoFormat::Av1 => Codec::AV1,
			VideoFormat::PyroWave => return self.create_pyrowave(ctx, context, shape, source_size),
		};

		// Convert pixel format.
		let pixel_format = match ctx.chroma_sampling_type {
			VideoChromaSampling::Yuv420 => ChromaFormat::Yuv420,
			VideoChromaSampling::Yuv444 => ChromaFormat::Yuv444,
		};

		// Convert bit depth based on dynamic range.
		let bit_depth = match ctx.dynamic_range {
			VideoDynamicRange::Sdr => pixelforge::BitDepth::Eight,
			VideoDynamicRange::Hdr => pixelforge::BitDepth::Ten,
		};

		// The stream's colour, and the RGB frames the compositor hands over. The
		// frames' real format and colour space are only known per frame; the
		// encoding loop reconfigures the encoder to them as they arrive.
		let (source, color) = session_colors(ctx.dynamic_range, ctx.hdr_format, ctx.full_range, ctx.rec601);

		// The FEC share of the launch plays no part in the peak.
		let fec = self.config.fec_percentage;
		let peak = ctx.budget(fec, fec).peak_encoder_bps().max(ctx.bitrate) as u32;

		// Create encode configuration.
		let config = match codec {
			Codec::H264 => EncodeConfig::h264(shape.width, shape.height),
			Codec::H265 => EncodeConfig::h265(shape.width, shape.height),
			Codec::AV1 => EncodeConfig::av1(shape.width, shape.height),
		}
		.with_encoder_tuning_mode(EncoderTuningMode::LowLatency)
		.with_chroma_format(pixel_format)
		.with_bit_depth(bit_depth)
		.with_source(Source::Rgb(self.rgb_source(RgbFormat::BGRx, source, source_size)))
		.with_color(color)
		// The 1-frame VBV below caps every frame either way.
		.with_rate_control(match self.config.rate_control {
			RateControlMode::Cbr => RateControl::Cbr { bitrate: peak },
			RateControlMode::Vbr => RateControl::Vbr {
				target: peak,
				max: peak,
			},
		})
		.with_frame_rate(shape.fps_millihz, 1000)
		.with_gop_size(0) // Infinite GOP, we'll request IDR frames manually
		.with_max_reference_frames(ctx.max_reference_frames)
		// Each reference predicted from costs encode time (RADV H.264 takes ~75%
		// longer with two than with one); invalidation recovers from the whole
		// window either way.
		.with_active_reference_frames(1)
		// The newest LTR frame the client acknowledged stays outside the window, to recover
		// from a loss that covers all of it.
		.with_acknowledged_references(ctx.acknowledged_references)
		.with_virtual_buffer_size_ms(1_000_000 / shape.fps_millihz.max(1))
		.with_initial_virtual_buffer_size_ms(0);

		let config = if ctx.packed_444 {
			config.with_packed_yuv444()
		} else {
			config
		};

		// Acknowledged references take two more DPB slots, which a large frame at a low level
		// may not have. The stream goes on without them then.
		let encoder = match Encoder::new(context.clone(), config.clone()) {
			Err(e) if config.acknowledged_references => {
				tracing::warn!("Cannot keep acknowledged LTR frames ({e}), recovering from the reference window only.");
				Encoder::new(context.clone(), config.with_acknowledged_references(false))
			},
			result => result,
		};
		// The healthcheck doesn't advertise formats the GPU can't encode, so only a client
		// that requested one anyway should get the "unsupported" hint.
		let encoder = encoder.map_err(|e| {
			let hint = if context.supports_encode_format(codec, pixel_format, bit_depth) {
				""
			} else {
				" (this GPU does not support this format, try disabling YUV 4:4:4 or HDR in the client)"
			};
			format!(
				"Failed to create {codec:?} encoder ({:?}, {:?}): {e}{hint}",
				ctx.chroma_sampling_type, ctx.dynamic_range
			)
		})?;

		let mut encoder = StreamEncoder::Video(encoder);
		encoder
			.set_bitrate(ctx.bitrate as u32)
			.map_err(|e| format!("Failed to set the encoder's bitrate: {e}"))?;
		Ok(encoder)
	}

	/// PyroWave's encoder, for the browser. It is made for the first frame, and again whenever a
	/// frame's format or colour changes.
	fn create_pyrowave(
		&self,
		ctx: &VideoStreamContext,
		context: VideoContext,
		shape: Shape,
		source_size: Option<(u32, u32)>,
	) -> Result<StreamEncoder, String> {
		if !context.supports_pyrowave() {
			return Err("This GPU cannot run PyroWave".to_string());
		}
		let chroma = match ctx.chroma_sampling_type {
			VideoChromaSampling::Yuv420 => PyroWaveChroma::Yuv420,
			VideoChromaSampling::Yuv444 => PyroWaveChroma::Yuv444,
		};
		let (source, color) = session_colors(ctx.dynamic_range, ctx.hdr_format, ctx.full_range, ctx.rec601);
		let mut stream = PyroWaveStream::new(
			context.clone(),
			shape.width,
			shape.height,
			chroma,
			ctx.dynamic_range == VideoDynamicRange::Hdr,
			ctx.bitrate as u64,
			shape.fps_millihz.div_ceil(1000),
			Source::Rgb(self.rgb_source(RgbFormat::BGRx, source, source_size)),
			color,
		);
		if let Some(limit) = pyrowave_frame_limit(ctx, ctx.packet_size, self.live.fec_percentage()) {
			stream.limit_frame_bytes(limit);
		}
		Ok(StreamEncoder::PyroWave(stream))
	}
}

/// The most bytes a PyroWave frame may have in packets of `packet_size`: a native client takes at
/// most as many packets per frame as its FEC blocks hold.
fn pyrowave_frame_limit(ctx: &VideoStreamContext, packet_size: usize, fec_percentage: u8) -> Option<usize> {
	let capture_time = if ctx.capture_timing { 8 } else { 0 };
	if ctx.fec_gf16 {
		let capacity = gf16::frame_capacity(packet_size - NV_VIDEO_PACKET_SIZE);
		Some(capacity.saturating_sub(8 + capture_time))
	} else if ctx.pyrowave_records {
		Some(packetizer::frame_capacity(packet_size, fec_percentage).saturating_sub(capture_time))
	} else {
		None
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::extensions::HdrFormat;
	use crate::session::SessionKeyData;
	use ash::vk;
	use pixelforge::ColorRange;

	const ABGR16161616F: u32 = 0x48344241; // "AB4H"
	const XBGR16161616F: u32 = 0x48344258; // "XB4H"

	#[test]
	fn drm_fourcc_abgr_xbgr_fp16_maps_to_rgba16f() {
		// Regression guard for the XBGR16161616F (XB4H) case: NVIDIA's Wayland
		// WSI emits the X-variant for FP16 scRGB swapchains, and handling only
		// the A-variant caused 16F buffers to fall through to the 8-bit BGRx
		// fallback and produce garbled pixels.
		for fourcc in [ABGR16161616F, XBGR16161616F] {
			let (fmt, vk) = drm_fourcc_to_input(fourcc);
			assert_eq!(fmt, RgbFormat::RGBA16F);
			assert_eq!(vk, vk::Format::R16G16B16A16_SFLOAT);
		}
	}

	#[test]
	fn rec601_is_only_for_sdr_frames() {
		let range = ColorRange::Limited;
		let session = |dynamic_range, rec601| session_colors(dynamic_range, HdrFormat::Pq, false, rec601).1;
		assert_eq!(session(VideoDynamicRange::Sdr, true), StreamColor::Sdr601 { range });
		assert_eq!(session(VideoDynamicRange::Sdr, false), StreamColor::Sdr { range });
		assert_eq!(session(VideoDynamicRange::Hdr, true), StreamColor::Hdr10 { range });

		let frame = |content, always_hdr| frame_colors(content, HdrFormat::Pq, false, true, always_hdr).1;
		assert_eq!(frame(FrameColorSpace::Srgb, false), StreamColor::Sdr601 { range });
		assert_eq!(frame(FrameColorSpace::Srgb, true), StreamColor::Hdr10 { range });
		assert_eq!(frame(FrameColorSpace::Bt2020Pq, false), StreamColor::Hdr10 { range });
		assert_eq!(frame(FrameColorSpace::ScrgbLinear, false), StreamColor::Hdr10 { range });
	}

	#[test]
	fn pyrowave_frames_fit_the_packets_of_their_size() {
		for (pyrowave_records, fec_gf16) in [(true, false), (true, true)] {
			let ctx = VideoStreamContext {
				pyrowave_records,
				fec_gf16,
				packet_size: 1360,
				..Default::default()
			};
			let limit = |packet_size| pyrowave_frame_limit(&ctx, packet_size, 20).unwrap();
			assert!(limit(992) < limit(1360));
			let mut packetizer = Packetizer::new(false, watch::channel(SessionKeyData::new(vec![0; 16], 1)).1);
			let mut packetize = |bytes: usize, size: usize| {
				let data = vec![0u8; bytes];
				let mut sequence = 0;
				if fec_gf16 {
					packetizer.packetize_gf16(&data, FrameType::Key, 0, size, 2, 20, 1, &mut sequence, 0, 0)
				} else {
					packetizer.packetize(&data, FrameType::Key, 0, size, 2, 20, 1, &mut sequence, 0, 0, None)
				}
			};
			assert!(packetize(limit(1360), 1360).is_ok());
			assert!(packetize(limit(992), 992).is_ok());
			// A frame at the limit of the larger size does not go into the smaller packets. With the
			// usual FEC it can, at the cost of its FEC.
			if fec_gf16 {
				assert!(packetize(limit(1360), 992).is_err());
			}
		}
		assert_eq!(pyrowave_frame_limit(&VideoStreamContext::default(), 1360, 20), None);
	}

	/// The frame number, epoch, size of each packet and first sequence number of the next batch.
	async fn next_batch(packets: &mut mpsc::Receiver<PacketBatch>) -> (u32, u32, usize, u16) {
		let (epoch, payload, _) = packets.recv().await.unwrap().into_parts();
		let BatchPayload::Shards(shards) = payload else {
			panic!("a Moonlight client gets packets");
		};
		let packet = &shards.as_bytes()[..shards.shard_size()];
		// RTP header (12) and its padding (4), then the stream packet index and the frame number.
		let frame = u32::from_le_bytes(packet[20..24].try_into().unwrap());
		let sequence = u16::from_be_bytes(packet[2..4].try_into().unwrap());
		(epoch, frame, shards.shard_size(), sequence)
	}

	#[tokio::test]
	async fn a_reset_changes_the_packet_size_with_the_frame_numbers() {
		let ctx = VideoStreamContext {
			packet_size: 992,
			fps_millihz: 60_000,
			minimum_fec_packets: 2,
			..Default::default()
		};
		let in_flight = Arc::new(AtomicUsize::new(0));
		let (messages, message_rx) = mpsc::channel(16);
		let (packet_tx, mut packets) = mpsc::channel(16);
		let keys = watch::channel(SessionKeyData::new(vec![0; 16], 1)).1;
		let (_sink, sink_rx) = watch::channel(VideoSink::GameStream);
		let (_light, light_rx) = watch::channel(None);
		tokio::spawn(run_packet_consumer(
			message_rx,
			packet_tx,
			StatsSender::new(1),
			in_flight.clone(),
			broadcast::channel(1).0,
			Packetizer::new(false, keys),
			Arc::new(ctx.clone()),
			Arc::new(LiveVideo::new(20)),
			VideoStreamConfig::default(),
			sink_rx,
			light_rx,
			"owner",
		));
		let frame = || {
			let now = std::time::Instant::now();
			in_flight.fetch_add(1, Ordering::Relaxed);
			let context = FrameContext {
				created_at: now,
				sequence: None,
				channel_wait: Default::default(),
				import: Default::default(),
				convert: Default::default(),
				submit: Default::default(),
				submitted_at: now,
				inject_hdr: false,
				hdr_metadata: None,
				content: None,
			};
			let packet = encoder::EncodedPacket {
				data: vec![7; 5000],
				key_frame: true,
				recovery_frame: false,
				long_term: false,
				gpu_time: None,
				wall_latency: Default::default(),
			};
			ConsumerMessage::Frame(context, PendingPacket::Ready(Box::new(packet)))
		};
		let reset = |epoch, packet_size| {
			let context = Arc::new(VideoStreamContext {
				packet_size,
				..ctx.clone()
			});
			ConsumerMessage::ResetCounters(StreamReset { epoch, context })
		};
		// Queued at once, so the frames before a reset are still waiting when it comes.
		for message in [
			frame(),
			frame(),
			reset(1, 1360),
			frame(),
			frame(),
			reset(2, 992),
			frame(),
		] {
			messages.try_send(message).ok().unwrap();
		}
		let mut batches = Vec::new();
		for _ in 0..5 {
			batches.push(next_batch(&mut packets).await);
		}
		let sizes: Vec<_> = (batches.iter())
			.map(|(epoch, frame, size, _)| (*epoch, *frame, *size))
			.collect();
		// The RTP header goes on top of the packet size.
		assert_eq!(
			sizes,
			[(0, 1, 1008), (0, 2, 1008), (1, 1, 1376), (1, 2, 1376), (2, 1, 1008)]
		);
		let first_sequence = batches[0].3;
		assert_eq!(batches[2].3, first_sequence);
		assert_eq!(batches[4].3, first_sequence);
	}
}
