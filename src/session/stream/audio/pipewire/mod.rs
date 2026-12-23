//! The session's own PipeWire: the applications' audio server. The host needs PipeWire and
//! WirePlumber 0.5 or later (the health check checks them).
//!
//! Each session runs a `pipewire` and a `wireplumber` of its own (see [`daemon`]). Native PipeWire,
//! PulseAudio, ALSA (through the PipeWire ALSA plugin) and JACK applications all reach it, with no
//! settings for each library. Moonshine owns the sink and the microphone, and its clock drives the
//! graph (see [`client`]).

mod client;
pub(crate) mod daemon;
pub(crate) mod pad_card;
mod ring;

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_shutdown::ShutdownManager;

use self::client::{ClientThread, Output};
pub(crate) use self::client::{format_pod, init, positions};
use self::daemon::Layout;
pub(crate) use self::ring::SampleRing;
use super::AudioChannels;
use super::AudioFrame;
use super::microphone::Microphone;
use super::tee::AudioTee;
use crate::session::manager::SessionShutdownReason;

/// How long the daemons have to start, and WirePlumber to make Moonshine's sink the default.
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// The session's PipeWire. Dropping it before [`PipeWireAudio::run`] stops the daemons.
pub(crate) struct PipeWireAudio {
	layout: Layout,
	client: ClientThread,
}

impl PipeWireAudio {
	/// Start the daemons in `session_dir`, with a sink in `channels` and, with `microphone`, a
	/// microphone. Blocks until WirePlumber made them the defaults.
	pub fn start(
		session_dir: &Path,
		channels: AudioChannels,
		microphone: bool,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, String> {
		let layout = Layout::new(session_dir);
		let client = ClientThread::spawn(layout.clone(), channels, microphone, stop, START_TIMEOUT)?;
		Ok(Self { layout, client })
	}

	/// The PipeWire socket, for the applications (`PIPEWIRE_REMOTE`).
	pub fn socket(&self) -> PathBuf {
		self.layout.socket()
	}

	/// The socket of PipeWire's PulseAudio server (`PULSE_SERVER`).
	pub fn pulse_socket(&self) -> PathBuf {
		self.layout.pulse_socket()
	}

	/// Send the session's sound to the encoders: one frame each tick, in `channels`. The
	/// microphone plays the client's microphone. The daemons stop when the session stops.
	pub fn run(
		self,
		channels: AudioChannels,
		packet_duration_ms: u32,
		frame_tx: crossbeam_channel::Sender<AudioFrame>,
		frame_recycle_rx: crossbeam_channel::Receiver<AudioFrame>,
		tee: AudioTee,
		microphone: Option<Microphone>,
	) -> Result<(), String> {
		self.client.run(Output {
			channels,
			packet_duration_ms,
			frame_tx,
			frame_recycle_rx,
			tee,
			microphone,
		})
	}
}

#[cfg(test)]
mod tests {
	use std::process::{Command, Stdio};
	use std::time::Instant;

	use super::*;
	use crate::session::stream::audio::SINK_SAMPLE_RATE;

	/// A 16-bit stereo WAV file: a 440 Hz tone at half scale, for `seconds`.
	fn write_tone(path: &Path, seconds: f32) {
		let frames = (SINK_SAMPLE_RATE as f32 * seconds) as u32;
		let data_len = frames * 4;
		let mut wav = Vec::with_capacity(44 + data_len as usize);
		wav.extend_from_slice(b"RIFF");
		wav.extend_from_slice(&(36 + data_len).to_le_bytes());
		wav.extend_from_slice(b"WAVEfmt ");
		wav.extend_from_slice(&16u32.to_le_bytes());
		wav.extend_from_slice(&1u16.to_le_bytes());
		wav.extend_from_slice(&2u16.to_le_bytes());
		wav.extend_from_slice(&SINK_SAMPLE_RATE.to_le_bytes());
		wav.extend_from_slice(&(SINK_SAMPLE_RATE * 4).to_le_bytes());
		wav.extend_from_slice(&4u16.to_le_bytes());
		wav.extend_from_slice(&16u16.to_le_bytes());
		wav.extend_from_slice(b"data");
		wav.extend_from_slice(&data_len.to_le_bytes());
		for i in 0..frames {
			let t = i as f32 / SINK_SAMPLE_RATE as f32;
			let sample = (0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 32767.0) as i16;
			wav.extend_from_slice(&sample.to_le_bytes());
			wav.extend_from_slice(&sample.to_le_bytes());
		}
		std::fs::write(path, wav).unwrap();
	}

	/// Run `command` with the session's sockets, and return the loudest sample of each channel
	/// that the clock sent meanwhile.
	fn play(
		audio_socket: &Path,
		pulse_socket: &Path,
		frames: &crossbeam_channel::Receiver<AudioFrame>,
		channels: usize,
		command: &[&str],
	) -> Vec<f32> {
		let mut child = Command::new(command[0])
			.args(&command[1..])
			.env("PIPEWIRE_REMOTE", audio_socket)
			.env("PULSE_SERVER", format!("unix:{}", pulse_socket.display()))
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.spawn()
			.unwrap();
		let mut loudest = vec![0f32; channels];
		loop {
			while let Ok(frame) = frames.try_recv() {
				assert_eq!(frame.buf.len() % channels, 0);
				for (i, sample) in frame.buf.iter().enumerate() {
					loudest[i % channels] = loudest[i % channels].max(sample.abs());
				}
			}
			if child.try_wait().unwrap().is_some() {
				break;
			}
			std::thread::sleep(Duration::from_millis(5));
		}
		loudest
	}

	/// The whole path on a real PipeWire: the clients' samples reach the clock, also after the
	/// graph was idle, an application that records is seen, and a 7.1 sink replaces a stereo one.
	/// About 25 s: run it with `--ignored`. Needs pipewire and WirePlumber 0.5.
	#[test]
	#[ignore]
	fn the_session_pipewire_carries_the_sound() {
		if let Err(e) = daemon::check_wireplumber() {
			eprintln!("skipped: {e}");
			return;
		}
		let dir = tempfile::tempdir().unwrap();
		let tone = dir.path().join("tone.wav");
		write_tone(&tone, 1.5);
		let tone = tone.to_str().unwrap();
		let session = dir.path().join("session");
		std::fs::create_dir(&session).unwrap();

		let stop = ShutdownManager::<SessionShutdownReason>::new();
		// Started in stereo, run in 7.1: the sink is created again.
		let audio = PipeWireAudio::start(&session, AudioChannels::Stereo, true, stop.clone()).unwrap();
		let (socket, pulse) = (audio.socket(), audio.pulse_socket());
		let (frame_tx, frame_rx) = crossbeam_channel::bounded(256);
		let (_recycle_tx, recycle_rx) = crossbeam_channel::bounded(3);
		let (microphone, handle) = Microphone::new();
		audio
			.run(
				AudioChannels::Surround71,
				10,
				frame_tx,
				recycle_rx,
				AudioTee::default(),
				Some(microphone),
			)
			.unwrap();
		std::thread::sleep(Duration::from_millis(500));

		let mut players: Vec<(&str, Vec<&str>)> =
			vec![("pw-play", vec!["pw-play", tone]), ("paplay", vec!["paplay", tone])];
		if Path::new("/etc/alsa/conf.d/99-pipewire-default.conf").exists() {
			players.push(("aplay", vec!["aplay", "-q", tone]));
		}
		for (name, command) in &players {
			let loudest = play(&socket, &pulse, &frame_rx, 8, command);
			eprintln!("{name}: {loudest:?}");
			assert!(loudest[0] > 0.3 && loudest[1] > 0.3, "{name} peaked at {loudest:?}");
		}

		// Idle for longer than WirePlumber's suspend timeout (5 s): silence keeps coming.
		let idle_start = Instant::now();
		let mut idle_frames = 0;
		while idle_start.elapsed() < Duration::from_secs(11) {
			if let Ok(frame) = frame_rx.recv_timeout(Duration::from_millis(100)) {
				// The ring still holds the end of the last tone for a few ticks.
				if idle_start.elapsed() > Duration::from_millis(500) {
					assert!(frame.buf.iter().all(|s| *s == 0.0), "sound while idle");
				}
				idle_frames += 1;
			}
		}
		assert!(idle_frames > 900, "only {idle_frames} silent frames in 11 s");
		let loudest = play(&socket, &pulse, &frame_rx, 8, &["pw-play", tone]);
		assert!(loudest[0] > 0.3, "after the idle time, pw-play peaked at {loudest:?}");

		// Moonshine's sink drives the graph, and the clock sends one frame per tick: 100 a second.
		let mut player = Command::new("pw-play")
			.arg(tone)
			.env("PIPEWIRE_REMOTE", &socket)
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.spawn()
			.unwrap();
		std::thread::sleep(Duration::from_millis(300));
		while frame_rx.try_recv().is_ok() {}
		let counted = Instant::now();
		let top = Command::new("pw-top")
			.args(["-b", "-n", "2"])
			.env("PIPEWIRE_REMOTE", &socket)
			.output()
			.unwrap();
		let mut count = 0;
		while counted.elapsed() < Duration::from_millis(1000) {
			if frame_rx.recv_timeout(Duration::from_millis(50)).is_ok() {
				count += 1;
			}
		}
		let _ = player.wait();
		let top = String::from_utf8_lossy(&top.stdout);
		eprintln!("{top}");
		let lines: Vec<&str> = top.lines().collect();
		let driver = lines
			.iter()
			.rposition(|line| line.trim_end().ends_with(" moonshine"))
			.expect("the sink is not in pw-top");
		assert!(
			lines[driver + 1..]
				.iter()
				// `+` follows in the same cycle, `=` one cycle later (PipeWire's async followers).
				.take_while(|line| line.contains(" + ") || line.contains(" = "))
				.any(|line| line.contains("pw-play")),
			"pw-play does not follow Moonshine's sink"
		);
		assert!((95..=105).contains(&count), "{count} frames in one second");

		// An application that records from the default source opens the client's microphone.
		let wanted = handle.wanted();
		assert_eq!(*wanted.borrow(), None);
		let mut recorder = Command::new("pw-record")
			.arg(dir.path().join("recorded.wav"))
			.env("PIPEWIRE_REMOTE", &socket)
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.spawn()
			.unwrap();
		let started = Instant::now();
		while wanted.borrow().is_none() && started.elapsed() < Duration::from_secs(5) {
			std::thread::sleep(Duration::from_millis(50));
		}
		let recording = wanted.borrow().clone();
		let _ = recorder.kill();
		let _ = recorder.wait();
		assert!(recording.is_some(), "no application was seen recording");
		let started = Instant::now();
		while wanted.borrow().is_some() && started.elapsed() < Duration::from_secs(5) {
			std::thread::sleep(Duration::from_millis(50));
		}
		assert_eq!(*wanted.borrow(), None);

		stop.trigger_shutdown(SessionShutdownReason::UserStopped).ok();
	}

	/// Haptics that a game plays on a pad's card leave in blocks of 1 ms, one each 1 ms, and the
	/// session's sound keeps its own cycle. About 10 s: run it with `--ignored`. Needs pipewire,
	/// WirePlumber 0.5 and `pacat`.
	#[test]
	#[ignore]
	fn a_pads_haptics_leave_each_millisecond() {
		use std::io::Write;
		use std::sync::Arc;

		use crate::session::stream::control::FeedbackCommand;
		use crate::session::stream::control::input::pad_sound::{HAPTICS_BLOCK, PadSound};

		if let Err(e) = daemon::check_wireplumber() {
			eprintln!("skipped: {e}");
			return;
		}
		let dir = tempfile::tempdir().unwrap();
		let stop = ShutdownManager::<SessionShutdownReason>::new();
		let audio = PipeWireAudio::start(dir.path(), AudioChannels::Stereo, true, stop.clone()).unwrap();
		let (socket, pulse) = (audio.socket(), audio.pulse_socket());
		let (frame_tx, frame_rx) = crossbeam_channel::bounded(256);
		let (_recycle_tx, recycle_rx) = crossbeam_channel::bounded(3);
		(audio.run(
			AudioChannels::Stereo,
			5,
			frame_tx,
			recycle_rx,
			AudioTee::default(),
			None,
		))
		.unwrap();

		let (feedback, mut messages) = tokio::sync::mpsc::channel(64);
		let sound = Arc::new(PadSound::new(0, true, feedback));
		sound.set_haptics(true);
		let _card = pad_card::PadCard::new(&socket, 0, None, sound).unwrap();
		std::thread::sleep(Duration::from_millis(1000));

		// As a game does: the card's four channels, through the PulseAudio server.
		let mut game = Command::new("pacat")
			.args(["--playback", "--raw", "--format=s16le", "--rate=48000", "--channels=4"])
			.args([
				"--channel-map=front-left,front-right,rear-left,rear-right",
				"--latency-msec=10",
			])
			.arg(
				"--device=alsa_output.usb-Sony_Interactive_Entertainment_DualSense_Wireless_Controller-00.analog-surround-40",
			)
			.env("PULSE_SERVER", format!("unix:{}", pulse.display()))
			.stdin(Stdio::piped())
			.spawn()
			.unwrap();
		let mut input = game.stdin.take().unwrap();
		// It connects first: what waits for that would stay behind for good.
		std::thread::sleep(Duration::from_millis(500));
		while frame_rx.try_recv().is_ok() {}
		// 4 s in real time: a faint sound, and a 1 ms knock each 100 ms.
		let writer = std::thread::spawn(move || {
			let start = Instant::now();
			let mut knocks = Vec::new();
			for ms in 0..4000u32 {
				let knock = ms % 100 == 50;
				let level: i16 = if knock { 20000 } else { 1 };
				let frame = [0, 0, level, level].map(i16::to_le_bytes);
				if knock {
					knocks.push(Instant::now());
				}
				input.write_all(&frame.as_flattened().repeat(48)).unwrap();
				input.flush().unwrap();
				std::thread::sleep(
					(start + Duration::from_millis(u64::from(ms) + 1)).saturating_duration_since(Instant::now()),
				);
			}
			knocks
		});
		let (mut arrivals, mut heard, mut session_frames) = (Vec::new(), Vec::new(), 0);
		while !writer.is_finished() {
			session_frames += frame_rx.try_iter().count();
			while let Ok(message) = messages.try_recv() {
				let FeedbackCommand::Extension { kind: 0x5601, body } = message else {
					continue;
				};
				assert_eq!(body.len(), 12 + HAPTICS_BLOCK * 4);
				let now = Instant::now();
				arrivals.push(now);
				let loud = |sample: &[u8; 2]| i16::from_le_bytes(*sample) > 10000;
				if body[12..].as_chunks::<2>().0.iter().any(loud)
					&& heard
						.last()
						.is_none_or(|last: &Instant| now - *last > Duration::from_millis(50))
				{
					heard.push(now);
				}
			}
			std::thread::sleep(Duration::from_micros(100));
		}
		let knocks = writer.join().unwrap();
		let _ = game.wait();

		// The start of the stream aside.
		let percentile = |values: &mut Vec<Duration>, percent: usize| {
			values.sort();
			values[(values.len() - 1) * percent / 100]
		};
		let mut gaps: Vec<Duration> = arrivals[arrivals.len() / 4..].windows(2).map(|w| w[1] - w[0]).collect();
		let (median, p95) = (percentile(&mut gaps, 50), percentile(&mut gaps, 95));
		let mut delays: Vec<Duration> = (heard.iter().skip(10))
			.filter_map(|at| Some(*at - *knocks.iter().rfind(|knock| *knock <= at)?))
			.collect();
		eprintln!(
			"{} blocks, gaps: median {median:?}, 95% {p95:?}; {} knocks, from pacat: median {:?}, 95% {:?}; {session_frames} session frames",
			arrivals.len(),
			heard.len(),
			percentile(&mut delays, 50),
			percentile(&mut delays, 95),
		);
		assert!(arrivals.len() > 3500, "{} blocks in 4 s", arrivals.len());
		assert!(median < Duration::from_micros(1500), "a block each {median:?}");
		assert!(p95 < Duration::from_millis(3), "5% of the gaps are over {p95:?}");
		assert!((700..=900).contains(&session_frames), "{session_frames} session frames");
	}
}
