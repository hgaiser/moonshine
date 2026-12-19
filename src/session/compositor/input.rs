//! Input from the Moonlight control stream, in the compositor seat's terms.
//!
//! The control stream sends events straight to ferriscope's seat through
//! [`CompositorInput`]. Keys, buttons and relative motion pass through as they
//! are; the helpers here convert the events whose units differ: absolute
//! motion and touch (client screen or normalised coordinates to output
//! coordinates) and scroll (Moonlight's 120 units per detent to wheel notches).

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use ferriscope::{
	ClipboardData, ClipboardReceiver, ClipboardSender, CursorControl, CursorReceiver, CursorUpdate, DisplayMode,
	FocusReceiver, FramePacing, InputEvent, InputSender, ModeSender, PacingSender, TextFieldChange, TextFieldReceiver,
};
use tokio::sync::{broadcast, watch};

/// The compositor's seat and output mode, connected once the compositor has launched.
///
/// Events sent before then, or after the compositor stopped, are dropped.
#[derive(Clone)]
pub(crate) struct CompositorInput {
	sender: Arc<OnceLock<InputSender>>,
	mode: Arc<OnceLock<ModeSender>>,
	clipboard: Arc<OnceLock<ClipboardSender>>,
	/// What the session's apps copy.
	copies: broadcast::Sender<ClipboardData>,
	/// What the session's clipboard holds last: the apps' last copy, or what a client put there.
	last_copy: Arc<std::sync::Mutex<Option<ClipboardData>>>,
	cursor: Arc<OnceLock<CursorControl>>,
	pacing: Arc<OnceLock<PacingSender>>,
	/// Opens and closes the compositor's second output.
	second_screen: Arc<OnceLock<ferriscope::SecondScreen>>,
	/// The output refresh rate in mHz.
	rate_millihz: Arc<AtomicU32>,
	/// The cursor's changes while it is apart from the frames.
	cursor_updates: broadcast::Sender<CursorUpdate>,
	/// Whether an app window has the focus.
	app_focused: Arc<watch::Sender<bool>>,
	/// The changes of the apps' focused text field, while reports are on.
	text_fields: broadcast::Sender<TextFieldChange>,
	/// The compositor output size, which absolute and touch input map onto: the width in the
	/// high 32 bits, the height in the low.
	size: Arc<AtomicU64>,
}

impl CompositorInput {
	pub(crate) fn new(width: u32, height: u32) -> Self {
		Self {
			sender: Arc::default(),
			mode: Arc::default(),
			clipboard: Arc::default(),
			copies: broadcast::channel(4).0,
			last_copy: Arc::default(),
			cursor: Arc::default(),
			pacing: Arc::default(),
			second_screen: Arc::default(),
			rate_millihz: Arc::new(AtomicU32::new(60_000)),
			cursor_updates: broadcast::channel(256).0,
			app_focused: Arc::new(watch::channel(false).0),
			text_fields: broadcast::channel(16).0,
			size: Arc::new(AtomicU64::new(pack(width, height))),
		}
	}

	/// The same, with an output refresh rate of `rate_millihz`.
	pub(crate) fn with_rate(self, rate_millihz: u32) -> Self {
		self.rate_millihz.store(rate_millihz, Ordering::Relaxed);
		self
	}

	/// Connect the launched compositor's seat, output, clipboard, cursor and frame pacing.
	pub(super) fn connect(
		&self,
		sender: InputSender,
		(mode, pacing): (ModeSender, PacingSender),
		(clipboard, copies): (ClipboardSender, ClipboardReceiver),
		(cursor, cursor_updates): (CursorControl, CursorReceiver),
		(focus, text_fields): (FocusReceiver, TextFieldReceiver),
		second_screen: ferriscope::SecondScreen,
	) {
		let _ = self.sender.set(sender);
		let _ = self.second_screen.set(second_screen);
		let _ = self.mode.set(mode);
		let _ = self.pacing.set(pacing);
		let _ = self.clipboard.set(clipboard);
		let _ = self.cursor.set(cursor);
		let updates = self.cursor_updates.clone();
		let _ = std::thread::Builder::new().name("cursor".to_string()).spawn(move || {
			while let Some(update) = cursor_updates.recv() {
				let _ = updates.send(update);
			}
		});
		let app_focused = self.app_focused.clone();
		let _ = std::thread::Builder::new()
			.name("app focus".to_string())
			.spawn(move || {
				while let Some(focused) = focus.recv() {
					app_focused.send_replace(focused);
				}
			});
		let fields = self.text_fields.clone();
		let _ = std::thread::Builder::new()
			.name("text fields".to_string())
			.spawn(move || {
				while let Some(change) = text_fields.recv() {
					let _ = fields.send(change);
				}
			});
		// The apps' copies, for whoever listens; this ends with the compositor.
		let broadcast = self.copies.clone();
		let last_copy = self.last_copy.clone();
		let _ = std::thread::Builder::new()
			.name("clipboard".to_string())
			.spawn(move || {
				while let Some(copy) = copies.recv() {
					*last_copy.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(copy.clone());
					let _ = broadcast.send(copy);
				}
			});
	}

	/// Put data on the session's clipboard.
	pub(crate) fn set_clipboard(&self, data: ClipboardData) {
		if let Some(clipboard) = self.clipboard.get() {
			*self.last_copy.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(data.clone());
			let _ = clipboard.set(data);
		}
	}

	/// What the session's clipboard holds last, if anything.
	pub(crate) fn clipboard(&self) -> Option<ClipboardData> {
		self.last_copy
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.clone()
	}

	/// Take the cursor out of the frames and report it (`true`, which also reports the whole
	/// state again), or put it back in the frames (`false`).
	pub(crate) fn set_cursor_separate(&self, separate: bool) {
		if let Some(cursor) = self.cursor.get() {
			let _ = cursor.set_separate(separate);
		}
	}

	/// The cursor's changes from now on, while it is apart from the frames.
	pub(crate) fn cursor_updates(&self) -> broadcast::Receiver<CursorUpdate> {
		self.cursor_updates.subscribe()
	}

	/// Whether an app window has the focus, and its changes.
	pub(crate) fn app_focused(&self) -> watch::Receiver<bool> {
		self.app_focused.subscribe()
	}

	/// Start (`true`) or stop the reports of the apps' focused text field.
	pub(crate) fn set_text_field_reports(&self, on: bool) {
		self.send(InputEvent::TextFieldReports(on));
	}

	/// The changes of the apps' focused text field from now on, while reports are on.
	pub(crate) fn text_fields(&self) -> broadcast::Receiver<TextFieldChange> {
		self.text_fields.subscribe()
	}

	/// What the session's apps copy from now on.
	pub(crate) fn copies(&self) -> broadcast::Receiver<ClipboardData> {
		self.copies.subscribe()
	}

	/// The output size.
	pub(crate) fn size(&self) -> (u32, u32) {
		let size = self.size.load(Ordering::Relaxed);
		((size >> 32) as u32, size as u32)
	}

	/// Change the output's size and refresh rate. Input maps onto the new size at once.
	pub(crate) fn set_mode(&self, width: u32, height: u32, fps_millihz: u32) {
		let Some(mode) = self.mode.get() else {
			return;
		};
		let rate = f64::from(fps_millihz) / 1000.0;
		if mode.set(DisplayMode { width, height, rate }).is_ok() {
			self.size.store(pack(width, height), Ordering::Relaxed);
			self.rate_millihz.store(fps_millihz, Ordering::Relaxed);
		}
	}

	/// The output refresh rate in mHz.
	pub(crate) fn rate_millihz(&self) -> u32 {
		self.rate_millihz.load(Ordering::Relaxed)
	}

	/// Time the apps' frames: see [`FramePacing`].
	pub(crate) fn set_pacing(&self, pacing: FramePacing) {
		if let Some(sender) = self.pacing.get() {
			let _ = sender.set(pacing);
		}
	}

	/// Open the compositor's second output at `width` x `height`: its frames. `None` before the
	/// compositor runs, or after it stopped.
	pub(crate) fn open_second_screen(&self, width: u32, height: u32) -> Option<ferriscope::FrameReceiver> {
		self.second_screen.get()?.open(width, height).ok()
	}

	/// Close the compositor's second output.
	pub(crate) fn close_second_screen(&self) {
		if let Some(second_screen) = self.second_screen.get() {
			let _ = second_screen.close();
		}
	}

	/// Send one event to the seat.
	pub(crate) fn send(&self, event: InputEvent) {
		if let Some(sender) = self.sender.get() {
			let _ = sender.send(event);
		}
	}

	/// Send one touch event. `wl_touch` clients act on `frame`, and each
	/// Moonlight touch event is one complete frame.
	pub(crate) fn send_touch(&self, event: InputEvent) {
		self.send(event);
		self.send(InputEvent::TouchFrame);
	}

	/// Absolute pointer motion from a position on the client's screen of
	/// `screen_width` × `screen_height`, rescaled to the output.
	pub(crate) fn pointer_motion(&self, x: i16, y: i16, screen_width: i16, screen_height: i16) -> InputEvent {
		let scale = |value: i16, screen: i16, output: u32| {
			if screen > 0 {
				f64::from(value) / f64::from(screen) * f64::from(output)
			} else {
				f64::from(value)
			}
		};
		let (width, height) = self.size();
		InputEvent::PointerMotion {
			x: scale(x, screen_width, width),
			y: scale(y, screen_height, height),
		}
	}

	/// A touch or pen position in normalised video coordinates, in output
	/// coordinates. ferriscope applies the same output fill as for the pointer.
	pub(crate) fn touch_point(&self, x: f32, y: f32) -> (f64, f64) {
		let (width, height) = self.size();
		(f64::from(x) * f64::from(width), f64::from(y) * f64::from(height))
	}
}

fn pack(width: u32, height: u32) -> u64 {
	(u64::from(width) << 32) | u64::from(height)
}

/// A scroll of `amount` in Moonlight's high-resolution units (120 per detent,
/// positive up or right) as wheel notches in the Wayland `wl_pointer.axis`
/// sign convention (positive down or right), so the vertical sign is flipped.
///
/// ferriscope expands a notch to exactly one continuous `wl_pointer.axis` unit
/// and 120 `axis_value120`, matching gamescope (`wlserver_mousewheel`,
/// `wlserver.cpp:3131-3138`).
pub(crate) fn scroll(amount: i16, horizontal: bool) -> InputEvent {
	let notches = f64::from(amount) / 120.0;
	InputEvent::PointerAxis {
		horizontal,
		value: if horizontal { notches } else { -notches },
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn rescales_absolute_motion_to_output() {
		let input = CompositorInput::new(1920, 1080);
		assert_eq!(
			input.pointer_motion(50, 100, 100, 200),
			InputEvent::PointerMotion { x: 960.0, y: 540.0 }
		);
		// Without a screen size the position is taken as is.
		assert_eq!(
			input.pointer_motion(50, 100, 0, 0),
			InputEvent::PointerMotion { x: 50.0, y: 100.0 }
		);
	}

	#[test]
	fn maps_scroll_to_pointer_axis_with_wayland_sign() {
		// One detent up: Moonlight positive, flipped to Wayland's positive-down.
		assert_eq!(
			scroll(120, false),
			InputEvent::PointerAxis {
				horizontal: false,
				value: -1.0
			}
		);
		assert_eq!(
			scroll(-120, false),
			InputEvent::PointerAxis {
				horizontal: false,
				value: 1.0
			}
		);
		// Horizontal is already right-positive in both conventions (no flip).
		assert_eq!(
			scroll(60, true),
			InputEvent::PointerAxis {
				horizontal: true,
				value: 0.5
			}
		);
	}

	#[test]
	fn touch_is_scaled_from_normalized_to_output_coordinates() {
		assert_eq!(CompositorInput::new(1920, 1080).touch_point(0.5, 0.25), (960.0, 270.0));
	}

	#[test]
	fn events_before_launch_are_dropped() {
		// Not connected yet: sending must not panic or block.
		CompositorInput::new(1920, 1080).send(InputEvent::Key {
			code: 30,
			pressed: true,
		});
	}
}
