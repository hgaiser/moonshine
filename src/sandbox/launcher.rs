//! Starts an application in a bubblewrap sandbox, and stops it.
//!
//! The steps:
//!
//! 1. Start `bwrap` with the sandbox's mounts. It waits on `--block-fd` before it runs anything.
//! 2. Read the init's host PID from `--info-fd`, and open a pidfd on it.
//! 3. Start the device helper, and wait until it has hidden the host's `/dev` in the sandbox.
//! 4. Release bwrap. It runs the init (Moonshine's own binary), which runs the application.
//! 5. Start the device task, which adds the session's pads through the device helper.
//!
//! Stop: SIGTERM to the init, which stops every process in the sandbox; SIGKILL after
//! [`STOP_WAIT`].

use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_shutdown::ShutdownManager;

use super::device_helper::{HOSTDEV, READY, SOCKET_FD};
use super::devices::DeviceTask;
use super::init::{InitSpec, POST_TIMEOUT, STOP_TIMEOUT};
use super::{DEVICES_ARG, INIT_ARG, SandboxConfig};
use crate::session::manager::SessionShutdownReason;

/// Where the init (Moonshine's own binary) is mounted in the sandbox.
const INIT_PATH: &str = "/run/.moonshine-init";

/// How long Moonshine waits for the sandbox to stop before SIGKILL. Longer than the init's own
/// budget ([`STOP_TIMEOUT`] + [`POST_TIMEOUT`]), shorter than the session's shutdown timeout.
const STOP_WAIT: Duration = Duration::from_secs(8);

/// How long to wait for bwrap and the device helper to be ready.
const SETUP_TIMEOUT: Duration = Duration::from_secs(10);

/// The value of `/run/host/container-manager` in the sandbox. SDL then watches `/dev/input` with
/// inotify instead of udev, so it sees the pads that the device helper adds later.
const CONTAINER_MANAGER: &str = "moonshine";

/// Device nodes that every sandbox gets, if they exist.
const DEFAULT_DEVICES: &[&str] = &[
	"/dev/dri",
	"/dev/nvidia-caps",
	"/dev/nvidiactl",
	"/dev/nvidia-modeset",
	"/dev/nvidia-uvm",
	"/dev/nvidia-uvm-tools",
	"/dev/kfd",
	"/dev/fuse",
	"/dev/ntsync",
	"/dev/dma_heap",
	"/dev/udmabuf",
	"/dev/snd",
];

/// Fixed fd numbers in bwrap's process.
const INFO_FD: RawFd = 3;
const BLOCK_FD: RawFd = 4;
const EXE_FD: RawFd = 5;
const MANAGER_FD: RawFd = 6;

/// What to start in the sandbox.
pub(crate) struct LaunchSpec<'a> {
	pub sandbox: &'a SandboxConfig,
	/// Tags the session's pads (see [`super::device_tag`]).
	pub session_name: &'a str,
	pub command: &'a [String],
	/// `KEY=value` entries; the whole environment of the application.
	pub envs: Vec<String>,
	/// The expanded, absolute working directory.
	pub working_directory: Option<String>,
	pub pre_commands: &'a [Vec<String>],
	pub post_commands: &'a [Vec<String>],
	pub stdout: &'a Option<String>,
	pub stderr: &'a Option<String>,
	pub launch_timeout: Duration,
	/// The profile's home folder, mounted over `$HOME`.
	pub profile_home: Option<PathBuf>,
}

/// An application running in a sandbox. Dropping it stops the application.
pub(crate) struct SandboxedApplication {
	/// A pidfd of the init. It becomes readable when the init (and so the sandbox) exits.
	init: OwnedFd,
	stopping: Arc<AtomicBool>,
	devices: Option<DeviceTask>,
	helper: Option<std::process::Child>,
}

impl SandboxedApplication {
	/// Start the application. Must be called from async code on a runtime thread: bwrap gets
	/// `--die-with-parent`, which uses `PR_SET_PDEATHSIG`, and that follows the parent *thread*.
	/// A `spawn_blocking` thread exits when it is idle, and the sandbox would die with it.
	pub async fn spawn(spec: LaunchSpec<'_>, stop: ShutdownManager<SessionShutdownReason>) -> Result<Self, ()> {
		let bwrap = which::which("bwrap").map_err(|_| {
			tracing::error!("The sandbox is on, but bubblewrap (bwrap) is not installed.");
		})?;
		let home = dirs::home_dir().ok_or_else(|| tracing::error!("Cannot find the home folder."))?;
		if let Some(profile) = &spec.profile_home {
			std::fs::create_dir_all(profile)
				.map_err(|e| tracing::error!("Cannot create the profile folder {}: {e}", profile.display()))?;
		}

		let exe = open_own_executable()?;
		let (info_read, info_write) = pipe()?;
		let (block_read, block_write) = pipe()?;
		let (manager_read, manager_write) = pipe()?;
		write_all(&manager_write, CONTAINER_MANAGER.as_bytes())?;
		drop(manager_write);

		let init_spec = InitSpec {
			pre: spec.pre_commands.to_vec(),
			command: spec.command.to_vec(),
			post: spec.post_commands.to_vec(),
		};
		let init_arg =
			serde_json::to_string(&init_spec).map_err(|e| tracing::error!("Failed to encode the init's spec: {e}"))?;

		let plan = MountPlan {
			devices: existing_devices(spec.sandbox),
			run_entries: run_entries(),
			home: home.clone(),
			profile_home: spec.profile_home.clone(),
			working_directory: spec.working_directory.clone(),
		};
		let mut args = bwrap_args(&plan);
		args.extend(["--".into(), INIT_PATH.into(), INIT_ARG.into(), init_arg.into()]);

		let mut command = tokio::process::Command::new(&bwrap);
		command.args(&args).env_clear();
		for entry in &spec.envs {
			if let Some((key, value)) = entry.split_once('=') {
				command.env(key, value);
			}
		}
		command
			.stdin(Stdio::null())
			.stdout(standard_io(spec.stdout)?)
			.stderr(standard_io(spec.stderr)?);

		// Give bwrap its fds at fixed numbers.
		let fds = [
			(info_write.as_raw_fd(), INFO_FD),
			(block_read.as_raw_fd(), BLOCK_FD),
			(exe.as_raw_fd(), EXE_FD),
			(manager_read.as_raw_fd(), MANAGER_FD),
		];
		// SAFETY: only async-signal-safe calls (dup2) between fork and exec.
		unsafe {
			command.pre_exec(move || dup_to_fixed(&fds));
		}

		tracing::info!(command = ?spec.command, profile = ?spec.profile_home, "Launching application in a sandbox.");
		tracing::debug!(?args, "bwrap arguments");
		let mut child = command
			.spawn()
			.map_err(|e| tracing::error!("Failed to start bwrap: {e}"))?;
		// The child has its copies now.
		drop((info_write, block_read, exe, manager_read));

		// 2. The init's host PID.
		let init_pid = match tokio::time::timeout(SETUP_TIMEOUT, read_child_pid(info_read)).await {
			Ok(Ok(pid)) => pid,
			Ok(Err(())) | Err(_) => {
				tracing::error!(
					"bwrap did not start the sandbox. Check that unprivileged user namespaces are allowed."
				);
				let _ = child.kill().await;
				return Err(());
			},
		};
		let init = rustix::process::pidfd_open(
			rustix::process::Pid::from_raw(init_pid)
				.ok_or_else(|| tracing::error!("bwrap reported PID {init_pid}."))?,
			rustix::process::PidfdFlags::empty(),
		)
		.map_err(|e| tracing::error!("Failed to open a pidfd for the sandbox: {e}"))?;

		// 3. The device helper.
		let (helper, helper_socket) = match start_device_helper(init_pid).await {
			Ok(helper) => helper,
			Err(()) => {
				let _ = child.kill().await;
				return Err(());
			},
		};

		// 4. Release bwrap.
		write_all(&block_write, b"1")?;
		drop(block_write);

		// 5. The device task.
		let devices = DeviceTask::start(super::device_tag(spec.session_name), helper_socket).ok();

		// Exit monitor.
		let stopping = Arc::new(AtomicBool::new(false));
		let (early_tx, mut early_rx) = tokio::sync::oneshot::channel();
		{
			let stopping = stopping.clone();
			tokio::spawn(async move {
				let status = child.wait().await;
				let _ = early_tx.send(());
				if !stopping.load(Ordering::SeqCst) {
					tracing::info!(?status, "Application exited; stopping session.");
					let _ = stop.trigger_shutdown(SessionShutdownReason::ApplicationStopped);
				}
			});
		}

		let application = Self {
			init,
			stopping,
			devices,
			helper: Some(helper),
		};

		// Like the systemd launcher: an application that exits right away failed to launch.
		if tokio::time::timeout(spec.launch_timeout, &mut early_rx).await.is_ok() {
			tracing::warn!("Application exited shortly after launch.");
			return Err(());
		}
		tracing::info!("Application launched in a sandbox.");
		Ok(application)
	}
}

impl Drop for SandboxedApplication {
	fn drop(&mut self) {
		self.stopping.store(true, Ordering::SeqCst);
		if !wait_for_exit(&self.init, Duration::ZERO) {
			let _ = rustix::process::pidfd_send_signal(&self.init, rustix::process::Signal::TERM);
			if !wait_for_exit(&self.init, STOP_WAIT) {
				tracing::warn!("The sandbox did not stop in time; killing it.");
				let _ = rustix::process::pidfd_send_signal(&self.init, rustix::process::Signal::KILL);
				wait_for_exit(&self.init, Duration::from_secs(2));
			}
		}
		// Closing the device helper's socket (in the device task) makes the device helper exit.
		self.devices.take();
		if let Some(mut helper) = self.helper.take() {
			let _ = helper.kill();
			let _ = helper.wait();
		}
		tracing::info!("Sandbox stopped.");
	}
}

/// Wait until the process of a pidfd exits. Returns whether it did within `timeout`.
fn wait_for_exit(pidfd: &OwnedFd, timeout: Duration) -> bool {
	let deadline = std::time::Instant::now() + timeout;
	loop {
		let remaining = deadline.saturating_duration_since(std::time::Instant::now());
		let mut fds = [libc::pollfd {
			fd: pidfd.as_raw_fd(),
			events: libc::POLLIN,
			revents: 0,
		}];
		// SAFETY: valid array.
		let result = unsafe { libc::poll(fds.as_mut_ptr(), 1, remaining.as_millis() as libc::c_int) };
		if result > 0 {
			return true;
		}
		if result == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
			return false;
		}
	}
}

/// What the sandbox mounts, from the host's state.
#[derive(Debug, Default)]
pub(super) struct MountPlan {
	/// Device nodes and folders to bind into `/dev`.
	pub devices: Vec<PathBuf>,
	/// The entries of the host's `/run` (without `udev`), and the target of each symbolic link.
	pub run_entries: Vec<(PathBuf, Option<PathBuf>)>,
	pub home: PathBuf,
	pub profile_home: Option<PathBuf>,
	pub working_directory: Option<String>,
}

/// The bwrap arguments, without the command.
pub(super) fn bwrap_args(plan: &MountPlan) -> Vec<OsString> {
	let mut args: Vec<OsString> = Vec::new();
	let mut push = |items: &[&dyn AsRef<std::ffi::OsStr>]| args.extend(items.iter().map(|i| i.as_ref().to_os_string()));

	push(&[
		&"--die-with-parent",
		&"--unshare-user",
		&"--unshare-pid",
		&"--as-pid-1",
		&"--info-fd",
		&INFO_FD.to_string(),
		&"--block-fd",
		&BLOCK_FD.to_string(),
		// The host's files, writable as before: a game can still write to a library on another disk.
		&"--bind",
		&"/",
		&"/",
	]);

	// A profile has its own home folder, `/tmp` and `/dev/shm`, like another user. Without one, the
	// application shares them with the host as before (a host wineserver needs both).
	if let Some(profile) = &plan.profile_home {
		push(&[&"--bind", profile, &plan.home, &"--tmpfs", &"/tmp"]);
	}

	// A new /dev with only the basic nodes, an empty /dev/input and the devices the application
	// may use. The pads come later, through the device helper.
	push(&[&"--dev", &"/dev", &"--dir", &"/dev/input"]);
	if plan.profile_home.is_none() {
		push(&[&"--bind", &"/dev/shm", &"/dev/shm"]);
	}
	for device in &plan.devices {
		push(&[&"--dev-bind", device, device]);
	}
	push(&[&"--proc", &"/proc"]);

	// /run without udev's database: SDL then lists only the devices it can see.
	push(&[&"--tmpfs", &"/run"]);
	for (entry, link) in &plan.run_entries {
		match link {
			Some(target) => push(&[&"--symlink", target, entry]),
			None => push(&[&"--bind", entry, entry]),
		}
	}
	if plan.profile_home.is_some() {
		// The X11 sockets, for Xwayland, in the private /tmp.
		push(&[&"--bind", &"/tmp/.X11-unix", &"/tmp/.X11-unix"]);
	}
	push(&[
		&"--ro-bind-data",
		&MANAGER_FD.to_string(),
		&"/run/host/container-manager",
		&"--ro-bind-fd",
		&EXE_FD.to_string(),
		&INIT_PATH,
		&"--dev-bind",
		&"/dev",
		&HOSTDEV,
	]);

	if let Some(directory) = &plan.working_directory {
		push(&[&"--chdir", directory]);
	} else {
		push(&[&"--chdir", &plan.home]);
	}
	args
}

/// The default and configured devices that exist on this computer.
fn existing_devices(config: &SandboxConfig) -> Vec<PathBuf> {
	let mut devices: Vec<PathBuf> = DEFAULT_DEVICES.iter().map(PathBuf::from).collect();
	// /dev/nvidia0, /dev/nvidia1, ...
	if let Ok(entries) = std::fs::read_dir("/dev") {
		let mut gpus: Vec<PathBuf> = entries
			.filter_map(Result::ok)
			.map(|e| e.path())
			.filter(|p| {
				p.file_name()
					.and_then(|n| n.to_str())
					.and_then(|n| n.strip_prefix("nvidia"))
					.is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
			})
			.collect();
		gpus.sort();
		devices.extend(gpus);
	}
	devices.extend(config.devices.iter().cloned());
	devices.retain(|d| d.exists());
	devices.dedup();
	devices
}

/// The entries of the host's `/run`, except udev's database and Moonshine's own mount points.
fn run_entries() -> Vec<(PathBuf, Option<PathBuf>)> {
	let Ok(entries) = std::fs::read_dir("/run") else {
		return Vec::new();
	};
	let mut entries: Vec<(PathBuf, Option<PathBuf>)> = entries
		.filter_map(Result::ok)
		.filter(|e| {
			let name = e.file_name();
			name != "udev" && name != "host" && !name.to_string_lossy().starts_with(".moonshine")
		})
		.map(|e| {
			let path = e.path();
			let link = e
				.file_type()
				.is_ok_and(|t| t.is_symlink())
				.then(|| std::fs::read_link(&path).ok())
				.flatten();
			(path, link)
		})
		.collect();
	entries.sort();
	entries
}

/// Map a systemd `StandardOutput`/`StandardError` value to a file for bwrap.
pub(super) fn standard_io(value: &Option<String>) -> Result<Stdio, ()> {
	let Some(value) = value.as_deref() else {
		return Ok(Stdio::null());
	};
	let open = |path: &str, append: bool, truncate: bool| -> Result<Stdio, ()> {
		std::fs::OpenOptions::new()
			.create(true)
			.write(true)
			.append(append)
			.truncate(truncate)
			.open(path)
			.map(Stdio::from)
			.map_err(|e| tracing::error!("Cannot open the output file {path}: {e}"))
	};
	if let Some(path) = value.strip_prefix("file:") {
		return open(path, false, false);
	}
	if let Some(path) = value.strip_prefix("append:") {
		return open(path, true, false);
	}
	if let Some(path) = value.strip_prefix("truncate:") {
		return open(path, false, true);
	}
	Ok(match value {
		"null" => Stdio::null(),
		// Moonshine's own output, which goes to the journal when it runs as a service.
		_ => {
			if value != "inherit" {
				tracing::debug!("Output \"{value}\" in the sandbox goes to Moonshine's own output.");
			}
			Stdio::inherit()
		},
	})
}

/// Open Moonshine's own executable as an `O_PATH` fd, for `--ro-bind-fd`.
fn open_own_executable() -> Result<OwnedFd, ()> {
	let exe = std::env::current_exe().map_err(|e| tracing::error!("Cannot find Moonshine's executable: {e}"))?;
	// After a rebuild, the running binary is deleted and a new one has its path.
	let exe = match exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
		Some(path) => PathBuf::from(path),
		None => exe,
	};
	rustix::fs::open(
		&exe,
		rustix::fs::OFlags::PATH | rustix::fs::OFlags::CLOEXEC,
		rustix::fs::Mode::empty(),
	)
	.map_err(|e| tracing::error!("Cannot open Moonshine's executable {}: {e}", exe.display()))
}

fn pipe() -> Result<(OwnedFd, OwnedFd), ()> {
	rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
		.map_err(|e| tracing::error!("Failed to create a pipe: {e}"))
}

fn write_all(fd: &OwnedFd, data: &[u8]) -> Result<(), ()> {
	let mut file = std::fs::File::from(
		fd.try_clone()
			.map_err(|e| tracing::error!("Failed to clone an fd: {e}"))?,
	);
	file.write_all(data)
		.map_err(|e| tracing::error!("Failed to write to bwrap: {e}"))
}

/// In the child, between fork and exec: put each fd at its fixed number. The sources are moved
/// above the targets first, so a source that already sits on a target number is not overwritten.
fn dup_to_fixed(fds: &[(RawFd, RawFd)]) -> std::io::Result<()> {
	let mut moved = Vec::with_capacity(fds.len());
	for &(source, target) in fds {
		// SAFETY: async-signal-safe syscall.
		let high = unsafe { libc::fcntl(source, libc::F_DUPFD_CLOEXEC, 100) };
		if high < 0 {
			return Err(std::io::Error::last_os_error());
		}
		moved.push((high, target));
	}
	for (high, target) in moved {
		// SAFETY: async-signal-safe syscall. dup2 clears close-on-exec on the target.
		if unsafe { libc::dup2(high, target) } < 0 {
			return Err(std::io::Error::last_os_error());
		}
	}
	Ok(())
}

/// Read `"child-pid": N` from bwrap's info fd.
async fn read_child_pid(info: OwnedFd) -> Result<i32, ()> {
	tokio::task::spawn_blocking(move || {
		let mut file = std::fs::File::from(info);
		let mut text = String::new();
		let mut buffer = [0u8; 256];
		loop {
			let n = file.read(&mut buffer).map_err(|_| ())?;
			if n == 0 {
				break;
			}
			text.push_str(&String::from_utf8_lossy(&buffer[..n]));
			if text.contains('}') {
				break;
			}
		}
		parse_child_pid(&text).ok_or(())
	})
	.await
	.map_err(|_| ())?
}

pub(super) fn parse_child_pid(info: &str) -> Option<i32> {
	let value: serde_json::Value = serde_json::from_str(info.trim()).ok()?;
	value.get("child-pid")?.as_i64().map(|pid| pid as i32)
}

/// Start the device helper for the sandbox whose init has `init_pid`, and wait for its `ready`.
async fn start_device_helper(init_pid: i32) -> Result<(std::process::Child, OwnedFd), ()> {
	let (ours, theirs) = rustix::net::socketpair(
		rustix::net::AddressFamily::UNIX,
		rustix::net::SocketType::SEQPACKET,
		rustix::net::SocketFlags::CLOEXEC,
		None,
	)
	.map_err(|e| tracing::error!("Failed to create the device helper's socket: {e}"))?;

	let mut command = std::process::Command::new("/proc/self/exe");
	command.arg(DEVICES_ARG).arg(init_pid.to_string());
	let fds = [(theirs.as_raw_fd(), SOCKET_FD)];
	// SAFETY: only async-signal-safe calls (dup2) between fork and exec.
	unsafe {
		command.pre_exec(move || dup_to_fixed(&fds));
	}
	let helper = command
		.stdin(Stdio::null())
		.spawn()
		.map_err(|e| tracing::error!("Failed to start the sandbox-devices helper: {e}"))?;
	drop(theirs);

	let ours = tokio::task::spawn_blocking(move || -> Result<OwnedFd, String> {
		let timeout =
			rustix::net::sockopt::set_socket_timeout(&ours, rustix::net::sockopt::Timeout::Recv, Some(SETUP_TIMEOUT));
		timeout.map_err(|e| e.to_string())?;
		let mut reply = [0u8; 512];
		let n = rustix::net::recv(&ours, &mut reply, rustix::net::RecvFlags::empty()).map_err(|e| e.to_string())?;
		let reply = String::from_utf8_lossy(&reply[..n.0]).into_owned();
		rustix::net::sockopt::set_socket_timeout(&ours, rustix::net::sockopt::Timeout::Recv, None)
			.map_err(|e| e.to_string())?;
		if reply == READY {
			Ok(ours)
		} else {
			Err(reply.trim_start_matches("error ").to_string())
		}
	})
	.await
	.map_err(|_| ())?;

	match ours {
		Ok(socket) => Ok((helper, socket)),
		Err(e) => {
			tracing::error!("The sandbox-devices helper failed: {e}");
			Err(())
		},
	}
}

const _: () = assert!(STOP_TIMEOUT.as_secs() + POST_TIMEOUT.as_secs() < STOP_WAIT.as_secs());

#[cfg(test)]
mod tests {
	use super::*;

	fn args(plan: &MountPlan) -> Vec<String> {
		bwrap_args(plan)
			.into_iter()
			.map(|a| a.to_string_lossy().into_owned())
			.collect()
	}

	fn has(args: &[String], seq: &[&str]) -> bool {
		args.windows(seq.len()).any(|w| w.iter().zip(seq).all(|(a, b)| a == b))
	}

	#[test]
	fn without_a_profile_the_home_tmp_and_shm_are_shared() {
		let plan = MountPlan {
			home: "/home/alice".into(),
			devices: vec!["/dev/dri".into()],
			run_entries: vec![
				("/run/user".into(), None),
				("/run/lock".into(), Some("/var/lock".into())),
			],
			..Default::default()
		};
		let a = args(&plan);
		assert!(has(&a, &["--bind", "/", "/"]));
		assert!(!a.iter().any(|x| x == "/tmp"));
		assert!(has(&a, &["--bind", "/dev/shm", "/dev/shm"]));
		assert!(has(&a, &["--dev-bind", "/dev/dri", "/dev/dri"]));
		assert!(has(&a, &["--bind", "/run/user", "/run/user"]));
		assert!(has(&a, &["--symlink", "/var/lock", "/run/lock"]));
		assert!(has(&a, &["--chdir", "/home/alice"]));
		assert!(has(&a, &["--dev-bind", "/dev", HOSTDEV]));
		assert!(has(&a, &["--ro-bind-fd", "5", INIT_PATH]));
		// /dev comes before the devices, /run before its entries.
		let pos = |x: &str| a.iter().position(|y| y == x).unwrap();
		assert!(pos("--dev") < pos("/dev/dri"));
		assert!(pos("--tmpfs") < pos("/run/user"));
	}

	#[test]
	fn a_profile_gets_its_own_home_and_tmp() {
		let plan = MountPlan {
			home: "/home/alice".into(),
			profile_home: Some("/home/alice/.local/share/moonshine/profiles/bob".into()),
			working_directory: Some("/home/alice/Games".into()),
			..Default::default()
		};
		let a = args(&plan);
		assert!(has(
			&a,
			&[
				"--bind",
				"/home/alice/.local/share/moonshine/profiles/bob",
				"/home/alice"
			]
		));
		assert!(has(&a, &["--tmpfs", "/tmp"]));
		assert!(has(&a, &["--bind", "/tmp/.X11-unix", "/tmp/.X11-unix"]));
		assert!(!has(&a, &["--bind", "/dev/shm", "/dev/shm"]));
		assert!(has(&a, &["--chdir", "/home/alice/Games"]));
	}

	#[test]
	fn child_pid_is_read_from_the_info() {
		assert_eq!(parse_child_pid("{\n    \"child-pid\": 4242\n}\n"), Some(4242));
		assert_eq!(parse_child_pid("{}"), None);
		assert_eq!(parse_child_pid("garbage"), None);
	}

	#[test]
	fn standard_io_values() {
		assert!(standard_io(&None).is_ok());
		assert!(standard_io(&Some("journal".into())).is_ok());
		let tempdir = tempfile::tempdir().unwrap();
		let file = tempdir.path().join("out.log");
		assert!(standard_io(&Some(format!("append:{}", file.display()))).is_ok());
		assert!(file.exists());
	}
}
