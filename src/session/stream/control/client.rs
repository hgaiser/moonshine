//! One client of the control stream: the owner's device, or a guest's.
//!
//! Both have their own keys, message numbers, streams, input and feedback, and [`Client`] handles
//! these the same way for both. What only the owner may ask for (the session's size, clipboard,
//! commands and so on) is in [`super::extension`].

use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Instant;

use tokio::sync::{mpsc, watch};
use tokio_enet::{Host, Packet, PacketMode, PeerId, PeerState, Throttle};

use super::guests::{GuestLink, GuestMedia};
use super::input::{InputHandler, pad_sound};
use super::repeat_input::{INPUT_REPEAT_MESSAGE, RepeatInput};
use super::stream_requests::StreamRequests;
use super::{ControlMessage, FeedbackCommand, build_hdr_mode_payload, build_termination_payload, encode_control};
use crate::session::SessionKeysReceiver;
use crate::session::compositor::frame::{HdrMetadata, HdrModeState};
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::StartSignal;
use crate::session::stream::video::VideoStreamHandle;

/// Graceful end of the stream (`NVST_DISCONN_SERVER_TERMINATED_CLOSED`), which clients show
/// without an error.
const TERMINATED: u32 = 0x80030023;

/// An end that clients show as "Something went wrong on your host PC when starting the stream"
/// (`NVST_DISCONN_SERVER_VFP_PROTECTED_CONTENT`): the only code with a message that fits.
const START_FAILED: u32 = 0x800e9302;

pub(crate) struct Client {
	/// The client, for the log.
	name: String,
	/// The client's ENet peer, while it is connected.
	pub peer: Option<PeerId>,
	pub keys_rx: SessionKeysReceiver,
	/// The sequence number of the next message to the client.
	sequence_number: u32,
	pub video: VideoStreamHandle,
	audio_start: StartSignal,
	media: GuestMedia,
	/// Whether the client started its streams.
	started: bool,
	/// Its stream's HDR mode and metadata, in an HDR session.
	hdr_mode: Option<watch::Receiver<HdrModeState>>,
	/// The client did not hear of the HDR mode since its start.
	hdr_due: bool,
	/// What goes back to the client (rumble, lights, answers), and where that waits.
	pub feedback_tx: mpsc::Sender<FeedbackCommand>,
	feedback_rx: mpsc::Receiver<FeedbackCommand>,
	/// The first command of it, once [`Self::poll_feedback`] saw one.
	next_feedback: Option<FeedbackCommand>,
	pub input: Arc<InputHandler>,
	/// Its input that it repeats until it is confirmed.
	pub repeat_input: RepeatInput,
	/// What it asks of its own stream.
	pub stream: StreamRequests,
	/// The peer that ENet is set up for a pad's sound with.
	sound_peer: Option<PeerId>,
}

impl Client {
	/// The owner's device, which is not connected yet. `hdr_mode` is `None` in an SDR session.
	pub(crate) fn owner(
		keys_rx: SessionKeysReceiver,
		video: VideoStreamHandle,
		audio_start: StartSignal,
		input: Arc<InputHandler>,
		hdr_mode: Option<watch::Receiver<HdrModeState>>,
	) -> Self {
		let (feedback_tx, feedback_rx) = mpsc::channel(64);
		let stream = StreamRequests::new(video.clone(), feedback_tx.clone(), Some(input.compositor().clone()));
		Self {
			name: "The client".to_string(),
			peer: None,
			keys_rx,
			sequence_number: 0,
			video,
			audio_start,
			media: GuestMedia::Full,
			started: false,
			hdr_mode,
			hdr_due: false,
			feedback_tx,
			feedback_rx,
			next_feedback: None,
			input,
			repeat_input: RepeatInput::default(),
			sound_peer: None,
			stream,
		}
	}

	/// A guest that connected as `peer`, in a session that is HDR or not.
	pub(crate) fn guest(link: &GuestLink, peer: PeerId, hdr: bool) -> Self {
		let (feedback_tx, feedback_rx) = mpsc::channel(64);
		Self {
			name: format!("Guest {}", link.name),
			peer: Some(peer),
			keys_rx: link.keys_rx.clone(),
			sequence_number: 0,
			video: link.video.clone(),
			audio_start: link.audio_start.clone(),
			media: link.media,
			started: false,
			hdr_mode: link.video.guest_hdr_mode().filter(|_| hdr),
			hdr_due: false,
			stream: StreamRequests::new(link.video.clone(), feedback_tx.clone(), None),
			feedback_tx,
			feedback_rx,
			next_feedback: None,
			input: link.input.clone(),
			repeat_input: RepeatInput::default(),
			sound_peer: None,
		}
	}

	/// Queue an extension message to the client.
	pub(crate) fn extension(&self, kind: u16, body: Vec<u8>) {
		let _ = self.feedback_tx.try_send(FeedbackCommand::Extension { kind, body });
	}

	/// Handle what every client may send. Gives back a message that is not of that kind.
	pub(super) async fn handle<'a>(&mut self, message: ControlMessage<'a>) -> Option<ControlMessage<'a>> {
		match message {
			ControlMessage::RequestIdrFrame => self.video.request_idr_frame(),
			ControlMessage::InvalidateReferenceFrames { first, last } => {
				self.video.invalidate_reference_frames(first, last)
			},
			ControlMessage::LtrFrameAck { frame } => self.video.acknowledge_reference_frame(frame),
			ControlMessage::StartB => {
				if !self.started {
					tracing::info!("{} started ({:?}).", self.name, self.media);
				}
				self.started = true;
				self.hdr_due = true;
				// A device without picture and sound only pings their ports.
				if self.media == GuestMedia::Full {
					self.video.trigger();
					self.audio_start.trigger();
				}
			},
			ControlMessage::InputData(event) => self.raw_input(event).await,
			ControlMessage::Extension {
				kind: kind @ (pad_sound::MICROPHONE_MESSAGE | pad_sound::AUDIO_CONTROL_MESSAGE),
				body,
			} => {
				let feedback_tx = self.feedback_tx.clone();
				self.input.handle_pad_sound(kind, body, feedback_tx).await;
			},
			ControlMessage::Extension {
				kind: INPUT_REPEAT_MESSAGE,
				body,
			} => {
				for event in self.repeat_input.message(body) {
					self.raw_input(&event).await;
				}
			},
			ControlMessage::Extension { kind, body } if self.stream.handle(kind, body) => {},
			message => return Some(message),
		}
		None
	}

	/// Handle an input datagram sent beside the ENet connection. False when it is another client's.
	pub(crate) async fn direct_input(&mut self, data: &[u8], now: Instant) -> bool {
		let launch_key = self.keys_rx.borrow().remote_input_key.clone();
		if !self.repeat_input.is_from(&launch_key, data) {
			return false;
		}
		if self.peer.is_some() {
			for event in self.repeat_input.datagram(&launch_key, data, now) {
				self.raw_input(&event).await;
			}
		}
		true
	}

	async fn raw_input(&self, event: &[u8]) {
		let _ = self.input.handle_raw_input(event, self.feedback_tx.clone()).await;
	}

	/// Send a message to the client, sealed with its keys. Without a connection it is dropped.
	pub(crate) fn send(&mut self, host: &mut Host, payload: &[u8], mode: PacketMode) {
		let Some(peer_id) = self.peer else {
			return;
		};
		if let Ok(packet) = encode_control(&self.keys_rx.borrow(), self.sequence_number, payload)
			&& let Some(peer) = host.peer_mut(peer_id)
			&& peer.state() == PeerState::Connected
		{
			let _ = peer
				.send(0, Packet::new(packet, mode))
				.map_err(|e| tracing::warn!("Failed to send a control message to {}: {e}", self.name));
		}
		self.sequence_number += 1;
	}

	/// Ready while a message waits for [`Self::send_feedback`].
	pub(crate) fn poll_feedback(&mut self, cx: &mut Context<'_>) -> Poll<()> {
		if self.next_feedback.is_none() {
			self.next_feedback = ready!(self.feedback_rx.poll_recv(cx));
		}
		Poll::Ready(())
	}

	/// Send the messages that wait. Without a connection they are dropped.
	pub(crate) fn send_feedback(&mut self, host: &mut Host) {
		self.stream.poll_http();
		if self.peer.is_some() {
			self.stream.poll(Instant::now());
		} else {
			self.sound_peer = None;
		}
		while let Some(command) = self.next_feedback.take().or_else(|| self.feedback_rx.try_recv().ok()) {
			if command.is_sound() && self.sound_peer != self.peer {
				self.sound_peer = self.peer;
				if let Some(peer) = self.peer.and_then(|id| host.peer_mut(id)) {
					// ENet drops these messages when the round trip varies, and more of them each time:
					// do not let it drop more.
					peer.set_throttle(Throttle {
						deceleration: 0,
						..Default::default()
					});
				}
			}
			tracing::trace!("Control feedback for {}: {command:?}", self.name);
			self.send(host, &command.as_packet(), command.mode());
		}
	}

	/// When a confirmation of repeated input is due.
	pub(crate) fn confirm_at(&self) -> Option<Instant> {
		self.peer.and_then(|_| self.repeat_input.confirm_at())
	}

	/// The client repeats its input until it hears that it arrived.
	pub(crate) fn confirm_input(&mut self, host: &mut Host, now: Instant) {
		if self.peer.is_some()
			&& let Some(body) = self.repeat_input.confirmation(now)
		{
			let command = FeedbackCommand::Extension {
				kind: INPUT_REPEAT_MESSAGE,
				body,
			};
			self.send(host, &command.as_packet(), command.mode());
		}
	}

	/// Tell the client the HDR mode and metadata after its start, and when they change.
	/// `fallback` is the metadata of content that declares none.
	pub(crate) fn send_hdr(&mut self, host: &mut Host, fallback: impl FnOnce() -> HdrMetadata) {
		let Some(hdr_mode) = self.hdr_mode.as_mut() else {
			return;
		};
		if !self.started || self.peer.is_none() || !(self.hdr_due || hdr_mode.has_changed().unwrap_or(false)) {
			return;
		}
		self.hdr_due = false;
		let state = hdr_mode.borrow_and_update().clone();
		let metadata = state.enabled.then(|| state.metadata.unwrap_or_else(fallback));
		self.send(
			host,
			&build_hdr_mode_payload(state.enabled, metadata.as_ref()),
			PacketMode::ReliableSequenced,
		);
		tracing::debug!("Sent HDR mode to {}: enabled={}", self.name, state.enabled);
	}

	/// Tell the client that the stream ended: without an error, or because the application did not
	/// start.
	pub(crate) fn send_termination(&mut self, host: &mut Host, reason: Option<SessionShutdownReason>) {
		let code = match reason {
			Some(SessionShutdownReason::ApplicationFailed) => START_FAILED,
			_ => TERMINATED,
		};
		self.send(host, &build_termination_payload(code), PacketMode::ReliableSequenced);
	}
}
