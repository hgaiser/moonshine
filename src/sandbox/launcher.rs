//! Starts an application in a bubblewrap sandbox, and stops it.
//!
//! The steps:
//!
//! 1. Start `bwrap` with the sandbox's mounts. It runs the init (Moonshine's own binary).
//! 2. Read the init's host PID from `--info-fd`, and open a pidfd on it.
//! 3. Wait until the init reports that it runs. bwrap writes `--info-fd` before it sets up the
//!    mounts, so only now is the sandbox's mount namespace complete.
//! 4. Start the device helper, and wait until it has hidden the host's `/dev` in the sandbox.
//! 5. Send the init its go. It runs the application.
//! 6. Start the device task, which adds the session's pads through the device helper.
//!
//! When systemd is installed and Moonshine's cgroup is delegated, bwrap starts in a cgroup of its
//! own, with a private `$XDG_RUNTIME_DIR`, and the init starts a user manager there (see
//! `user_manager.rs`).
//!
//! Stop: SIGTERM to the init, which stops every process in the sandbox, and SIGKILL after the stop
//! timeout. Moonshine itself sends SIGKILL to the init when the sandbox still runs
//! [`STOP_MARGIN`] later.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;

use super::device_helper::{HOSTDEV, READY, SOCKET_FD};
use super::devices::{DeviceTask, HeldStart};
use super::host_commands::HostCommands;
use super::hostdev::Entry;
use super::init::{GO_FD, InitSpec, READY_FD};
use super::uinput_proxy::UinputProxy;
use super::user_manager::{self, SandboxCgroup, UserManagerSpec};
use super::{DEVICES_ARG, INIT_ARG, SandboxConfig};
use crate::session::manager::SessionShutdownReason;

/// Where the init (Moonshine's own binary) is mounted in the sandbox.
pub(super) const INIT_PATH: &str = "/run/.moonshine-init";

/// How much longer than the init's own budget (the stop timeout) Moonshine waits for the sandbox
/// to stop, before it sends SIGKILL to the init.
const STOP_MARGIN: Duration = Duration::from_secs(3);

/// How long to wait for bwrap and the device helper to be ready.
const SETUP_TIMEOUT: Duration = Duration::from_secs(10);

/// The value of `/run/host/container-manager` in the sandbox. SDL then watches `/dev/input` with
/// inotify instead of udev, so it sees the pads that the device helper adds later.
const CONTAINER_MANAGER: &str = "moonshine";

/// Fixed fd numbers in bwrap's process.
const INFO_FD: RawFd = 3;
const EXE_FD: RawFd = 5;
const MANAGER_FD: RawFd = 6;
const SESSION_SELECT_FD: RawFd = 8;

/// The folder in the sandbox with Moonshine's helpers for Steam. It comes first in `PATH`.
const STEAM_HELPERS: &str = "/run/moonshine/bin";

/// Steam started with `-steamos3` runs `steamos-session-select` for "Switch to Desktop" in its power
/// menu. Moonshine's version shuts Steam down, which ends the session.
const STEAMOS_SESSION_SELECT: &str = include_str!("../../dist/steamos-session-select");

/// What to start in the sandbox.
pub(crate) struct LaunchSpec<'a> {
	pub sandbox: &'a SandboxConfig,
	/// The application's name, for its lines in the journal.
	pub name: &'a str,
	pub session_name: &'a str,
	/// Tags the session's pads (see [`super::device_tag`]) and names its uinput proxy.
	pub device_name: &'a str,
	pub command: &'a [String],
	/// `KEY=value` entries; the whole environment of the application.
	pub envs: Vec<String>,
	/// The expanded, absolute working directory.
	pub working_directory: Option<String>,
	pub pre_commands: &'a [Vec<String>],
	pub post_commands: &'a [Vec<String>],
	pub stdout: &'a Option<String>,
	pub stderr: &'a Option<String>,
	/// Whether the application also gets the computer's own controllers.
	pub host_gamepads: bool,
	/// Whether Steam gets Moonshine's `steamos-session-select`, first in `PATH`.
	pub steam_integration: bool,
	/// An exit in this time after the start is a failed launch.
	pub launch_timeout: Duration,
	/// The number of the client's pads, which the application's start waits for.
	pub gamepads: usize,
	/// The profile's home folder, mounted over `$HOME`.
	pub profile_home: Option<PathBuf>,
}

/// An application running in a sandbox. Dropping it stops the application.
pub(crate) struct SandboxedApplication {
	/// A pidfd of the init. It becomes readable when the init (and so the sandbox) exits.
	init: OwnedFd,
	/// How long to wait for the sandbox to stop before SIGKILL.
	stop_wait: Duration,
	stopping: Arc<AtomicBool>,
	/// When the application started, once it did.
	started: Arc<OnceLock<Instant>>,
	devices: Option<DeviceTask>,
	helper: Option<std::process::Child>,
	uinput_proxy: Option<UinputProxy>,
	/// The sandbox's cgroup, when it has a user manager. Removed after the sandbox stopped.
	_cgroup: Option<SandboxCgroup>,
	/// Pauses the sandbox's processes (Quick Suspend).
	suspender: super::Suspender,
	/// Dropped after the sandbox stopped (fields drop after `drop`).
	_post_commands: PostCommands,
}

/// Runs the post commands when it drops.
struct PostCommands {
	host: HostCommands,
	commands: Vec<Vec<String>>,
}

impl Drop for PostCommands {
	fn drop(&mut self) {
		self.host.spawn_post(std::mem::take(&mut self.commands));
	}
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

		// The pre commands, on the host. The post commands run when this guard drops: after the
		// sandbox stopped, or when the launch failed.
		let host_commands = HostCommands {
			name: spec.name.to_string(),
			envs: spec.envs.clone(),
			working_directory: spec
				.working_directory
				.as_ref()
				.map(PathBuf::from)
				.unwrap_or_else(|| home.clone()),
			stdout: spec.stdout.clone(),
			stderr: spec.stderr.clone(),
		};
		let post_commands = PostCommands {
			host: host_commands.clone(),
			commands: spec.post_commands.to_vec(),
		};
		host_commands.run_pre(spec.pre_commands).await?;

		let exe = open_own_executable()?;
		let (info_read, info_write) = pipe()?;
		let (go_read, go_write) = pipe()?;
		let (ready_read, ready_write) = pipe()?;
		let (manager_read, manager_write) = pipe()?;
		write_all(&manager_write, CONTAINER_MANAGER.as_bytes())?;
		drop(manager_write);
		let session_select = match spec.steam_integration {
			true => {
				let (read, write) = pipe()?;
				write_all(&write, STEAMOS_SESSION_SELECT.as_bytes())?;
				Some(read)
			},
			false => None,
		};

		let user_manager = prepare_user_manager(&spec);
		let init_spec = InitSpec {
			command: spec.command.to_vec(),
			user_manager: user_manager.as_ref().map(|(_, manager)| manager.clone()),
			stop_timeout: spec.sandbox.stop_timeout(),
		};
		let init_arg =
			serde_json::to_string(&init_spec).map_err(|e| tracing::error!("Failed to encode the init's spec: {e}"))?;

		let mut devices = sandbox_devices(spec.sandbox, spec.host_gamepads);
		// The nodes directly in /dev, so the device task can remove them when they go away.
		let bound_nodes: Vec<String> = devices
			.iter()
			.filter_map(|entry| match entry {
				Entry::Bind(path) if path.parent() == Some(Path::new("/dev")) && !path.is_dir() => {
					path.to_str().map(str::to_string)
				},
				_ => None,
			})
			.collect();
		// The uinput proxy, at /dev/uinput in the sandbox.
		let uinput_proxy = {
			let (name, tag) = (spec.device_name.to_string(), super::device_tag(spec.device_name));
			tokio::task::spawn_blocking(move || UinputProxy::start(&name, &tag))
				.await
				.map_err(|e| e.to_string())
				.and_then(|result| result)
				.map_err(|e| tracing::warn!("The uinput proxy failed: {e}."))
				.ok()
		};
		// Without CUSE, the sandbox gets the real /dev/uinput, and the device task adds the virtual
		// controllers that appear from now on. With CUSE, a proxy that fails can be repaired, so the
		// sandbox stays isolated.
		let mut others_virtual = None;
		if uinput_proxy.is_none() {
			if !Path::new("/dev/cuse").exists() && super::devices::is_ready(HOST_UINPUT) {
				tracing::warn!(
					"Applications in the sandbox get the real /dev/uinput: other sessions and the desktop can also get the input devices that they create (such as Steam Input's controllers)."
				);
				others_virtual = Some(super::hostdev::virtual_gamepads());
				devices.push(Entry::Bind(HOST_UINPUT.into()));
			} else {
				tracing::warn!(
					"Applications in the sandbox cannot create input devices (such as Steam Input's controllers). This needs access to /dev/cuse, or to /dev/uinput when there is no /dev/cuse."
				);
			}
		}
		let plan = MountPlan {
			devices,
			uinput: uinput_proxy.as_ref().map(|proxy| proxy.node().to_path_buf()),
			run_entries: run_entries(),
			home: home.clone(),
			profile_home: spec.profile_home.clone(),
			working_directory: spec.working_directory.clone(),
			steam_helpers: spec.steam_integration,
			private_runtime: private_runtime(user_manager.as_ref().map(|(_, manager)| manager), &spec),
			x11_sockets: x11_sockets(),
			x11_locks: x11_locks(),
			hidden: hidden_paths(&spec.sandbox.hide),
		};
		let mut args = bwrap_args(&plan);
		args.extend(["--".into(), INIT_PATH.into(), INIT_ARG.into(), init_arg.into()]);

		let mut command = tokio::process::Command::new(&bwrap);
		command.args(&args).env_clear();
		// Newer AppImage runtimes only mount with a setuid fusermount, which the sandbox does not have.
		// With this, they extract the image instead. The application's environment can override it.
		command.env("APPIMAGE_EXTRACT_AND_RUN", "1");
		// The sandbox has no udev database, so gilrs (Rust) finds no pad through udev. With this
		// it watches `/dev/input` with inotify, as SDL does with `/run/host/container-manager`.
		command.env("GILRS_DISABLE_UDEV", "1");
		for entry in &spec.envs {
			if let Some((key, value)) = entry.split_once('=') {
				command.env(key, value);
			}
		}
		if spec.steam_integration {
			command.env("PATH", steam_path(&spec.envs));
		}
		if let Some((_, manager)) = &user_manager {
			// The bus of the sandbox's own manager, in the private runtime folder. These win over
			// `spec.envs`: those have Moonshine's own environment, with the desktop's bus. The init
			// gives the application the desktop's bus when the manager does not get ready.
			command.env("XDG_RUNTIME_DIR", &manager.runtime_dir);
			command.env(
				"DBUS_SESSION_BUS_ADDRESS",
				format!("unix:path={}/bus", manager.runtime_dir),
			);
		}
		command
			.stdin(Stdio::null())
			.stdout(standard_io(spec.stdout, spec.name, Priority::Info)?)
			.stderr(standard_io(spec.stderr, spec.name, Priority::Error)?);

		// Give bwrap its fds at fixed numbers.
		let mut fds = vec![
			(info_write.as_raw_fd(), INFO_FD),
			(go_read.as_raw_fd(), GO_FD),
			(ready_write.as_raw_fd(), READY_FD),
			(exe.as_raw_fd(), EXE_FD),
			(manager_read.as_raw_fd(), MANAGER_FD),
		];
		if let Some(read) = &session_select {
			fds.push((read.as_raw_fd(), SESSION_SELECT_FD));
		}
		let cgroup_procs = user_manager.as_ref().map(|(cgroup, _)| cgroup.procs_fd());
		// SAFETY: only async-signal-safe calls (write, dup2) between fork and exec.
		unsafe {
			command.pre_exec(move || {
				// Into the sandbox's cgroup, before the fds move: the fixed numbers could replace
				// this one. On a failure, the init sees that it is not in the cgroup, and starts the
				// application without the user manager.
				if let Some(fd) = cgroup_procs {
					libc::write(fd, c"0".as_ptr().cast(), 1);
				}
				dup_to_fixed(&fds)
			});
		}

		tracing::info!(
			command = ?spec.command,
			profile = ?spec.profile_home,
			user_manager = user_manager.is_some(),
			"Launching application in a sandbox."
		);
		tracing::debug!(?args, "bwrap arguments");
		let mut child = command
			.spawn()
			.map_err(|e| tracing::error!("Failed to start bwrap: {e}"))?;
		// The child has its copies now.
		drop((info_write, go_read, ready_write, exe, manager_read, session_select));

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

		// 3. The init runs, so bwrap's setup is done.
		if !matches!(
			tokio::time::timeout(SETUP_TIMEOUT, read_ready(ready_read)).await,
			Ok(true)
		) {
			tracing::error!("The sandbox's init did not start.");
			let _ = child.kill().await;
			return Err(());
		}

		// 4. The device helper.
		let (helper, helper_socket) = match start_device_helper(init_pid).await {
			Ok(helper) => helper,
			Err(()) => {
				let _ = child.kill().await;
				return Err(());
			},
		};

		// 5. The device task. It releases the init when the client's pads are in the sandbox.
		let started = Arc::new(OnceLock::new());
		let devices = DeviceTask::start(
			super::device_tag(spec.device_name),
			helper_socket,
			spec.host_gamepads,
			others_virtual,
			bound_nodes,
			HeldStart::new(go_write, spec.gamepads, started.clone()),
		);

		// Exit monitor.
		let stopping = Arc::new(AtomicBool::new(false));
		{
			let (stopping, started) = (stopping.clone(), started.clone());
			let launch_timeout = spec.launch_timeout;
			// bwrap's and the init's own errors go to the application's stderr too.
			let hint = match spec.stderr.as_deref() {
				None | Some("null") => "Set `stderr = \"journal\"` for the application to see its output.",
				Some(_) => "See the application's stderr output for the reason.",
			};
			tokio::spawn(async move {
				let status = match child.wait().await {
					Ok(status) => describe_exit(status),
					Err(e) => format!("an unknown status ({e})"),
				};
				if stopping.load(Ordering::SeqCst) {
					return;
				}
				let ran = started.get().map(Instant::elapsed).unwrap_or_default();
				let reason = if ran < launch_timeout {
					tracing::warn!(
						"The application exited within {} s of its start, with {status}. {hint}",
						launch_timeout.as_secs_f32()
					);
					SessionShutdownReason::ApplicationFailed
				} else {
					tracing::info!("Application exited with {status}; stopping session.");
					SessionShutdownReason::ApplicationStopped
				};
				let _ = stop.trigger_shutdown(reason);
			});
		}

		let cgroup = user_manager.map(|(cgroup, _)| cgroup);
		let suspender = super::Suspender::new(
			cgroup.as_ref().map(|cgroup| cgroup.path().to_path_buf()),
			init_pid,
			vec![helper.id() as i32],
		);
		let application = Self {
			init,
			stop_wait: spec.sandbox.stop_timeout() + STOP_MARGIN,
			stopping,
			started,
			devices,
			helper: Some(helper),
			uinput_proxy,
			_cgroup: cgroup,
			suspender,
			_post_commands: post_commands,
		};

		tracing::info!("The sandbox is ready.");
		Ok(application)
	}
}

impl SandboxedApplication {
	/// What pauses the sandbox's processes.
	pub fn suspender(&self) -> super::Suspender {
		self.suspender.clone()
	}
}

impl Drop for SandboxedApplication {
	fn drop(&mut self) {
		self.stopping.store(true, Ordering::SeqCst);
		// An application that still waits for its pads does not start any more.
		if self.started.get().is_none() {
			self.devices.take();
		}
		// Paused processes would not stop on SIGTERM.
		if let Err(e) = self.suspender.resume() {
			tracing::debug!("Failed to let the sandbox's processes go on before it stops: {e}");
		}
		if !wait_for_exit(&self.init, Duration::ZERO) {
			let _ = rustix::process::pidfd_send_signal(&self.init, rustix::process::Signal::TERM);
			// The wait can take as long as the configured stop timeout: on a runtime thread, let the
			// runtime move its other tasks to another thread meanwhile.
			let stopped = block_in_place_if_possible(|| wait_for_exit(&self.init, self.stop_wait));
			if !stopped {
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
		self.uinput_proxy.take();
		tracing::info!("Sandbox stopped.");
	}
}

/// Run `f` with [`tokio::task::block_in_place`] on a worker thread of a multi-threaded runtime,
/// and directly anywhere else (`block_in_place` panics on a current-thread runtime).
fn block_in_place_if_possible<T>(f: impl FnOnce() -> T) -> T {
	match tokio::runtime::Handle::try_current().map(|handle| handle.runtime_flavor()) {
		Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
		_ => f(),
	}
}

/// Wait until the process of a pidfd exits. Returns whether it did within `timeout`.
fn wait_for_exit(pidfd: &OwnedFd, timeout: Duration) -> bool {
	let deadline = Instant::now() + timeout;
	loop {
		let remaining = deadline.saturating_duration_since(Instant::now());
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
	/// The entries of `/dev` (see [`hostdev`](super::hostdev)), and the configured extra devices.
	pub devices: Vec<Entry>,
	/// The session's uinput proxy, bound at `/dev/uinput`.
	pub uinput: Option<PathBuf>,
	/// The entries of the host's `/run` (without `udev`), and the target of each symbolic link.
	pub run_entries: Vec<(PathBuf, Option<PathBuf>)>,
	pub home: PathBuf,
	pub profile_home: Option<PathBuf>,
	pub working_directory: Option<String>,
	/// Whether to add Moonshine's `steamos-session-select` in [`STEAM_HELPERS`].
	pub steam_helpers: bool,
	/// A private `$XDG_RUNTIME_DIR`, so that the application cannot reach the desktop's sockets.
	pub private_runtime: Option<PrivateRuntime>,
	/// The host's X11 sockets, bound in the sandbox's own `/tmp/.X11-unix`.
	pub x11_sockets: Vec<PathBuf>,
	/// The host's X11 lock files (`/tmp/.X<n>-lock`), bound over themselves when the sandbox shares
	/// the host's `/tmp`.
	pub x11_locks: Vec<PathBuf>,
	/// The paths of the `hide` setting, mounted over last.
	pub hidden: Vec<Hidden>,
}

/// A path of the host that the sandbox hides.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Hidden {
	/// A folder, covered by an empty tmpfs.
	Folder(PathBuf),
	/// Anything else, covered by `/dev/null`. bwrap's `--ro-bind` mounts it `nodev`, so opening the
	/// file fails with `EACCES`.
	File(PathBuf),
}

/// A tmpfs over `$XDG_RUNTIME_DIR`, with only the session's own sockets from the host's.
#[derive(Debug, Default)]
pub(super) struct PrivateRuntime {
	pub dir: PathBuf,
	/// The host's entries to keep, each with its place in the sandbox: the session's folder, the
	/// compositor's Wayland socket and the desktop's session bus.
	pub binds: Vec<(PathBuf, PathBuf)>,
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

	// A new /dev with the basic nodes, an empty /dev/input and the host's other devices. The pads
	// come later, through the device helper.
	push(&[&"--dev", &"/dev", &"--dir", &"/dev/input"]);
	if plan.profile_home.is_none() {
		push(&[&"--bind", &"/dev/shm", &"/dev/shm"]);
	}
	for device in &plan.devices {
		match device {
			Entry::Bind(path) => push(&[&"--dev-bind", path, path]),
			Entry::Symlink(path, target) => push(&[&"--symlink", target, path]),
		}
	}
	if let Some(proxy) = &plan.uinput {
		push(&[&"--dev-bind", proxy, &"/dev/uinput"]);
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
	if let Some(runtime) = &plan.private_runtime {
		push(&[&"--perms", &"0700", &"--tmpfs", &runtime.dir]);
		for (source, target) in &runtime.binds {
			push(&[&"--bind", source, target]);
		}
	}
	if plan.steam_helpers {
		push(&[
			&"--perms",
			&"0755",
			&"--ro-bind-data",
			&SESSION_SELECT_FD.to_string(),
			&format!("{STEAM_HELPERS}/steamos-session-select"),
		]);
	}
	// A /tmp/.X11-unix of the sandbox's own user, with the host's X11 sockets (ferriscope's
	// Xwayland). The host's folder belongs to root, which the user namespace shows as `nobody`: an
	// Xwayland in the sandbox (gamescope's) does not accept such a folder.
	push(&[&"--perms", &"1777", &"--tmpfs", &X11_SOCKETS]);
	for socket in &plan.x11_sockets {
		push(&[&"--bind", socket, socket]);
	}
	// An Xwayland in the sandbox cannot see the host's processes, so it takes each lock file of the
	// host's /tmp for a stale one and removes it. A mount point cannot be removed: it skips them.
	if plan.profile_home.is_none() {
		for lock in &plan.x11_locks {
			push(&[&"--ro-bind", lock, lock]);
		}
	}
	// Last, so that no later mount shows a hidden path again.
	for hidden in &plan.hidden {
		match hidden {
			Hidden::Folder(path) => push(&[&"--tmpfs", path]),
			Hidden::File(path) => push(&[&"--ro-bind", &"/dev/null", path]),
		}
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

/// The last value of `key` in `KEY=value` entries. A later entry wins, as in `Command::env`.
fn env_value<'a>(envs: &'a [String], key: &str) -> Option<&'a str> {
	envs.iter()
		.rev()
		.find_map(|entry| entry.strip_prefix(key)?.strip_prefix('='))
		.filter(|value| !value.is_empty())
}

/// A cgroup and the init's spec for the sandbox's own user manager, when systemd is installed and
/// Moonshine's cgroup is delegated.
fn prepare_user_manager(spec: &LaunchSpec<'_>) -> Option<(SandboxCgroup, UserManagerSpec)> {
	let Some(systemd) = user_manager::find_systemd() else {
		tracing::debug!("systemd is not installed; the sandbox gets no user manager of its own.");
		return None;
	};
	let Some(runtime_dir) = runtime_dir(spec) else {
		user_manager::warn_unavailable("XDG_RUNTIME_DIR is not set", false);
		return None;
	};
	let cgroup = SandboxCgroup::create(spec.session_name)
		.map_err(|e| user_manager::warn_unavailable(&e.message, e.denied))
		.ok()?;
	let fallback_bus = runtime_dir
		.join("bus")
		.exists()
		.then(|| format!("unix:path={}", runtime_dir.join(user_manager::HOST_BUS).display()));
	let manager = UserManagerSpec {
		systemd: systemd.to_string_lossy().into_owned(),
		runtime_dir: runtime_dir.to_string_lossy().into_owned(),
		cgroup: cgroup.cgroup().to_owned(),
		fallback_bus,
	};
	Some((cgroup, manager))
}

/// The private runtime folder: the session's folder (its PipeWire) and the compositor's Wayland
/// socket stay. The desktop's other sockets (PipeWire, PulseAudio, the user manager) do
/// not: a game's audio must not reach the desktop's speakers.
///
/// The desktop's session bus stays. With a user manager, it is at [`user_manager::HOST_BUS`], for
/// when the manager does not get ready. Without one, it is at its own place, where
/// `DBUS_SESSION_BUS_ADDRESS` points: that can be another socket than `bus`, as in a container that
/// starts a bus for Moonshine.
///
/// `None` when `$XDG_RUNTIME_DIR` is not known: the application then sees the host's.
fn private_runtime(manager: Option<&UserManagerSpec>, spec: &LaunchSpec<'_>) -> Option<PrivateRuntime> {
	let dir = match manager {
		Some(manager) => PathBuf::from(&manager.runtime_dir),
		None => runtime_dir(spec)?,
	};
	let mut binds = vec![dir.join(spec.session_name)];
	if let Some(display) = env_value(&spec.envs, "WAYLAND_DISPLAY") {
		let socket = dir.join(display);
		binds.push(PathBuf::from(format!("{}.lock", socket.display())));
		binds.push(socket);
	}
	binds.retain(|path| path.starts_with(&dir) && path.exists());
	binds.sort();
	let mut binds: Vec<(PathBuf, PathBuf)> = binds.into_iter().map(|path| (path.clone(), path)).collect();
	// The session's PipeWire, also at the standard places, for clients that do not read
	// `PIPEWIRE_REMOTE` or `PULSE_SERVER` (such as Steam's container).
	for entry in ["pipewire-0", "pulse"] {
		let source = dir.join(spec.session_name).join(entry);
		if source.exists() {
			binds.push((source, dir.join(entry)));
		}
	}
	let bus = dir.join("bus");
	match manager {
		Some(manager) if manager.fallback_bus.is_some() => binds.push((bus, dir.join(user_manager::HOST_BUS))),
		Some(_) => {},
		None => {
			let bus = env_value(&spec.envs, "DBUS_SESSION_BUS_ADDRESS")
				.and_then(unix_bus_path)
				.filter(|path| path.starts_with(&dir))
				.unwrap_or(bus);
			if bus.exists() {
				binds.push((bus.clone(), bus));
			}
		},
	}
	Some(PrivateRuntime { dir, binds })
}

/// The socket of a D-Bus address such as `unix:path=/run/user/1000/bus,guid=0123`.
fn unix_bus_path(address: &str) -> Option<PathBuf> {
	let options = address.strip_prefix("unix:")?;
	let path = options.split(',').find_map(|option| option.strip_prefix("path="))?;
	Some(PathBuf::from(path))
}

/// The application's `$XDG_RUNTIME_DIR`, when it is absolute.
fn runtime_dir(spec: &LaunchSpec<'_>) -> Option<PathBuf> {
	env_value(&spec.envs, "XDG_RUNTIME_DIR")
		.map(PathBuf::from)
		.or_else(dirs::runtime_dir)
		.filter(|dir| dir.is_absolute())
}

/// The paths of the `hide` setting that exist, with `~` and variables expanded and symbolic links
/// resolved (a mount on a link would cover its target anyway, and the link must lead to the cover).
fn hidden_paths(configured: &[PathBuf]) -> Vec<Hidden> {
	let mut hidden = Vec::new();
	for path in configured {
		let text = path.to_string_lossy();
		let expanded = match shellexpand::full(&text) {
			Ok(expanded) => PathBuf::from(expanded.as_ref()),
			Err(e) => {
				tracing::warn!("Cannot expand the hidden path {text:?}, so the sandbox does not hide it: {e}");
				continue;
			},
		};
		if !expanded.is_absolute() {
			tracing::warn!("The hidden path {text:?} is not absolute, so the sandbox does not hide it.");
			continue;
		}
		let Ok(resolved) = expanded.canonicalize() else {
			tracing::debug!("The hidden path {} does not exist.", expanded.display());
			continue;
		};
		hidden.push(if resolved.is_dir() {
			Hidden::Folder(resolved)
		} else {
			Hidden::File(resolved)
		});
	}
	hidden
}

/// The application's `PATH` with [`STEAM_HELPERS`] first. A later entry wins, as in `Command::env`.
fn steam_path(envs: &[String]) -> String {
	let path = env_value(envs, "PATH").unwrap_or("/usr/local/bin:/usr/bin:/bin");
	format!("{STEAM_HELPERS}:{path}")
}

/// The real uinput device.
const HOST_UINPUT: &str = "/dev/uinput";

/// The host's devices for the sandbox, and the configured extra devices that exist.
fn sandbox_devices(config: &SandboxConfig, host_gamepads: bool) -> Vec<Entry> {
	let mut devices = super::hostdev::initial_entries(host_gamepads);
	for extra in &config.devices {
		if extra.exists() && !devices.contains(&Entry::Bind(extra.clone())) {
			devices.push(Entry::Bind(extra.clone()));
		}
	}
	devices
}

/// The folder of the X11 sockets.
const X11_SOCKETS: &str = "/tmp/.X11-unix";

/// The host's X11 sockets.
fn x11_sockets() -> Vec<PathBuf> {
	let Ok(entries) = std::fs::read_dir(X11_SOCKETS) else {
		return Vec::new();
	};
	let mut sockets: Vec<PathBuf> = entries
		.filter_map(Result::ok)
		.filter(|e| e.file_type().is_ok_and(|t| t.is_socket()))
		.map(|e| e.path())
		.collect();
	sockets.sort();
	sockets
}

/// The host's X11 lock files.
fn x11_locks() -> Vec<PathBuf> {
	let Ok(entries) = std::fs::read_dir("/tmp") else {
		return Vec::new();
	};
	let mut locks: Vec<PathBuf> = entries
		.filter_map(Result::ok)
		.filter(|e| {
			let name = e.file_name();
			let name = name.to_string_lossy();
			name.strip_prefix(".X")
				.and_then(|rest| rest.strip_suffix("-lock"))
				.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
				&& e.file_type().is_ok_and(|t| t.is_file())
		})
		.map(|e| e.path())
		.collect();
	locks.sort();
	locks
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

/// journald's socket for output streams (what `systemd-cat` and systemd's own units use).
const JOURNAL_STREAM_SOCKET: &str = "/run/systemd/journal/stdout";

/// The syslog priority of the lines of an output stream in the journal.
#[derive(Clone, Copy)]
pub(super) enum Priority {
	Error = 3,
	Info = 6,
}

/// Map a systemd `StandardOutput`/`StandardError` value to a file for bwrap. The journal values
/// connect to journald's stream socket, with `identifier` as the lines' `SYSLOG_IDENTIFIER`.
pub(super) fn standard_io(value: &Option<String>, identifier: &str, priority: Priority) -> Result<Stdio, ()> {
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
	if value == "null" {
		return Ok(Stdio::null());
	}
	// systemd sends "kmsg" and "syslog" to the journal too.
	if ["journal", "kmsg", "syslog"]
		.iter()
		.any(|prefix| value.starts_with(prefix))
	{
		match journal_stream(identifier, priority) {
			Ok(stream) => return Ok(Stdio::from(OwnedFd::from(stream))),
			Err(e) => {
				tracing::debug!("Cannot connect to the journal ({e}); the output goes to Moonshine's own output.")
			},
		}
	} else if value != "inherit" {
		tracing::debug!("Output \"{value}\" in the sandbox goes to Moonshine's own output.");
	}
	Ok(Stdio::inherit())
}

/// The exit status of bwrap (which is the init's, which is the application's), for the log.
fn describe_exit(status: std::process::ExitStatus) -> String {
	use std::os::unix::process::ExitStatusExt;
	match (status.code(), status.signal()) {
		(Some(code @ 125), _) => format!("exit code {code} (the sandbox's init failed)"),
		(Some(code @ 127), _) => format!("exit code {code} (the command could not be started)"),
		(Some(code), _) if code > 128 => format!("exit code {code} (signal {})", code - 128),
		(Some(code), _) => format!("exit code {code}"),
		(None, Some(signal)) => format!("signal {signal}"),
		(None, None) => format!("{status}"),
	}
}

/// Open an output stream to journald. The header is the one of journald's stdout protocol: the
/// identifier, the unit (empty: journald takes it from the cgroup), the priority, and four flags
/// (level prefix, forward to syslog, kmsg, console).
fn journal_stream(identifier: &str, priority: Priority) -> std::io::Result<std::os::unix::net::UnixStream> {
	use std::io::Write;
	let mut stream = std::os::unix::net::UnixStream::connect(JOURNAL_STREAM_SOCKET)?;
	stream.shutdown(std::net::Shutdown::Read)?;
	let identifier: String = identifier.chars().filter(|c| !c.is_control()).collect();
	write!(stream, "{identifier}\n\n{}\n0\n0\n0\n0\n", priority as u8)?;
	Ok(stream)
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

/// Wait for the init's byte on the ready pipe. False at end of file (the sandbox failed).
async fn read_ready(ready: OwnedFd) -> bool {
	tokio::task::spawn_blocking(move || {
		let mut byte = [0u8; 1];
		std::fs::File::from(ready).read(&mut byte).is_ok_and(|n| n == 1)
	})
	.await
	.unwrap_or(false)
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
			devices: vec![
				Entry::Bind("/dev/dri".into()),
				Entry::Symlink("/dev/log".into(), "/run/systemd/journal/dev-log".into()),
			],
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
		assert!(has(&a, &["--symlink", "/run/systemd/journal/dev-log", "/dev/log"]));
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
	fn hidden_paths_are_covered_after_every_other_mount() {
		let plan = MountPlan {
			home: "/home/alice".into(),
			run_entries: vec![("/run/user".into(), None)],
			hidden: vec![
				Hidden::Folder("/run/user/1000/secrets".into()),
				Hidden::File("/home/alice/.config/moonshine/key.pem".into()),
			],
			..Default::default()
		};
		let a = args(&plan);
		assert!(has(&a, &["--tmpfs", "/run/user/1000/secrets"]));
		assert!(has(
			&a,
			&["--ro-bind", "/dev/null", "/home/alice/.config/moonshine/key.pem"]
		));
		let pos = |x: &str| a.iter().position(|y| y == x).unwrap();
		assert!(pos("/run/user") < pos("/run/user/1000/secrets"));
		assert!(pos("/run/user/1000/secrets") < pos(INIT_PATH));
	}

	#[test]
	fn hidden_paths_that_exist_are_resolved() {
		let dir = tempfile::tempdir().unwrap();
		let folder = dir.path().join("folder");
		let file = dir.path().join("key.pem");
		let link = dir.path().join("link");
		std::fs::create_dir(&folder).unwrap();
		std::fs::write(&file, "secret").unwrap();
		std::os::unix::fs::symlink(&folder, &link).unwrap();
		let hidden = hidden_paths(&[
			folder.clone(),
			file.clone(),
			link,
			dir.path().join("missing"),
			"relative/path".into(),
		]);
		let folder = folder.canonicalize().unwrap();
		assert_eq!(
			hidden,
			vec![
				Hidden::Folder(folder.clone()),
				Hidden::File(file.canonicalize().unwrap()),
				Hidden::Folder(folder),
			]
		);
	}

	#[test]
	fn a_user_manager_gets_a_private_runtime_folder() {
		let plan = MountPlan {
			home: "/home/alice".into(),
			run_entries: vec![("/run/user".into(), None)],
			private_runtime: Some(PrivateRuntime {
				dir: "/run/user/1000".into(),
				binds: vec![
					("/run/user/1000/moonshine".into(), "/run/user/1000/moonshine".into()),
					("/run/user/1000/wayland-1".into(), "/run/user/1000/wayland-1".into()),
					("/run/user/1000/bus".into(), "/run/user/1000/.moonshine-host-bus".into()),
				],
			}),
			..Default::default()
		};
		let a = args(&plan);
		assert!(has(&a, &["--perms", "0700", "--tmpfs", "/run/user/1000"]));
		assert!(has(
			&a,
			&["--bind", "/run/user/1000/moonshine", "/run/user/1000/moonshine"]
		));
		assert!(has(
			&a,
			&["--bind", "/run/user/1000/wayland-1", "/run/user/1000/wayland-1"]
		));
		assert!(has(
			&a,
			&["--bind", "/run/user/1000/bus", "/run/user/1000/.moonshine-host-bus"]
		));
		// Over the host's /run/user, and the session's sockets over the tmpfs.
		let pos = |x: &str| a.iter().position(|y| y == x).unwrap();
		assert!(pos("/run/user") < pos("/run/user/1000"));
		assert!(pos("/run/user/1000") < pos("/run/user/1000/wayland-1"));
	}

	/// A launch spec with `envs`, for the session `moonshine`.
	fn spec_with_envs(sandbox: &SandboxConfig, envs: Vec<String>) -> LaunchSpec<'_> {
		LaunchSpec {
			sandbox,
			name: "app",
			session_name: "moonshine",
			device_name: "moonshine",
			command: &[],
			envs,
			working_directory: None,
			pre_commands: &[],
			post_commands: &[],
			stdout: &None,
			stderr: &None,
			host_gamepads: false,
			steam_integration: false,
			launch_timeout: Duration::from_secs(1),
			gamepads: 0,
			profile_home: None,
		}
	}

	#[test]
	fn the_runtime_folder_is_private_without_a_user_manager() {
		let runtime = tempfile::tempdir().unwrap();
		let dir = runtime.path();
		for entry in ["moonshine", "moonshine/pulse", "pipewire-0", "pulse"] {
			std::fs::create_dir(dir.join(entry)).unwrap();
		}
		std::fs::write(dir.join("moonshine/pipewire-0"), b"").unwrap();
		for entry in ["wayland-1", "wayland-1.lock", "bus"] {
			std::fs::write(dir.join(entry), b"").unwrap();
		}
		let sandbox = SandboxConfig::default();
		let spec = spec_with_envs(
			&sandbox,
			vec![
				format!("XDG_RUNTIME_DIR={}", dir.display()),
				"WAYLAND_DISPLAY=wayland-1".into(),
			],
		);

		let private = private_runtime(None, &spec).unwrap();

		assert_eq!(private.dir, dir);
		let same = |name: &str| (dir.join(name), dir.join(name));
		assert_eq!(
			private.binds,
			vec![
				same("moonshine"),
				same("wayland-1"),
				same("wayland-1.lock"),
				(dir.join("moonshine/pipewire-0"), dir.join("pipewire-0")),
				(dir.join("moonshine/pulse"), dir.join("pulse")),
				same("bus"),
			]
		);
	}

	#[test]
	fn without_a_user_manager_the_sandbox_gets_the_applications_bus() {
		let runtime = tempfile::tempdir().unwrap();
		let dir = runtime.path();
		for entry in ["bus", "bus-moonshine"] {
			std::fs::write(dir.join(entry), b"").unwrap();
		}
		let sandbox = SandboxConfig::default();
		let binds = |address: String| {
			let envs = vec![
				format!("XDG_RUNTIME_DIR={}", dir.display()),
				format!("DBUS_SESSION_BUS_ADDRESS={address}"),
			];
			private_runtime(None, &spec_with_envs(&sandbox, envs)).unwrap().binds
		};
		let same = |name: &str| vec![(dir.join(name), dir.join(name))];
		let own = dir.join("bus-moonshine");
		assert_eq!(binds(format!("unix:path={}", own.display())), same("bus-moonshine"));
		assert_eq!(
			binds(format!("unix:path={},guid=0123", own.display())),
			same("bus-moonshine")
		);
		// The sandbox has the host's other paths, and an abstract socket has none.
		assert_eq!(binds("unix:path=/tmp/elsewhere".into()), same("bus"));
		assert_eq!(binds("unix:abstract=/tmp/dbus-x".into()), same("bus"));
	}

	#[test]
	fn the_host_x11_lock_files_cannot_be_removed_without_a_profile() {
		let plan = MountPlan {
			home: "/home/alice".into(),
			x11_sockets: vec!["/tmp/.X11-unix/X1".into()],
			x11_locks: vec!["/tmp/.X1-lock".into()],
			..Default::default()
		};
		let a = args(&plan);
		assert!(has(&a, &["--perms", "1777", "--tmpfs", "/tmp/.X11-unix"]));
		assert!(has(&a, &["--bind", "/tmp/.X11-unix/X1", "/tmp/.X11-unix/X1"]));
		assert!(has(&a, &["--ro-bind", "/tmp/.X1-lock", "/tmp/.X1-lock"]));
	}

	#[test]
	fn a_profile_gets_its_own_home_and_tmp() {
		let plan = MountPlan {
			home: "/home/alice".into(),
			profile_home: Some("/home/alice/.local/share/moonshine/profiles/bob".into()),
			working_directory: Some("/home/alice/Games".into()),
			x11_sockets: vec!["/tmp/.X11-unix/X1".into()],
			x11_locks: vec!["/tmp/.X1-lock".into()],
			..Default::default()
		};
		let a = args(&plan);
		// The private /tmp has no lock files of the host.
		assert!(!a.iter().any(|x| x == "/tmp/.X1-lock"));
		assert!(has(
			&a,
			&[
				"--bind",
				"/home/alice/.local/share/moonshine/profiles/bob",
				"/home/alice"
			]
		));
		assert!(has(&a, &["--tmpfs", "/tmp"]));
		// The sandbox's own X11 folder over the private /tmp, and the host's sockets in it.
		assert!(has(&a, &["--perms", "1777", "--tmpfs", "/tmp/.X11-unix"]));
		assert!(has(&a, &["--bind", "/tmp/.X11-unix/X1", "/tmp/.X11-unix/X1"]));
		let pos = |x: &str| a.iter().position(|y| y == x).unwrap();
		assert!(pos("/tmp") < pos("/tmp/.X11-unix"));
		assert!(pos("/tmp/.X11-unix") < pos("/tmp/.X11-unix/X1"));
		assert!(!has(&a, &["--bind", "/dev/shm", "/dev/shm"]));
		assert!(has(&a, &["--chdir", "/home/alice/Games"]));
	}
}
