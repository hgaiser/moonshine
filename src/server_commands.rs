//! Server commands: commands the user names in the config, which a paired device with the
//! permission runs on this computer during its stream (Apollo's `server_cmd`, which Nightjar
//! calls "PC commands").
//!
//! The paired HTTPS `/serverinfo` lists each command's name as `<ServerCommand>`, in order, to a
//! device with `crate::clients::Permissions::SERVER_COMMAND`. The client sends control message
//! [`MESSAGE`] with the command's index: one byte, or four bytes little-endian. Moonshine runs
//! the command without a shell, at most once a second, and logs how it ended.
//!
//! ```toml
//! [[stream.control.command]]
//! name = "Lower the volume"
//! command = ["pactl", "set-sink-volume", "@DEFAULT_SINK@", "-10%"]
//! ```

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// The control message that runs a command.
pub const MESSAGE: u16 = 0x3000;

/// The shortest time between two commands.
const INTERVAL: Duration = Duration::from_secs(1);

/// A command a device may run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerCommand {
	/// What the device shows.
	pub name: String,
	/// The program and its arguments.
	pub command: Vec<String>,
}

/// The index a run message names: one byte, or four bytes little-endian.
pub fn index(body: &[u8]) -> Option<usize> {
	match *body {
		[index] => Some(usize::from(index)),
		[a, b, c, d] => usize::try_from(u32::from_le_bytes([a, b, c, d])).ok(),
		_ => None,
	}
}

/// Why a command did not run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
	/// The message is malformed, or names no command.
	Unknown,
	/// The device may not run commands.
	Permission,
	/// Another command ran less than a second ago.
	TooSoon,
}

/// Runs the commands of one stream.
pub struct Runner {
	commands: Vec<ServerCommand>,
	last: Option<Instant>,
}

impl Runner {
	pub fn new(commands: Vec<ServerCommand>) -> Self {
		Self { commands, last: None }
	}

	/// The command a run message names, when it may run now; it counts as run.
	pub fn take(&mut self, body: &[u8], allowed: bool, now: Instant) -> Result<&ServerCommand, Refusal> {
		let command = index(body)
			.and_then(|index| self.commands.get(index))
			.filter(|command| !command.command.is_empty())
			.ok_or(Refusal::Unknown)?;
		if !allowed {
			return Err(Refusal::Permission);
		}
		if self.last.is_some_and(|last| now.duration_since(last) < INTERVAL) {
			return Err(Refusal::TooSoon);
		}
		self.last = Some(now);
		Ok(command)
	}

	/// Run the command a message names, if it may run, and log how it ends.
	pub fn run(&mut self, body: &[u8], allowed: bool) {
		match self.take(body, allowed, Instant::now()) {
			Ok(command) => spawn(command.clone()),
			Err(refusal) => tracing::warn!("Not running a server command ({refusal:?})."),
		}
	}
}

fn spawn(command: ServerCommand) {
	tracing::info!("A client runs the server command \"{}\".", command.name);
	let child = tokio::process::Command::new(&command.command[0])
		.args(&command.command[1..])
		.stdin(std::process::Stdio::null())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::null())
		.kill_on_drop(false)
		.spawn();
	match child {
		Ok(mut child) => {
			tokio::spawn(async move {
				match child.wait().await {
					Ok(status) if status.success() => {
						tracing::info!("The server command \"{}\" finished.", command.name)
					},
					Ok(status) => tracing::warn!("The server command \"{}\" ended with {status}.", command.name),
					Err(e) => tracing::warn!("Failed to wait for the server command \"{}\": {e}", command.name),
				}
			});
		},
		Err(e) => tracing::warn!("Failed to run the server command \"{}\": {e}", command.name),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn commands() -> Vec<ServerCommand> {
		vec![
			ServerCommand {
				name: "First".to_string(),
				command: vec!["true".to_string()],
			},
			ServerCommand {
				name: "Empty".to_string(),
				command: Vec::new(),
			},
		]
	}

	#[test]
	fn the_index_has_one_or_four_bytes() {
		assert_eq!(index(&[2]), Some(2));
		assert_eq!(index(&[1, 0, 0, 0]), Some(1));
		assert_eq!(index(&[0, 1, 0, 0]), Some(256));
		assert_eq!(index(&[]), None);
		assert_eq!(index(&[1, 0]), None);
	}

	#[test]
	fn a_command_runs_once_a_second_with_the_permission() {
		let mut runner = Runner::new(commands());
		let now = Instant::now();
		assert_eq!(runner.take(&[0], false, now).err(), Some(Refusal::Permission));
		assert_eq!(
			runner.take(&[0], true, now).map(|c| c.name.clone()),
			Ok("First".to_string())
		);
		assert_eq!(
			runner.take(&[0], true, now + Duration::from_millis(500)).err(),
			Some(Refusal::TooSoon)
		);
		assert!(runner.take(&[0, 0, 0, 0], true, now + INTERVAL).is_ok());
		// No command, or one without a program.
		assert_eq!(
			runner.take(&[1], true, now + INTERVAL * 3).err(),
			Some(Refusal::Unknown)
		);
		assert_eq!(
			runner.take(&[7], true, now + INTERVAL * 3).err(),
			Some(Refusal::Unknown)
		);
	}
}
