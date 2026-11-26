//! An optional sandbox for applications, built with bubblewrap (`bwrap`).
//!
//! With the sandbox on, an application:
//!
//! - sees only the gamepads of its own session: its `/dev/input` starts empty, and a keeper
//!   process mounts each pad of the session into it while the application runs;
//! - runs in its own PID namespace under a small init process, so stopping the session stops every
//!   process of the application, also the ones that forked into the background;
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

mod devices;
mod init;
mod keeper;
mod launcher;
pub mod profiles;

pub(crate) use devices::announce as announce_nodes;
pub(crate) use launcher::{LaunchSpec, SandboxedApplication};

/// The name suffix of the sandbox's pads. The udev rule (`72-moonshine-isolation.rules`) matches
/// the input nodes by this name: inputtino does not set `phys` for uinput pads, and the DualSense
/// driver leaves `phys` empty on its input devices (the HID device keeps it, in `HID_PHYS`).
pub(crate) const NAME_SUFFIX: &str = " (sandbox)";

/// The argument that makes the Moonshine binary run the sandbox's init process.
const INIT_ARG: &str = "__moonshine-sandbox-init";

/// The argument that makes the Moonshine binary run the keeper process.
const KEEPER_ARG: &str = "__moonshine-sandbox-keeper";

/// The `[sandbox]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
	/// Whether applications run in a sandbox, with only the gamepads of their own session.
	pub enabled: bool,

	/// More device nodes or folders to make visible in the sandbox's `/dev`, for example
	/// `/dev/ttyACM0`. The GPU, `/dev/fuse`, `/dev/ntsync` and sound devices are always there.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub devices: Vec<PathBuf>,
}

impl SandboxConfig {
	pub fn is_default(&self) -> bool {
		self == &Self::default()
	}
}

/// Run a sandbox helper process if this process was started as one, and exit.
///
/// Moonshine starts itself again for two helpers: the init process inside the sandbox, and the
/// keeper that mounts the session's pads into it. Call this first in `main`, before any thread
/// starts (so before a tokio runtime): the keeper must be single-threaded to enter the sandbox's
/// namespaces. If the process was not started as a helper, this returns and does nothing.
///
/// A program that uses Moonshine as a library and turns the sandbox on must call it too.
pub fn run_helper_if_requested() {
	let mut args = std::env::args_os().skip(1);
	let Some(first) = args.next() else {
		return;
	};
	let rest: Vec<String> = args.map(|a| a.to_string_lossy().into_owned()).collect();
	if first == INIT_ARG {
		std::process::exit(init::run(&rest));
	}
	if first == KEEPER_ARG {
		std::process::exit(keeper::run(&rest));
	}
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

/// The pads of a session are tagged with this `phys` prefix, so the udev rule and the device task
/// can recognize them.
pub(crate) fn device_tag(session_name: &str) -> String {
	format!("moonshine/{session_name}/")
}

/// A virtual pad tagged for the sandbox of `session_name`, for tests and tools such as
/// `moonshine-bench`. The pad is removed when this is dropped.
#[doc(hidden)]
pub struct TestGamepad(#[allow(dead_code)] inputtino::Joypad);

#[doc(hidden)]
impl TestGamepad {
	/// An Xbox pad (uinput) or, with `playstation`, a DualSense (uhid, with a `hidraw` node).
	pub fn new(session_name: &str, index: u8, playstation: bool) -> Result<Self, String> {
		let phys = format!("{}{index}", device_tag(session_name));
		let uniq = format!("00:11:22:33:{index:02x}");
		let pad = if playstation {
			let name = format!("Moonshine PS5 controller{NAME_SUFFIX}");
			let definition = inputtino::DeviceDefinition::new(&name, 0x054C, 0x0CE6, 0x8111, &phys, &uniq);
			inputtino::Joypad::PS5(inputtino::PS5Joypad::new(&definition).map_err(|e| e.to_string())?)
		} else {
			let name = format!("Moonshine XOne controller{NAME_SUFFIX}");
			let definition = inputtino::DeviceDefinition::new(&name, 0x045e, 0x02dd, 0x0100, &phys, &uniq);
			let pad = inputtino::XboxOneJoypad::new(&definition).map_err(|e| e.to_string())?;
			if let Ok(nodes) = pad.get_nodes() {
				let nodes: Vec<String> = nodes.iter().map(|n| n.to_string_lossy().into_owned()).collect();
				announce_nodes(&device_tag(session_name), &nodes);
			}
			inputtino::Joypad::XboxOne(pad)
		};
		Ok(Self(pad))
	}
}
