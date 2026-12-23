//! Control message 0x554A: the stream's client asks for clips and recordings, and the host
//! answers with the DVR's state and each clip's result.
//!
//! A frame, little-endian: version u8 (1), kind u8, flags u16 (0), request id u32 (0 for a state
//! the host sends on its own), then the kind's body. A request (kind 1): op u8 (1 query, 2 save a
//! clip, 3 start a recording, 4 stop it), seconds u16 (0: the whole buffer). A state (kind 2):
//! state u8, reason u8, buffered seconds u16, buffer seconds u16, recording seconds u32, quota
//! used u64, quota u64. A clip's result (kind 3): outcome u8 (0 saved, 1 refused, 2 failed),
//! reason u8, seconds u16, bytes u64, id length u16, id.

use std::sync::Arc;

use tokio::sync::{mpsc, watch};

use super::{Clip, Dvr, Reason, Status};
use crate::session::stream::control::FeedbackCommand;

/// The message type, both ways.
pub const MESSAGE: u16 = 0x554A;
/// The version of the frame, and of `StreamDvrVersion` in serverinfo.
pub const VERSION: u8 = 1;

const KIND_REQUEST: u8 = 1;
const KIND_STATE: u8 = 2;
const KIND_CLIP: u8 = 3;

/// What the client asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
	Query,
	SaveClip,
	StartRecord,
	StopRecord,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
	pub id: u32,
	pub op: Op,
	/// 0: the whole buffer.
	pub seconds: u16,
}

impl Request {
	pub fn parse(body: &[u8]) -> Option<Self> {
		if body.len() < 11 || body[0] != VERSION || body[1] != KIND_REQUEST {
			return None;
		}
		let op = match body[8] {
			1 => Op::Query,
			2 => Op::SaveClip,
			3 => Op::StartRecord,
			4 => Op::StopRecord,
			_ => return None,
		};
		Some(Self {
			id: u32::from_le_bytes(body[4..8].try_into().ok()?),
			op,
			seconds: u16::from_le_bytes([body[9], body[10]]),
		})
	}
}

fn header(kind: u8, id: u32) -> Vec<u8> {
	let mut out = vec![VERSION, kind, 0, 0];
	out.extend_from_slice(&id.to_le_bytes());
	out
}

/// The state, as an answer to request `id` (0: on its own).
pub fn state(id: u32, status: &Status) -> Vec<u8> {
	let mut out = header(KIND_STATE, id);
	out.push(status.state as u8);
	out.push(status.reason as u8);
	out.extend_from_slice(&(status.ring_buffered_secs.min(u32::from(u16::MAX)) as u16).to_le_bytes());
	out.extend_from_slice(&(status.ring_capacity_secs.min(u32::from(u16::MAX)) as u16).to_le_bytes());
	out.extend_from_slice(&status.recording_elapsed_secs.to_le_bytes());
	out.extend_from_slice(&status.quota_used_bytes.to_le_bytes());
	out.extend_from_slice(&status.quota_limit_bytes.to_le_bytes());
	out
}

/// A clip's result, as an answer to request `id`. `failed`: it was written in part.
pub fn clip(id: u32, result: &Result<Clip, Reason>) -> Vec<u8> {
	let mut out = header(KIND_CLIP, id);
	match result {
		Ok(clip) => {
			out.push(0);
			out.push(Reason::None as u8);
			out.extend_from_slice(&((clip.duration_ms / 1000).min(u64::from(u16::MAX)) as u16).to_le_bytes());
			out.extend_from_slice(&clip.size_bytes.to_le_bytes());
			let clip_id = &clip.id.as_bytes()[..clip.id.len().min(64)];
			out.extend_from_slice(&(clip_id.len() as u16).to_le_bytes());
			out.extend_from_slice(clip_id);
		},
		Err(reason) => {
			let refused = !matches!(reason, Reason::IoError | Reason::DiskFull | Reason::PermissionDenied);
			out.push(if refused { 1 } else { 2 });
			out.push(*reason as u8);
			out.extend_from_slice(&0u16.to_le_bytes());
			out.extend_from_slice(&0u64.to_le_bytes());
			out.extend_from_slice(&0u16.to_le_bytes());
		},
	}
	out
}

/// The DVR's messages with the client of one stream.
pub(crate) struct DvrMessages {
	dvr: Arc<Dvr>,
	changes: watch::Receiver<u64>,
	answers: mpsc::Sender<FeedbackCommand>,
}

impl DvrMessages {
	pub fn new(dvr: Arc<Dvr>, answers: mpsc::Sender<FeedbackCommand>) -> Self {
		Self {
			changes: dvr.subscribe(),
			dvr,
			answers,
		}
	}

	/// The DVR's state, when it changed (a clip or recording from here or from the native API).
	pub fn poll(&mut self) -> Option<Vec<u8>> {
		if !self.changes.has_changed().unwrap_or(false) {
			return None;
		}
		self.changes.borrow_and_update();
		Some(state(0, &self.dvr.status()))
	}

	/// Do what the client asks for. A clip takes a while, so the answer comes from its own task.
	pub fn handle(&self, body: &[u8]) {
		let Some(request) = Request::parse(body) else {
			return;
		};
		let (dvr, answers) = (self.dvr.clone(), self.answers.clone());
		tokio::spawn(async move {
			let body = match request.op {
				Op::Query => state(request.id, &dvr.status()),
				Op::StartRecord => match dvr.start_recording() {
					Ok(()) => state(request.id, &dvr.status()),
					Err(reason) => clip(request.id, &Err(reason)),
				},
				Op::SaveClip => {
					let seconds = (request.seconds > 0).then_some(u32::from(request.seconds));
					clip(request.id, &dvr.save_clip(seconds).await)
				},
				Op::StopRecord => clip(request.id, &dvr.stop_recording().await),
			};
			let _ = answers.send(FeedbackCommand::Extension { kind: MESSAGE, body }).await;
		});
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::dvr::State;

	#[test]
	fn frames_have_their_layout() {
		let request = [1, 1, 0, 0, 7, 0, 0, 0, 2, 15, 0];
		assert_eq!(
			Request::parse(&request),
			Some(Request {
				id: 7,
				op: Op::SaveClip,
				seconds: 15
			})
		);
		assert_eq!(Request::parse(&request[..10]), None);
		assert_eq!(Request::parse(&[1, 1, 0, 0, 7, 0, 0, 0, 9, 0, 0]), None);
		let status = Status {
			state: State::Armed,
			reason: Reason::None,
			ring_buffered_secs: 12,
			ring_capacity_secs: 30,
			recording: false,
			recording_elapsed_secs: 0,
			quota_used_bytes: 5,
			quota_limit_bytes: 6,
			clips_dir_available: true,
			container: "mp4",
			settings_note: String::new(),
		};
		let frame = state(7, &status);
		assert_eq!(frame.len(), 8 + 26);
		assert_eq!(&frame[8..14], &[1, 0, 12, 0, 30, 0]);
		let refused = clip(3, &Err(Reason::NoKeyframeYet));
		assert_eq!(&refused[8..10], &[1, 5]);
		assert_eq!(refused.len(), 8 + 14);
	}
}
