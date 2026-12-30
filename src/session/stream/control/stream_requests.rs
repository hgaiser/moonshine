//! What a client asks of its own stream: its bitrate and frame rate (0x553C and `GET /bitrate`),
//! its arrival and FEC reports, and the reports it wants back about the pictures and the link.
//!
//! The owner's device and every guest have their own, which drives their own encoder. The frame
//! rate is the capture's, which every client shares, so only the owner may change it.

use std::time::Instant;

use tokio::sync::mpsc;

use super::FeedbackCommand;
use crate::session::compositor::input::CompositorInput;
use crate::session::stream::video::VideoStreamHandle;
use crate::session::stream::video::client_fec::{FEC_REPORT_MESSAGE, FecReport};
use crate::session::stream::video::congestion::{ArrivalReport, TRANSPORT_FEEDBACK_MESSAGE};
use crate::session::stream::video::host_timing::{self, CLOCK_SYNC_MESSAGE, HOST_TIMING_MESSAGE};
use crate::session::stream::video::http_bitrate::BitrateRequest;
use crate::session::stream::video::link_notice::{self, LINK_NOTICE_MESSAGE, LinkNotices};
use crate::session::stream::video::loss_pace::{FEC_STATUS_MESSAGE, LossPace};
use crate::session::stream::video::pipeline_rates::{self, PIPELINE_RATES_MESSAGE, RateReports};
use crate::session::stream::video::rate::{Outcome, RATE_CHANGE_MESSAGE, RateRequest, Reason, Status};
use crate::session::stream::video::rate_control::RateController;

pub(crate) struct StreamRequests {
	video: VideoStreamHandle,
	/// Messages to the client.
	feedback_tx: mpsc::Sender<FeedbackCommand>,
	/// The compositor, whose frame rate follows the owner's requests. `None` for a guest.
	compositor: Option<CompositorInput>,
	/// The stream's bitrate, FEC and audio repeats.
	rate: RateController,
	/// Slows the packets down after lost frames.
	loss_pace: LossPace,
	/// Bitrates asked for over HTTP.
	http_requests: Option<mpsc::UnboundedReceiver<BitrateRequest>>,
	/// Reports of the pipeline's frame rates, while the client asks for them.
	rate_reports: Option<RateReports>,
	/// Link notices, while the client asks for them.
	link_notices: Option<LinkNotices>,
}

impl StreamRequests {
	pub(crate) fn new(
		video: VideoStreamHandle,
		feedback_tx: mpsc::Sender<FeedbackCommand>,
		compositor: Option<CompositorInput>,
	) -> Self {
		Self {
			rate: RateController::new(video.rate_config(), Instant::now()),
			loss_pace: LossPace::default(),
			http_requests: video.http_bitrate().take_requests(),
			video,
			feedback_tx,
			compositor,
			rate_reports: None,
			link_notices: None,
		}
	}

	/// The client is gone: the next one starts from its launch, with its own path, clock and
	/// requests.
	pub(crate) fn reset(&mut self) {
		self.rate_reports = None;
		self.link_notices = None;
		self.loss_pace = LossPace::default();
		self.video.set_loss_pace(None);
		self.video.reset_least_pace();
		self.video.timing().request(host_timing::Request::default());
		self.rate = RateController::new(self.video.rate_config(), Instant::now());
		self.video.apply_plan(&self.rate.plan());
	}

	/// Handle a message of type `kind`. False when it is not about the client's stream.
	pub(crate) fn handle(&mut self, kind: u16, body: &[u8]) -> bool {
		let now = Instant::now();
		let valid = match kind {
			RATE_CHANGE_MESSAGE => self.change_rate(body),
			// The bitrate follows what the path takes.
			TRANSPORT_FEEDBACK_MESSAGE => ArrivalReport::parse(body).map(|report| {
				if let Some(plan) = self.rate.arrivals(&report, self.video.send_log(), now) {
					self.video.apply_plan(&plan);
				}
			}),
			// Under `auto`, the share of video FEC follows.
			FEC_REPORT_MESSAGE => FecReport::parse(body).map(|report| {
				tracing::trace!("FEC report: {report:?}");
				if let Some(plan) = self.rate.fec_report(&report, now) {
					self.video.apply_plan(&plan);
				}
			}),
			FEC_STATUS_MESSAGE => self.loss_pace.report(body, now),
			PIPELINE_RATES_MESSAGE => pipeline_rates::parse_request(body).ok().map(|interval| {
				tracing::debug!("Client asks for the pipeline's frame rates: {interval:?}.");
				self.rate_reports = interval.map(|interval| RateReports::new(interval, self.video.counters(), now));
			}),
			HOST_TIMING_MESSAGE => host_timing::Request::parse(body).map(|request| {
				tracing::debug!("Client asks for the pictures' times: {request:?}");
				self.video.timing().request(request);
			}),
			CLOCK_SYNC_MESSAGE => self.video.timing().clock_reply(body, now).map(|body| {
				let _ = self.feedback_tx.try_send(FeedbackCommand::Extension { kind, body });
			}),
			LINK_NOTICE_MESSAGE => link_notice::parse_request(body).map(|wanted| {
				if wanted && self.video.rate_config().adaptive {
					tracing::debug!("Client asks for link notices.");
					self.link_notices.get_or_insert_with(LinkNotices::new);
				} else {
					self.link_notices = None;
				}
			}),
			_ => return false,
		};
		if valid.is_none() {
			tracing::debug!("Ignoring an invalid message 0x{kind:04x} of {} bytes.", body.len());
		}
		true
	}

	/// A request to change the bitrate or frame rate. The encode loop applies it between frames;
	/// its answer goes back to the client then.
	fn change_rate(&mut self, body: &[u8]) -> Option<()> {
		let mut request = RateRequest::parse(body)?;
		tracing::debug!("Client asks for a rate change: {request:?}");
		let refuse_rate = self.compositor.is_none() && request.fps_millihz != 0;
		if refuse_rate {
			request.fps_millihz = 0;
		}
		// Only a bitrate makes the client steer; a query or a frame rate does not.
		let bitrate =
			(request.bitrate_kbps != 0).then(|| self.rate.client_bitrate(request.bitrate_kbps, Instant::now()));
		let answer = self.video.change_rate(request, bitrate, self.rate.stream_kbps());
		let feedback_tx = self.feedback_tx.clone();
		let compositor = self.compositor.clone();
		tokio::spawn(async move {
			let Ok(mut result) = answer.await else {
				return;
			};
			if refuse_rate {
				result.rate = Outcome::new(Status::Refused, Reason::HostLimit);
			}
			if let Some(compositor) = compositor
				&& request.fps_millihz != 0
				&& result.rate.status == Status::Applied
			{
				let (width, height) = compositor.size();
				compositor.set_mode(width, height, result.fps_millihz);
			}
			let _ = feedback_tx
				.send(FeedbackCommand::Extension {
					kind: RATE_CHANGE_MESSAGE,
					body: result.encode(request.serial),
				})
				.await;
		});
		Some(())
	}

	/// Take the bitrates asked for over HTTP, and show the stream's for `/serverinfo`.
	pub(crate) fn poll_http(&mut self) {
		while let Some(request) = self
			.http_requests
			.as_mut()
			.and_then(|requests| requests.try_recv().ok())
		{
			tracing::debug!("Client asks for {} kb/s over HTTP.", request.kbps);
			let bitrate = self.rate.client_bitrate(request.kbps, Instant::now());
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
		self.video
			.http_bitrate()
			.set(self.rate.launch_kbps(), self.rate.stream_kbps());
	}

	/// Send the messages that are due now: a link notice, the pipeline's frame rates, and the
	/// pictures' times. Also update the pace after lost frames.
	pub(crate) fn poll(&mut self, now: Instant) {
		let pace = self.loss_pace.pace(self.rate.stream_kbps(), now);
		self.video.set_loss_pace(pace);
		let notice = self.link_notices.as_mut().and_then(|notices| {
			let notice = self.rate.link_notice();
			let body = notices.poll(notice, now)?;
			tracing::debug!("Sending link notice {notice:?}.");
			Some((LINK_NOTICE_MESSAGE, body.to_vec()))
		});
		let rates = (self.rate_reports.as_mut())
			.and_then(|reports| reports.poll(self.video.counters(), now))
			.map(|report| (PIPELINE_RATES_MESSAGE, report.to_vec()));
		let timing = self.video.timing().report(now).map(|body| (HOST_TIMING_MESSAGE, body));
		for (kind, body) in [notice, rates, timing].into_iter().flatten() {
			let _ = self.feedback_tx.try_send(FeedbackCommand::Extension { kind, body });
		}
	}
}
