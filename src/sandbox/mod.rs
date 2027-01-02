//! The sandbox that every application runs in, built with bubblewrap (`bwrap`).
//!
//! An application:
//!
//! - sees only the gamepads of its own session: its `/dev/input` starts empty, and a helper
//!   process mounts each pad of the session into it while the application runs;
//! - runs in its own PID namespace under a small init process, so stopping the session stops every
//!   process of the application, also the ones that forked into the background;
//! - gets a systemd user manager and a session bus of its own, when systemd is installed and
//!   Moonshine's cgroup is delegated (see `user_manager.rs`);
//! - can have a profile: its own home folder, so that for example Steam in the stream can use
//!   another account than Steam on the desktop.
//!
//! The sandbox is not a security boundary. The application can still write to the user's files
//! (outside a profile) and talk to the session bus. It stops well-behaved games from taking pads
//! that are not theirs.
//!
//! See `spikes/bwrap/README.md` in the repository for the tests behind this design.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

mod device_helper;
mod devices;
mod fuse;
mod host_commands;
mod hostdev;
mod init;
mod launcher;
pub mod profiles;
mod suspend;
mod uinput_proxy;
mod user_manager;

pub(crate) use launcher::{LaunchSpec, SandboxedApplication};
pub(crate) use suspend::Suspender;

/// The name suffix of the sandbox's pads. The udev rule (`72-moonshine-isolation.rules`) matches
/// the input nodes by this name or by the HID device's `phys`: the HID drivers leave `phys` empty
/// on their input devices (the HID device keeps it, in `HID_PHYS`), and some name their input
/// devices themselves (the Switch Pro Controller's driver).
pub(crate) const NAME_SUFFIX: &str = " (sandbox)";

/// The argument that makes the Moonshine binary run the sandbox's init process.
const INIT_ARG: &str = "__moonshine-sandbox-init";

/// The argument that makes the Moonshine binary run the device helper process.
const DEVICES_ARG: &str = "__moonshine-sandbox-devices";

/// How long an application gets to exit after Moonshine asks it to stop, by default.
const DEFAULT_STOP_TIMEOUT_SECS: u64 = 5;

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's `skip_serializing_if` passes a reference.
fn is_default_stop_timeout_secs(secs: &u64) -> bool {
	*secs == DEFAULT_STOP_TIMEOUT_SECS
}

/// The `[sandbox]` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
	/// The old switch for the sandbox. Applications always run in a sandbox now; Moonshine warns
	/// when a configuration still sets it.
	#[serde(default, rename = "enabled", skip_serializing)]
	pub deprecated_enabled: Option<bool>,

	/// More device nodes or folders to make visible in the sandbox's `/dev`, for example
	/// `/dev/ttyACM0`. The GPU, `/dev/fuse`, `/dev/ntsync` and sound devices are always there.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub devices: Vec<PathBuf>,

	/// Files and folders of the host that the applications must not see, for example
	/// Moonshine's own private key. In the sandbox, a folder is empty and a file cannot be
	/// opened. `~` and environment variables are expanded; paths that do not exist are skipped.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub hide: Vec<PathBuf>,

	/// Seconds that the application gets to exit when the stream stops, before Moonshine kills
	/// it. Moonshine sends SIGTERM to every process in the sandbox, and SIGKILL after this time.
	/// Raise it for applications that save for longer when they exit.
	#[serde(skip_serializing_if = "is_default_stop_timeout_secs")]
	pub stop_timeout_secs: u64,
}

impl Default for SandboxConfig {
	fn default() -> Self {
		Self {
			deprecated_enabled: None,
			devices: Vec::new(),
			hide: Vec::new(),
			stop_timeout_secs: DEFAULT_STOP_TIMEOUT_SECS,
		}
	}
}

impl SandboxConfig {
	/// The time that the application gets to exit, before SIGKILL.
	pub(crate) fn stop_timeout(&self) -> std::time::Duration {
		std::time::Duration::from_secs(self.stop_timeout_secs)
	}
}

/// Run a sandbox helper process if this process was started as one, and exit.
///
/// Moonshine starts itself again for two helpers: the init process inside the sandbox, and the
/// helper that mounts the session's pads into it. Call this first in `main`, before any thread
/// starts (so before a tokio runtime): the device helper must be single-threaded to enter the sandbox's
/// namespaces. If the process was not started as a helper, this returns and does nothing.
///
/// A program that uses Moonshine as a library and turns the sandbox on must call it too.
pub fn run_helper_if_requested() {
	let mut args = std::env::args_os();
	let program = args.next().unwrap_or_default();
	let mut args = args.map(|a| a.to_string_lossy().into_owned());
	if fuse::is_fusermount(&program) {
		std::process::exit(fuse::run(&args.collect::<Vec<_>>()));
	}
	let Some(first) = args.next() else {
		return;
	};
	let rest: Vec<String> = args.collect();
	if first == INIT_ARG {
		std::process::exit(init::run(&rest));
	}
	if first == DEVICES_ARG {
		std::process::exit(device_helper::run(&rest));
	}
}

/// Check that bubblewrap can create a sandbox, and a sandbox in it (Steam's games need that). On
/// success, returns the path of `bwrap`. On failure, returns what is wrong and how to fix it.
/// Blocking: it runs `bwrap`.
pub fn check() -> Result<PathBuf, String> {
	let bwrap = which::which("bwrap").map_err(|_| {
		"bubblewrap (bwrap) is not installed. Moonshine starts every application in a bubblewrap sandbox: install the bubblewrap package.".to_string()
	})?;
	// On Ubuntu 26.04, AppArmor allows the outer sandbox but takes the capabilities that the inner one
	// needs. On Ubuntu 24.04, it does not allow the outer one.
	let output = std::process::Command::new(&bwrap)
		.args([
			"--unshare-user",
			"--unshare-pid",
			"--bind",
			"/",
			"/",
			"--dev",
			"/dev",
			"--proc",
			"/proc",
		])
		.arg(&bwrap)
		.args(["--unshare-user", "--dev-bind", "/", "/", "true"])
		.stdin(std::process::Stdio::null())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::piped())
		.output()
		.map_err(|e| format!("Cannot run bubblewrap ({}): {e}", bwrap.display()))?;
	if !output.status.success() {
		return Err(format!(
			"bubblewrap cannot create a sandbox, or a sandbox in it (Steam's games need that): {}. Unprivileged user namespaces must be allowed. On Ubuntu, install Moonshine's AppArmor profile: see TIPS.md.",
			String::from_utf8_lossy(&output.stderr).trim()
		));
	}
	Ok(bwrap)
}

/// Whether a Steam client runs outside any sandbox: a process in Moonshine's own PID namespace has
/// `~/.steam/steam.pipe` open (the check `steam.sh` uses). A client in a sandbox has its own PID
/// namespace. Blocking: it reads `/proc`.
pub(crate) fn host_steam_client_running() -> bool {
	let Some(pipe) = dirs::home_dir().map(|home| home.join(".steam/steam.pipe")) else {
		return false;
	};
	let Ok(own_namespace) = std::fs::read_link("/proc/self/ns/pid") else {
		return false;
	};
	let Ok(processes) = std::fs::read_dir("/proc") else {
		return false;
	};
	processes.filter_map(Result::ok).any(|process| {
		let path = process.path();
		if !process
			.file_name()
			.to_string_lossy()
			.chars()
			.all(|c| c.is_ascii_digit())
		{
			return false;
		}
		if std::fs::read_link(path.join("ns/pid")).ok().as_ref() != Some(&own_namespace) {
			return false;
		}
		std::fs::read_dir(path.join("fd")).is_ok_and(|fds| {
			fds.filter_map(Result::ok)
				.any(|fd| std::fs::read_link(fd.path()).is_ok_and(|target| target == pipe))
		})
	})
}

/// A name for the devices of one session. The kernel shows every device to all containers, so a
/// Moonshine in another container must not take them for its own.
pub(crate) fn unique_device_name(session_name: &str) -> String {
	let id = uuid::Uuid::new_v4().simple().to_string();
	format!("{session_name}-{}", &id[..8])
}

/// The pads of a session are tagged with this `phys` prefix, so the udev rule and the device task
/// can recognize them.
pub(crate) fn device_tag(device_name: &str) -> String {
	format!("moonshine/{device_name}/")
}

/// Run `command` in a sandbox for the session `session_name` (no compositor, the caller's
/// environment and output), and wait until it exits. For tests and tools such as
/// `moonshine-sandbox-test`. Call [`run_helper_if_requested`] first in `main`.
#[doc(hidden)]
pub async fn run_test_sandbox(
	session_name: &str,
	command: &[String],
	host_gamepads: bool,
	steam_integration: bool,
	pre_commands: &[Vec<String>],
	post_commands: &[Vec<String>],
) -> Result<(), ()> {
	let config = SandboxConfig::default();
	let inherit = Some("inherit".to_string());
	let stop = async_shutdown::ShutdownManager::new();
	let application = SandboxedApplication::spawn(
		LaunchSpec {
			sandbox: &config,
			name: session_name,
			session_name,
			device_name: session_name,
			command,
			envs: std::env::vars().map(|(key, value)| format!("{key}={value}")).collect(),
			working_directory: None,
			pre_commands,
			post_commands,
			stdout: &inherit,
			stderr: &inherit,
			host_gamepads,
			steam_integration,
			launch_timeout: std::time::Duration::from_millis(200),
			gamepads: 0,
			profile_home: None,
		},
		stop.clone(),
	)
	.await?;
	stop.wait_shutdown_triggered().await;
	drop(application);
	Ok(())
}

/// The kind of a [`TestGamepad`].
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestPadKind {
	Xbox,
	DualSense,
	DualShock4,
	SwitchPro,
	SteamController,
}

/// A virtual pad tagged for the sandbox of `session_name`, for tests and tools such as
/// `moonshine-bench`. The pad is removed when this is dropped.
#[doc(hidden)]
pub struct TestGamepad {
	pad: crate::session::stream::control::input::gamepad::Pad,
	feedback: std::sync::mpsc::Receiver<String>,
}

#[doc(hidden)]
impl TestGamepad {
	/// An Xbox pad or, with `playstation`, a DualSense, which needs vhci-hcd.
	pub fn new(session_name: &str, index: u8, playstation: bool) -> Result<Self, String> {
		let kind = if playstation {
			TestPadKind::DualSense
		} else {
			TestPadKind::Xbox
		};
		Self::with_kind(session_name, index, kind)
	}

	/// A pad of the given kind, made as a session makes it.
	pub fn with_kind(session_name: &str, index: u8, kind: TestPadKind) -> Result<Self, String> {
		use crate::session::stream::control::input::gamepad::Pad;
		use crate::session::stream::control::input::virtual_pad::usb::UsbPad;
		use crate::session::stream::control::input::virtual_pad::{Feedback, ProfileKind, VirtualPad};
		use crate::usb::vhci::{self, Vhci};

		let tag = device_tag(session_name);
		let (sender, feedback) = std::sync::mpsc::channel();
		let on_feedback = move |f: Feedback| {
			let _ = sender.send(format!("{f:?}"));
		};
		let kind = match kind {
			TestPadKind::Xbox => ProfileKind::XboxOne,
			TestPadKind::DualSense => ProfileKind::DualSense,
			TestPadKind::DualShock4 => ProfileKind::DualShock4,
			TestPadKind::SwitchPro => ProfileKind::SwitchPro,
			TestPadKind::SteamController => ProfileKind::SteamController,
		};
		let mac = [0x00, 0x11, 0x22, 0x33, index, 0x00];
		let pad = if kind.is_wired() {
			let vhci = Vhci::new(vhci::CONTROLLER);
			UsbPad::new(vhci, kind, &tag, mac, on_feedback).map(Pad::Usb)
		} else {
			let phys = format!("{tag}{index}");
			let name = format!("{}{NAME_SUFFIX}", kind.name());
			VirtualPad::new(&name, &phys, mac, on_feedback).map(Pad::Uhid)
		}
		.map_err(|e| e.to_string())?;
		Ok(Self { pad, feedback })
	}

	/// Set the pad's state: Moonlight's button flags, sticks (X right, Y up), triggers,
	/// acceleration (m/s²) and angular speed (degrees per second) in SDL's axes.
	pub fn set(
		&self,
		buttons: u32,
		sticks: [(i16, i16); 2],
		triggers: (u8, u8),
		accel: Option<[f32; 3]>,
		gyro: Option<[f32; 3]>,
	) {
		self.pad.update(|state| {
			state.buttons = buttons;
			state.left_stick = sticks[0];
			state.right_stick = sticks[1];
			(state.left_trigger, state.right_trigger) = triggers;
			if let Some(accel) = accel {
				state.accel = accel;
			}
			if let Some(gyro) = gyro {
				state.gyro = gyro;
			}
		});
	}

	/// The pad's nodes, once the driver made them (waits for up to a few seconds).
	pub fn nodes(&self) -> Vec<String> {
		self.pad.nodes()
	}

	/// The feedback (rumble, LED, trigger effects) that programs sent since the last call.
	pub fn feedback(&self) -> Vec<String> {
		self.feedback.try_iter().collect()
	}
}
