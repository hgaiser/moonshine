//! The control messages of the protocol extensions (see [`crate::extensions`]): those a client
//! sends, which [`Extensions::handle`] takes, and those the host sends, as
//! [`FeedbackCommand::Extension`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use tokio::sync::mpsc;

use super::FeedbackCommand;
use super::clipboard::{CLIPBOARD_MESSAGE, ClipboardSync};
use super::cursor::{CURSOR_REQUEST_MESSAGE, CursorShapes, Message};
use super::display_caps::{DISPLAY_CAPS_MESSAGE, DisplayCaps};
use super::keyboard_layout::{self, KEYBOARD_LAYOUT_MESSAGE};
use super::phase_lock::{PHASE_REPORT_MESSAGE, PhaseLock, Report};
use super::text_field::{self, TEXT_FIELD_MESSAGE, TextFieldNotices};
use crate::clients::Permissions;
use crate::session::compositor::frame::HdrMetadata;
use crate::session::compositor::input::CompositorInput;
use crate::session::stream::control::screen_change::{self, SCREEN_CHANGE_MESSAGE};
use crate::session::stream::video::VideoStreamHandle;
use crate::session::stream::video::client_fec::{FEC_REPORT_MESSAGE, FecReport};
use crate::session::stream::video::congestion::{ArrivalReport, TRANSPORT_FEEDBACK_MESSAGE};
use crate::session::stream::video::host_timing::{self, HOST_TIMING_MESSAGE};
use crate::session::stream::video::http_bitrate::BitrateRequest;
use crate::session::stream::video::link_notice::{self, LINK_NOTICE_MESSAGE, LinkNotices};
use crate::session::stream::video::pipeline_rates::{self, PIPELINE_RATES_MESSAGE, RateReports};
use crate::session::stream::video::rate::{FRAME_RATES_MILLIHZ, RATE_CHANGE_MESSAGE, RateRequest, Status};
use crate::session::stream::video::rate_control::RateController;

/// Control message type of a change of the stream's size and frame rate.
pub const RECONFIGURE_MESSAGE: u16 = 0x5532;

/// A request for a new stream size and frame rate (0x5532).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reconfigure {
	pub width: u32,
	pub height: u32,
	pub fps_millihz: u32,
}

impl Reconfigure {
	/// The sizes a request may set, per side.
	const SIDES: std::ops::RangeInclusive<u32> = 256..=8192;

	/// Parses a request: version u8 (1), reserved u8, width u16, height u16, reserved u16,
	/// fps_millihz u32, little-endian. Sizes outside 256 to 8192, odd sizes and rates outside
	/// 10 to 500 fps are refused.
	pub fn parse(body: &[u8]) -> Option<Self> {
		if body.len() < 12 || body[0] != 1 {
			return None;
		}
		let side = |at: usize| u32::from(u16::from_le_bytes([body[at], body[at + 1]]));
		let request = Self {
			width: side(2),
			height: side(4),
			fps_millihz: u32::from_le_bytes(body[8..12].try_into().expect("four bytes")),
		};
		let valid_side = |value: u32| Self::SIDES.contains(&value) && value.is_multiple_of(2);
		(valid_side(request.width) && valid_side(request.height) && FRAME_RATES_MILLIHZ.contains(&request.fps_millihz))
			.then_some(request)
	}
}

/// Handles the extension messages of one client's control stream.
pub(crate) struct Extensions {
	/// Messages to the client.
	feedback_tx: mpsc::Sender<FeedbackCommand>,
	/// The stream's video, for rate changes.
	video: VideoStreamHandle,
	/// The compositor, whose output follows the stream's size and frame rate.
	compositor: CompositorInput,
	/// The stream's bitrate, FEC and audio repeats.
	rate: RateController,
	/// What the session's device may do ([`Permissions`] bits).
	permissions: Arc<AtomicU32>,
	clipboard: ClipboardSync,
	/// The server commands this stream's device may run.
	commands: crate::server_commands::Runner,
	cursor: CursorShapes,
	/// The frame timing, while the client's reports allow it.
	phase_lock: Option<PhaseLock>,
	/// The keymap follows the client's keyboard layout.
	keyboard_layout: bool,
	/// Reports of the pipeline's frame rates, while the client asks for them.
	rate_reports: Option<RateReports>,
	/// Link notices, while the client asks for them.
	link_notices: Option<LinkNotices>,
	/// Text field notices.
	text_fields: TextFieldNotices,
	/// The client's display, for an HDR session: the one of the launch, then the one each display
	/// luminance message (0x5531) gives.
	display: Option<DisplayState>,
}

/// The luminance of the display that shows an HDR session.
struct DisplayState {
	/// The display of the launch, which a client that leaves gives back.
	launch: Option<ferriscope::DisplayLuminance>,
	/// The display the apps and the stream's metadata follow now.
	current: Option<ferriscope::DisplayLuminance>,
}

impl Extensions {
	pub fn new(
		feedback_tx: mpsc::Sender<FeedbackCommand>,
		video: VideoStreamHandle,
		compositor: CompositorInput,
		permissions: Arc<AtomicU32>,
		hdr_display: Option<Option<ferriscope::DisplayLuminance>>,
		commands: Vec<crate::server_commands::ServerCommand>,
	) -> Self {
		let rate = RateController::new(video.rate_config(), std::time::Instant::now());
		Self {
			feedback_tx,
			video,
			compositor,
			rate,
			permissions,
			clipboard: ClipboardSync::new(),
			commands: crate::server_commands::Runner::new(commands),
			cursor: CursorShapes::new(),
			phase_lock: None,
			keyboard_layout: false,
			rate_reports: None,
			link_notices: None,
			text_fields: TextFieldNotices::new(),
			display: hdr_display.map(|launch| DisplayState {
				launch,
				current: launch,
			}),
		}
	}

	/// The HDR metadata of content that declares none: that of the client's display now.
	pub fn hdr_fallback(&self) -> HdrMetadata {
		HdrMetadata::fallback_for(self.display.as_ref().and_then(|display| display.current))
	}

	/// The client's display changed (0x5531): the apps and the stream's metadata follow it.
	fn display_caps(&mut self, body: &[u8]) {
		let Some(caps) = DisplayCaps::parse(body) else {
			tracing::debug!("Ignoring an invalid display luminance of {} bytes.", body.len());
			return;
		};
		let Some(display) = self.display.as_ref() else {
			tracing::debug!("Ignoring the client's display luminance in an SDR session: {caps:?}");
			return;
		};
		let Some(calibration) = caps.calibration() else {
			tracing::debug!("The client's display gives no luminance, the session keeps its own: {caps:?}");
			return;
		};
		let luminance = Some(calibration.display_luminance());
		if display.current == luminance {
			return;
		}
		tracing::info!(
			"The client's display changed: peak {} nits, full frame {} nits, black {} millinits.",
			calibration.peak_nits,
			calibration.max_fall_nits,
			calibration.min_millinits
		);
		self.set_display(luminance);
	}

	fn set_display(&mut self, luminance: Option<ferriscope::DisplayLuminance>) {
		if let Some(display) = self.display.as_mut() {
			display.current = luminance;
		}
		self.compositor
			.send(ferriscope::InputEvent::DisplayLuminance(luminance));
		self.video.set_display_luminance(luminance);
	}

	fn allows(&self, bit: u32) -> bool {
		self.permissions.load(Ordering::Relaxed) & bit != 0
	}

	/// An app copied: the message that gives it to the client, if the client takes it.
	pub fn copied(&mut self, copy: &ferriscope::ClipboardData) -> Option<FeedbackCommand> {
		let may_read = self.allows(Permissions::CLIPBOARD_READ);
		let body = self.clipboard.copied(copy, may_read)?;
		tracing::debug!(
			"Sending an app's copy of {} bytes of {}.",
			copy.data.len(),
			copy.mime_type
		);
		Some(FeedbackCommand::Extension {
			kind: CLIPBOARD_MESSAGE,
			body,
		})
	}

	/// Whether the client draws the cursor.
	pub fn cursor_active(&self) -> bool {
		self.cursor.active()
	}

	/// A change of the cursor: the messages for the client, if it draws the cursor.
	pub fn cursor(&mut self, update: &ferriscope::CursorUpdate) -> Vec<Message> {
		self.cursor.update(update, self.compositor.size())
	}

	/// The client is gone: the cursor goes back into the video.
	pub fn client_left(&mut self) {
		if self.cursor.active() {
			self.cursor = CursorShapes::new();
			self.compositor.set_cursor_separate(false);
		}
		if self.phase_lock.take().is_some() {
			self.compositor.set_pacing(ferriscope::FramePacing::default());
		}
		self.rate_reports = None;
		self.link_notices = None;
		self.video.timing().request(host_timing::Request::default());
		if self.text_fields.on() {
			self.text_fields.set(false);
			self.compositor.set_text_field_reports(false);
		}
		// The next client starts from its launch: its own path, clock and bitrate requests.
		self.rate = RateController::new(self.video.rate_config(), std::time::Instant::now());
		self.video.apply_plan(&self.rate.plan());
		// The next client starts from the display of the launch.
		if let Some(display) = self.display.as_ref()
			&& display.current != display.launch
		{
			self.set_display(display.launch);
		}
		if std::mem::take(&mut self.keyboard_layout) {
			self.compositor.send(ferriscope::InputEvent::KeyboardLayout {
				layout: String::new(),
				variant: String::new(),
			});
		}
	}

	/// A request for the pipeline's frame rates.
	fn pipeline_rates(&mut self, body: &[u8]) {
		match pipeline_rates::parse_request(body) {
			Ok(Some(interval)) => {
				tracing::debug!("Client asks for the pipeline's frame rates every {interval:?}.");
				let now = std::time::Instant::now();
				self.rate_reports = Some(RateReports::new(interval, self.video.counters(), now));
			},
			Ok(None) => self.rate_reports = None,
			Err(()) => tracing::debug!("Ignoring an invalid pipeline rates request of {} bytes.", body.len()),
		}
	}

	/// A report of the client's FEC results: under `auto`, the share of video FEC follows.
	fn fec_report(&mut self, body: &[u8]) {
		let Some(report) = FecReport::parse(body) else {
			tracing::debug!("Ignoring an invalid FEC report of {} bytes.", body.len());
			return;
		};
		tracing::trace!("FEC report: {report:?}");
		if let Some(plan) = self.rate.fec_report(&report, std::time::Instant::now()) {
			self.video.apply_plan(&plan);
		}
	}

	/// A request for text field notices (0x553B), for a device that may type.
	fn text_field_request(&mut self, body: &[u8]) {
		match text_field::parse_request(body) {
			Some(true) if self.allows(Permissions::KEYBOARD) => {
				if !self.text_fields.on() {
					tracing::debug!("Client asks for text field notices.");
					self.text_fields.set(true);
					self.compositor.set_text_field_reports(true);
				}
			},
			Some(_) => {
				if self.text_fields.on() {
					self.text_fields.set(false);
					self.compositor.set_text_field_reports(false);
				}
			},
			None => tracing::debug!("Ignoring an invalid text field request of {} bytes.", body.len()),
		}
	}

	/// Whether the client wants notices about text fields.
	pub fn wants_text_fields(&self) -> bool {
		self.text_fields.on()
	}

	/// A change of the apps' focused text field: its notice, if the client asked for them.
	pub fn text_field(&mut self, change: &ferriscope::TextFieldChange) -> Option<FeedbackCommand> {
		let body = self.text_fields.notice(change)?;
		tracing::debug!("Sending text field notice {change:?}.");
		Some(FeedbackCommand::Extension {
			kind: TEXT_FIELD_MESSAGE,
			body: body.to_vec(),
		})
	}

	/// A request for link notices (0x5538).
	fn link_notice_request(&mut self, body: &[u8]) {
		match link_notice::parse_request(body) {
			Some(true) if self.video.rate_config().adaptive => {
				tracing::debug!("Client asks for link notices.");
				self.link_notices.get_or_insert_with(LinkNotices::new);
			},
			Some(_) => self.link_notices = None,
			None => tracing::debug!("Ignoring an invalid link notice request of {} bytes.", body.len()),
		}
	}

	/// A message that is due now: a link notice, the pictures' times, or the pipeline's frame rates.
	pub fn due(&mut self, now: std::time::Instant) -> Option<FeedbackCommand> {
		if let Some(notices) = self.link_notices.as_mut() {
			let notice = self.rate.link_notice();
			if let Some(body) = notices.poll(notice, now) {
				tracing::debug!("Sending link notice {notice:?}.");
				return Some(FeedbackCommand::Extension {
					kind: LINK_NOTICE_MESSAGE,
					body: body.to_vec(),
				});
			}
		}
		if let Some(report) = self
			.rate_reports
			.as_mut()
			.and_then(|reports| reports.poll(self.video.counters(), now))
		{
			return Some(FeedbackCommand::Extension {
				kind: PIPELINE_RATES_MESSAGE,
				body: report.to_vec(),
			});
		}
		let body = self.video.timing().report(now)?;
		Some(FeedbackCommand::Extension {
			kind: HOST_TIMING_MESSAGE,
			body,
		})
	}

	/// The client's keyboard layout: the keymap follows it.
	fn keyboard_layout(&mut self, body: &[u8]) {
		if !self.allows(Permissions::KEYBOARD) {
			return;
		}
		let Some(layout) = keyboard_layout::parse(body) else {
			tracing::debug!(
				"Ignoring a keyboard layout this host does not know ({} bytes).",
				body.len()
			);
			return;
		};
		tracing::info!(
			"The client types with keyboard layout '{}' (variant '{}').",
			layout.layout,
			layout.variant
		);
		self.keyboard_layout = true;
		self.compositor.send(ferriscope::InputEvent::KeyboardLayout {
			layout: layout.layout,
			variant: layout.variant,
		});
	}

	/// A slack report: the apps' frames are timed to the client's display.
	fn phase(&mut self, body: &[u8]) {
		if Report::is_release(body) {
			if self.phase_lock.take().is_some() {
				tracing::debug!("The client released the phase lock; frames follow the host's clock again.");
				self.compositor.set_pacing(ferriscope::FramePacing::default());
			}
			return;
		}
		let Some(report) = Report::parse(body) else {
			tracing::debug!("Ignoring an invalid phase report of {} bytes.", body.len());
			return;
		};
		let rate_millihz = self.compositor.rate_millihz();
		let lock = self.phase_lock.get_or_insert_with(PhaseLock::new);
		match lock.update(&report, rate_millihz) {
			Some(pacing) => {
				tracing::trace!("Phase report {report:?} gives {pacing:?}.");
				self.compositor.set_pacing(pacing);
			},
			None => {
				tracing::debug!(
					"The client's refresh period of {} ns does not fit {rate_millihz} mHz; frames are not phase locked.",
					report.period_ns
				);
				self.phase_lock = None;
				self.compositor.set_pacing(ferriscope::FramePacing::default());
			},
		}
	}

	/// Handles a message of type `kind` with the bytes after its type and length.
	pub fn handle(&mut self, kind: u16, body: &[u8]) {
		match kind {
			RATE_CHANGE_MESSAGE => self.change_rate(body),
			RECONFIGURE_MESSAGE => self.reconfigure(body),
			TRANSPORT_FEEDBACK_MESSAGE => self.arrivals(body),
			CLIPBOARD_MESSAGE => {
				let may_set = self.allows(Permissions::CLIPBOARD_SET);
				if let Some(data) = self.clipboard.received(body, may_set) {
					self.compositor.set_clipboard(data);
				}
			},
			crate::server_commands::MESSAGE => {
				let allowed = self.allows(Permissions::SERVER_COMMAND);
				self.commands.run(body, allowed);
			},
			PHASE_REPORT_MESSAGE => self.phase(body),
			KEYBOARD_LAYOUT_MESSAGE => self.keyboard_layout(body),
			PIPELINE_RATES_MESSAGE => self.pipeline_rates(body),
			HOST_TIMING_MESSAGE => match host_timing::Request::parse(body) {
				Some(request) => {
					tracing::debug!("Client asks for the pictures' times: {request:?}");
					self.video.timing().request(request);
				},
				None => tracing::debug!("Ignoring an invalid timing request of {} bytes.", body.len()),
			},
			FEC_REPORT_MESSAGE => self.fec_report(body),
			LINK_NOTICE_MESSAGE => self.link_notice_request(body),
			TEXT_FIELD_MESSAGE => self.text_field_request(body),
			DISPLAY_CAPS_MESSAGE => self.display_caps(body),
			SCREEN_CHANGE_MESSAGE => {
				if let Some(answer) = screen_change::answer(body, Some(self.compositor.size())) {
					tracing::debug!("The client changed its screen: {body:?} -> {answer:?}");
					let _ = self.feedback_tx.try_send(FeedbackCommand::Extension {
						kind: SCREEN_CHANGE_MESSAGE,
						body: answer.to_vec(),
					});
				}
			},
			CURSOR_REQUEST_MESSAGE => match self.cursor.requested(body) {
				Some(separate) => {
					tracing::debug!("Client asks for the cursor apart from the video: {separate}.");
					self.compositor.set_cursor_separate(separate);
				},
				None => tracing::debug!("Ignoring an invalid cursor request of {} bytes.", body.len()),
			},
			_ => tracing::trace!("Ignoring control message 0x{kind:04x} of {} bytes.", body.len()),
		}
	}

	/// A report of when video packets arrived: the bitrate follows what the path takes.
	fn arrivals(&mut self, body: &[u8]) {
		let Some(report) = ArrivalReport::parse(body) else {
			tracing::debug!("Ignoring a malformed arrival report of {} bytes.", body.len());
			return;
		};
		let now = std::time::Instant::now();
		if let Some(plan) = self.rate.arrivals(&report, self.video.send_log(), now) {
			self.video.apply_plan(&plan);
		}
	}

	/// A request for a new size and frame rate: the compositor's output changes to it, and the
	/// encoder follows with the first frame of the new size, a key frame.
	fn reconfigure(&self, body: &[u8]) {
		let Some(request) = Reconfigure::parse(body) else {
			tracing::debug!("Ignoring an invalid reconfigure of {} bytes.", body.len());
			return;
		};
		tracing::info!(
			"Client asks for {}x{} at {} mHz.",
			request.width,
			request.height,
			request.fps_millihz
		);
		self.video.reshape(request.width, request.height, request.fps_millihz);
		self.compositor
			.set_mode(request.width, request.height, request.fps_millihz);
	}

	/// A request to change the bitrate or frame rate. The encode loop applies it between frames;
	/// its answer goes back to the client then.
	fn change_rate(&mut self, body: &[u8]) {
		let Some(request) = RateRequest::parse(body) else {
			tracing::debug!("Ignoring a malformed rate change of {} bytes.", body.len());
			return;
		};
		tracing::debug!("Client asks for a rate change: {request:?}");
		// Only a bitrate makes the client steer; a query or a frame rate does not.
		let bitrate = (request.bitrate_kbps != 0).then(|| {
			self.rate
				.client_bitrate(request.bitrate_kbps, std::time::Instant::now())
		});
		let answer = self.video.change_rate(request, bitrate, self.rate.stream_kbps());
		let feedback_tx = self.feedback_tx.clone();
		let compositor = self.compositor.clone();
		tokio::spawn(async move {
			if let Ok(result) = answer.await {
				if request.fps_millihz != 0 && result.rate.status == Status::Applied {
					let (width, height) = compositor.size();
					compositor.set_mode(width, height, result.fps_millihz);
				}
				let _ = feedback_tx
					.send(FeedbackCommand::Extension {
						kind: RATE_CHANGE_MESSAGE,
						body: result.encode(request.serial),
					})
					.await;
			}
		});
	}

	/// A bitrate from `GET /bitrate`: set as a 0x553C bitrate is, and the bitrate set goes back.
	pub fn http_bitrate(&mut self, request: BitrateRequest) {
		tracing::debug!("Client asks for {} kb/s over HTTP.", request.kbps);
		let bitrate = self.rate.client_bitrate(request.kbps, std::time::Instant::now());
		let rate_request = RateRequest {
			serial: 0,
			bitrate_kbps: request.kbps,
			fps_millihz: 0,
		};
		let answer = self
			.video
			.change_rate(rate_request, Some(bitrate), self.rate.stream_kbps());
		tokio::spawn(async move {
			if let Ok(result) = answer.await {
				let _ = request.reply.send(result.bitrate_kbps);
			}
		});
	}

	/// The bitrate of the launch and the one the stream runs at, in the client's kb/s.
	pub fn bitrates(&self) -> (u32, u32) {
		(self.rate.launch_kbps(), self.rate.stream_kbps())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn reconfigure(width: u16, height: u16, fps_millihz: u32) -> Vec<u8> {
		let mut body = vec![1, 0];
		body.extend(width.to_le_bytes());
		body.extend(height.to_le_bytes());
		body.extend([0, 0]);
		body.extend(fps_millihz.to_le_bytes());
		body
	}

	#[test]
	fn a_reconfigure_parses() {
		assert_eq!(
			Reconfigure::parse(&reconfigure(1920, 1080, 59_940)),
			Some(Reconfigure {
				width: 1920,
				height: 1080,
				fps_millihz: 59_940
			})
		);
	}

	#[test]
	fn an_unusable_reconfigure_is_refused() {
		assert_eq!(Reconfigure::parse(&reconfigure(1921, 1080, 60_000)), None);
		assert_eq!(Reconfigure::parse(&reconfigure(128, 1080, 60_000)), None);
		assert_eq!(Reconfigure::parse(&reconfigure(1920, 1080, 5_000)), None);
		assert_eq!(Reconfigure::parse(&reconfigure(1920, 1080, 60_000)[..11]), None);
	}
}
