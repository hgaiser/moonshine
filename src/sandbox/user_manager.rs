//! A systemd user manager of the sandbox's own.
//!
//! Applications such as `start-cosmic` run `systemctl --user`. The host's user manager does not
//! answer it in the sandbox: systemctl refuses a manager that is not in its PID namespace. So,
//! when systemd is installed, the sandbox gets its own `systemd --user`:
//!
//! - in a private `$XDG_RUNTIME_DIR` (a tmpfs), so that its sockets cannot replace the desktop's.
//!   Its D-Bus socket is the applications' session bus, so that `systemctl --user` and the D-Bus
//!   clients of systemd reach the same manager;
//! - in a cgroup of its own, below Moonshine's. A user manager must create its own cgroups, so
//!   this needs a delegated cgroup (`Delegate=yes` in Moonshine's service);
//! - with a target of Moonshine's own instead of `default.target`, so that it does not start the
//!   desktop's user services. PipeWire is masked: it would take the audio of the games, which
//!   must go to the session's own PipeWire (bound into the private runtime folder).
//!
//! The init (PID 1 of the sandbox) starts the manager before the application, and waits until it
//! is ready. When the application exits, the init stops it with every other process. When the
//! manager does not get ready, the application gets the desktop's session bus, as before: it is in
//! the private runtime folder at [`HOST_BUS`].

use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Where systemd's binary is, on the distributions that have it.
const SYSTEMD_PATHS: &[&str] = &[
	"/usr/lib/systemd/systemd",
	"/lib/systemd/systemd",
	"/run/current-system/systemd/lib/systemd/systemd",
];

/// The target that the sandbox's manager starts.
const TARGET: &str = "moonshine-sandbox.target";

const TARGET_UNIT: &str = "\
[Unit]
Description=Moonshine sandbox
Documentation=https://github.com/hgaiser/moonshine
Wants=dbus.socket
After=dbus.socket
";

/// Units that the sandbox's manager must not start: a PipeWire in the sandbox would take the
/// games' audio.
const MASKED_UNITS: &[&str] = &[
	"pipewire.socket",
	"pipewire.service",
	"pipewire-pulse.socket",
	"pipewire-pulse.service",
	"wireplumber.service",
	"pulseaudio.socket",
	"pulseaudio.service",
];

/// The accessibility service, with its settings in memory. It writes "accessibility is on" to the
/// user's settings when a program listens ([`crate::session::accessibility`] does), and those are
/// the desktop's too.
const ACCESSIBILITY_UNIT: &str = "at-spi-dbus-bus.service.d";
const ACCESSIBILITY_SETTINGS: &str = "[Service]\nEnvironment=GSETTINGS_BACKEND=memory\n";

/// The bus must not start the desktop's notification service. KDE Plasma's only waits until a Plasma
/// desktop shows the notifications, so an application that sends one would wait for minutes. With
/// this file, which comes before the system's, it gets an error at once. A desktop in the sandbox
/// that takes the name itself still gets the notifications.
const NOTIFICATIONS_SERVICE: &str = "org.freedesktop.Notifications.service";
const NOTIFICATIONS: &str = "[D-BUS Service]\nName=org.freedesktop.Notifications\nExec=/bin/false\n";

/// How long the init waits for the manager to be ready. It needs about 100 ms.
const READY_TIMEOUT: Duration = Duration::from_secs(5);

/// The init's socket for the manager's `READY=1`, in the private runtime folder.
const NOTIFY_SOCKET: &str = ".moonshine-notify";

/// The desktop's session bus, in the private runtime folder.
pub(super) const HOST_BUS: &str = ".moonshine-host-bus";

/// What the init needs to start the manager.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct UserManagerSpec {
	/// systemd's binary.
	pub systemd: String,
	/// The private `$XDG_RUNTIME_DIR`.
	pub runtime_dir: String,
	/// The cgroup (v2 path) that bwrap moves into. When the init is not in it, the move failed,
	/// and the manager does not start.
	pub cgroup: String,
	/// The desktop's session bus, for the application when the manager does not get ready.
	#[serde(default)]
	pub fallback_bus: Option<String>,
}

/// systemd's binary, if it is installed. Symlinks are resolved: on NixOS, the sandbox gets the
/// path in the store.
pub(super) fn find_systemd() -> Option<PathBuf> {
	let path = SYSTEMD_PATHS.iter().map(PathBuf::from).find(|path| path.is_file())?;
	Some(path.canonicalize().unwrap_or(path))
}

/// A cgroup for one sandbox, below Moonshine's own. Removed when it drops.
pub(super) struct SandboxCgroup {
	path: PathBuf,
	/// The v2 path, as `/proc/self/cgroup` shows it.
	cgroup: String,
	/// Its `cgroup.procs`, open for writing. bwrap writes `0` to it before it runs, to move
	/// itself in.
	procs: OwnedFd,
}

impl SandboxCgroup {
	/// Create a cgroup for the sandbox of `session_name`. Fails when Moonshine's cgroup is not
	/// delegated to its user.
	pub fn create(session_name: &str) -> Result<Self, CgroupError> {
		// With Moonshine's PID in the name, a cgroup that a crashed Moonshine left is not in the way.
		static NEXT: AtomicU64 = AtomicU64::new(0);

		let own = std::fs::read_to_string("/proc/self/cgroup")
			.map_err(|e| CgroupError::io(format!("cannot read /proc/self/cgroup: {e}"), &e))?;
		let own = own_cgroup(&own).ok_or_else(|| CgroupError {
			message: "Moonshine is not in a cgroup v2 hierarchy".into(),
			denied: false,
		})?;
		let name = format!(
			"sandbox-{session_name}-{}-{}",
			std::process::id(),
			NEXT.fetch_add(1, Ordering::Relaxed)
		);
		let cgroup = format!("{}/{name}", own.trim_end_matches('/'));
		let path = Path::new("/sys/fs/cgroup").join(cgroup.trim_start_matches('/'));
		std::fs::create_dir(&path)
			.map_err(|e| CgroupError::io(format!("cannot create the cgroup {}: {e}", path.display()), &e))?;
		let procs = std::fs::OpenOptions::new()
			.write(true)
			.open(path.join("cgroup.procs"))
			.map(OwnedFd::from);
		match procs {
			Ok(procs) => Ok(Self { path, cgroup, procs }),
			Err(e) => {
				let _ = std::fs::remove_dir(&path);
				Err(CgroupError::io(
					format!("cannot open {}/cgroup.procs: {e}", path.display()),
					&e,
				))
			},
		}
	}

	/// The v2 path, for [`UserManagerSpec::cgroup`].
	pub fn cgroup(&self) -> &str {
		&self.cgroup
	}

	/// The cgroup's directory.
	pub fn path(&self) -> &Path {
		&self.path
	}

	/// The fd of `cgroup.procs`, for bwrap's `pre_exec`.
	pub fn procs_fd(&self) -> i32 {
		self.procs.as_raw_fd()
	}
}

/// Why the sandbox gets no cgroup.
#[derive(Debug)]
pub(super) struct CgroupError {
	pub message: String,
	/// Whether the kernel refused it: Moonshine's cgroup is not delegated.
	pub denied: bool,
}

impl CgroupError {
	fn io(message: String, e: &std::io::Error) -> Self {
		let denied = matches!(e.raw_os_error(), Some(libc::EACCES | libc::EPERM | libc::EROFS));
		Self { message, denied }
	}
}

impl Drop for SandboxCgroup {
	fn drop(&mut self) {
		// The sandbox's processes are gone or going: the kernel kills them when the init exits. A
		// cgroup can only be removed when it is empty, so try for a short time, on a thread of its
		// own: this can drop on a tokio thread.
		let path = std::mem::take(&mut self.path);
		let remove = move || remove_when_empty(&path);
		if let Err(e) = std::thread::Builder::new().name("sandbox-cgroup".into()).spawn(remove) {
			tracing::warn!("Failed to start a thread to remove the sandbox's cgroup: {e}");
		}
	}
}

fn remove_when_empty(path: &Path) {
	let deadline = Instant::now() + Duration::from_secs(2);
	loop {
		match remove_tree(path) {
			Ok(()) => return,
			Err(e) if Instant::now() >= deadline => {
				tracing::warn!("Failed to remove the sandbox's cgroup {}: {e}", path.display());
				return;
			},
			Err(_) => std::thread::sleep(Duration::from_millis(50)),
		}
	}
}

/// Remove a cgroup and the cgroups below it.
fn remove_tree(path: &Path) -> std::io::Result<()> {
	for entry in std::fs::read_dir(path)? {
		let entry = entry?;
		if entry.file_type()?.is_dir() {
			remove_tree(&entry.path())?;
		}
	}
	match std::fs::remove_dir(path) {
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
		result => result,
	}
}

/// The cgroup v2 path in the contents of `/proc/self/cgroup`.
fn own_cgroup(contents: &str) -> Option<&str> {
	contents.lines().find_map(|line| line.strip_prefix("0::"))
}

/// Log once that the applications get no user manager of their own. With `delegate_hint`, the
/// log says how to fix it.
pub(super) fn warn_unavailable(reason: &str, delegate_hint: bool) {
	static WARNED: Once = Once::new();
	WARNED.call_once(|| {
		let hint = match delegate_hint {
			true => " Add `Delegate=yes` and `DelegateSubgroup=main` to Moonshine's service to fix this.",
			false => "",
		};
		tracing::warn!(
			"Applications get no systemd user manager of their own ({reason}), so `systemctl --user` fails in the sandbox.{hint}"
		)
	});
}

/// In the init: write the units, start the manager and wait until it is ready. Returns whether it
/// got ready. When it did not, the application runs without it. `stop_requested` tells whether
/// Moonshine asked the sandbox to stop: the init then stops waiting.
pub(super) fn start(
	spec: &UserManagerSpec,
	spawn: impl FnOnce(&[String], &[(&str, String)]) -> Option<i32>,
	stop_requested: impl Fn() -> bool,
) -> bool {
	// bwrap moves itself into the cgroup before it runs. If that failed, the manager would make
	// its cgroups in Moonshine's.
	let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
	if own_cgroup(&own) != Some(spec.cgroup.as_str()) {
		eprintln!(
			"moonshine sandbox init: the sandbox is not in its cgroup {}; starting the application without a user manager",
			spec.cgroup
		);
		return false;
	}
	let runtime_dir = Path::new(&spec.runtime_dir);
	if let Err(e) = write_units(runtime_dir) {
		eprintln!("moonshine sandbox init: cannot write the user manager's units: {e}");
		return false;
	}
	let notify_path = runtime_dir.join(NOTIFY_SOCKET);
	let notify = match UnixDatagram::bind(&notify_path) {
		Ok(socket) => socket,
		Err(e) => {
			eprintln!("moonshine sandbox init: cannot create the notify socket: {e}");
			return false;
		},
	};
	let command = [spec.systemd.clone(), "--user".into(), format!("--unit={TARGET}")];
	let Some(pid) = spawn(
		&command,
		&[("NOTIFY_SOCKET", notify_path.to_string_lossy().into_owned())],
	) else {
		return false;
	};

	let ready = wait_ready(&notify, pid, &stop_requested);
	let _ = std::fs::remove_file(&notify_path);
	if !ready {
		// A manager that gets ready later would serve the bus that the application does not use.
		// SAFETY: plain syscall. The init reaps it later.
		unsafe { libc::kill(pid, libc::SIGTERM) };
		if !stop_requested() {
			eprintln!(
				"moonshine sandbox init: the user manager did not get ready; starting the application without it"
			);
		}
	}
	ready
}

/// The application's extra environment: the desktop's session bus when the manager is not ready.
/// Otherwise it keeps the manager's bus, which Moonshine already set.
pub(super) fn app_envs(spec: &UserManagerSpec, ready: bool) -> Vec<(&'static str, String)> {
	match (&spec.fallback_bus, ready) {
		(Some(bus), false) => vec![("DBUS_SESSION_BUS_ADDRESS", bus.clone())],
		_ => Vec::new(),
	}
}

/// Wait for `READY=1` from the manager. Stops early when it exits, or when Moonshine asks the
/// sandbox to stop.
fn wait_ready(notify: &UnixDatagram, pid: i32, stop_requested: &impl Fn() -> bool) -> bool {
	let deadline = Instant::now() + READY_TIMEOUT;
	let _ = notify.set_read_timeout(Some(Duration::from_millis(100)));
	let mut buffer = [0u8; 4096];
	while Instant::now() < deadline {
		if let Ok(n) = notify.recv(&mut buffer)
			&& is_ready(&buffer[..n])
		{
			return true;
		}
		let mut status = 0;
		// SAFETY: plain syscall with a valid pointer.
		if unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } == pid {
			eprintln!("moonshine sandbox init: the user manager exited");
			return false;
		}
		if stop_requested() {
			return false;
		}
	}
	false
}

/// Whether a notify message has `READY=1`.
fn is_ready(message: &[u8]) -> bool {
	message.split(|&b| b == b'\n').any(|line| line == b"READY=1")
}

/// The target, the masks and the D-Bus service, in the private runtime folder. `user.control` comes before the
/// user's own folders in the search path, so the masks win over the user's units.
fn write_units(runtime_dir: &Path) -> std::io::Result<()> {
	let control = runtime_dir.join("systemd/user.control");
	std::fs::create_dir_all(&control)?;
	std::fs::write(control.join(TARGET), TARGET_UNIT)?;
	for unit in MASKED_UNITS {
		std::os::unix::fs::symlink("/dev/null", control.join(unit))?;
	}
	std::fs::create_dir_all(control.join(ACCESSIBILITY_UNIT))?;
	std::fs::write(
		control.join(ACCESSIBILITY_UNIT).join("moonshine.conf"),
		ACCESSIBILITY_SETTINGS,
	)?;
	let services = runtime_dir.join("dbus-1/services");
	std::fs::create_dir_all(&services)?;
	std::fs::write(services.join(NOTIFICATIONS_SERVICE), NOTIFICATIONS)?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn own_cgroup_is_the_v2_line() {
		let contents = "1:name=systemd:/old\n0::/system.slice/moonshine@me.service/main\n";
		assert_eq!(own_cgroup(contents), Some("/system.slice/moonshine@me.service/main"));
		assert_eq!(own_cgroup("1:cpu:/x\n"), None);
	}

	#[test]
	fn ready_is_found_among_other_fields() {
		assert!(is_ready(b"STATUS=Startup finished\nREADY=1\n"));
		assert!(is_ready(b"READY=1"));
		assert!(!is_ready(b"STATUS=READY=1"));
		assert!(!is_ready(b"RELOADING=1"));
	}

	#[test]
	fn the_application_gets_the_desktops_bus_only_without_a_ready_manager() {
		let mut spec = UserManagerSpec {
			systemd: "/usr/lib/systemd/systemd".into(),
			runtime_dir: "/run/user/1000".into(),
			cgroup: "/moonshine/sandbox".into(),
			fallback_bus: Some("unix:path=/run/user/1000/.moonshine-host-bus".into()),
		};
		assert!(app_envs(&spec, true).is_empty());
		assert_eq!(
			app_envs(&spec, false),
			[(
				"DBUS_SESSION_BUS_ADDRESS",
				"unix:path=/run/user/1000/.moonshine-host-bus".to_string()
			)]
		);
		spec.fallback_bus = None;
		assert!(app_envs(&spec, false).is_empty());
	}

	#[test]
	fn units_mask_pipewire_and_add_the_target() {
		let dir = tempfile::tempdir().unwrap();
		write_units(dir.path()).unwrap();
		let control = dir.path().join("systemd/user.control");
		assert!(
			std::fs::read_to_string(control.join(TARGET))
				.unwrap()
				.contains("Wants=dbus.socket")
		);
		for unit in MASKED_UNITS {
			assert_eq!(std::fs::read_link(control.join(unit)).unwrap(), Path::new("/dev/null"));
		}
	}
}
