//! The session's features for the owner's device: each part that answers its messages, or that
//! tells it about changes in the session (the apps' copies, cursor and text fields, the DVR, a
//! pause of the game). A guest has none of these.

use std::sync::Arc;
use std::time::Instant;

use tokio::sync::{broadcast, mpsc, watch};

use super::capture_timing;
use super::cursor;
use super::extension::Extensions;
use super::input::InputHandler;
use super::launch_curtain::{LAUNCH_CURTAIN_MESSAGE, LaunchCurtain};
use super::text_field::FocusedField;
use super::{ControlStreamContext, FeedbackCommand};
use crate::dvr::Dvr;
use crate::dvr::message::DvrMessages;
use crate::server_commands::ServerCommand;
use crate::session::compositor::frame::HdrMetadata;
use crate::session::quick_suspend::{self, QuickSuspend, SuspendMessages};
use crate::session::stream::video::VideoStreamHandle;
use crate::usb::UsbStream;

pub(crate) struct OwnerFeatures {
	/// Messages to the owner's device.
	feedback_tx: mpsc::Sender<FeedbackCommand>,
	input: Arc<InputHandler>,
	extensions: Extensions,
	/// The device's USB devices, which go with this stream.
	usb: Option<UsbStream>,
	dvr: Option<DvrMessages>,
	quick_suspend: Option<SuspendMessages>,
	launch_curtain: Arc<LaunchCurtain>,
	app_focused: watch::Receiver<bool>,
	/// The device asked for capture times.
	capture_timing: bool,
	/// What the session's apps copy, for clipboard sync.
	copies: broadcast::Receiver<ferriscope::ClipboardData>,
	/// The cursor, for a device that draws it.
	cursor_updates: broadcast::Receiver<ferriscope::CursorUpdate>,
	/// The apps' focused text field, for a device that shows its own keyboard.
	field: FocusedField,
}

impl OwnerFeatures {
	pub(crate) fn new(
		context: &ControlStreamContext,
		feedback_tx: mpsc::Sender<FeedbackCommand>,
		video: VideoStreamHandle,
		input: Arc<InputHandler>,
		commands: Vec<ServerCommand>,
		quick_suspend: Option<Arc<QuickSuspend>>,
		dvr: Option<Arc<Dvr>>,
	) -> Self {
		let compositor = input.compositor();
		Self {
			extensions: Extensions::new(
				feedback_tx.clone(),
				video,
				compositor.clone(),
				input.permissions(),
				context.hdr.then_some(context.display_luminance),
				commands,
			),
			usb: (context.usb.as_ref()).map(|usb| usb.stream(input.device_tag(), feedback_tx.clone())),
			dvr: dvr.map(|dvr| DvrMessages::new(dvr, feedback_tx.clone())),
			quick_suspend: quick_suspend.map(SuspendMessages::new),
			launch_curtain: context.launch_curtain.clone(),
			app_focused: compositor.app_focused(),
			capture_timing: context.capture_timing,
			copies: compositor.copies(),
			cursor_updates: compositor.cursor_updates(),
			field: FocusedField::new(compositor.text_fields(), context.sandbox_root.clone()),
			feedback_tx,
			input,
		}
	}

	/// The device connected its control stream.
	pub(crate) fn connected(&mut self) {
		self.input.connected();
		self.launch_curtain.connected();
		if let Some(usb) = &mut self.usb {
			usb.reconnected();
		}
	}

	/// The device is gone: the session goes back to what the launch asked for.
	pub(crate) fn left(&mut self) {
		self.extensions.client_left();
	}

	/// The HDR metadata of content that declares none: that of the device's display now.
	pub(crate) fn hdr_fallback(&self) -> HdrMetadata {
		self.extensions.hdr_fallback()
	}

	/// Handle a message of type `kind`. `guests` is whether guests are connected.
	pub(crate) fn handle(&mut self, kind: u16, body: &[u8], guests: bool) {
		match kind {
			crate::usb::message::MESSAGE => {
				if let Some(usb) = &self.usb {
					usb.message(body, self.input.may_send_all_input());
				}
			},
			crate::dvr::message::MESSAGE => {
				if let Some(dvr) = &self.dvr {
					dvr.handle(body);
				}
			},
			quick_suspend::MESSAGE => {
				let answer = (self.quick_suspend.as_mut()).and_then(|suspend| suspend.handle(body, guests));
				self.send(kind, answer);
			},
			capture_timing::CLOCK_REQUEST_MESSAGE if self.capture_timing => {
				let reply = capture_timing::clock_reply(body, Instant::now());
				self.send(capture_timing::CLOCK_REPLY_MESSAGE, reply.map(|reply| reply.to_vec()));
			},
			_ => self.extensions.handle(kind, body),
		}
	}

	/// Queue the messages about what changed in the session. `connected` is whether the device is
	/// there: without it, the launch curtain waits.
	pub(crate) fn poll(&mut self, connected: bool) {
		while let Some(copy) = next(&mut self.copies, || {}) {
			if let Some(command) = self.extensions.copied(&copy) {
				let _ = self.feedback_tx.try_send(command);
			}
		}
		if let Some(change) = self.field.poll(self.extensions.wants_text_fields())
			&& let Some(command) = self.extensions.text_field(&change)
		{
			let _ = self.feedback_tx.try_send(command);
		}
		if connected {
			let focused = *self.app_focused.borrow();
			let curtain = self.launch_curtain.poll(focused, Instant::now());
			self.send(LAUNCH_CURTAIN_MESSAGE, curtain);
		}
		let state = self.dvr.as_mut().and_then(DvrMessages::poll);
		self.send(crate::dvr::message::MESSAGE, state);
		let state = self.quick_suspend.as_mut().and_then(SuspendMessages::poll);
		self.send(quick_suspend::MESSAGE, state);
	}

	/// The cursor's changes, for a device that draws it. Only the newest position goes, but one
	/// before a change of look goes first.
	pub(crate) fn cursor(&mut self) -> Vec<cursor::Message> {
		let mut messages = Vec::new();
		let mut position = None;
		let (extensions, compositor) = (&mut self.extensions, self.input.compositor());
		while let Some(update) = next(&mut self.cursor_updates, || {
			// Changes were lost: ask for the whole state again.
			if extensions.cursor_active() {
				compositor.set_cursor_separate(true);
			}
		}) {
			if matches!(update, ferriscope::CursorUpdate::Position { .. }) {
				position = Some(update);
				continue;
			}
			for update in position.take().into_iter().chain([update]) {
				messages.extend(extensions.cursor(&update));
			}
		}
		if let Some(update) = position {
			messages.extend(extensions.cursor(&update));
		}
		messages
	}

	/// Queue an extension message to the device, if there is one.
	fn send(&self, kind: u16, body: Option<Vec<u8>>) {
		if let Some(body) = body {
			let _ = self.feedback_tx.try_send(FeedbackCommand::Extension { kind, body });
		}
	}
}

/// The next message that waits, if any. Calls `lost` when messages were lost before it.
pub(super) fn next<T: Clone>(receiver: &mut broadcast::Receiver<T>, mut lost: impl FnMut()) -> Option<T> {
	loop {
		match receiver.try_recv() {
			Ok(message) => return Some(message),
			Err(broadcast::error::TryRecvError::Lagged(_)) => lost(),
			Err(_) => return None,
		}
	}
}
