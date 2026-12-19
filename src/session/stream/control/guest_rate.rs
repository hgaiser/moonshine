//! A guest's own bitrate: its rate changes (0x553C) and `GET /bitrate`, its arrival reports and
//! its FEC reports drive its own encoder, as the owner's drive the owner's.
//!
//! The frame rate is the capture's, which every client shares, so a guest cannot change it: that
//! part of its request is refused.

use tokio::sync::mpsc;

use super::FeedbackCommand;
use crate::session::stream::video::VideoStreamHandle;
use crate::session::stream::video::client_fec::{FEC_REPORT_MESSAGE, FecReport};
use crate::session::stream::video::congestion::{ArrivalReport, TRANSPORT_FEEDBACK_MESSAGE};
use crate::session::stream::video::http_bitrate::BitrateRequest;
use crate::session::stream::video::rate::{Outcome, RATE_CHANGE_MESSAGE, RateRequest, Reason, Status};
use crate::session::stream::video::rate_control::RateController;

pub(crate) struct GuestRate {
	rate: RateController,
	video: VideoStreamHandle,
	/// Where the answers to its rate changes go.
	feedback_tx: mpsc::Sender<FeedbackCommand>,
	/// Its bitrates asked for over HTTP.
	http_requests: Option<mpsc::UnboundedReceiver<BitrateRequest>>,
}

impl GuestRate {
	pub(crate) fn new(video: VideoStreamHandle, feedback_tx: mpsc::Sender<FeedbackCommand>) -> Self {
		let http_requests = video.http_bitrate().take_requests();
		Self {
			rate: RateController::new(video.rate_config(), std::time::Instant::now()),
			video,
			feedback_tx,
			http_requests,
		}
	}

	/// Handle a message of type `kind` from the guest. False when it is not about the rate.
	pub(crate) fn handle(&mut self, kind: u16, body: &[u8]) -> bool {
		let now = std::time::Instant::now();
		match kind {
			RATE_CHANGE_MESSAGE => self.change_rate(body),
			TRANSPORT_FEEDBACK_MESSAGE => {
				if let Some(report) = ArrivalReport::parse(body)
					&& let Some(plan) = self.rate.arrivals(&report, self.video.send_log(), now)
				{
					self.video.apply_plan(&plan);
				}
			},
			FEC_REPORT_MESSAGE => {
				if let Some(report) = FecReport::parse(body)
					&& let Some(plan) = self.rate.fec_report(&report, now)
				{
					self.video.apply_plan(&plan);
				}
			},
			_ => return false,
		}
		true
	}

	/// A rate change: the bitrate is set as the owner's is; a frame rate is refused.
	fn change_rate(&mut self, body: &[u8]) {
		let Some(request) = RateRequest::parse(body) else {
			return;
		};
		let refuse_rate = request.fps_millihz != 0;
		let request = RateRequest {
			fps_millihz: 0,
			..request
		};
		let bitrate = (request.bitrate_kbps != 0).then(|| {
			self.rate
				.client_bitrate(request.bitrate_kbps, std::time::Instant::now())
		});
		let answer = self.video.change_rate(request, bitrate, self.rate.stream_kbps());
		let feedback_tx = self.feedback_tx.clone();
		tokio::spawn(async move {
			if let Ok(mut result) = answer.await {
				if refuse_rate {
					result.rate = Outcome::new(Status::Refused, Reason::HostLimit);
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

	/// Take the bitrates asked for over HTTP, and show the stream's for `/serverinfo`.
	pub(crate) fn poll_http(&mut self) {
		if let Some(requests) = self.http_requests.as_mut() {
			while let Ok(request) = requests.try_recv() {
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
		}
		self.video
			.http_bitrate()
			.set(self.rate.launch_kbps(), self.rate.stream_kbps());
	}
}
