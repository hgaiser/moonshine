//! The session's own `pipewire` and `wireplumber`.
//!
//! They run in the session's folder (`$XDG_RUNTIME_DIR/<session>`), with an environment of their
//! own: their sockets, configuration and state stay in that folder, and they do not use the
//! desktop's session bus. So they cannot reach the desktop's sound cards, and the desktop's
//! PipeWire does not see them.
//!
//! - `pipewire` runs the graph, with PipeWire's PulseAudio server in the same process. Its socket
//!   is `<session>/pipewire-0`, and the PulseAudio socket is `<session>/pulse/native`.
//! - `wireplumber` links the applications' streams to Moonshine's sink and microphone. Its
//!   profile has no device monitors, so it does not open the computer's sound cards, cameras or
//!   Bluetooth devices. WirePlumber 0.4 (Ubuntu 24.04) reads Lua files instead of the profile, so
//!   the folder has both: each version ignores the other's.

use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The oldest WirePlumber whose configuration Moonshine can give.
const MIN_WIREPLUMBER: (u32, u32) = (0, 4);

/// How long `pipewire` has to create its socket.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a daemon has to stop, before it is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// The graph: the native protocol, PipeWire's PulseAudio server, and a timer that drives the graph.
/// No device monitors: the session has no sound card. Moonshine creates the sink and the
/// microphone itself, as streams.
const PIPEWIRE_CONF: &str = r#"# Moonshine's PipeWire for one session. Moonshine writes this file at each session.
context.properties = {
    core.daemon = true
    core.name = pipewire-0
    link.max-buffers = 16
    default.clock.rate = 48000
    default.clock.allowed-rates = [ 48000 ]
    default.clock.quantum = 240
    default.clock.min-quantum = 64
    default.clock.max-quantum = 2048
    settings.check-quantum = true
    settings.check-rate = true
}
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    audio.adapt = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-rt
        args = { nice.level = -11 rt.prio = 88 }
        flags = [ ifexists nofail ]
    }
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-profiler }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access args = { } }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
    { name = libpipewire-module-protocol-pulse }
]
pulse.properties = {
    server.address = [ "unix:native" ]
}
stream.properties = {
    adapter.auto-port-config = { mode = dsp }
}
context.objects = [
    { factory = spa-node-factory
        args = {
            factory.name = support.node.driver
            node.name = Dummy-Driver
            node.group = pipewire.dummy
            priority.driver = 20000
        }
    }
    { factory = spa-node-factory
        args = {
            factory.name = support.node.driver
            node.name = Freewheel-Driver
            priority.driver = 19000
            node.group = pipewire.freewheel
            node.freewheel = true
        }
    }
]
"#;

/// WirePlumber's profile: no device monitors, and nothing that needs the session bus.
const WIREPLUMBER_CONF: &str = r#"# Moonshine's WirePlumber for one session. Moonshine writes this file at each session.
wireplumber.profiles = {
  main = {
    monitor.alsa = disabled
    monitor.alsa-midi = disabled
    monitor.bluez = disabled
    monitor.bluez-midi = disabled
    monitor.bluez.seat-monitoring = disabled
    monitor.v4l2 = disabled
    monitor.libcamera = disabled
    support.dbus = disabled
    support.reserve-device = disabled
    support.logind = disabled
    support.portal-permissionstore = disabled
  }
}
"#;

/// The same for WirePlumber 0.4: these replace its own files of the same name, which enable the
/// device monitors.
const WIREPLUMBER_04_CONF: [(&str, &str); 2] = [
	(
		"main.lua.d",
		r#"-- Moonshine's WirePlumber 0.4 for one session. Moonshine writes this file at each session.
load_module("metadata")
default_access.properties["enable-flatpak-portal"] = false
default_access.enable()
device_defaults.enable()
stream_defaults.enable()
load_script("intended-roles.lua")
load_script("suspend-node.lua")
"#,
	),
	("bluetooth.lua.d", "-- Moonshine's session has no Bluetooth devices.\n"),
];

/// Where the session's PipeWire keeps its files.
#[derive(Clone, Debug)]
pub(crate) struct Layout {
	/// The session's folder: the daemons' `$XDG_RUNTIME_DIR`.
	pub runtime_dir: PathBuf,
	/// Configuration and state, in `<session>/pipewire`.
	pub own_dir: PathBuf,
}

impl Layout {
	pub fn new(session_dir: &Path) -> Self {
		Self {
			runtime_dir: session_dir.to_path_buf(),
			own_dir: session_dir.join("pipewire"),
		}
	}

	/// The PipeWire socket, for the applications and Moonshine.
	pub fn socket(&self) -> PathBuf {
		self.runtime_dir.join("pipewire-0")
	}

	/// The PulseAudio socket of PipeWire's PulseAudio server.
	pub fn pulse_socket(&self) -> PathBuf {
		self.runtime_dir.join("pulse").join("native")
	}

	/// Not `pipewire.conf`: PipeWire would also load the host's `pipewire.conf.d` drop-ins.
	fn pipewire_conf(&self) -> PathBuf {
		self.own_dir.join("moonshine-session.conf")
	}

	fn config_home(&self) -> PathBuf {
		self.own_dir.join("config")
	}

	fn state_home(&self) -> PathBuf {
		self.own_dir.join("state")
	}

	/// Write the configuration, and remove the sockets of an earlier session.
	fn prepare(&self) -> std::io::Result<()> {
		let wireplumber_home = self.config_home().join("wireplumber");
		let wireplumber_dir = wireplumber_home.join("wireplumber.conf.d");
		std::fs::create_dir_all(&wireplumber_dir)?;
		std::fs::create_dir_all(self.state_home())?;
		std::fs::create_dir_all(self.runtime_dir.join("pulse"))?;
		std::fs::write(self.pipewire_conf(), PIPEWIRE_CONF)?;
		std::fs::write(wireplumber_dir.join("99-moonshine.conf"), WIREPLUMBER_CONF)?;
		for (dir, conf) in WIREPLUMBER_04_CONF {
			let dir = wireplumber_home.join(dir);
			std::fs::create_dir_all(&dir)?;
			std::fs::write(dir.join("90-enable-all.lua"), conf)?;
		}
		for stale in [
			self.socket(),
			self.runtime_dir.join("pipewire-0.lock"),
			self.runtime_dir.join("pipewire-0-manager"),
			self.runtime_dir.join("pipewire-0-manager.lock"),
			self.pulse_socket(),
			self.runtime_dir.join("pulse").join("pid"),
		] {
			let _ = std::fs::remove_file(stale);
		}
		Ok(())
	}

	/// The daemons' environment: only their own folders, and no session bus.
	fn envs(&self) -> Vec<(&'static str, String)> {
		let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_string());
		let mut envs = vec![
			("PATH", path),
			("XDG_RUNTIME_DIR", self.runtime_dir.display().to_string()),
			("PIPEWIRE_RUNTIME_DIR", self.runtime_dir.display().to_string()),
			("XDG_CONFIG_HOME", self.config_home().display().to_string()),
			("XDG_STATE_HOME", self.state_home().display().to_string()),
			("DBUS_SESSION_BUS_ADDRESS", "disabled:".to_string()),
			("PIPEWIRE_LOG_SYSTEMD", "false".to_string()),
		];
		if let Ok(home) = std::env::var("HOME") {
			envs.push(("HOME", home));
		}
		envs
	}
}

/// The running daemons. Dropping them stops them.
pub(crate) struct Daemons {
	wireplumber: Option<Child>,
	pipewire: Option<Child>,
}

impl Daemons {
	/// Start `pipewire` and `wireplumber`, and wait for the PipeWire socket.
	///
	/// The daemons get `SIGTERM` when the calling thread ends, so call this on a thread that lives
	/// as long as the session's audio.
	pub fn start(layout: &Layout) -> Result<Self, String> {
		check_wireplumber()?;
		layout
			.prepare()
			.map_err(|e| format!("cannot write the configuration in {}: {e}", layout.own_dir.display()))?;

		let mut daemons = Self {
			wireplumber: None,
			pipewire: None,
		};
		let mut pipewire = daemon_command("pipewire", layout);
		pipewire.arg("-c").arg(layout.pipewire_conf());
		daemons.pipewire = Some(spawn(pipewire, "pipewire")?);

		let started = Instant::now();
		while !layout.socket().exists() {
			if started.elapsed() > SOCKET_TIMEOUT {
				return Err(format!("pipewire did not create {}", layout.socket().display()));
			}
			if let Some(Ok(Some(status))) = daemons.pipewire.as_mut().map(Child::try_wait) {
				return Err(format!("pipewire exited ({status})"));
			}
			std::thread::sleep(Duration::from_millis(10));
		}

		daemons.wireplumber = Some(spawn(daemon_command("wireplumber", layout), "wireplumber")?);
		Ok(daemons)
	}

	/// Whether a daemon exited.
	pub fn exited(&mut self) -> Option<String> {
		for (name, child) in [("wireplumber", &mut self.wireplumber), ("pipewire", &mut self.pipewire)] {
			if let Some(Ok(Some(status))) = child.as_mut().map(Child::try_wait) {
				return Some(format!("{name} exited ({status})"));
			}
		}
		None
	}
}

impl Drop for Daemons {
	fn drop(&mut self) {
		// WirePlumber first: it is a client of pipewire.
		for child in [self.wireplumber.take(), self.pipewire.take()].into_iter().flatten() {
			stop(child);
		}
	}
}

fn daemon_command(program: &str, layout: &Layout) -> Command {
	let mut command = Command::new(program);
	command
		.env_clear()
		.envs(layout.envs())
		.current_dir(&layout.runtime_dir)
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped());
	// SAFETY: prctl is async-signal-safe.
	unsafe {
		command.pre_exec(|| {
			// Stop with Moonshine, also when it does not stop cleanly.
			if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
				return Err(std::io::Error::last_os_error());
			}
			Ok(())
		});
	}
	command
}

fn spawn(mut command: Command, name: &'static str) -> Result<Child, String> {
	let mut child = command.spawn().map_err(|e| format!("cannot start {name}: {e}"))?;
	if let Some(stdout) = child.stdout.take() {
		forward_log(stdout, name);
	}
	if let Some(stderr) = child.stderr.take() {
		forward_log(stderr, name);
	}
	Ok(child)
}

/// The daemon's lines, in Moonshine's log.
fn forward_log(pipe: impl std::io::Read + Send + 'static, name: &'static str) {
	let _ = std::thread::Builder::new().name(format!("{name}-log")).spawn(move || {
		for line in BufReader::new(pipe).lines().map_while(Result::ok) {
			// PipeWire marks errors with `[E]` (or `E` in WirePlumber), warnings with `W`.
			let level = line.trim_start().trim_start_matches('[').chars().next();
			match level {
				Some('E') | Some('W') => tracing::debug!(target: "moonshine::pipewire", "{name}: {line}"),
				_ => tracing::trace!(target: "moonshine::pipewire", "{name}: {line}"),
			}
		}
	});
}

fn stop(mut child: Child) {
	let pid = child.id() as libc::pid_t;
	// SAFETY: the child is ours and has not been reaped, so its pid is still its own.
	unsafe { libc::kill(pid, libc::SIGTERM) };
	let started = Instant::now();
	while started.elapsed() < STOP_TIMEOUT {
		if let Ok(Some(_)) = child.try_wait() {
			return;
		}
		std::thread::sleep(Duration::from_millis(10));
	}
	let _ = child.kill();
	let _ = child.wait();
}

/// Whether `pipewire` and a WirePlumber that reads Moonshine's profile are installed.
pub(crate) fn check_wireplumber() -> Result<(u32, u32, u32), String> {
	if which("pipewire").is_none() {
		return Err("pipewire is not installed".to_string());
	}
	if which("wireplumber").is_none() {
		return Err("wireplumber is not installed".to_string());
	}
	let output = Command::new("wireplumber")
		.arg("--version")
		.env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
		.stdin(Stdio::null())
		.output()
		.map_err(|e| format!("cannot run wireplumber --version: {e}"))?;
	let text = String::from_utf8_lossy(&output.stdout);
	let version = parse_wireplumber_version(&text)
		.ok_or_else(|| format!("cannot read the WirePlumber version from {:?}", text.trim()))?;
	if (version.0, version.1) < MIN_WIREPLUMBER {
		return Err(format!(
			"WirePlumber {}.{}.{} is older than {}.{}",
			version.0, version.1, version.2, MIN_WIREPLUMBER.0, MIN_WIREPLUMBER.1
		));
	}
	Ok(version)
}

/// The version in `wireplumber --version`'s "Compiled with libwireplumber 0.5.21".
fn parse_wireplumber_version(text: &str) -> Option<(u32, u32, u32)> {
	let line = text.lines().find(|line| line.contains("libwireplumber"))?;
	let version = line.split_whitespace().last()?;
	let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
	Some((parts.next()??, parts.next()??, parts.next().flatten().unwrap_or(0)))
}

fn which(program: &str) -> Option<PathBuf> {
	std::env::var_os("PATH")?
		.to_str()?
		.split(':')
		.map(|dir| Path::new(dir).join(program))
		.find(|path| path.is_file())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_wireplumber_version_is_read() {
		let text = "wireplumber\nCompiled with libwireplumber 0.5.21\nLinked with libwireplumber 0.5.21\n";
		assert_eq!(parse_wireplumber_version(text), Some((0, 5, 21)));
		assert_eq!(
			parse_wireplumber_version("Compiled with libwireplumber 0.4.17"),
			Some((0, 4, 17))
		);
		assert_eq!(parse_wireplumber_version("something else"), None);
	}

	#[test]
	fn the_daemons_get_no_session_bus_and_their_own_folders() {
		let layout = Layout::new(Path::new("/run/user/1000/moonshine"));
		let envs = layout.envs();
		let get = |key: &str| envs.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_str());
		assert_eq!(get("DBUS_SESSION_BUS_ADDRESS"), Some("disabled:"));
		assert_eq!(get("XDG_RUNTIME_DIR"), Some("/run/user/1000/moonshine"));
		assert_eq!(get("XDG_STATE_HOME"), Some("/run/user/1000/moonshine/pipewire/state"));
		assert_eq!(get("XDG_CONFIG_HOME"), Some("/run/user/1000/moonshine/pipewire/config"));
		assert_eq!(
			layout.pulse_socket(),
			Path::new("/run/user/1000/moonshine/pulse/native")
		);
		assert_eq!(layout.socket(), Path::new("/run/user/1000/moonshine/pipewire-0"));
	}

	#[test]
	fn the_profile_turns_the_device_monitors_off() {
		for monitor in ["monitor.alsa", "monitor.bluez", "monitor.v4l2", "monitor.libcamera"] {
			assert!(WIREPLUMBER_CONF.contains(&format!("{monitor} = disabled")), "{monitor}");
		}
		for (dir, conf) in WIREPLUMBER_04_CONF {
			assert!(!conf.contains("monitor"), "{dir}");
		}
		assert!(!PIPEWIRE_CONF.contains("api.alsa"));
	}
}
