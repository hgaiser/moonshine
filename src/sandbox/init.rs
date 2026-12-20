//! PID 1 of the sandbox.
//!
//! bwrap runs this (`--as-pid-1`) in the sandbox's own PID namespace. It:
//!
//! 0. writes to [`READY_FD`] (bwrap's setup of the mounts is done when the init runs), and waits
//!    for a byte on [`GO_FD`]: Moonshine sends it when the device helper has hidden the host's
//!    `/dev`. End of file there means that Moonshine gave up, and the init exits;
//! 1. starts the sandbox's own systemd user manager, when Moonshine asks for one (see
//!    `user_manager.rs`), and waits until it is ready. When Moonshine sends SIGTERM meanwhile, the
//!    application does not start;
//! 2. runs the application, and reaps every process that is orphaned in the namespace;
//! 3. when the application exits, or Moonshine sends SIGTERM: sends SIGTERM to every process in the
//!    namespace (the user manager too), and SIGKILL after the stop timeout (`stop_timeout_secs`
//!    in the `[sandbox]` table, 5 s by default);
//! 4. exits with the application's exit status. When PID 1 exits, the kernel kills anything left.
//!
//! The pre and post commands run on the host (see `host_commands.rs`), not here.
//!
//! Moonshine's own wait is 3 s longer than this budget (see `launcher.rs`). Steam needs about 4 s
//! to exit cleanly.

use std::os::fd::RawFd;
use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::user_manager::{self, UserManagerSpec};

/// The fd on which the init reports that it runs (a pipe to Moonshine).
pub(super) const READY_FD: RawFd = 7;

/// The fd on which the init waits for Moonshine's go (a pipe from Moonshine).
pub(super) const GO_FD: RawFd = 4;

/// What the init runs. Moonshine passes it as one JSON argument.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct InitSpec {
	pub command: Vec<String>,
	/// The sandbox's own systemd user manager, if it gets one.
	#[serde(default)]
	pub user_manager: Option<UserManagerSpec>,
	/// Time for the processes to exit after SIGTERM, before SIGKILL.
	pub stop_timeout: Duration,
}

/// The exit status when the init itself fails.
const INIT_FAILED: i32 = 125;

pub(super) fn run(args: &[String]) -> i32 {
	let Some(spec) = args.first().and_then(|arg| serde_json::from_str::<InitSpec>(arg).ok()) else {
		eprintln!("moonshine sandbox init: expected one JSON argument");
		return INIT_FAILED;
	};
	if spec.command.is_empty() {
		eprintln!("moonshine sandbox init: the command is empty");
		return INIT_FAILED;
	}

	let signals = Signals::block();
	if !handshake() {
		eprintln!("moonshine sandbox init: Moonshine did not release the sandbox");
		return INIT_FAILED;
	}
	let mut init = Init {
		signals,
		stopping: false,
		stop_timeout: spec.stop_timeout,
	};

	// 1. The user manager.
	let mut envs = Vec::new();
	if let Some(manager) = &spec.user_manager {
		let ready = user_manager::start(manager, spawn, || init.signals.pending());
		envs = user_manager::app_envs(manager, ready);
		if init.signals.pending() {
			init.stopping = true;
		}
	}
	// 2. and 3. The application.
	let status = init.run_main(&spec.command, &envs);
	// Anything that is left.
	init.kill_all(libc::SIGKILL);
	status
}

struct Init {
	signals: Signals,
	/// Whether Moonshine asked to stop.
	stopping: bool,
	/// Time for the processes to exit after SIGTERM, before SIGKILL.
	stop_timeout: Duration,
}

impl Init {
	/// Run the application until it and every other process in the namespace are gone. When
	/// Moonshine already asked to stop, only stop the other processes.
	fn run_main(&mut self, command: &[String], envs: &[(&str, String)]) -> i32 {
		let mut status = None;
		let main_pid = match self.stopping {
			true => {
				status = Some(128 + libc::SIGTERM);
				None
			},
			false => match spawn(command, envs) {
				Some(pid) => Some(pid),
				None => return 127,
			},
		};
		let mut kill_at: Option<Instant> = None;
		if self.stopping {
			self.kill_all(libc::SIGTERM);
			kill_at = Some(Instant::now() + self.stop_timeout);
		}
		loop {
			match reap() {
				Reaped::Pid(pid, code) => {
					if Some(pid) == main_pid {
						status = Some(code);
						// The application is gone: stop what it left behind.
						self.kill_all(libc::SIGTERM);
						kill_at.get_or_insert(Instant::now() + self.stop_timeout);
					}
					continue;
				},
				Reaped::NoChildren => return status.unwrap_or(0),
				Reaped::None => {},
			}
			if let Some(at) = kill_at
				&& Instant::now() >= at
			{
				self.kill_all(libc::SIGKILL);
			}
			if self.signals.wait(Duration::from_millis(100)) {
				self.stopping = true;
				self.kill_all(libc::SIGTERM);
				kill_at.get_or_insert(Instant::now() + self.stop_timeout);
			}
		}
	}

	/// Send a signal to every process in the namespace, except this one.
	fn kill_all(&self, signal: i32) {
		// SAFETY: plain syscall. As PID 1, -1 means every other process in the namespace.
		unsafe { libc::kill(-1, signal) };
	}
}

/// Report that the init runs, and wait for Moonshine's go. Closes both fds, so the application
/// does not inherit them. Returns whether Moonshine sent the go.
fn handshake() -> bool {
	// SAFETY: plain syscalls on the fds that Moonshine gave to bwrap.
	unsafe {
		let reported = libc::write(READY_FD, c"1".as_ptr().cast(), 1) == 1;
		libc::close(READY_FD);
		let mut byte = 0u8;
		let n = loop {
			let n = libc::read(GO_FD, (&raw mut byte).cast(), 1);
			if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
				continue;
			}
			break n;
		};
		libc::close(GO_FD);
		reported && n == 1
	}
}

/// Start a command, with the signals that the init blocks unblocked again. Rust's `Command` keeps
/// the signal mask, and an application with SIGTERM blocked would not stop.
fn spawn(command: &[String], envs: &[(&str, String)]) -> Option<i32> {
	use std::os::unix::process::CommandExt;

	let (program, args) = command.split_first()?;
	let mut command = Command::new(program);
	command.args(args).envs(envs.iter().map(|(key, value)| (key, value)));
	// SAFETY: only async-signal-safe calls between fork and exec.
	unsafe {
		command.pre_exec(|| {
			let mut empty: libc::sigset_t = std::mem::zeroed();
			libc::sigemptyset(&mut empty);
			libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
			Ok(())
		});
	}
	match command.spawn() {
		// The child is reaped with `waitpid(-1)` in `reap`, not through `Child`.
		Ok(child) => Some(child.id() as i32),
		Err(e) => {
			eprintln!("moonshine sandbox init: cannot start {program:?}: {e}");
			None
		},
	}
}

enum Reaped {
	/// A process exited, with its exit status (128 + signal for a signal).
	Pid(i32, i32),
	/// No process exited yet.
	None,
	/// No processes are left.
	NoChildren,
}

fn reap() -> Reaped {
	let mut status = 0;
	// SAFETY: plain syscall with a valid pointer.
	let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
	if pid > 0 {
		let code = if libc::WIFEXITED(status) {
			libc::WEXITSTATUS(status)
		} else if libc::WIFSIGNALED(status) {
			128 + libc::WTERMSIG(status)
		} else {
			return Reaped::None;
		};
		return Reaped::Pid(pid, code);
	}
	if pid < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
		return Reaped::NoChildren;
	}
	Reaped::None
}

/// SIGTERM and SIGINT, blocked and read with `sigtimedwait`.
///
/// As PID 1 of a namespace, the init gets signals from Moonshine (outside the namespace) only if it
/// handles them; a blocked signal counts.
struct Signals {
	set: libc::sigset_t,
}

impl Signals {
	fn block() -> Self {
		// SAFETY: the set is initialized by sigemptyset before use.
		unsafe {
			let mut set: libc::sigset_t = std::mem::zeroed();
			libc::sigemptyset(&mut set);
			libc::sigaddset(&mut set, libc::SIGTERM);
			libc::sigaddset(&mut set, libc::SIGINT);
			libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
			Self { set }
		}
	}

	/// Whether SIGTERM or SIGINT is pending. It stays pending, for [`Self::wait`].
	fn pending(&self) -> bool {
		// SAFETY: the set is initialized by sigemptyset (in sigpending) before use.
		unsafe {
			let mut pending: libc::sigset_t = std::mem::zeroed();
			libc::sigpending(&mut pending);
			libc::sigismember(&pending, libc::SIGTERM) == 1 || libc::sigismember(&pending, libc::SIGINT) == 1
		}
	}

	/// Wait up to `timeout` for SIGTERM or SIGINT. Returns whether one arrived.
	fn wait(&self, timeout: Duration) -> bool {
		let timeout = libc::timespec {
			tv_sec: timeout.as_secs() as libc::time_t,
			tv_nsec: timeout.subsec_nanos() as libc::c_long,
		};
		// SAFETY: valid pointers.
		let signal = unsafe { libc::sigtimedwait(&self.set, std::ptr::null_mut(), &timeout) };
		signal == libc::SIGTERM || signal == libc::SIGINT
	}
}

#[cfg(test)]
mod tests {
	use super::{InitSpec, UserManagerSpec};

	#[test]
	fn spec_round_trips_as_json() {
		let spec = InitSpec {
			command: vec!["steam".into(), "-gamepadui".into()],
			user_manager: Some(UserManagerSpec {
				systemd: "/usr/lib/systemd/systemd".into(),
				runtime_dir: "/run/user/1000".into(),
				cgroup: "/system.slice/moonshine@me.service/sandbox-moonshine-1-0".into(),
				fallback_bus: Some("unix:path=/run/user/1000/.moonshine-host-bus".into()),
			}),
			stop_timeout: std::time::Duration::from_secs(30),
		};
		let json = serde_json::to_string(&spec).unwrap();
		assert_eq!(serde_json::from_str::<InitSpec>(&json).unwrap(), spec);
	}
}
