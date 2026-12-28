//! Create one of Moonshine's virtual pads and drive it, to test it with `evtest`, `jstest`, SDL or
//! Steam without a Moonlight client. Prints its nodes and the feedback (rumble, LED) it gets.
//!
//! ```sh
//! moonshine-pad-test --kind switch-pro --gyro 0,90,0 --seconds 30
//! ```

use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use moonshine::sandbox::{TestGamepad, TestPadKind};

#[derive(Clone, Copy, ValueEnum)]
enum Kind {
	Xbox,
	Dualsense,
	/// A wired DualSense, on vhci-hcd (needs write access to its files).
	DualsenseUsb,
	Dualshock4,
	SwitchPro,
	SteamController,
}

#[derive(Parser)]
struct Args {
	/// The pad to make.
	#[arg(long, value_enum, default_value = "dualsense")]
	kind: Kind,

	/// The pad's index (0-15).
	#[arg(long, default_value_t = 0)]
	index: u8,

	/// How long the pad stays.
	#[arg(long, default_value_t = 20)]
	seconds: u64,

	/// Press and release these Moonlight button flags (for example 0x1000 for A) every second.
	#[arg(long, value_parser = parse_hex)]
	buttons: Option<u32>,

	/// Hold the buttons instead of pressing and releasing them.
	#[arg(long)]
	hold: bool,

	/// Keep the pad at rest for this many seconds before the sticks, triggers and motion values
	/// apply: some readers take the first value of an axis as its rest position.
	#[arg(long, default_value_t = 0)]
	rest: u64,

	/// Hold the left stick at this X,Y (-32768 to 32767, Y up).
	#[arg(long, value_parser = parse_pair)]
	left_stick: Option<(i16, i16)>,

	/// Hold the left and right triggers at these values (0 to 255).
	#[arg(long, value_parser = parse_pair_u8)]
	triggers: Option<(u8, u8)>,

	/// Acceleration in m/s², X,Y,Z in SDL's axes.
	#[arg(long, value_parser = parse_vector, allow_hyphen_values = true)]
	accel: Option<[f32; 3]>,

	/// Angular speed in degrees per second, X,Y,Z in SDL's axes.
	#[arg(long, value_parser = parse_vector, allow_hyphen_values = true)]
	gyro: Option<[f32; 3]>,

	/// The session name in the pad's `phys`.
	#[arg(long, default_value = "moonshine-pad-test")]
	session: String,
}

fn parse_hex(value: &str) -> Result<u32, String> {
	let value = value.trim_start_matches("0x");
	u32::from_str_radix(value, 16).map_err(|e| e.to_string())
}

fn parse_list<T: std::str::FromStr>(value: &str, count: usize) -> Result<Vec<T>, String> {
	let values: Vec<T> = value
		.split(',')
		.map(|v| v.trim().parse().map_err(|_| format!("bad number: {v}")))
		.collect::<Result<_, _>>()?;
	if values.len() != count {
		return Err(format!("expected {count} values"));
	}
	Ok(values)
}

fn parse_pair(value: &str) -> Result<(i16, i16), String> {
	let v = parse_list(value, 2)?;
	Ok((v[0], v[1]))
}

fn parse_pair_u8(value: &str) -> Result<(u8, u8), String> {
	let v = parse_list(value, 2)?;
	Ok((v[0], v[1]))
}

fn parse_vector(value: &str) -> Result<[f32; 3], String> {
	let v = parse_list(value, 3)?;
	Ok([v[0], v[1], v[2]])
}

fn main() -> std::process::ExitCode {
	tracing_subscriber::fmt()
		.with_env_filter(
			tracing_subscriber::EnvFilter::try_from_env("MOONSHINE_LOG")
				.unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
		)
		.init();
	let args = Args::parse();
	let kind = match args.kind {
		Kind::Xbox => TestPadKind::Xbox,
		Kind::Dualsense => TestPadKind::DualSense,
		Kind::DualsenseUsb => TestPadKind::DualSenseUsb,
		Kind::Dualshock4 => TestPadKind::DualShock4,
		Kind::SwitchPro => TestPadKind::SwitchPro,
		Kind::SteamController => TestPadKind::SteamController,
	};
	let pad = match TestGamepad::with_kind(&args.session, args.index, kind) {
		Ok(pad) => pad,
		Err(e) => {
			eprintln!("Failed to create the pad: {e}");
			return std::process::ExitCode::FAILURE;
		},
	};
	println!("nodes: {}", pad.nodes().join(" "));

	let sticks = [args.left_stick.unwrap_or((0, 0)), (0, 0)];
	let triggers = args.triggers.unwrap_or((0, 0));
	let start = Instant::now();
	let mut tick = 0u64;
	while start.elapsed() < Duration::from_secs(args.seconds) {
		let buttons = match args.buttons {
			Some(buttons) if args.hold || tick.is_multiple_of(2) => buttons,
			_ => 0,
		};
		if start.elapsed() < Duration::from_secs(args.rest) {
			pad.set(0, [(0, 0); 2], (0, 0), None, None);
		} else {
			pad.set(buttons, sticks, triggers, args.accel, args.gyro);
		}
		for feedback in pad.feedback() {
			println!("feedback: {feedback}");
		}
		tick += 1;
		std::thread::sleep(Duration::from_millis(500));
	}
	std::process::ExitCode::SUCCESS
}
