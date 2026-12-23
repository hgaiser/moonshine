//! Pausing a sandbox's processes and letting them go on (Quick Suspend).
//!
//! With a cgroup of its own, the sandbox is frozen through `cgroup.freeze`, which also holds
//! processes that start while it is frozen. Without one, each process in the sandbox's PID
//! namespace gets `SIGSTOP`, and `SIGCONT` to go on; the init stays, so the sandbox still stops
//! as usual.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a freeze may take before it counts as failed.
const FREEZE_WAIT: Duration = Duration::from_secs(2);

/// What pauses a sandbox. Cheap to clone; every clone pauses the same sandbox.
#[derive(Clone, Debug)]
pub(crate) struct Suspender {
	/// The sandbox's cgroup directory, when it has one.
	cgroup: Option<PathBuf>,
	/// The host PID of the sandbox's init, in the sandbox's PID namespace.
	init_pid: i32,
	/// Processes of the namespace that are not the application's (the device helper).
	skip: Vec<i32>,
}

impl Suspender {
	pub(super) fn new(cgroup: Option<PathBuf>, init_pid: i32, skip: Vec<i32>) -> Self {
		Self { cgroup, init_pid, skip }
	}

	/// The sandbox's file system.
	pub fn root(&self) -> PathBuf {
		format!("/proc/{}/root", self.init_pid).into()
	}

	/// Pause the sandbox's processes. Returns how many are paused.
	pub fn suspend(&self) -> std::io::Result<usize> {
		match &self.cgroup {
			Some(cgroup) => {
				std::fs::write(cgroup.join("cgroup.freeze"), "1")?;
				let deadline = Instant::now() + FREEZE_WAIT;
				while !frozen(cgroup)? {
					if Instant::now() >= deadline {
						let _ = std::fs::write(cgroup.join("cgroup.freeze"), "0");
						return Err(std::io::Error::new(
							std::io::ErrorKind::TimedOut,
							"the sandbox did not freeze in time",
						));
					}
					std::thread::sleep(Duration::from_millis(10));
				}
				count_procs(cgroup)
			},
			None => {
				let processes = self.namespace_processes()?;
				for pid in &processes {
					// SAFETY: kill with a PID and a signal number has no memory effects.
					unsafe { libc::kill(*pid, libc::SIGSTOP) };
				}
				Ok(processes.len())
			},
		}
	}

	/// Let the sandbox's processes go on.
	pub fn resume(&self) -> std::io::Result<()> {
		match &self.cgroup {
			Some(cgroup) => std::fs::write(cgroup.join("cgroup.freeze"), "0"),
			None => {
				for pid in self.namespace_processes()? {
					// SAFETY: as above.
					unsafe { libc::kill(pid, libc::SIGCONT) };
				}
				Ok(())
			},
		}
	}

	/// The processes in the init's PID namespace, but the init and the ones to skip.
	fn namespace_processes(&self) -> std::io::Result<Vec<i32>> {
		let namespace = std::fs::read_link(format!("/proc/{}/ns/pid", self.init_pid))?;
		Ok(std::fs::read_dir("/proc")?
			.filter_map(Result::ok)
			.filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
			.filter(|pid| *pid != self.init_pid && !self.skip.contains(pid))
			.filter(|pid| std::fs::read_link(format!("/proc/{pid}/ns/pid")).is_ok_and(|ns| ns == namespace))
			.collect())
	}
}

/// Whether a cgroup's freeze is done (`frozen 1` in `cgroup.events`).
fn frozen(cgroup: &Path) -> std::io::Result<bool> {
	Ok(std::fs::read_to_string(cgroup.join("cgroup.events"))?
		.lines()
		.any(|line| line.trim() == "frozen 1"))
}

/// The processes in a cgroup and the cgroups below it.
fn count_procs(cgroup: &Path) -> std::io::Result<usize> {
	let mut count = std::fs::read_to_string(cgroup.join("cgroup.procs"))?
		.lines()
		.filter(|line| !line.trim().is_empty())
		.count();
	for entry in std::fs::read_dir(cgroup)?.filter_map(Result::ok) {
		if entry.file_type()?.is_dir() {
			count += count_procs(&entry.path())?;
		}
	}
	Ok(count)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_frozen_cgroup_is_read_from_its_events() {
		let dir = std::env::temp_dir().join(format!("moonshine-freeze-{}", std::process::id()));
		std::fs::create_dir_all(dir.join("child")).unwrap();
		std::fs::write(dir.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
		assert!(!frozen(&dir).unwrap());
		std::fs::write(dir.join("cgroup.events"), "populated 1\nfrozen 1\n").unwrap();
		assert!(frozen(&dir).unwrap());
		std::fs::write(dir.join("cgroup.procs"), "10\n11\n").unwrap();
		std::fs::write(dir.join("child/cgroup.procs"), "12\n").unwrap();
		assert_eq!(count_procs(&dir).unwrap(), 3);
		std::fs::remove_dir_all(&dir).unwrap();
	}

	/// The state letter of a process (`T` when stopped).
	fn state(pid: i32) -> char {
		let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
		stat.rsplit(')').next().unwrap().trim_start().chars().next().unwrap()
	}

	#[test]
	fn signals_stop_the_processes_of_the_namespace_but_its_init() {
		// An init (`sh`) with a child (`sleep`) in a PID namespace of their own.
		let Ok(mut unshare) = std::process::Command::new("unshare")
			.args([
				"--user",
				"--map-root-user",
				"--pid",
				"--fork",
				"sh",
				"-c",
				"sleep 30 & wait",
			])
			.spawn()
		else {
			return;
		};
		let children = |pid: u32| -> Vec<i32> {
			std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
				.unwrap_or_default()
				.split_whitespace()
				.filter_map(|child| child.parse().ok())
				.collect()
		};
		let deadline = Instant::now() + Duration::from_secs(5);
		let (init, sleep) = loop {
			if let Some(init) = children(unshare.id()).first().copied()
				&& let Some(sleep) = children(init as u32).first().copied()
			{
				break (init, sleep);
			}
			if Instant::now() >= deadline || unshare.try_wait().unwrap().is_some() {
				// No user namespaces here.
				let _ = unshare.kill();
				return;
			}
			std::thread::sleep(Duration::from_millis(10));
		};

		let suspender = Suspender::new(None, init, Vec::new());
		assert_eq!(suspender.suspend().unwrap(), 1);
		std::thread::sleep(Duration::from_millis(50));
		assert_eq!(state(sleep), 'T');
		assert_ne!(state(init), 'T');
		suspender.resume().unwrap();
		std::thread::sleep(Duration::from_millis(50));
		assert_ne!(state(sleep), 'T');

		unshare.kill().unwrap();
		unshare.wait().unwrap();
		// SAFETY: as in `suspend`.
		unsafe { libc::kill(sleep, libc::SIGKILL) };
	}
}
