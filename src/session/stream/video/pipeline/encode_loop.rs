//! The capture and encode loop: takes the compositor's frames, follows what the client asks for,
//! and submits each frame to the encoder.

use std::ops::ControlFlow;
use std::os::fd::{AsFd, AsRawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use pixelforge::{Frame, PixelForgeError, RgbFormat, Source, VideoContext};
use smithay::backend::allocator::Buffer;
use tokio::sync::{broadcast, mpsc, watch};

use super::content_rate::ContentRate;
use super::dmabuf::{CachedImport, DmaBufImporter, DmaBufPlane};
use super::encoder::StreamEncoder;
use super::light::{Light, LightMeter, LightSource};
use super::slow_game::SlowGame;
use super::{
	ConsumerMessage, FrameContext, MAX_FRAMES_IN_FLIGHT, PacketBatch, VideoPipelineInner, always_hdr,
	drm_fourcc_to_input, dynamic_hdr, fence, frame_colors, injects_hdr, is_hdr, sdr_source, session_colors,
};
use crate::session::compositor::frame::{FrameColorSpace, HdrMetadata, HdrModeState, color_space, hdr_metadata};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::video::frame_hub::FrameHub;
use crate::session::stream::video::live::LiveVideo;
use crate::session::stream::video::rate::{
	self, Outcome, RateRequest, RateResult, Reason, Shape, Status, StreamChange,
};
use crate::session::stream::video::rate_control::ClientBitrate;
use crate::session::stream::video::{ReferenceRequest, StreamReset, VideoDynamicRange, VideoStreamContext};

/// What the client and the session ask of the encoder while it runs.
pub(super) struct Requests {
	pub key_frames: broadcast::Receiver<()>,
	pub references: broadcast::Receiver<ReferenceRequest>,
	/// Restarts of the client's frame numbers.
	pub resets: broadcast::Receiver<StreamReset>,
	pub changes: mpsc::UnboundedReceiver<StreamChange>,
}

/// Where the submitted frames go: to the packet consumer.
pub(super) struct EncodedFrames {
	pub messages: mpsc::Sender<ConsumerMessage>,
	/// The frames submitted but not yet taken by the network sender, for the drop gate (see
	/// [`MAX_FRAMES_IN_FLIGHT`]). A frame's slot is released when the sender takes its batch, or
	/// when the consumer drops it.
	pub in_flight: Arc<AtomicUsize>,
	/// Lets the drop warning tell a backed-up send queue (network) from frames still encoding
	/// (GPU). Weak, so it doesn't keep the channel open.
	pub send_queue: mpsc::WeakSender<PacketBatch>,
	/// The light of the newest picture that was measured.
	pub light: watch::Sender<Option<Light>>,
}

impl EncodedFrames {
	fn in_flight(&self) -> usize {
		self.in_flight.load(Ordering::Relaxed)
	}

	/// Hand a submitted frame to the consumer. False when the consumer is gone.
	fn send(&self, context: FrameContext, packet: super::PendingPacket) -> bool {
		self.in_flight.fetch_add(1, Ordering::Relaxed);
		self.messages
			.blocking_send(ConsumerMessage::Frame(context, packet))
			.is_ok()
	}
}

/// Maps the client's frame numbers to the encoder's display order, for reference frame
/// invalidation.
///
/// The consumer numbers the frames it sends from 1 within an epoch, and pixelforge's display order
/// increments once per submitted frame, so within an epoch a frame's display order is
/// `base + (frame number - 1)`. A rare readback drop can skew this by a frame, which at worst
/// over-invalidates into a (safe) IDR, or skips a new loss until the client's reports pass the
/// last answer (a short delay).
#[derive(Debug, Default)]
struct FrameNumbers {
	/// The display order of the next submitted frame.
	next: u64,
	/// The display order of the first frame of the epoch.
	base: u64,
	/// The last loss answered: its first display order, and that of the frame that answers it.
	answered: Option<(u64, u64)>,
}

impl FrameNumbers {
	/// The display order of the client's frame number `frame`. Frame 0, from a client that reports
	/// from the start, maps like frame 1.
	fn display_order(&self, frame: u32) -> u64 {
		self.base.wrapping_add(u64::from(frame.max(1)) - 1)
	}

	/// Whether a loss of the display orders `first..=last` repeats the last one answered. The
	/// client reports every frame it drops until that answer reaches it; a report that reaches the
	/// answering frame means the answer was lost too.
	fn is_answered(&self, first: u64, last: u64) -> bool {
		self.answered
			.is_some_and(|(answered_first, answer)| first >= answered_first && last < answer)
	}

	/// The next submitted frame answers a loss from `first` on.
	fn answer(&mut self, first: u64) {
		self.answered = Some((first, self.next));
	}

	/// A new encoder numbers its frames from 0; the client's numbers carry on.
	fn new_encoder(&mut self) {
		self.base = self.base.wrapping_sub(self.next);
		self.next = 0;
		self.answered = None;
	}
}

pub(super) struct EncodeLoop<'a> {
	pipeline: &'a VideoPipelineInner,
	/// What the client and the host agreed on. A resuming client brings its own.
	ctx: Arc<VideoStreamContext>,
	live: &'a LiveVideo,
	context: VideoContext,
	requests: Requests,
	encoded: EncodedFrames,

	encoder: StreamEncoder,
	/// The encoder's bitrate when the rate controller or the client changed it from the launch's.
	encoder_bps: Option<u32>,
	/// The shape the encoder was made for, and the one the client asked for. The encoder is made
	/// again with the first frame of the size asked for.
	shape: Shape,
	wanted: Shape,
	numbers: FrameNumbers,
	/// A key frame was asked for in this turn of the loop.
	key_frame_due: bool,
	/// An invalidation recovered and its recovery frame isn't submitted yet: the client drops every
	/// frame until it arrives, so a static screen encodes the last frame again.
	recovery_due: bool,
	/// Whether the encoder holds a frame, to encode again.
	has_encoded: bool,
	/// No encoder could be made for the client, so the stream rests.
	no_encoder: bool,
	/// Whether the client was away at the last turn.
	away: bool,

	frame_interval: Duration,
	/// The rate the frames come at, for the encoder's budget of each frame.
	content_rate: ContentRate,
	/// The pictures of a slower game, for a client that wants them on every beat.
	slow_game: SlowGame,

	/// Imports the DMA-BUFs without a copy. Made for the first frame.
	importer: Option<DmaBufImporter>,

	/// The metadata of HDR content that declares none.
	hdr_fallback: HdrMetadata,
	/// The last HDR mode sent to the control stream.
	hdr_state: HdrModeState,
	hdr_state_tx: watch::Sender<HdrModeState>,
	/// Measures the pictures, for the HDR formats that tell the screen about each of them.
	light_meter: Option<LightMeter>,

	last_frame_at: Instant,
	/// The last picture, for the encoder of a client that resumes on a static screen.
	last_frame: Option<Arc<ferriscope::Frame>>,
	/// When the last warning of dropped frames was.
	last_drop_warning: Option<Instant>,
}

impl<'a> EncodeLoop<'a> {
	pub(super) fn new(
		pipeline: &'a VideoPipelineInner,
		context: VideoContext,
		encoder: StreamEncoder,
		requests: Requests,
		encoded: EncodedFrames,
		hdr_state_tx: watch::Sender<HdrModeState>,
	) -> Self {
		let ctx = pipeline.context.clone();
		let shape = Shape::of(&ctx);
		let frame_interval = interval(shape.fps_millihz);
		let now = Instant::now();
		let light_meter = light_meter(&ctx, &context);
		Self {
			pipeline,
			live: &pipeline.live,
			context,
			requests,
			encoded,
			encoder,
			encoder_bps: None,
			shape,
			wanted: shape,
			numbers: FrameNumbers::default(),
			key_frame_due: false,
			recovery_due: false,
			has_encoded: false,
			no_encoder: false,
			away: false,
			frame_interval,
			content_rate: ContentRate::new(shape.fps_millihz, now),
			slow_game: SlowGame::new(frame_interval),
			importer: None,
			hdr_fallback: HdrMetadata::fallback_for(ctx.display_luminance),
			hdr_state: HdrModeState {
				enabled: ctx.dynamic_range == VideoDynamicRange::Hdr,
				metadata: None,
			},
			ctx,
			hdr_state_tx,
			light_meter,
			last_frame_at: now,
			last_frame: None,
			last_drop_warning: None,
		}
	}

	/// Encode until the session stops. An `Err` is a failure the stream cannot go on from.
	pub(super) fn run(mut self, frames: FrameHub, stop: &ShutdownManager<SessionShutdownReason>) -> Result<(), String> {
		// The compositor is launched before the streams start.
		let mut frames = frames.subscribe()?;
		while !stop.is_shutdown_triggered() {
			self.key_frame_due = false;
			self.follow_presence();
			self.take_resets()?;
			self.take_key_frame_requests();
			self.take_reference_requests();
			self.apply_changes();

			let repeat_at = (self.slow_game.due()).filter(|_| self.live.timing.repeats() && !self.rests());
			let wait = repeat_at.map_or(self.frame_interval, |at| {
				at.saturating_duration_since(Instant::now()).min(self.frame_interval)
			});
			match frames.recv_timeout(wait) {
				Ok(frame) if self.rests() => self.last_frame = Some(frame),
				Ok(frame) => {
					if self.encode(frame)?.is_break() {
						tracing::debug!("Packet consumer gone; stopping encoding loop.");
						break;
					}
				},
				Err(ferriscope::RecvTimeoutError::Timeout) => self.without_frame(repeat_at)?,
				Err(ferriscope::RecvTimeoutError::Disconnected) => {
					tracing::debug!("Frame channel disconnected - compositor stopped");
					let _ = stop.trigger_shutdown(SessionShutdownReason::CompositorStopped);
					break;
				},
			}
		}

		// Drain in-flight encodes, so every packet reaches the consumer.
		if let Err(e) = self.encoder.flush() {
			tracing::warn!("Failed to flush encoder: {e}");
		}
		Ok(())
	}

	/// Whether the captures are dropped before the encoder.
	fn rests(&self) -> bool {
		self.away || self.no_encoder
	}

	fn request_key_frame(&mut self) {
		self.encoder.request_idr();
		self.key_frame_due = true;
	}

	/// The encoder rests while the client is away. A client that comes back starts from a key frame.
	fn follow_presence(&mut self) {
		let away = self.live.away();
		if away == self.away {
			return;
		}
		self.away = away;
		if away {
			tracing::info!("The client is away; the encoder rests until it is back.");
		} else {
			tracing::info!("The client is back; encoding again from a key frame.");
			self.request_key_frame();
		}
	}

	/// Restart the client's frame numbers when it connected again.
	///
	/// Moonlight starts every (re)connected session with its frame counter at 1 and waits for an
	/// IDR. Because the pipeline keeps running across a resume, a reconnecting client would see the
	/// first frame's index as a huge jump from its expected 1, counted as ~100% frame loss within
	/// its sampling window, which immediately trips CONN_STATUS_POOR ("Your network connection
	/// isn't performing well"). So the frame and RTP sequence counters restart, with an IDR.
	///
	/// The client gets an encoder of its own, as it may ask for another codec or colour than the
	/// one before it.
	///
	/// Without an encoder for it, the stream rests until another client resumes: the game goes on.
	fn take_resets(&mut self) -> Result<(), String> {
		let mut reset = None;
		loop {
			match self.requests.resets.try_recv() {
				Ok(newest) => reset = Some(newest),
				// The newest reset is still queued; the next try_recv returns it.
				Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
				Err(_) => break,
			}
		}
		let Some(reset) = reset else {
			return Ok(());
		};
		tracing::info!("Resetting video frame counter for resumed client and forcing IDR.");
		// The counters live on the consumer task; reset them in order.
		let _ = self
			.encoded
			.messages
			.blocking_send(ConsumerMessage::ResetCounters(reset.clone()));
		self.ctx = reset.context;
		let started = Instant::now();
		// The frames of the encoder before go to the consumer first.
		if let Err(e) = self.encoder.flush() {
			tracing::warn!("Failed to flush encoder: {e}");
		}
		let encoder = self
			.pipeline
			.new_encoder(&self.ctx, self.context.clone(), self.shape, self.pipeline.scale_from);
		self.encoder = match encoder {
			Ok(encoder) => encoder,
			Err(e) => {
				tracing::error!("The resumed client gets no video: {e}");
				self.no_encoder = true;
				return Ok(());
			},
		};
		self.no_encoder = false;
		self.encoder_bps = None;
		self.light_meter = light_meter(&self.ctx, &self.context);
		self.hdr_fallback = HdrMetadata::fallback_for(self.ctx.display_luminance);
		tracing::info!(
			"Encoding {:?} {:?} {:?} for the resumed client, made in {:?}.",
			self.ctx.video_format,
			self.ctx.chroma_sampling_type,
			self.ctx.dynamic_range,
			started.elapsed()
		);
		self.numbers = FrameNumbers::default();
		self.has_encoded = false;
		self.recovery_due = false;
		self.request_key_frame();
		// The last picture, as a static screen brings no new one.
		if let Some(frame) = self.last_frame.take() {
			let _ = self.encode(frame)?;
		}
		Ok(())
	}

	fn take_key_frame_requests(&mut self) {
		loop {
			match self.requests.key_frames.try_recv() {
				Ok(()) => tracing::debug!("IDR frame requested"),
				Err(broadcast::error::TryRecvError::Lagged(n)) => {
					tracing::debug!("IDR frame channel lagged by {n} messages.")
				},
				Err(_) => break,
			}
			self.request_key_frame();
		}
	}

	/// Take the client's reports of lost and received reference frames.
	///
	/// A loss takes effect on the next submitted frame, which then predicts from a surviving
	/// reference instead of forcing an IDR (the encoder still falls back to an IDR when no
	/// reference survives). Acknowledged LTR frames are what it can recover from when the loss
	/// covers its window.
	fn take_reference_requests(&mut self) {
		loop {
			match self.requests.references.try_recv() {
				Ok(ReferenceRequest::Acknowledge(frame)) => {
					let order = self.numbers.display_order(frame);
					tracing::trace!("Client acknowledged LTR frame {frame} (display order {order})");
					self.encoder.acknowledge_reference(order);
				},
				Ok(ReferenceRequest::Invalidate { first, last }) => {
					let first_order = self.numbers.display_order(first);
					if self.numbers.is_answered(first_order, self.numbers.display_order(last)) {
						tracing::trace!(
							"Skipping reference frame invalidation from client frame {first}, already answered"
						);
						continue;
					}
					tracing::debug!(
						"Reference frame invalidation requested from client frame {first} (display order {first_order})"
					);
					// The encoder falls back to an IDR when no reference from before the loss is left.
					if self.encoder.invalidate_reference_frames(first_order) {
						self.recovery_due = true;
					} else {
						self.key_frame_due = true;
					}
					self.numbers.answer(first_order);
				},
				Err(broadcast::error::TryRecvError::Lagged(n)) => {
					// Missed some loss reports; force an IDR to be safe. A missed
					// acknowledgement alone costs nothing, but they are not told apart.
					tracing::debug!("Invalidation channel lagged by {n} messages; forcing IDR.");
					self.request_key_frame();
				},
				Err(_) => break,
			}
		}
	}

	/// Apply the changes the client and the rate controller asked for since the last call.
	fn apply_changes(&mut self) {
		while let Ok(change) = self.requests.changes.try_recv() {
			match change {
				StreamChange::Plan { encoder_bps } => {
					if self.encoder_bps != Some(encoder_bps) && self.set_bitrate(encoder_bps) {
						tracing::debug!("Encoding at {} kb/s.", encoder_bps / 1000);
					}
				},
				StreamChange::Rate {
					request,
					bitrate,
					stream_kbps,
					reply,
				} => {
					let result = self.change_rate(request, bitrate, stream_kbps);
					tracing::info!(
						"Rate change {}: {} kb/s ({:?}), {} mHz ({:?}).",
						request.serial,
						result.bitrate_kbps,
						result.bitrate.status,
						result.fps_millihz,
						result.rate.status
					);
					let _ = reply.send(result);
				},
				StreamChange::Reshape(next) => {
					tracing::info!(
						"Client asks for {}x{} at {} mHz.",
						next.width,
						next.height,
						next.fps_millihz
					);
					self.wanted = next;
				},
				StreamChange::DisplayLuminance(display) => {
					self.hdr_fallback = HdrMetadata::fallback_for(display);
				},
			}
		}
	}

	/// Set the encoder's bitrate, from its next frame on and without a key frame. False when the
	/// encoder refuses it.
	fn set_bitrate(&mut self, encoder_bps: u32) -> bool {
		match self.encoder.set_bitrate(encoder_bps) {
			Ok(()) => {
				self.encoder_bps = Some(encoder_bps);
				true
			},
			Err(e) => {
				tracing::warn!("The encoder did not take a bitrate of {} kb/s: {e}", encoder_bps / 1000);
				false
			},
		}
	}

	/// Apply a client's request to change the bitrate, which the rate controller set, or the frame
	/// rate.
	fn change_rate(&mut self, request: RateRequest, bitrate: Option<ClientBitrate>, stream_kbps: u32) -> RateResult {
		let (outcome, bitrate_kbps) = match bitrate {
			None => (Outcome::UNCHANGED, stream_kbps),
			Some(answer) if self.set_bitrate(answer.plan.encoder_bps) => (answer.outcome, answer.kbps),
			Some(_) => (Outcome::new(Status::Refused, Reason::EncoderFailed), stream_kbps),
		};
		let rate = if request.fps_millihz == 0 {
			// A query has nothing to change: its rate is invalid as a change.
			if request.is_query() {
				Outcome::new(Status::Refused, Reason::Invalid)
			} else {
				Outcome::UNCHANGED
			}
		} else if !rate::FRAME_RATES_MILLIHZ.contains(&request.fps_millihz) {
			Outcome::new(Status::Refused, Reason::Invalid)
		} else {
			// The control stream sets the compositor to it; the encoder follows with its next frame.
			self.wanted.fps_millihz = request.fps_millihz;
			Outcome::APPLIED
		};
		RateResult {
			bitrate_kbps,
			fps_millihz: self.wanted.fps_millihz,
			bitrate: outcome,
			rate,
		}
	}

	/// Count a frame for the encoder's budget, which follows the rate the frames come at.
	fn budget_frame(&mut self, now: Instant) {
		let Some(fps_millihz) = self.content_rate.frame(now) else {
			return;
		};
		match self.encoder.set_frame_rate(fps_millihz) {
			Ok(()) => tracing::debug!("Budgeting each frame for {fps_millihz} mHz, the rate frames come at."),
			Err(e) => tracing::warn!("The encoder did not take a frame rate of {fps_millihz} mHz: {e}"),
		}
	}

	/// No frame came in time: encode the last one again when the client waits for a key frame or a
	/// recovery frame, or when the beat of a slower game (`repeat_at`) is due.
	fn without_frame(&mut self, repeat_at: Option<Instant>) -> Result<(), String> {
		// A repeated picture is less important than a new one, so not while the encoder or the
		// network lags.
		let beat = repeat_at
			.filter(|at| *at <= Instant::now())
			.and_then(|_| self.slow_game.repeat())
			.filter(|_| self.encoded.in_flight() + 1 < MAX_FRAMES_IN_FLIGHT);
		if (self.key_frame_due || self.recovery_due || beat.is_some()) && self.has_encoded && !self.rests() {
			self.encode_again(beat)?;
		}
		if !self.key_frame_due && self.last_frame_at.elapsed() > Duration::from_secs(5) {
			tracing::warn!("No frames received for 5 seconds");
			self.last_frame_at = Instant::now();
		}
		Ok(())
	}

	/// Encode the last frame again, which the encoder still holds in its input image. `beat` is the
	/// time of the picture it stands for, if any.
	fn encode_again(&mut self, beat: Option<Instant>) -> Result<(), String> {
		let now = Instant::now();
		if beat.is_some() {
			self.budget_frame(now);
		} else {
			tracing::debug!("Re-encoding last frame for IDR or recovery (no re-import)");
		}
		match self.encoder.repeat() {
			Ok(packet) => {
				let submitted_at = Instant::now();
				let context = FrameContext {
					created_at: beat.unwrap_or(now).min(now),
					sequence: None,
					channel_wait: Duration::ZERO,
					import: Duration::ZERO,
					convert: Duration::ZERO,
					submit: submitted_at.duration_since(now),
					submitted_at,
					inject_hdr: injects_hdr(&self.encoder),
					hdr_metadata: self.hdr_state.metadata.or(Some(self.hdr_fallback)),
					content: None,
				};
				self.numbers.next += 1;
				self.live.counters.repeated();
				self.recovery_due = false;
				self.encoded.send(context, packet);
			},
			Err(PixelForgeError::DeviceLost) => {
				return Err("Failed to re-encode frame for IDR request: the GPU was lost".to_string());
			},
			Err(e) => {
				tracing::warn!("Failed to re-encode frame for IDR or recovery: {e}");
				// Don't retry every interval: make the next captured frame an IDR.
				if std::mem::take(&mut self.recovery_due) {
					self.encoder.request_idr();
				}
			},
		}
		Ok(())
	}

	/// Whether a new capture may go to the encoder.
	///
	/// If the consumer (packetize/network-send) is too far behind, the capture is skipped *before*
	/// encoding it so the stream stays realtime instead of accumulating latency. That keeps the
	/// encoded P-frame chain valid (a skipped frame never enters the encoder's reference state).
	/// Encoding the last frame again for a key frame is never gated: the client needs it.
	fn admits_frame(&mut self) -> bool {
		if self.encoded.in_flight() < MAX_FRAMES_IN_FLIGHT {
			return true;
		}
		if self
			.last_drop_warning
			.is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
		{
			// Batches waiting for the sender hold slots only until it takes them, so any queued
			// batch means the socket isn't draining.
			let queued = (self.encoded.send_queue.upgrade()).map_or(0, |tx| tx.max_capacity() - tx.capacity());
			if queued > 0 {
				tracing::warn!(
					queued,
					"Video send backpressure: the network isn't keeping up; dropping captured frames before encode to \
					 stay realtime."
				);
			} else {
				tracing::warn!(
					"Video encode backpressure: the encoder isn't keeping up; dropping captured frames before encode \
					 to stay realtime."
				);
			}
			self.last_drop_warning = Some(Instant::now());
		}
		false
	}

	/// Encode a captured frame. A frame that cannot be used is dropped. Breaks when the consumer is
	/// gone.
	fn encode(&mut self, frame: Arc<ferriscope::Frame>) -> Result<ControlFlow<()>, String> {
		// The one before goes back to the compositor now, as on a display.
		self.last_frame = Some(frame.clone());
		self.live.counters.captured(frame.info.sequence);
		self.budget_frame(Instant::now());
		if !self.admits_frame() {
			return Ok(ControlFlow::Continue(()));
		}

		let received_at = Instant::now();
		let captured_at = frame.info.captured_at;
		self.slow_game.picture(captured_at, received_at);
		let (import, format) = match self.import(&frame) {
			Ok(import) => import,
			Err(e) => {
				tracing::warn!("Dropping frame: {e}");
				return Ok(ControlFlow::Continue(()));
			},
		};
		let imported_at = Instant::now();

		// A change that came while waiting for the frame applies first, so a new size and rate make
		// one encoder.
		self.apply_changes();
		let ferriscope::FrameData::DmaBuf(dmabuf) = &frame.data;
		let size = (dmabuf.dmabuf.width(), dmabuf.dmabuf.height());
		self.follow_shape(size)?;
		let content = color_space(&frame.info.colour);
		let metadata = hdr_metadata(&frame.info.colour, self.hdr_fallback);
		self.follow_colors(content, format, size, metadata.map(|metadata| metadata.peak_nits()))?;
		self.report_hdr(metadata);
		let configured_at = Instant::now();

		// Submits the colour conversion and the encode without blocking.
		match self.encoder.submit(Frame::image(import.source())) {
			Ok(packet) => {
				let submitted_at = Instant::now();
				let inject_hdr = injects_hdr(&self.encoder);
				let context = FrameContext {
					created_at: captured_at,
					sequence: Some(frame.info.sequence),
					channel_wait: received_at.duration_since(captured_at),
					import: imported_at.duration_since(received_at),
					convert: configured_at.duration_since(imported_at),
					submit: submitted_at.duration_since(configured_at),
					submitted_at,
					inject_hdr,
					hdr_metadata: self.hdr_state.metadata.or(Some(self.hdr_fallback)),
					content: Some(content),
				};
				self.numbers.next += 1;
				self.live.counters.submitted();
				self.recovery_due = false;
				let consumer_there = self.encoded.send(context, packet);

				// The encoder reads the frame after `submit` returns. Once it has, dropping the
				// frame returns its buffer to the compositor. The encode itself is already queued,
				// so this wait does not delay the frame; it is the colour conversion, well under a
				// frame interval.
				if let Err(e) = import.source().wait_released() {
					tracing::warn!("Failed to wait for the encoder to read a frame: {e}");
				} else if inject_hdr {
					self.measure_light(&import, content);
				}
				if !consumer_there {
					return Ok(ControlFlow::Break(()));
				}
			},
			Err(PixelForgeError::DeviceLost) => {
				return Err("Failed to encode frame: the GPU was lost".to_string());
			},
			Err(e) => tracing::warn!("Failed to encode frame: {e}"),
		}

		if !self.key_frame_due {
			self.last_frame_at = Instant::now();
		}
		self.has_encoded = true;
		Ok(ControlFlow::Continue(()))
	}

	/// Import a frame's DMA-BUF, once the compositor rendered it. The `Arc` keeps the image alive
	/// while the encoder reads it.
	fn import(&mut self, frame: &ferriscope::Frame) -> Result<(Arc<CachedImport>, RgbFormat), String> {
		// ferriscope only delivers DMA-BUF frames to embedders.
		let ferriscope::FrameData::DmaBuf(dmabuf_frame) = &frame.data;
		let dmabuf = &dmabuf_frame.dmabuf;
		let fourcc = dmabuf.format().code as u32;
		let modifier = u64::from(dmabuf.format().modifier);
		let (width, height) = (dmabuf.width(), dmabuf.height());
		tracing::trace!(
			"Received frame: format=0x{fourcc:08X}, modifier={modifier:#x}, {width}x{height}, planes={}",
			dmabuf.num_planes()
		);

		let importer = match &mut self.importer {
			Some(importer) => importer,
			importer => importer.insert(
				DmaBufImporter::new(self.context.clone())
					.map_err(|e| format!("Failed to create DMA-BUF importer: {e}"))?,
			),
		};

		// `None` means the compositor's render was finished already.
		if let Some(fence) = &dmabuf_frame.acquire_fence {
			fence::wait_sync_file(fence.as_fd(), fence::FENCE_TIMEOUT).map_err(|e| e.to_string())?;
		}

		// The planes borrow the frame's fds, which stay open until the frame is dropped.
		let mut planes = [DmaBufPlane {
			fd: 0,
			offset: 0,
			stride: 0,
			modifier: 0,
		}; 4];
		let mut count = 0;
		for ((fd, offset), stride) in dmabuf.handles().zip(dmabuf.offsets()).zip(dmabuf.strides()).take(4) {
			planes[count] = DmaBufPlane {
				fd: fd.as_raw_fd(),
				offset,
				stride,
				modifier,
			};
			count += 1;
		}
		let planes = &planes[..count];

		let (format, vk_format) = drm_fourcc_to_input(fourcc);
		let import = importer
			.import_or_reuse(planes[0].fd, width, height, vk_format, planes)
			.map_err(|e| format!("Failed to import DMA-BUF: {e}"))?;
		Ok((import, format))
	}

	/// Make the encoder again for a frame of a new size, or of the size asked for with a new frame
	/// rate. Its first frame is a key frame.
	fn follow_shape(&mut self, (width, height): (u32, u32)) -> Result<(), String> {
		// A stream that scales stays at the size it asked for, and scales each frame to it.
		let scales = self.pipeline.scale_from.is_some();
		let (stream_width, stream_height) = if scales {
			(self.wanted.width, self.wanted.height)
		} else {
			(width, height)
		};
		let was = self.shape;
		let resized = (stream_width, stream_height) != (was.width, was.height);
		let new_rate = (scales || (width, height) == (self.wanted.width, self.wanted.height))
			&& self.wanted.fps_millihz != was.fps_millihz;
		if !resized && !new_rate {
			return Ok(());
		}

		let next = Shape {
			width: stream_width,
			height: stream_height,
			fps_millihz: self.wanted.fps_millihz,
		};
		self.encoder = self
			.pipeline
			.new_encoder(&self.ctx, self.context.clone(), next, Some((width, height)))?;
		// Made at the launch's bitrate; then at the one the stream runs at.
		if let Some(bitrate) = self.encoder_bps.filter(|bitrate| *bitrate as usize != self.ctx.bitrate) {
			self.set_bitrate(bitrate);
		}
		tracing::info!(
			"Encoding {}x{} at {} mHz from now on (was {}x{} at {} mHz).",
			next.width,
			next.height,
			next.fps_millihz,
			was.width,
			was.height,
			was.fps_millihz
		);
		self.shape = next;
		self.content_rate = ContentRate::new(next.fps_millihz, Instant::now());
		self.frame_interval = interval(next.fps_millihz);
		self.slow_game = SlowGame::new(self.frame_interval);
		self.numbers.new_encoder();
		self.recovery_due = false;
		Ok(())
	}

	/// Tell the encoder what a frame is, and what the stream says about it.
	///
	/// Both can change between frames (the render path, or HDR content starting and stopping), and
	/// the encoder only does work when they do. In an HDR stream, SDR frames are encoded as BT.709
	/// (or BT.601) and HDR frames as BT.2020+PQ, with dynamic VUI switching in the encoder. scRGB's and SDR's
	/// reference whites are pixelforge's per-source defaults (80 and 203 nits).
	fn follow_colors(
		&mut self,
		content: FrameColorSpace,
		format: RgbFormat,
		frame_size: (u32, u32),
		peak_nits: Option<f32>,
	) -> Result<(), String> {
		let ctx = &self.ctx;
		let (source, color) = match ctx.dynamic_range {
			VideoDynamicRange::Sdr => {
				let (_, color) = session_colors(ctx.dynamic_range, ctx.hdr_format, ctx.full_range, ctx.rec601);
				(sdr_source(content), color)
			},
			VideoDynamicRange::Hdr => {
				frame_colors(content, ctx.hdr_format, ctx.full_range, ctx.rec601, always_hdr(ctx))
			},
		};
		let was_hdr = is_hdr(&self.encoder);
		let mut rgb = self.pipeline.rgb_source(format, source, Some(frame_size));
		// An SDR stream's HDR frames are tone mapped from it. Nothing else needs it.
		rgb.peak_nits = peak_nits.filter(|_| ctx.dynamic_range == VideoDynamicRange::Sdr);
		self.encoder
			.reconfigure(Source::Rgb(rgb), color)
			.map_err(|e| format!("Failed to reconfigure the encoder for the frame: {e}"))?;
		if is_hdr(&self.encoder) != was_hdr {
			tracing::debug!(
				"Switched encoder to {color:?} for a {format:?} {source:?} frame (conversion {:?})",
				self.encoder.conversion()
			);
		}
		Ok(())
	}

	/// Forward a change of the HDR mode to the control stream: whether the frame is encoded as
	/// BT.2020+PQ or as SDR, and its metadata.
	fn report_hdr(&mut self, metadata: Option<HdrMetadata>) {
		let state = HdrModeState {
			enabled: is_hdr(&self.encoder),
			metadata: metadata.filter(|_| self.ctx.dynamic_range == VideoDynamicRange::Hdr),
		};
		if state == self.hdr_state {
			return;
		}
		match (state.enabled, state.metadata) {
			(true, Some(m)) => tracing::info!(
				"Content switched to HDR (BT.2020/PQ): maxCLL {} nits, maxFALL {} nits",
				m.max_cll,
				m.max_fall
			),
			(true, None) => tracing::info!("Content switched to HDR (BT.2020/PQ)"),
			(false, _) => tracing::info!(
				"Content switched to SDR ({})",
				if self.ctx.rec601 { "BT.601" } else { "BT.709" }
			),
		}
		self.hdr_state = state.clone();
		let _ = self.hdr_state_tx.send(state);
	}

	/// Measure a picture's light, for the HDR formats that tell the screen about it.
	fn measure_light(&mut self, import: &CachedImport, content: FrameColorSpace) {
		let Some(meter) = self.light_meter.as_mut() else {
			return;
		};
		let started = Instant::now();
		let (image, format, size) = import.image();
		let source = match content {
			FrameColorSpace::Srgb => LightSource::Srgb,
			FrameColorSpace::ScrgbLinear => LightSource::Scrgb,
			FrameColorSpace::Bt2020Pq => LightSource::Pq,
		};
		match meter.measure(image, format, size, source) {
			Ok(light) => {
				let _ = self.encoded.light.send(light);
			},
			Err(e) => {
				tracing::warn!("Failed to measure a picture, so this stream stops measuring: {e}");
				self.light_meter = None;
			},
		}
		tracing::trace!("Measured the picture in {:?}.", started.elapsed());
	}
}

/// Measures the pictures, for the HDR formats that tell the screen about each of them.
fn light_meter(ctx: &VideoStreamContext, context: &VideoContext) -> Option<LightMeter> {
	let kind = dynamic_hdr(ctx)?;
	match LightMeter::new(context.clone()) {
		Ok(meter) => {
			tracing::info!("Measuring each HDR picture for {kind:?}.");
			Some(meter)
		},
		Err(e) => {
			tracing::warn!("Cannot measure the light of the pictures ({e}); {kind:?} goes without.");
			None
		},
	}
}

/// The time between two frames at a rate in millihertz.
fn interval(fps_millihz: u32) -> Duration {
	Duration::from_secs_f64(1000.0 / f64::from(fps_millihz.max(1)))
}

#[cfg(test)]
mod tests {
	use super::FrameNumbers;

	#[test]
	fn client_frame_numbers_map_to_display_order() {
		let mut numbers = FrameNumbers {
			next: 100,
			..Default::default()
		};
		numbers.base = 100;
		assert_eq!(numbers.display_order(1), 100);
		assert_eq!(numbers.display_order(25), 124);
		assert_eq!(numbers.display_order(0), 100);
		// A new encoder starts at 0 with the client's frame 31.
		numbers.next = 130;
		numbers.new_encoder();
		assert_eq!(numbers.display_order(31), 0);
		assert_eq!(numbers.display_order(33), 2);
	}

	#[test]
	fn only_repeats_of_the_answered_loss_are_skipped() {
		let mut numbers = FrameNumbers {
			next: 20,
			..Default::default()
		};
		assert!(!numbers.is_answered(1, 2));
		// The loss from display order 10 is answered by the frame at 20.
		numbers.answer(10);
		assert!(numbers.is_answered(10, 10));
		assert!(numbers.is_answered(12, 19));
		// The answer itself was lost.
		assert!(!numbers.is_answered(12, 20));
		// Loss from before the answered one.
		assert!(!numbers.is_answered(8, 9));
	}
}
