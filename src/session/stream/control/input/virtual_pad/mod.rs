//! Virtual gamepads on uhid: the kernel's HID driver for the emulated pad (`hid-playstation`,
//! `hid-nintendo`, `hid-microsoft`) makes the input devices, and SDL and Steam can talk to the
//! `hidraw` node as they talk to a real pad. The Steam Controller has no kernel driver: only its
//! `hidraw` node exists.
//!
//! A [`VirtualPad`] owns one uhid device and one thread. The thread answers the driver's requests
//! (feature reports, the Switch handshake), turns output reports into [`Feedback`], and sends the
//! pad's state again at the interval a real pad would, for profiles that need that.

use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod crc;
mod dualsense;
mod dualshock4;
mod steam_controller;
mod switch_pro;
mod uhid;
mod xbox_one;

/// Moonlight's button flags (`*_FLAG` in `Limelight.h`).
pub(crate) mod buttons {
	pub const UP: u32 = 0x0001;
	pub const DOWN: u32 = 0x0002;
	pub const LEFT: u32 = 0x0004;
	pub const RIGHT: u32 = 0x0008;
	pub const START: u32 = 0x0010;
	pub const BACK: u32 = 0x0020;
	pub const LEFT_STICK: u32 = 0x0040;
	pub const RIGHT_STICK: u32 = 0x0080;
	pub const LEFT_SHOULDER: u32 = 0x0100;
	pub const RIGHT_SHOULDER: u32 = 0x0200;
	pub const HOME: u32 = 0x0400;
	pub const A: u32 = 0x1000;
	pub const B: u32 = 0x2000;
	pub const X: u32 = 0x4000;
	pub const Y: u32 = 0x8000;
	pub const PADDLE1: u32 = 0x01_0000;
	pub const PADDLE2: u32 = 0x02_0000;
	pub const PADDLE3: u32 = 0x04_0000;
	pub const PADDLE4: u32 = 0x08_0000;
	pub const TOUCHPAD: u32 = 0x10_0000;
	pub const MISC: u32 = 0x20_0000;
}

/// Standard gravity, in m/s².
const GRAVITY: f32 = 9.80665;

/// The emulated pad.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProfileKind {
	DualSense,
	DualShock4,
	SwitchPro,
	SteamController,
	XboxOne,
}

impl ProfileKind {
	/// Whether the pad has an accelerometer and a gyroscope.
	pub fn has_motion(self) -> bool {
		!matches!(self, Self::XboxOne)
	}

	/// The device name, before the sandbox's suffix. Games show the name that SDL or Steam give
	/// the vendor and product ID instead.
	pub fn name(self) -> &'static str {
		match self {
			Self::DualSense => "Moonshine PS5 controller",
			Self::DualShock4 => "Moonshine PS4 controller",
			Self::SwitchPro => "Moonshine Switch controller",
			Self::SteamController => "Moonshine Steam controller",
			Self::XboxOne => "Moonshine XOne controller",
		}
	}

	/// Whether a kernel driver makes input devices (event and joystick nodes) for the pad.
	fn has_input_nodes(self) -> bool {
		!matches!(self, Self::SteamController)
	}

	fn profile(self, mac: [u8; 6]) -> Box<dyn Profile> {
		match self {
			Self::DualSense => Box::new(dualsense::DualSense::new(mac)),
			Self::DualShock4 => Box::new(dualshock4::DualShock4::new(mac)),
			Self::SwitchPro => Box::new(switch_pro::SwitchPro::new(mac)),
			Self::SteamController => Box::new(steam_controller::SteamController::new(mac)),
			Self::XboxOne => Box::new(xbox_one::XboxOne::new()),
		}
	}
}

/// The battery state that a pad reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BatteryState {
	Discharging,
	Charging,
	Full,
}

/// A finger on the touchpad, in `0..=1` of its width and height.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct TouchPoint {
	/// The contact's tracking number (7 bits), new for each touch.
	pub id: u8,
	pub active: bool,
	pub x: f32,
	pub y: f32,
}

/// The state of a pad, in Moonlight's terms.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PadState {
	/// Moonlight's button flags (see [`buttons`]).
	pub buttons: u32,
	pub left_trigger: u8,
	pub right_trigger: u8,
	/// X to the right, Y up.
	pub left_stick: (i16, i16),
	pub right_stick: (i16, i16),
	/// Acceleration in m/s², gravity included, in SDL's sensor axes.
	pub accel: [f32; 3],
	/// Angular speed in degrees per second, in SDL's sensor axes.
	pub gyro: [f32; 3],
	pub touch: [TouchPoint; 2],
	pub battery_state: BatteryState,
	pub battery_percent: u8,
}

impl Default for PadState {
	fn default() -> Self {
		Self {
			buttons: 0,
			left_trigger: 0,
			right_trigger: 0,
			left_stick: (0, 0),
			right_stick: (0, 0),
			// A pad that lies still and flat.
			accel: [0.0, GRAVITY, 0.0],
			gyro: [0.0; 3],
			touch: [TouchPoint::default(); 2],
			battery_state: BatteryState::Full,
			battery_percent: 100,
		}
	}
}

impl PadState {
	fn pressed(&self, button: u32) -> bool {
		self.buttons & button != 0
	}

	/// The d-pad as a hat: 0 is up, then clockwise to 7; 8 is released. Opposite directions
	/// cancel out.
	fn hat(&self) -> u8 {
		let vertical = i8::from(self.pressed(buttons::DOWN)) - i8::from(self.pressed(buttons::UP));
		let horizontal = i8::from(self.pressed(buttons::RIGHT)) - i8::from(self.pressed(buttons::LEFT));
		match (vertical, horizontal) {
			(-1, 0) => 0,
			(-1, 1) => 1,
			(0, 1) => 2,
			(1, 1) => 3,
			(1, 0) => 4,
			(1, -1) => 5,
			(0, -1) => 6,
			(-1, -1) => 7,
			_ => 8,
		}
	}
}

/// A stick axis (`-32768..=32767`) as `0..=255`, 128 in the middle.
fn axis_u8(value: i16) -> u8 {
	scale_axis(i32::from(value), 255)
}

/// A stick axis with Y up as `0..=255` with Y down, 128 in the middle.
fn axis_u8_inverted(value: i16) -> u8 {
	scale_axis(-i32::from(value), 255)
}

/// `value` (`-32768..=32768`) scaled to `0..=max`, rounded.
fn scale_axis(value: i32, max: u32) -> u8 {
	let value = (value + 32768).clamp(0, 65535) as u32;
	((value * max + 32767) / 65535) as u8
}

/// `value * scale`, rounded and clamped to `i16`.
fn scale_i16(value: f32, scale: f32) -> i16 {
	(value * scale).round().clamp(-32768.0, 32767.0) as i16
}

/// What a pad asks of the client.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Feedback {
	/// Motor strengths, `0..=0xFFFF`.
	Rumble {
		low_frequency: u16,
		high_frequency: u16,
	},
	/// Trigger motor strengths, `0..=0xFFFF`.
	TriggerRumble {
		left: u16,
		right: u16,
	},
	Led {
		red: u8,
		green: u8,
		blue: u8,
	},
	/// A DualSense adaptive trigger effect, as the DualSense report has it.
	TriggerEffect {
		flags: u8,
		type_left: u8,
		type_right: u8,
		left: [u8; 10],
		right: [u8; 10],
	},
}

/// What a profile does with an output report.
#[derive(Debug, Default, PartialEq)]
struct Reaction {
	feedback: Vec<Feedback>,
	/// Input reports to send right away (answers to commands).
	replies: Vec<Vec<u8>>,
}

/// How the kernel sees the device.
struct Identity {
	bus: u16,
	vendor: u32,
	product: u32,
	version: u32,
	descriptor: &'static [u8],
}

/// The report layouts and protocol of one emulated pad.
trait Profile: Send {
	fn identity(&self) -> Identity;

	/// The input report for `state`.
	fn input_report(&mut self, state: &PadState) -> Vec<u8>;

	/// A separate report for the battery, for pads that do not carry it in the input report.
	fn battery_report(&self, _state: &PadState) -> Option<Vec<u8>> {
		None
	}

	/// A feature report that the driver asks for, or `None` if the pad has no such report.
	fn feature_report(&mut self, _number: u8) -> Option<Vec<u8>> {
		None
	}

	/// Handle an output report (or a report that the driver sets). Replies carry `state`.
	fn output_report(&mut self, report: &[u8], state: &PadState, reaction: &mut Reaction);

	/// How often a real pad sends its state when nothing changes, if programs rely on that.
	fn period(&self) -> Option<Duration>;

	/// How often the pad sends its battery report, for pads that send it on their own (programs
	/// that open the pad later would otherwise never get it). A multiple of [`Self::period`].
	fn battery_period(&self) -> Option<Duration> {
		None
	}
}

/// `EINVAL`, for a feature report the pad does not have.
const EINVAL: u16 = 22;

/// How long the pad waits for the kernel to make its nodes.
const NODES_TIMEOUT: Duration = Duration::from_secs(5);

struct Inner {
	profile: Box<dyn Profile>,
	state: PadState,
}

struct Shared {
	fd: OwnedFd,
	inner: Mutex<Inner>,
}

impl Shared {
	fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
		self.inner.lock().unwrap_or_else(|e| e.into_inner())
	}

	fn write(&self, event: &[u8]) {
		if let Err(e) = uhid::write(&self.fd, event) {
			tracing::trace!("Failed to write a uhid event: {e}");
		}
	}

	/// A feature reply carries a request ID and cannot be replaced by the
	/// next state. Only wait on the feedback thread, without the state lock.
	fn reply(&self, stop: &OwnedFd, event: &[u8]) {
		use rustix::event::{PollFd, PollFlags, poll};
		loop {
			match uhid::write(&self.fd, event) {
				Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
				Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
				Err(e) => return tracing::trace!("Failed to reply to uhid: {e}"),
				Ok(()) => return,
			}
			// A state update can take the available space before we write.
			// Keep this one reply pending until sent, disconnected or stopped.
			let mut fds = [
				PollFd::new(&self.fd, PollFlags::OUT),
				PollFd::new(stop, PollFlags::empty()),
			];
			match poll(&mut fds, None) {
				Err(rustix::io::Errno::INTR) => continue,
				Err(_) => return,
				Ok(_) if !fds[1].revents().is_empty() || fds[0].revents() != PollFlags::OUT => return,
				Ok(_) => (),
			}
		}
	}

	/// Return true when the latest state must be retried on writable.
	fn state_blocked(&self, inner: &mut Inner) -> bool {
		let report = inner.profile.input_report(&inner.state);
		match uhid::write(&self.fd, &uhid::input2(&report)) {
			Ok(()) => false,
			Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => true,
			Err(e) => {
				tracing::trace!("Failed to write a uhid event: {e}");
				false
			},
		}
	}
}

/// A virtual pad. Dropping it removes the device.
pub(crate) struct VirtualPad {
	shared: Arc<Shared>,
	phys: String,
	input_nodes: bool,
	/// A byte requests a state retry. Closing the pipe stops the thread.
	stop: Option<OwnedFd>,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl VirtualPad {
	/// Create a pad. `mac` is the pad's address, in the order it is written (`00:11:..`). It
	/// becomes the device's `uniq`. `on_feedback` runs on the pad's thread.
	pub fn new(
		kind: ProfileKind,
		name: &str,
		phys: &str,
		mac: [u8; 6],
		on_feedback: impl Fn(Feedback) + Send + 'static,
	) -> std::io::Result<Self> {
		let fd = uhid::open()?;
		let profile = kind.profile(mac);
		let identity = profile.identity();
		let uniq = mac.map(|b| format!("{b:02x}")).join(":");
		uhid::write(
			&fd,
			&uhid::create2(&uhid::DeviceInfo {
				name,
				phys,
				uniq: &uniq,
				bus: identity.bus,
				vendor: identity.vendor,
				product: identity.product,
				version: identity.version,
				descriptor: identity.descriptor,
			}),
		)?;

		let period = profile.period();
		let battery_period = profile.battery_period();
		let state = PadState::default();
		let shared = Arc::new(Shared {
			fd,
			inner: Mutex::new(Inner { profile, state }),
		});
		let (stop_rx, stop_tx) =
			rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK)?;
		let thread = std::thread::Builder::new().name("virtual-pad".into()).spawn({
			let shared = shared.clone();
			move || run(&shared, &stop_rx, period, battery_period, &on_feedback)
		})?;

		Ok(Self {
			shared,
			phys: phys.to_string(),
			input_nodes: kind.has_input_nodes(),
			stop: Some(stop_tx),
			thread: Some(thread),
		})
	}

	/// Change the state and send it.
	pub fn update(&self, change: impl FnOnce(&mut PadState)) {
		let mut inner = self.shared.lock();
		let before = inner.state.clone();
		change(&mut inner.state);
		if inner.state == before {
			return;
		}
		if self.shared.state_blocked(&mut inner)
			&& inner.profile.period().is_none()
			&& let Some(wake) = &self.stop
		{
			// Xbox has no periodic report to correct a dropped release. Wake the
			// feedback thread. A full pipe already contains a wakeup.
			let _ = rustix::io::write(wake, &[1u8]);
		}
		if (inner.state.battery_state, inner.state.battery_percent) != (before.battery_state, before.battery_percent)
			&& let Some(report) = inner.profile.battery_report(&inner.state)
		{
			self.shared.write(&uhid::input2(&report));
		}
	}

	/// A function that waits until the driver made the pad's nodes, and returns them: the
	/// `hidraw` node and the event and joystick nodes. It blocks for up to a few seconds.
	pub fn nodes_waiter(&self) -> impl FnOnce() -> Vec<String> + Send + 'static {
		let phys = self.phys.clone();
		let input_nodes = self.input_nodes;
		move || wait_for_nodes(&phys, input_nodes)
	}
}

fn wait_for_nodes(phys: &str, input_nodes: bool) -> Vec<String> {
	let start = Instant::now();
	let mut last = Vec::new();
	while start.elapsed() < NODES_TIMEOUT {
		let nodes = uhid::nodes(phys);
		// The driver adds its input devices one after the other: wait until the list holds
		// still for a moment.
		if !nodes.is_empty() && nodes == last && (!input_nodes || nodes.iter().any(|n| n.starts_with("/dev/input/"))) {
			return nodes;
		}
		last = nodes;
		std::thread::sleep(Duration::from_millis(200));
	}
	last
}

impl Drop for VirtualPad {
	fn drop(&mut self) {
		drop(self.stop.take());
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
		self.shared.write(&uhid::destroy());
	}
}

/// The pad's thread: answer the kernel and send the state at the pad's interval.
fn run(
	shared: &Shared,
	stop: &OwnedFd,
	period: Option<Duration>,
	battery_period: Option<Duration>,
	on_feedback: &dyn Fn(Feedback),
) {
	use rustix::event::{PollFd, PollFlags, Timespec, poll};

	let mut retry = false;
	let mut next_report = period.map(|p| Instant::now() + p);
	let mut next_battery = battery_period.map(|_| Instant::now());
	loop {
		let timeout = next_report.map(|at| {
			let left = at.saturating_duration_since(Instant::now());
			Timespec {
				tv_sec: left.as_secs() as _,
				tv_nsec: left.subsec_nanos() as _,
			}
		});
		let events = if retry {
			PollFlags::IN | PollFlags::OUT
		} else {
			PollFlags::IN
		};
		let mut fds = [PollFd::new(&shared.fd, events), PollFd::new(stop, PollFlags::IN)];
		match poll(&mut fds, timeout.as_ref()) {
			Ok(_) | Err(rustix::io::Errno::INTR) => {},
			Err(e) => {
				tracing::warn!("Failed to wait for uhid events: {e}");
				return;
			},
		}
		let wake = fds[1].revents();
		if wake.intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL) {
			return;
		}
		if wake.contains(PollFlags::IN) {
			let _ = rustix::io::read(stop, &mut [0u8; 256]);
			retry = true;
		}
		if fds[0].revents().contains(PollFlags::OUT) {
			retry = shared.state_blocked(&mut shared.lock());
		}
		if !(fds[0].revents() & !PollFlags::OUT).is_empty() {
			// Recheck shutdown and report deadlines even when a broker
			// continuously supplies requests. Poll is level-triggered.
			match uhid::read(&shared.fd) {
				Ok(Some(event)) => {
					for feedback in handle(shared, event, stop) {
						on_feedback(feedback);
					}
				},
				Ok(None) => (),
				Err(e) => {
					tracing::warn!("Failed to read a uhid event: {e}");
					return;
				},
			}
		}
		if let (Some(at), Some(period)) = (next_report, period)
			&& Instant::now() >= at
		{
			let mut inner = shared.lock();
			shared.state_blocked(&mut inner);
			if let (Some(at), Some(battery_period)) = (next_battery, battery_period)
				&& Instant::now() >= at
				&& let Some(report) = inner.profile.battery_report(&inner.state)
			{
				shared.write(&uhid::input2(&report));
				next_battery = Some(Instant::now() + battery_period);
			}
			drop(inner);
			next_report = Some(at.max(Instant::now() - period) + period);
		}
	}
}

/// Answer one kernel event. Returns the feedback for the client.
fn handle(shared: &Shared, event: uhid::Event, stop: &OwnedFd) -> Vec<Feedback> {
	let mut reaction = Reaction::default();
	match event {
		uhid::Event::Output(report) => {
			let inner = &mut *shared.lock();
			inner.profile.output_report(&report, &inner.state, &mut reaction);
		},
		uhid::Event::GetReport { id, number } => {
			let report = shared.lock().profile.feature_report(number);
			tracing::trace!(number, known = report.is_some(), "Feature report requested.");
			shared.reply(stop, &uhid::get_report_reply(id, report.as_deref().ok_or(EINVAL)));
		},
		uhid::Event::SetReport { id, number, mut data } => {
			if number != 0 && data.first() != Some(&number) {
				data.insert(0, number);
			}
			{
				let inner = &mut *shared.lock();
				inner.profile.output_report(&data, &inner.state, &mut reaction);
			}
			shared.reply(stop, &uhid::set_report_reply(id, 0));
		},
		uhid::Event::Start => tracing::trace!("uhid device started."),
		uhid::Event::Open | uhid::Event::Close | uhid::Event::Stop | uhid::Event::Other(_) => {},
	}
	for reply in &reaction.replies {
		shared.reply(stop, &uhid::input2(reply));
	}
	reaction.feedback
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn xbox_release_survives_a_stalled_broker() {
		use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};
		let (fd, peer) = socketpair(
			AddressFamily::UNIX,
			SocketType::SEQPACKET,
			SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
			None,
		)
		.unwrap();
		let profile = ProfileKind::XboxOne.profile([0; 6]);
		let shared = Arc::new(Shared {
			fd,
			inner: Mutex::new(Inner {
				profile,
				state: PadState::default(),
			}),
		});
		let (rx, tx) =
			rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK).unwrap();
		let thread = std::thread::spawn({
			let shared = shared.clone();
			move || run(&shared, &rx, None, None, &|_| {})
		});
		let pad = VirtualPad {
			shared,
			phys: String::new(),
			input_nodes: true,
			stop: Some(tx),
			thread: Some(thread),
		};
		pad.update(|s| s.buttons = buttons::A);
		let mut report = [0; 17];
		report[0] = 1;
		report[14] = 1;
		let held = uhid::input2(&report);
		loop {
			if let Err(e) = uhid::write(&pad.shared.fd, &held) {
				assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock);
				break;
			}
		}
		// Ask for a feature report while the outbound socket is full.
		let mut query = vec![0; uhid::EVENT_SIZE];
		query[..4].copy_from_slice(&9u32.to_ne_bytes()); // UHID_GET_REPORT
		query[4..8].copy_from_slice(&123u32.to_ne_bytes());
		uhid::write(&peer, &query).unwrap();
		std::thread::sleep(Duration::from_millis(1100));
		pad.update(|s| s.buttons = 0);
		let (mut released, mut replied) = (false, false);
		let until = Instant::now() + Duration::from_secs(2);
		let mut buf = vec![0; uhid::EVENT_SIZE];
		while Instant::now() < until {
			match rustix::io::read(&peer, &mut buf) {
				Ok(n) if n == buf.len() => {
					let kind = u32::from_ne_bytes(buf[..4].try_into().unwrap());
					released |= kind == 12 && buf[20] == 0;
					replied |= kind == 10 && buf[4..8] == 123u32.to_ne_bytes();
					if released && replied {
						return;
					}
				},
				Ok(_) => (),
				Err(rustix::io::Errno::AGAIN) => std::thread::sleep(Duration::from_millis(1)),
				Err(e) => panic!("{e}"),
			}
		}
		panic!("after draining: released={released}, replied={replied}");
	}

	#[test]
	fn hat_follows_the_dpad() {
		let hat = |buttons| {
			PadState {
				buttons,
				..Default::default()
			}
			.hat()
		};
		assert_eq!(hat(0), 8);
		assert_eq!(hat(buttons::UP), 0);
		assert_eq!(hat(buttons::UP | buttons::RIGHT), 1);
		assert_eq!(hat(buttons::RIGHT), 2);
		assert_eq!(hat(buttons::DOWN | buttons::RIGHT), 3);
		assert_eq!(hat(buttons::DOWN), 4);
		assert_eq!(hat(buttons::DOWN | buttons::LEFT), 5);
		assert_eq!(hat(buttons::LEFT), 6);
		assert_eq!(hat(buttons::UP | buttons::LEFT), 7);
		assert_eq!(hat(buttons::UP | buttons::DOWN), 8);
	}

	#[test]
	fn axes() {
		assert_eq!(axis_u8(-32768), 0);
		assert_eq!(axis_u8(0), 128);
		assert_eq!(axis_u8(32767), 255);
		assert_eq!(axis_u8_inverted(0), 128);
		assert_eq!(axis_u8_inverted(32767), 0);
		assert_eq!(axis_u8_inverted(-32768), 255);
		assert_eq!(scale_i16(1e9, 1.0), 32767);
		assert_eq!(scale_i16(-1.5, 2.0), -3);
	}
}
