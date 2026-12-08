//! Test the sandbox without a GPU: run a command in a sandbox, add an Xbox and a DualSense test
//! pad after a delay, and remove them again.
//!
//! ```sh
//! moonshine-sandbox-test --add-after 2 --remove-after 6 -- sh -c 'ls /dev/input; sleep 10'
//! ```

use std::time::Duration;

use clap::Parser;

#[derive(Parser)]
struct Args {
	/// Seconds after the start to add the test pads.
	#[arg(long, default_value_t = 2)]
	add_after: u64,

	/// Seconds after the add to remove the test pads.
	#[arg(long, default_value_t = 6)]
	remove_after: u64,

	/// Do not create test pads.
	#[arg(long)]
	no_pads: bool,

	/// Also give the sandbox the computer's own controllers (`host_gamepads = true`).
	#[arg(long)]
	host_gamepads: bool,

	/// Add Moonshine's `steamos-session-select` first in `PATH` (`steam_integration = true`).
	#[arg(long)]
	steam_integration: bool,

	/// A pre command (a shell command line). Can be given more than once.
	#[arg(long)]
	pre: Vec<String>,

	/// A post command (a shell command line). Can be given more than once.
	#[arg(long)]
	post: Vec<String>,

	/// The command to run in the sandbox.
	#[arg(trailing_var_arg = true, required = true)]
	command: Vec<String>,
}

const SESSION: &str = "moonshine-sandbox-test";

fn main() -> std::process::ExitCode {
	// The sandbox's helper processes are this binary too (see `moonshine::sandbox`).
	moonshine::sandbox::run_helper_if_requested();

	tracing_subscriber::fmt()
		.with_env_filter(
			tracing_subscriber::EnvFilter::try_from_env("MOONSHINE_LOG")
				.unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
		)
		.init();
	let args = Args::parse();

	if !args.no_pads {
		let (add, remove) = (args.add_after, args.remove_after);
		// The pads live on a thread of their own, which removes them after a while.
		std::thread::spawn(move || {
			std::thread::sleep(Duration::from_secs(add));
			let pads: Vec<_> = [false, true]
				.into_iter()
				.enumerate()
				.filter_map(|(index, playstation)| {
					moonshine::sandbox::TestGamepad::new(SESSION, index as u8, playstation)
						.map_err(|e| tracing::warn!(playstation, "Failed to create a test pad: {e}"))
						.ok()
				})
				.collect();
			tracing::info!("Created {} test pads.", pads.len());
			std::thread::sleep(Duration::from_secs(remove));
			drop(pads);
			tracing::info!("Removed the test pads.");
		});
	}

	let runtime = tokio::runtime::Builder::new_multi_thread()
		.enable_all()
		.build()
		.expect("tokio runtime");
	let shell = |lines: &[String]| -> Vec<Vec<String>> {
		lines
			.iter()
			.map(|line| vec!["sh".to_string(), "-c".to_string(), line.clone()])
			.collect()
	};
	let (pre, post) = (shell(&args.pre), shell(&args.post));
	match runtime.block_on(moonshine::sandbox::run_test_sandbox(
		SESSION,
		&args.command,
		args.host_gamepads,
		args.steam_integration,
		&pre,
		&post,
	)) {
		Ok(()) => std::process::ExitCode::SUCCESS,
		Err(()) => std::process::ExitCode::FAILURE,
	}
}
