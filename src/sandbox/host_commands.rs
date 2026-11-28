//! The application's pre and post commands. They run on the host, outside the sandbox, as child
//! processes of Moonshine: they can see and stop the desktop's processes (for example a desktop
//! Steam), and use `sudo` or `pkexec`.
//!
//! The pre commands run in order before the sandbox starts; a failed one stops the launch. The post
//! commands run in order after the sandbox has stopped, on a thread of their own, so the session
//! does not wait for them. They also run when the launch failed, as systemd's `ExecStopPost` does.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use super::launcher::{Priority, standard_io};

/// The time for each pre command, as systemd gives `ExecStartPre` (`TimeoutStartSec`).
const PRE_TIMEOUT: Duration = Duration::from_secs(90);

/// The time for each post command, as systemd gives `ExecStopPost` (`TimeoutStopSec`).
const POST_TIMEOUT: Duration = Duration::from_secs(90);

/// How the commands run: the application's environment, folder and output.
#[derive(Clone)]
pub(super) struct HostCommands {
	pub name: String,
	pub envs: Vec<String>,
	pub working_directory: PathBuf,
	pub stdout: Option<String>,
	pub stderr: Option<String>,
}

impl HostCommands {
	fn command(&self, argv: &[String]) -> Result<std::process::Command, ()> {
		let (program, args) = argv
			.split_first()
			.ok_or_else(|| tracing::error!("A pre or post command is empty."))?;
		let mut command = std::process::Command::new(program);
		command.args(args).env_clear().current_dir(&self.working_directory);
		for entry in &self.envs {
			if let Some((key, value)) = entry.split_once('=') {
				command.env(key, value);
			}
		}
		command
			.stdin(Stdio::null())
			.stdout(standard_io(&self.stdout, &self.name, Priority::Info)?)
			.stderr(standard_io(&self.stderr, &self.name, Priority::Error)?);
		Ok(command)
	}

	/// Run the pre commands in order. Returns an error when one fails or takes too long.
	pub async fn run_pre(&self, commands: &[Vec<String>]) -> Result<(), ()> {
		for argv in commands {
			tracing::info!(command = ?argv, "Running a pre command.");
			let mut child = tokio::process::Command::from(self.command(argv)?)
				.kill_on_drop(true)
				.spawn()
				.map_err(|e| tracing::error!("Cannot start the pre command {argv:?}: {e}"))?;
			match tokio::time::timeout(PRE_TIMEOUT, child.wait()).await {
				Ok(Ok(status)) if status.success() => {},
				Ok(Ok(status)) => {
					tracing::error!("The pre command {argv:?} failed ({status}).");
					return Err(());
				},
				Ok(Err(e)) => {
					tracing::error!("Cannot wait for the pre command {argv:?}: {e}");
					return Err(());
				},
				Err(_) => {
					tracing::error!(
						"The pre command {argv:?} did not finish in {} seconds.",
						PRE_TIMEOUT.as_secs()
					);
					return Err(());
				},
			}
		}
		Ok(())
	}

	/// Run the post commands in order, on a thread of their own.
	pub fn spawn_post(&self, commands: Vec<Vec<String>>) {
		if commands.is_empty() {
			return;
		}
		let this = self.clone();
		let started = std::thread::Builder::new()
			.name("post-commands".to_string())
			.spawn(move || {
				for argv in &commands {
					tracing::info!(command = ?argv, "Running a post command.");
					let Ok(mut command) = this.command(argv) else {
						continue;
					};
					match command.spawn() {
						Ok(mut child) => wait_or_kill(&mut child, argv),
						Err(e) => tracing::warn!("Cannot start the post command {argv:?}: {e}"),
					}
				}
			});
		if let Err(e) = started {
			tracing::warn!("Cannot run the post commands: {e}");
		}
	}
}

/// Wait for a post command; kill it after [`POST_TIMEOUT`].
fn wait_or_kill(child: &mut std::process::Child, argv: &[String]) {
	let deadline = Instant::now() + POST_TIMEOUT;
	loop {
		match child.try_wait() {
			Ok(Some(status)) => {
				if !status.success() {
					tracing::warn!("The post command {argv:?} failed ({status}).");
				}
				return;
			},
			Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
			Ok(None) => {
				tracing::warn!(
					"The post command {argv:?} did not finish in {} seconds; stopping it.",
					POST_TIMEOUT.as_secs()
				);
				let _ = child.kill();
				let _ = child.wait();
				return;
			},
			Err(e) => {
				tracing::warn!("Cannot wait for the post command {argv:?}: {e}");
				return;
			},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn commands(dir: &std::path::Path) -> HostCommands {
		HostCommands {
			name: "test".into(),
			envs: vec![format!("TEST_DIR={}", dir.display()), "PATH=/usr/bin:/bin".into()],
			working_directory: dir.to_path_buf(),
			stdout: None,
			stderr: None,
		}
	}

	#[tokio::test]
	async fn pre_commands_run_in_order_and_stop_at_a_failure() {
		let dir = tempfile::tempdir().unwrap();
		let host = commands(dir.path());
		let sh = |script: &str| vec!["sh".to_string(), "-c".to_string(), script.to_string()];
		assert!(
			host.run_pre(&[sh("echo a >> log"), sh("echo b >> \"$TEST_DIR/log\"")])
				.await
				.is_ok()
		);
		assert_eq!(std::fs::read_to_string(dir.path().join("log")).unwrap(), "a\nb\n");
		assert!(host.run_pre(&[sh("exit 3"), sh("echo c >> log")]).await.is_err());
		assert_eq!(std::fs::read_to_string(dir.path().join("log")).unwrap(), "a\nb\n");
	}

	#[test]
	fn post_commands_run_on_a_thread() {
		let dir = tempfile::tempdir().unwrap();
		commands(dir.path()).spawn_post(vec![vec!["sh".into(), "-c".into(), "echo done > log".into()]]);
		let log = dir.path().join("log");
		let start = Instant::now();
		while !log.exists() && start.elapsed() < Duration::from_secs(5) {
			std::thread::sleep(Duration::from_millis(20));
		}
		assert!(log.exists());
	}
}
