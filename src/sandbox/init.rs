//! PID 1 of the sandbox.
//!
//! bwrap runs this (`--as-pid-1`) in the sandbox's own PID namespace. It:
//!
//! 1. runs the pre commands in order (a failed one stops the launch);
//! 2. runs the application, and reaps every process that is orphaned in the namespace;
//! 3. when the application exits, or Moonshine sends SIGTERM: sends SIGTERM to every process in the
//!    namespace, and SIGKILL after [`STOP_TIMEOUT`];
//! 4. runs the post commands, all within [`POST_TIMEOUT`];
//! 5. exits with the application's exit status. When PID 1 exits, the kernel kills anything left.
//!
//! The budget (5 s + 2 s) stays under Moonshine's own wait of 8 s, which stays under the session's
//! shutdown timeout of 10 s. 5 s is what the systemd launcher gives (`TimeoutStopUSec`); Steam
//! needs about 4 s to exit cleanly.

use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Time for the processes to exit after SIGTERM, before SIGKILL.
pub(super) const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Time for all post commands together.
pub(super) const POST_TIMEOUT: Duration = Duration::from_secs(2);

/// What the init runs. Moonshine passes it as one JSON argument.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct InitSpec {
	pub pre: Vec<Vec<String>>,
	pub command: Vec<String>,
	pub post: Vec<Vec<String>>,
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
	let mut init = Init {
		signals,
		stopping: false,
	};

	// 1. Pre commands.
	let mut status = 0;
	let mut launch = true;
	for command in &spec.pre {
		match init.run_to_end(command, None) {
			Some(0) => {},
			result => {
				eprintln!("moonshine sandbox init: pre command {command:?} failed ({result:?})");
				status = 1;
				launch = false;
				break;
			},
		}
		if init.stopping {
			launch = false;
			break;
		}
	}

	// 2. and 3. The application.
	if launch {
		status = init.run_main(&spec.command);
	}

	// 4. Post commands.
	let deadline = Instant::now() + POST_TIMEOUT;
	for command in &spec.post {
		if init.run_to_end(command, Some(deadline)).is_none() && Instant::now() >= deadline {
			eprintln!("moonshine sandbox init: the post commands did not finish in time");
			break;
		}
	}
	// Anything the post commands left behind.
	init.kill_all(libc::SIGKILL);
	status
}

struct Init {
	signals: Signals,
	/// Whether Moonshine asked to stop.
	stopping: bool,
}

impl Init {
	/// Run the application until it and every other process in the namespace are gone.
	fn run_main(&mut self, command: &[String]) -> i32 {
		let Some(main_pid) = spawn(command) else {
			return 127;
		};
		let mut status = None;
		let mut kill_at: Option<Instant> = None;
		if self.stopping {
			self.kill_all(libc::SIGTERM);
			kill_at = Some(Instant::now() + STOP_TIMEOUT);
		}
		loop {
			match reap() {
				Reaped::Pid(pid, code) => {
					if pid == main_pid {
						status = Some(code);
						// The application is gone: stop what it left behind.
						self.kill_all(libc::SIGTERM);
						kill_at.get_or_insert(Instant::now() + STOP_TIMEOUT);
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
				kill_at.get_or_insert(Instant::now() + STOP_TIMEOUT);
			}
		}
	}

	/// Run one command until it exits, and return its exit status. Returns `None` if it could not
	/// start, or if the deadline passed (then it is killed).
	fn run_to_end(&mut self, command: &[String], deadline: Option<Instant>) -> Option<i32> {
		let pid = spawn(command)?;
		loop {
			match reap() {
				Reaped::Pid(reaped, code) if reaped == pid => return Some(code),
				Reaped::Pid(..) => continue,
				Reaped::NoChildren => return None,
				Reaped::None => {},
			}
			if let Some(deadline) = deadline
				&& Instant::now() >= deadline
			{
				// SAFETY: plain syscall.
				unsafe { libc::kill(pid, libc::SIGKILL) };
				return None;
			}
			if self.signals.wait(Duration::from_millis(100)) {
				self.stopping = true;
				// A stop during a pre command: stop it, as systemd stops `ExecStartPre`.
				if deadline.is_none() {
					// SAFETY: plain syscall.
					unsafe { libc::kill(pid, libc::SIGTERM) };
				}
			}
		}
	}

	/// Send a signal to every process in the namespace, except this one.
	fn kill_all(&self, signal: i32) {
		// SAFETY: plain syscall. As PID 1, -1 means every other process in the namespace.
		unsafe { libc::kill(-1, signal) };
	}
}

/// Start a command, with the signals that the init blocks unblocked again. Rust's `Command` keeps
/// the signal mask, and an application with SIGTERM blocked would not stop.
fn spawn(command: &[String]) -> Option<i32> {
	use std::os::unix::process::CommandExt;

	let (program, args) = command.split_first()?;
	let mut command = Command::new(program);
	command.args(args);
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
	use super::InitSpec;

	#[test]
	fn spec_round_trips_as_json() {
		let spec = InitSpec {
			pre: vec![vec!["echo".into(), "a b".into()]],
			command: vec!["steam".into(), "-gamepadui".into()],
			post: vec![],
		};
		let json = serde_json::to_string(&spec).unwrap();
		assert_eq!(serde_json::from_str::<InitSpec>(&json).unwrap(), spec);
	}
}
