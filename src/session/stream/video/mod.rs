use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_shutdown::ShutdownManager;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, watch};

use crate::gpu::GpuContext;
use crate::session::SessionKeysReceiver;
use crate::session::compositor::CompositorFrames;
use crate::session::compositor::frame::HdrModeState;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::{StartSignal, StartWaiter};

mod gso_socket;
mod pacing;
mod packetizer;
mod pipeline;
mod shard_batch;

pub use crate::session::compositor::frame::FrameColorSpace;
use gso_socket::UdpGsoSocket;
use pacing::{PACED_MAX_GSO_SEGMENTS, pacing_bytes_per_sec};
pub(crate) use pipeline::KcmpProbe;
use pipeline::{BatchPayload, MAX_FRAMES_IN_FLIGHT, PacketBatch, VideoPipeline};

/// An encoded frame for a sink that does its own framing (the browser).
#[derive(Debug)]
pub struct EncodedFrame {
	/// The bitstream: Annex B for H.264 and HEVC, OBUs for AV1.
	pub data: Vec<u8>,
	pub key_frame: bool,
	/// Whether the frame recovers from a reference frame invalidation.
	pub recovery: bool,
	/// Counts from 1 after each reset of the stream.
	pub frame_number: u32,
	/// When the compositor made the frame.
	pub captured_at: std::time::Instant,
}

/// Where the video stream sends its frames. There is one encoder per session; a takeover only
/// changes the sink.
#[derive(Clone, Debug, Default)]
pub(crate) enum VideoSink {
	/// The GameStream client, at the address its PINGs come from.
	#[default]
	GameStream,
	/// A browser. The sender waits when this channel is full, so the pipeline drops captures
	/// before it encodes them.
	Browser(mpsc::Sender<EncodedFrame>),
}

/// Configuration for the video stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoStreamConfig {
	/// Port to use for streaming video data.
	pub port: u16,

	/// What percentage of data packets should be parity packets.
	pub fec_percentage: u8,

	/// Whether to enable video stream encryption (AES-128-GCM).
	#[serde(default)]
	pub encrypt: bool,

	/// Whether to emit a WARN log when a single frame takes longer to encode and
	/// packetize than the frame budget.
	#[serde(default)]
	pub log_frame_spikes: bool,

	/// Upper bound for the client-requested video packet size, in bytes.
	///
	/// Moonlight's default packet size (1392 bytes) can exceed the path MTU
	/// over VPNs and tunnels, causing fragmented, dropped video. When non-zero,
	/// the client's `x-nv-video[0].packetSize` is clamped to this value; a
	/// smaller client request is honored. `0` disables the cap.
	///
	/// This is the stream's packet size, not a raw interface MTU: the on-wire
	/// UDP payload is `max_packet_size + 16` bytes. For example, to fit a
	/// 1420-byte WireGuard MTU over IPv4, use 1376 (1420 minus the 20-byte IP
	/// and 8-byte UDP headers and the 16-byte stream overhead).
	#[serde(default)]
	pub max_packet_size: usize,

	/// Size of the video socket's send buffer, in bytes.
	///
	/// Data in the send buffer has already left the pipeline, so it isn't
	/// covered by its frame dropping: when the host's own uplink is slower
	/// than the bitrate, up to this much video can queue in the kernel. The
	/// buffer only fills when that uplink is the bottleneck.
	///
	/// `0` sizes it to fit a keyframe burst (about eight average frames at the
	/// stream's bitrate and frame rate), keeping a larger host default. A
	/// non-zero value sets the size exactly, even below the host default: a
	/// smaller buffer lowers the worst-case queueing, at the cost of keyframes
	/// waiting for the socket to drain. The kernel caps it at
	/// `net.core.wmem_max`.
	#[serde(default)]
	pub send_buffer_size: usize,

	/// How the encoder holds the stream to its bitrate.
	#[serde(default)]
	pub rate_control: RateControlMode,
}

/// How the encoder holds the stream to its bitrate. Either way, no frame goes
/// over the per-frame budget (bitrate / frame rate).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RateControlMode {
	/// Constant bitrate. Some drivers (RADV) pad frames that need fewer bits
	/// with filler data up to the budget.
	#[default]
	Cbr,
	/// Variable bitrate capped at the bitrate: frames that need fewer bits are
	/// sent at their size, without filler. Needs a driver that supports VBR
	/// encoding.
	Vbr,
}

/// Smallest accepted packet size. Lower values would leave almost no room for
/// payload after the 16-byte NV video header, so a lower cap is ignored and a
/// smaller client request is rejected.
const MIN_PACKET_SIZE: usize = 200;
/// Largest accepted packet size, so one stream packet fits an IPv6 UDP datagram:
/// 65_535 - 40 (IPv6) - 8 (UDP) - 16 (stream overhead). The packetizer sizes its
/// buffers from the client's value, so an unbounded request could exhaust memory.
const MAX_PACKET_SIZE: usize = 65_471;

impl VideoStreamConfig {
	/// Whether a negotiated packet size is safe to packetize with.
	pub(crate) fn valid_packet_size(size: usize) -> bool {
		(MIN_PACKET_SIZE..=MAX_PACKET_SIZE).contains(&size)
	}

	/// Clamp a client-requested video packet size to `max_packet_size`.
	///
	/// A client only asks for what it believes it can receive, so a request
	/// smaller than the cap is honored; the cap only lowers oversized requests.
	/// A cap of `0` disables the limit.
	pub(crate) fn clamp_packet_size(&self, requested: usize) -> usize {
		if self.max_packet_size == 0 {
			return requested;
		}
		if self.max_packet_size < MIN_PACKET_SIZE {
			tracing::warn!(
				"max_packet_size {} is below the minimum of {MIN_PACKET_SIZE}, ignoring the cap.",
				self.max_packet_size
			);
			return requested;
		}
		requested.min(self.max_packet_size)
	}
}

impl Default for VideoStreamConfig {
	fn default() -> Self {
		Self {
			port: 47998,
			fec_percentage: 20,
			encrypt: false,
			log_frame_spikes: false,
			max_packet_size: 0,
			send_buffer_size: 0,
			rate_control: RateControlMode::default(),
		}
	}
}

/// The video bitrate that keeps a stream within `configured` bits per second,
/// as Sunshine computes it from `x-ml-video.configuredBitrateKbps` in
/// `cmd_announce()` (src/rtsp.cpp): take off the FEC parity (unless over 80%),
/// then the audio bitrate (at most a fifth of what's left), then 500 kb/s for
/// packet headers and control traffic (at most a tenth). The caps stop a low
/// bitrate from leaving almost nothing for video.
pub fn video_bitrate_within(configured: usize, fec_percentage: u8, audio_bitrate: usize) -> usize {
	let mut bitrate = configured as u64;
	if fec_percentage <= 80 {
		bitrate = bitrate * (100 - u64::from(fec_percentage)) / 100;
	}
	bitrate -= (audio_bitrate as u64).min(bitrate / 5);
	bitrate -= 500_000.min(bitrate / 10);
	bitrate as usize
}

/// Average frames a keyframe burst spans, FEC included, for sizing the
/// socket's send buffer when `send_buffer_size` is automatic.
const KEYFRAME_BURST_FRAMES: usize = 8;

/// Send buffer size that fits a keyframe burst at `bitrate` (bits per second)
/// and `fps`.
fn keyframe_burst_bytes(bitrate: usize, fps: u32) -> usize {
	let fps = usize::try_from(fps.max(1)).unwrap_or(usize::MAX);
	bitrate / 8 / fps * KEYFRAME_BURST_FRAMES
}

/// Statistics line format a `frame` line follows. Version 1 is [`FrameStats`]'s fields in
/// declaration order with their own names, every duration as whole microseconds, absent durations
/// omitted.
pub const STATS_VERSION: u8 = 1;

/// Writes a duration as whole microseconds, the unit every duration in this format uses.
fn serialize_micros<S: serde::Serializer>(duration: &std::time::Duration, serializer: S) -> Result<S::Ok, S::Error> {
	serializer.serialize_u64(u64::try_from(duration.as_micros()).unwrap_or(u64::MAX))
}

/// Writes an optional duration as whole microseconds. Pair with `skip_serializing_if` so absent
/// durations leave the record entirely.
fn serialize_micros_opt<S: serde::Serializer>(
	duration: &Option<std::time::Duration>,
	serializer: S,
) -> Result<S::Ok, S::Error> {
	match duration {
		Some(duration) => serialize_micros(duration, serializer),
		None => serializer.serialize_none(),
	}
}

/// Writes a point in time as microseconds since the Unix epoch.
fn serialize_unix_micros<S: serde::Serializer>(time: &std::time::SystemTime, serializer: S) -> Result<S::Ok, S::Error> {
	let since_epoch = time.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
	serialize_micros(&since_epoch, serializer)
}

/// Per-frame encoding statistics emitted by the video pipeline.
///
/// Sent in `StreamEvent::Frame`.
///
/// This struct's serde representation is the statistics socket's wire format: fields are written
/// with their own names in declaration order, durations as whole microseconds, and an absent duration is
/// omitted. A field added here is published on the socket by the same commit, so a field that must
/// stay internal needs `#[serde(skip)]`. `src/stats_socket.rs` locks the resulting format.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FrameStats {
	/// The frame's number on the wire (its frame index), which the client sees too, so the two
	/// sides' records of a frame can be matched.
	pub frame_number: u32,
	/// When the frame was captured, by the wall clock.
	#[serde(serialize_with = "serialize_unix_micros")]
	pub captured_at: std::time::SystemTime,
	/// The color space of the captured content; `None` for a keyframe re-encoded without a new
	/// capture.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub content: Option<FrameColorSpace>,
	/// Time the frame spent waiting in the compositor's output channel.
	#[serde(serialize_with = "serialize_micros")]
	pub channel_wait: std::time::Duration,
	/// Time spent importing the DMA-BUF into Vulkan.
	#[serde(serialize_with = "serialize_micros")]
	pub import: std::time::Duration,
	/// Time spent on GPU color conversion.
	#[serde(serialize_with = "serialize_micros")]
	pub convert: std::time::Duration,
	/// Time spent submitting the frame to the asynchronous encoder.
	#[serde(serialize_with = "serialize_micros")]
	pub submit: std::time::Duration,
	/// Time between submit completion and the packet consumer awaiting the encode future.
	#[serde(serialize_with = "serialize_micros")]
	pub consumer_queue: std::time::Duration,
	/// Elapsed wall time from submit completion until the consumer obtains the encoded packet.
	/// Includes time queued before the consumer polls the encode future.
	#[serde(serialize_with = "serialize_micros")]
	pub encode_wait: std::time::Duration,
	/// GPU video encode command duration, when the video queue supports timestamps.
	/// This excludes conversion, queueing, and bitstream readback, and is part of `encode_wait`.
	#[serde(serialize_with = "serialize_micros_opt", skip_serializing_if = "Option::is_none")]
	pub gpu_encode: Option<std::time::Duration>,
	/// Pixelforge's wall time from encode submission until bitstream readback finishes.
	/// Available when the video queue supports timestamps. This includes GPU
	/// scheduling and readback, but not the consumer's post-completion scheduling, and is part of
	/// `encode_wait`.
	#[serde(serialize_with = "serialize_micros_opt", skip_serializing_if = "Option::is_none")]
	pub bitstream_ready: Option<std::time::Duration>,
	/// Time spent packetizing the encoded data.
	#[serde(serialize_with = "serialize_micros")]
	pub packetize: std::time::Duration,
	/// Time spent sending the packets over the channel.
	#[serde(serialize_with = "serialize_micros")]
	pub send: std::time::Duration,
	/// Total end-to-end latency for this frame.
	#[serde(serialize_with = "serialize_micros")]
	pub total: std::time::Duration,
	/// Number of bytes encoded for this frame.
	pub encoded_bytes: usize,
	/// Whether this frame is a key (IDR) frame.
	pub is_key_frame: bool,
}

/// A video stream's start, frames and end, in that order.
///
/// Receivable through `SessionManager::bench_stats_receiver()`.
#[derive(Clone, Debug)]
pub enum StreamEvent {
	/// The encoder for a new stream is ready.
	Started(StreamInfo),
	/// A frame was encoded and sent.
	Frame(FrameStats),
	/// The stream ended, after its last frame.
	Stopped,
}

/// Where the video pipeline sends its [`StreamEvent`]s. It also keeps the stream in progress, so
/// a reader that joins partway through can be told what it missed.
#[derive(Clone)]
pub struct StatsSender {
	events: broadcast::Sender<StreamEvent>,
	/// The stream in progress. Locked while a stream's start or end is broadcast, and while a
	/// reader reads it and subscribes, so a reader sees each start and end exactly once: in this,
	/// or as an event.
	current: Arc<std::sync::Mutex<Option<StreamInfo>>>,
}

impl StatsSender {
	pub(crate) fn new(capacity: usize) -> Self {
		Self {
			events: broadcast::channel(capacity).0,
			current: Default::default(),
		}
	}

	/// Every event from now on.
	pub(crate) fn subscribe(&self) -> broadcast::Receiver<StreamEvent> {
		self.events.subscribe()
	}

	/// The stream in progress, if any, and every event after it.
	pub(crate) fn join(&self) -> (Option<StreamInfo>, broadcast::Receiver<StreamEvent>) {
		let current = self.lock_current();
		(*current, self.events.subscribe())
	}

	pub(crate) fn started(&self, info: StreamInfo) {
		let mut current = self.lock_current();
		*current = Some(info);
		let _ = self.events.send(StreamEvent::Started(info));
	}

	pub(crate) fn frame(&self, stats: FrameStats) {
		let _ = self.events.send(StreamEvent::Frame(stats));
	}

	pub(crate) fn stopped(&self) {
		let mut current = self.lock_current();
		*current = None;
		let _ = self.events.send(StreamEvent::Stopped);
	}

	fn lock_current(&self) -> std::sync::MutexGuard<'_, Option<StreamInfo>> {
		self.current.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
	}
}

/// The video stream as negotiated with the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct StreamInfo {
	/// Width in pixels.
	pub width: u32,
	/// Height in pixels.
	pub height: u32,
	/// Frames per second.
	pub fps: u32,
	/// Target bitrate in bits per second.
	pub bitrate: usize,
	#[serde(rename = "codec")]
	pub video_format: VideoFormat,
	pub dynamic_range: VideoDynamicRange,
	#[serde(rename = "chroma")]
	pub chroma_sampling_type: VideoChromaSampling,
}

impl From<&VideoStreamContext> for StreamInfo {
	fn from(context: &VideoStreamContext) -> Self {
		Self {
			width: context.width,
			height: context.height,
			fps: context.fps,
			bitrate: context.bitrate,
			video_format: context.video_format,
			dynamic_range: context.dynamic_range,
			chroma_sampling_type: context.chroma_sampling_type,
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoFormat {
	#[default]
	H264,
	Hevc,
	Av1,
}

impl TryFrom<u32> for VideoFormat {
	type Error = ();

	fn try_from(value: u32) -> Result<Self, Self::Error> {
		match value {
			0 => Ok(Self::H264),
			1 => Ok(Self::Hevc),
			2 => Ok(Self::Av1),
			_ => Err(()),
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoDynamicRange {
	#[default]
	Sdr,
	Hdr,
}

impl TryFrom<u32> for VideoDynamicRange {
	type Error = ();

	fn try_from(value: u32) -> Result<Self, Self::Error> {
		match value {
			0 => Ok(Self::Sdr),
			1 => Ok(Self::Hdr),
			_ => Err(()),
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoChromaSampling {
	#[default]
	Yuv420,
	Yuv444,
}

impl TryFrom<u32> for VideoChromaSampling {
	type Error = ();

	fn try_from(value: u32) -> Result<Self, Self::Error> {
		match value {
			0 => Ok(Self::Yuv420),
			1 => Ok(Self::Yuv444),
			_ => Err(()),
		}
	}
}

#[derive(Clone, Debug, Default)]
pub struct VideoStreamContext {
	/// Width of the video stream in pixels.
	pub width: u32,

	/// Height of the video stream in pixels.
	pub height: u32,

	/// Frames per second of the video stream.
	pub fps: u32,

	/// Size of each encoded packet in bytes.
	pub packet_size: usize,

	/// Target bitrate for the video encoder in bits per second (after reserving
	/// headroom for FEC, audio, and packet overhead).
	pub bitrate: usize,

	/// Total stream bitrate requested by the client in bits per second
	/// (`x-ml-video.configuredBitrateKbps * 1000`), before subtracting FEC/audio overhead.
	/// `None` when not specified (for example in benchmarks), in which case pacing derives the
	/// stream rate from `bitrate` and `fec_percentage`.
	pub configured_bitrate: Option<usize>,

	/// Minimum number of FEC packets to include for each frame.
	pub minimum_fec_packets: u32,

	/// Whether to apply QoS markings to video stream packets.
	pub qos: bool,

	/// Video format to use for encoding the stream.
	pub video_format: VideoFormat,

	/// Dynamic range of the video stream.
	pub dynamic_range: VideoDynamicRange,

	/// Chroma sampling type for the video stream.
	pub chroma_sampling_type: VideoChromaSampling,

	/// Maximum number of reference frames for the video encoder.
	pub max_reference_frames: u32,

	/// Whether the client asked for full-range (0-255) rather than
	/// limited-range (16-235) luma.
	pub full_range: bool,

	/// Whether the client has enabled video encryption.
	pub encrypt_video: bool,
}

/// Handle returned by `VideoStream::start` that gates the pipeline and packet handler.
///
/// The pipeline and packet handler are spawned immediately but wait for the start flag
/// until `trigger()` is called on `StartB`.
#[derive(Clone)]
pub(crate) struct VideoStreamHandle {
	start: StartSignal,
	idr_tx: broadcast::Sender<()>,
	/// Reference frame invalidation requests, carrying the inclusive
	/// `[first, last]` client frame-index range the client could not decode.
	invalidate_tx: broadcast::Sender<(u32, u32)>,
	/// Set by a resume; the packet handler fires the reset on the client's next PING.
	resume_pending: Arc<AtomicBool>,
	/// Where the frames go.
	sink: Arc<watch::Sender<VideoSink>>,
	/// Whether outgoing video packets should be paced for the active client.
	pacing_enabled: Arc<AtomicBool>,
}

impl VideoStreamHandle {
	/// Signal the video pipeline and packet handler to begin processing.
	pub fn trigger(&self) {
		self.start.trigger();
	}

	/// Request an IDR (key) frame from the encoder.
	pub fn request_idr_frame(&self) {
		let _ = self.idr_tx.send(());
	}

	/// Request reference frame invalidation for the inclusive client frame-index
	/// range `[first, last]` the client reported it could not decode.
	///
	/// The encoder drops the affected references and recovers by predicting from
	/// a surviving reference where possible, falling back to an IDR only when no
	/// reference survives — much cheaper than always re-sending a keyframe.
	pub fn invalidate_reference_frames(&self, first: u32, last: u32) {
		let _ = self.invalidate_tx.send((first, last));
	}

	/// Reset the stream's frame/sequence counters for a resuming client.
	///
	/// Called when a client reconnects to an already-running session. The pipeline
	/// keeps incrementing `frame_number` for the lifetime of the session, but a fresh
	/// Moonlight session expects frame numbers to start at 1; without a reset it counts
	/// the jump as massive frame loss and reports a poor connection. This also forces an
	/// IDR so the resumed client has a decodable starting frame.
	///
	/// The reset waits for the client's next PING: a reconnecting client usually arrives
	/// from a new UDP port, and firing immediately would send the IDR to the old address.
	pub fn request_reset(&self) {
		self.resume_pending.store(true, Ordering::Relaxed);
	}

	/// Enable or disable video packet pacing for this stream. Takes effect on the next frame.
	pub fn set_packet_pacing(&self, enabled: bool) {
		self.pacing_enabled.store(enabled, Ordering::Relaxed);
	}

	/// The start signal, for external triggering (e.g. bench binary).
	pub fn start_signal(&self) -> StartSignal {
		self.start.clone()
	}

	/// Send the frames somewhere else. A switch to a browser resets the stream (frame counters and
	/// a key frame) at once; a switch to GameStream waits for the client's PING, as a resume does.
	pub fn set_sink(&self, sink: VideoSink) {
		if matches!(sink, VideoSink::GameStream) {
			self.request_reset();
		}
		self.sink.send_replace(sink);
	}
}

pub(crate) struct VideoStream {
	socket: UdpGsoSocket,
	frames: CompositorFrames,
	gpu: GpuContext,
	hdr_metadata_tx: watch::Sender<HdrModeState>,
	stats_tx: StatsSender,
}

impl VideoStream {
	pub async fn new(
		config: VideoStreamConfig,
		address: String,
		frames: CompositorFrames,
		gpu: GpuContext,
		hdr_metadata_tx: watch::Sender<HdrModeState>,
		_stop: ShutdownManager<SessionShutdownReason>,
		stats_tx: StatsSender,
	) -> Result<Self, ()> {
		tracing::debug!("Initializing video stream.");

		let socket = UdpGsoSocket::new(&address, config.port).await?;

		tracing::debug!(
			"Listening for video messages on {}",
			socket
				.local_addr()
				.map_err(|e| tracing::warn!("Failed to get local address associated with video socket: {e}"))?
		);

		Ok(Self {
			socket,
			frames,
			gpu,
			hdr_metadata_tx,
			stats_tx,
		})
	}

	#[allow(clippy::too_many_arguments)]
	pub fn start(
		self,
		config: VideoStreamConfig,
		context: VideoStreamContext,
		keys_rx: SessionKeysReceiver,
		packet_pacing: bool,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<VideoStreamHandle, ()> {
		let Self {
			socket,
			frames,
			gpu,
			hdr_metadata_tx,
			stats_tx,
		} = self;

		// Apply QoS to UDP socket.
		if context.qos {
			let _ = socket.set_tos_v4(160);
		}

		// Room for a keyframe burst, which is several times the average frame,
		// unless configured otherwise.
		if config.send_buffer_size == 0 {
			socket.grow_send_buffer(keyframe_burst_bytes(context.bitrate, context.fps));
		} else {
			socket.set_send_buffer(config.send_buffer_size);
		}

		// Gate for pipeline + packet handler.
		let start = StartSignal::new();

		// IDR broadcast channel.
		let (idr_tx, _idr_rx) = broadcast::channel(1);

		// Reference frame invalidation broadcast channel. Sized for a small burst
		// of loss reports; the encode loop drains all pending each iteration.
		let (invalidate_tx, _invalidate_rx) = broadcast::channel(16);

		// Stream-reset broadcast channel (client reconnect/resume).
		let (reset_tx, _reset_rx) = broadcast::channel(1);
		let resume_pending = Arc::new(AtomicBool::new(false));
		let pacing_enabled = Arc::new(AtomicBool::new(packet_pacing));

		// Packet channel. Each queued batch holds its frame's in-flight slot, so the
		// channel never holds more than the in-flight limit.
		let (packet_tx, packet_rx) = mpsc::channel::<PacketBatch>(MAX_FRAMES_IN_FLIGHT);

		let (sink_tx, sink_rx) = watch::channel(VideoSink::GameStream);
		let pacing = PacingControl {
			enabled: pacing_enabled.clone(),
			bytes_per_sec: pacing_bytes_per_sec(context.configured_bitrate, context.bitrate, config.fec_percentage),
		};

		// Spawn packet handler — gated behind start.
		spawn_handle_video_packets(
			packet_rx,
			socket,
			pacing,
			start.waiter(),
			reset_tx.clone(),
			resume_pending.clone(),
			stop.clone(),
			sink_rx.clone(),
		);

		// Spawn pipeline thread — gated behind start.
		VideoPipeline::new(
			frames,
			gpu,
			config,
			context,
			keys_rx,
			packet_tx,
			idr_tx.clone(),
			idr_tx.subscribe(),
			invalidate_tx.subscribe(),
			reset_tx.subscribe(),
			stop.clone(),
			hdr_metadata_tx,
			start.waiter(),
			stats_tx,
			sink_rx,
		)
		.map_err(|()| tracing::error!("Failed to create video pipeline"))?;

		Ok(VideoStreamHandle {
			start,
			idr_tx,
			invalidate_tx,
			resume_pending,
			sink: Arc::new(sink_tx),
			pacing_enabled,
		})
	}
}

/// Minimum delay before retrying `timerfd` creation if enabling packet pacing failed transiently.
const PACING_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Live packet pacing toggle and target wire rate for the video packet handler.
struct PacingControl {
	enabled: Arc<AtomicBool>,
	bytes_per_sec: u64,
}

impl PacingControl {
	fn is_enabled(&self) -> bool {
		self.enabled.load(Ordering::Relaxed)
	}

	/// Apply `enabled` to `socket` and return whether pacing is now active on the socket.
	fn apply(&self, socket: &mut UdpGsoSocket, enabled: bool) -> bool {
		if enabled {
			if let Some(active) = socket.set_pacing(Some(self.bytes_per_sec)) {
				let rate_mbps = active as f64 * 8.0 / 1_000_000.0;
				tracing::info!(
					rate_mbps = format_args!("{rate_mbps:.1}"),
					max_gso_segments = PACED_MAX_GSO_SEGMENTS,
					"Enabled video packet pacing for stream"
				);
				true
			} else {
				false
			}
		} else {
			socket.set_pacing(None);
			tracing::info!("Disabled video packet pacing for stream");
			false
		}
	}
}

#[allow(clippy::too_many_arguments)]
fn spawn_handle_video_packets(
	mut packet_rx: mpsc::Receiver<PacketBatch>,
	mut socket: UdpGsoSocket,
	pacing: PacingControl,
	mut start: StartWaiter,
	reset_tx: broadcast::Sender<u32>,
	resume_pending: Arc<AtomicBool>,
	stop_session_manager: ShutdownManager<SessionShutdownReason>,
	mut sink: watch::Receiver<VideoSink>,
) {
	tokio::spawn(async move {
		if !start.wait(&stop_session_manager).await {
			return;
		}

		let mut buf = [0; 1024];
		let mut client_address = None;
		let mut applied_pacing = false;
		let mut last_pacing_retry: Option<std::time::Instant> = None;
		if pacing.is_enabled() {
			applied_pacing = pacing.apply(&mut socket, true);
			if !applied_pacing {
				last_pacing_retry = Some(std::time::Instant::now());
			}
		}
		// Epoch of the last reset fired; batches packetized before it carry old counters.
		let mut reset_epoch = 0u32;
		// Rate-limits the GSO-fallback warning.
		let mut last_send_warn: Option<std::time::Instant> = None;

		// Trigger session shutdown if we exit unexpectedly.
		let _stop_token = stop_session_manager.trigger_shutdown_token(SessionShutdownReason::VideoPacketHandlerStopped);
		let _delay_stop = stop_session_manager.delay_shutdown_token();

		let mut sink_open = true;
		while !stop_session_manager.is_shutdown_triggered() {
			tokio::select! {
				changed = sink.changed(), if sink_open => {
					if changed.is_err() {
						sink_open = false;
						continue;
					}
					// A browser has no PING to wait for: reset the stream now, so its first
					// frame is a key frame.
					if matches!(*sink.borrow_and_update(), VideoSink::Browser(_)) {
						reset_epoch += 1;
						let _ = reset_tx.send(reset_epoch);
					}
				},
				batch = stop_session_manager.wrap_cancel(packet_rx.recv()) => {
					match batch {
						Ok(Some(batch)) => {
							// Taking the batch frees its frame's in-flight slot, so a slow
							// send doesn't hold back encoding; a stall (or sustained pacing
							// backlog) still fills the slots with the batches queued behind it.
							let (epoch, payload) = batch.into_parts();
							// Frames from before a reset would reach the new client with old
							// frame numbers, making it drop the reset frames as stale.
							if epoch < reset_epoch {
								continue;
							}
							let shards = match payload {
								BatchPayload::Shards(shards) => shards,
								BatchPayload::Encoded(frame) => {
									let browser = match &*sink.borrow() {
										VideoSink::Browser(browser) => browser.clone(),
										VideoSink::GameStream => continue,
									};
									// Waiting here is the backpressure: the batches queue behind
									// this one and the pipeline drops new captures.
									match stop_session_manager.wrap_cancel(browser.send(frame)).await {
										Ok(_) => continue,
										Err(_) => break,
									}
								},
							};
							if !matches!(*sink.borrow(), VideoSink::GameStream) {
								continue;
							}
							if let Some(addr) = client_address {
								if shards.shard_count() == 0 {
									continue;
								}

								if !pacing.is_enabled() {
									last_pacing_retry = None;
									if applied_pacing {
										applied_pacing = pacing.apply(&mut socket, false);
									}
								} else if !applied_pacing
									&& last_pacing_retry
										.is_none_or(|t| t.elapsed() >= PACING_RETRY_INTERVAL)
								{
									applied_pacing = pacing.apply(&mut socket, true);
									if !applied_pacing {
										last_pacing_retry = Some(std::time::Instant::now());
									}
								}

								// Sends are wrapped in wrap_cancel so a socket that
								// stops draining cannot block session shutdown.
								match stop_session_manager
									.wrap_cancel(socket.send_batch(&shards, addr))
									.await
								{
									Ok(failed_chunks) => {
										if failed_chunks > 0
											&& last_send_warn
												.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1))
										{
											tracing::warn!(
												"GSO send failed for {failed_chunks} chunk(s), sent per-shard instead"
											);
											last_send_warn = Some(std::time::Instant::now());
										}
									},
									Err(_) => break,
								}
							}
						},
						Ok(None) => {
							tracing::debug!("Video packet channel closed.");
							break;
						},
						Err(_) => break,
					}
				},

				message = stop_session_manager.wrap_cancel(socket.recv_from(&mut buf)) => {
					let (len, address) = match message {
						Ok(Ok((len, address))) => (len, address),
						Ok(Err(e)) => {
							tracing::warn!("Failed to receive message: {e}");
							break;
						},
						Err(_) => break,
					};

					if &buf[..len] == b"PING" {
						tracing::trace!("Received video stream PING message from {address}.");
						client_address = Some(address);

						// Fire a resume's reset now that frames reach the client's current address.
						if resume_pending.swap(false, Ordering::Relaxed) {
							tracing::info!("Resumed client address is {address}, resetting video stream.");
							reset_epoch += 1;
							let _ = reset_tx.send(reset_epoch);
						}
					} else {
						tracing::warn!("Received unknown message on video stream of length {len}.");
					}
				},
			}
		}

		tracing::debug!("Video packet stream stopped.");
	});
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn shutdown_before_start_releases_packet_handler() {
		let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
		let (packet_tx, packet_rx) = mpsc::channel(1);
		let (reset_tx, _) = broadcast::channel(1);
		let start = StartSignal::new();
		let stop = ShutdownManager::new();
		spawn_handle_video_packets(
			packet_rx,
			socket,
			PacingControl {
				enabled: Arc::new(AtomicBool::new(false)),
				bytes_per_sec: pacing_bytes_per_sec(None, 0, 0),
			},
			start.waiter(),
			reset_tx,
			Arc::new(AtomicBool::new(false)),
			stop.clone(),
			watch::channel(VideoSink::GameStream).1,
		);

		stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown).unwrap();
		tokio::time::timeout(std::time::Duration::from_secs(1), packet_tx.closed())
			.await
			.expect("packet handler kept its socket after shutdown");
	}

	#[tokio::test]
	async fn stalled_sender_fills_in_flight_slots() {
		use std::sync::atomic::AtomicUsize;

		let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
		let (packet_tx, packet_rx) = mpsc::channel(MAX_FRAMES_IN_FLIGHT);
		let (reset_tx, _) = broadcast::channel(1);
		let start = StartSignal::new();
		let stop = ShutdownManager::new();
		// Until started, the sender doesn't drain the channel, like a stalled socket.
		spawn_handle_video_packets(
			packet_rx,
			socket,
			PacingControl {
				enabled: Arc::new(AtomicBool::new(false)),
				bytes_per_sec: pacing_bytes_per_sec(None, 0, 0),
			},
			start.waiter(),
			reset_tx,
			Arc::new(AtomicBool::new(false)),
			stop.clone(),
			watch::channel(VideoSink::GameStream).1,
		);

		let in_flight = Arc::new(AtomicUsize::new(0));
		for _ in 0..MAX_FRAMES_IN_FLIGHT {
			packet_tx.try_send(PacketBatch::holding_slot(&in_flight)).unwrap();
		}
		// Queued frames keep their slots, so the encoding thread's gate closes and
		// it drops captures instead of the queue growing.
		assert_eq!(in_flight.load(Ordering::Relaxed), MAX_FRAMES_IN_FLIGHT);
		assert_eq!(packet_tx.capacity(), 0);

		// Once the sender drains the queue, the slots free up.
		start.trigger();
		tokio::time::timeout(std::time::Duration::from_secs(1), async {
			while in_flight.load(Ordering::Relaxed) > 0 {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("sender kept in-flight slots after taking their batches");
	}

	#[test]
	fn keyframe_burst_scales_with_frame_size() {
		// 80 Mbps at 60 fps: ~166 KB average frames.
		assert_eq!(keyframe_burst_bytes(80_000_000, 60), 166_666 * KEYFRAME_BURST_FRAMES);
		// Doubling the frame rate halves the frames, and the burst.
		assert_eq!(keyframe_burst_bytes(80_000_000, 120), 83_333 * KEYFRAME_BURST_FRAMES);
		// A zero frame rate doesn't divide by zero.
		assert_eq!(keyframe_burst_bytes(8_000, 0), 1_000 * KEYFRAME_BURST_FRAMES);
	}

	#[test]
	fn video_bitrate_leaves_room_for_fec_audio_and_overhead() {
		// Sunshine's numbers for 20 Mb/s, 20% FEC and high-quality stereo.
		assert_eq!(video_bitrate_within(20_000_000, 20, 512_000), 14_988_000);
		// At a low bitrate the caps keep most of it for video.
		assert_eq!(video_bitrate_within(1_000_000, 20, 512_000), 576_000);
		// FEC over 80% isn't taken off.
		assert_eq!(video_bitrate_within(20_000_000, 90, 512_000), 18_988_000);
		// The largest bitrate a client can ask for doesn't overflow.
		let largest = u32::MAX as usize;
		assert!(video_bitrate_within(largest, 0, 0) < largest);
	}

	fn config(max_packet_size: usize) -> VideoStreamConfig {
		VideoStreamConfig {
			max_packet_size,
			..Default::default()
		}
	}

	#[test]
	fn rejects_out_of_range_packet_sizes() {
		assert!(!VideoStreamConfig::valid_packet_size(0));
		assert!(!VideoStreamConfig::valid_packet_size(16));
		assert!(!VideoStreamConfig::valid_packet_size(MIN_PACKET_SIZE - 1));
		assert!(VideoStreamConfig::valid_packet_size(MIN_PACKET_SIZE));
		assert!(VideoStreamConfig::valid_packet_size(1392));
		assert!(VideoStreamConfig::valid_packet_size(MAX_PACKET_SIZE));
		assert!(!VideoStreamConfig::valid_packet_size(MAX_PACKET_SIZE + 1));
		assert!(!VideoStreamConfig::valid_packet_size(usize::MAX));
	}

	#[test]
	fn no_cap_honors_requested() {
		assert_eq!(config(0).clamp_packet_size(1392), 1392);
	}

	#[test]
	fn smaller_client_request_is_honored() {
		assert_eq!(config(1200).clamp_packet_size(1024), 1024);
	}

	#[test]
	fn larger_client_request_is_capped() {
		assert_eq!(config(1200).clamp_packet_size(1392), 1200);
	}

	#[test]
	fn undersized_cap_is_ignored() {
		assert_eq!(config(50).clamp_packet_size(1392), 1392);
	}

	#[tokio::test]
	async fn packet_handler_toggles_pacing_live() {
		use std::sync::atomic::AtomicUsize;
		use std::time::{Duration, Instant};

		use super::shard_batch::ShardBatch;

		let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
		let server_addr = socket.local_addr().unwrap();
		let (packet_tx, packet_rx) = mpsc::channel(MAX_FRAMES_IN_FLIGHT);
		let (reset_tx, _) = broadcast::channel(1);
		let start = StartSignal::new();
		let stop = ShutdownManager::new();
		let pacing_enabled = Arc::new(AtomicBool::new(true));

		// 35 Mb/s stream -> 52.5 Mb/s paced (6.5625 MB/s): 80 shards * 1408B (~118 KB wire) takes ~17.1 ms.
		spawn_handle_video_packets(
			packet_rx,
			socket,
			PacingControl {
				enabled: pacing_enabled.clone(),
				bytes_per_sec: pacing_bytes_per_sec(Some(35_000_000), 28_000_000, 20),
			},
			start.waiter(),
			reset_tx,
			Arc::new(AtomicBool::new(false)),
			stop.clone(),
			watch::channel(VideoSink::GameStream).1,
		);
		start.trigger();

		let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let _ = socket2::SockRef::from(&client).set_recv_buffer_size(2 * 1024 * 1024);
		client.send_to(b"PING", server_addr).await.unwrap();
		tokio::time::sleep(Duration::from_millis(10)).await;

		let in_flight = Arc::new(AtomicUsize::new(0));
		let shard_count = 80usize;
		let shard_size = 1408usize;
		let mut buf = vec![0u8; shard_size + 64];

		let make_batch = |fill: u8| {
			PacketBatch::with_shards(
				ShardBatch::from_raw(vec![fill; shard_count * shard_size], shard_size),
				&in_flight,
			)
		};

		// Pacing initially ON.
		let t0 = Instant::now();
		packet_tx.send(make_batch(0xAB)).await.unwrap();
		for _ in 0..shard_count {
			let (len, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
				.await
				.expect("timed out waiting for paced packet")
				.unwrap();
			assert_eq!(len, shard_size);
		}
		let paced_elapsed = t0.elapsed();
		assert!(
			paced_elapsed >= Duration::from_millis(12),
			"expected paced batch to take >=12 ms, got {paced_elapsed:?}"
		);

		// Toggle pacing OFF live.
		pacing_enabled.store(false, Ordering::Relaxed);
		let t1 = Instant::now();
		packet_tx.send(make_batch(0xCD)).await.unwrap();
		for _ in 0..shard_count {
			let (len, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
				.await
				.expect("timed out waiting for unpaced packet")
				.unwrap();
			assert_eq!(len, shard_size);
		}
		let unpaced_elapsed = t1.elapsed();
		assert!(
			unpaced_elapsed < Duration::from_millis(10),
			"expected unpaced batch to finish quickly, got {unpaced_elapsed:?}"
		);

		// Toggle pacing back ON live.
		pacing_enabled.store(true, Ordering::Relaxed);
		let t2 = Instant::now();
		packet_tx.send(make_batch(0xEF)).await.unwrap();
		for _ in 0..shard_count {
			let (len, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
				.await
				.expect("timed out waiting for re-paced packet")
				.unwrap();
			assert_eq!(len, shard_size);
		}
		let repaced_elapsed = t2.elapsed();
		assert!(
			repaced_elapsed >= Duration::from_millis(12),
			"expected re-paced batch to take >=12 ms, got {repaced_elapsed:?}"
		);

		stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown).unwrap();
	}

	#[tokio::test]
	async fn paced_sender_applies_in_flight_backpressure_and_drains() {
		use std::sync::atomic::AtomicUsize;
		use std::time::Duration;

		use super::shard_batch::ShardBatch;

		let socket = UdpGsoSocket::new("127.0.0.1", 0).await.unwrap();
		let server_addr = socket.local_addr().unwrap();
		let (packet_tx, packet_rx) = mpsc::channel(MAX_FRAMES_IN_FLIGHT);
		let (reset_tx, _) = broadcast::channel(1);
		let start = StartSignal::new();
		let stop = ShutdownManager::new();
		let pacing_enabled = Arc::new(AtomicBool::new(true));

		// Floor at 10 Mb/s (1.25 MB/s): a 120-shard (~177 KB wire) batch takes ~137 ms to pace.
		spawn_handle_video_packets(
			packet_rx,
			socket,
			PacingControl {
				enabled: pacing_enabled.clone(),
				bytes_per_sec: pacing_bytes_per_sec(None, 0, 0),
			},
			start.waiter(),
			reset_tx,
			Arc::new(AtomicBool::new(false)),
			stop.clone(),
			watch::channel(VideoSink::GameStream).1,
		);
		start.trigger();

		let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let _ = socket2::SockRef::from(&client).set_recv_buffer_size(2 * 1024 * 1024);
		client.send_to(b"PING", server_addr).await.unwrap();
		tokio::time::sleep(Duration::from_millis(10)).await;

		let in_flight = Arc::new(AtomicUsize::new(0));
		let shard_size = 1408usize;
		let make_slow_batch = || {
			PacketBatch::with_shards(
				ShardBatch::from_raw(vec![0x42; 120 * shard_size], shard_size),
				&in_flight,
			)
		};

		// Queue one slow batch and wait for the sender to dequeue it (freeing its slot while it paces).
		packet_tx.try_send(make_slow_batch()).unwrap();
		tokio::time::timeout(Duration::from_secs(1), async {
			while in_flight.load(Ordering::Relaxed) > 0 {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("sender did not dequeue initial batch");

		// While the first batch is still pacing, subsequent frames fill the bounded queue and hold
		// all MAX_FRAMES_IN_FLIGHT slots so the pipeline drops new captures pre-encode.
		for _ in 0..MAX_FRAMES_IN_FLIGHT {
			packet_tx.try_send(PacketBatch::holding_slot(&in_flight)).unwrap();
		}
		assert_eq!(in_flight.load(Ordering::Relaxed), MAX_FRAMES_IN_FLIGHT);
		assert_eq!(packet_tx.capacity(), 0);

		// Once the paced batch finishes, the queued slots drain cleanly.
		tokio::time::timeout(Duration::from_secs(2), async {
			while in_flight.load(Ordering::Relaxed) > 0 {
				tokio::time::sleep(Duration::from_millis(5)).await;
			}
		})
		.await
		.expect("queued in-flight slots did not drain after paced batch finished");

		stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown).unwrap();
	}
}
