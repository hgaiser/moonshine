//! The session's own PipeWire: the applications' audio server. The host needs PipeWire and
//! WirePlumber 0.5 or later (the health check checks them).
//!
//! Each session runs a `pipewire` and a `wireplumber` of its own (see [`daemon`]). Native PipeWire,
//! PulseAudio, ALSA (through the PipeWire ALSA plugin) and JACK applications all reach it, with no
//! settings for each library. Moonshine owns the sink and the microphone (see [`client`]).
//!
//! Moonshine's clock is the master: each tick takes one tick of
//! the sink's samples from a [`ring::SampleRing`] (silence when no application plays), and gives
//! one tick of the client's microphone to the source.

mod client;
pub(crate) mod daemon;
mod ring;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;

use self::client::{ClientThread, Shared};
pub(crate) use self::client::{format_pod, init, positions};
use self::daemon::Layout;
use self::ring::SampleRing;
use super::microphone::{MICROPHONE_RATE, Microphone};
use super::tee::AudioTee;
use super::{AudioChannels, AudioFrame, DEFAULT_CLOCK_RATE_HZ, SINK_SAMPLE_RATE};
use crate::session::manager::SessionShutdownReason;

/// How long the daemons have to start, and WirePlumber to make Moonshine's sink the default.
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// The graph's quantum, in frames. The ring waits for one tick and one quantum.
const QUANTUM_FRAMES: usize = 240;

/// The session's PipeWire. Dropping it stops the daemons.
pub(crate) struct PipeWireAudio {
	layout: Layout,
	shared: Arc<Shared>,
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
		let tick = (SINK_SAMPLE_RATE / DEFAULT_CLOCK_RATE_HZ) as usize;
		let shared = Arc::new(Shared {
			sink: Mutex::new(SampleRing::new(
				channels as usize,
				tick + QUANTUM_FRAMES,
				tick * 4 + QUANTUM_FRAMES,
			)),
			microphone: Mutex::new(SampleRing::new(1, tick + QUANTUM_FRAMES, tick * 4 + QUANTUM_FRAMES)),
			recording: Mutex::new(None),
		});
		let client = ClientThread::spawn(
			layout.clone(),
			channels,
			microphone,
			shared.clone(),
			stop,
			START_TIMEOUT,
		)?;
		Ok(Self { layout, shared, client })
	}

	/// The PipeWire socket, for the applications (`PIPEWIRE_REMOTE`).
	pub fn socket(&self) -> PathBuf {
		self.layout.socket()
	}

	/// The socket of PipeWire's PulseAudio server (`PULSE_SERVER`).
	pub fn pulse_socket(&self) -> PathBuf {
		self.layout.pulse_socket()
	}

	/// Run Moonshine's clock: each tick sends one frame of the sink to the encoders, and gives one
	/// tick of the microphone to the source. The daemons stop when the session stops.
	#[allow(clippy::too_many_arguments)]
	pub fn run(
		self,
		channels: AudioChannels,
		packet_duration_ms: u32,
		frame_tx: crossbeam_channel::Sender<AudioFrame>,
		frame_recycle_rx: crossbeam_channel::Receiver<AudioFrame>,
		tee: AudioTee,
		microphone: Option<Microphone>,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<(), String> {
		let clock_rate_hz = match packet_duration_ms {
			5 | 10 => 1000 / packet_duration_ms,
			_ => DEFAULT_CLOCK_RATE_HZ,
		};
		let tick = (SINK_SAMPLE_RATE / clock_rate_hz) as usize;
		self.client.set_channels(channels);
		self.shared
			.sink
			.lock()
			.unwrap()
			.set_limits(tick + QUANTUM_FRAMES, tick * 4 + QUANTUM_FRAMES);
		self.shared
			.microphone
			.lock()
			.unwrap()
			.set_limits(tick + QUANTUM_FRAMES, tick * 4 + QUANTUM_FRAMES);

		std::thread::Builder::new()
			.name("pipewire-clock".to_string())
			.spawn(move || {
				Clock {
					audio: self,
					samples: tick * channels as usize,
					microphone,
					microphone_samples: vec![0.0; (MICROPHONE_RATE / clock_rate_hz) as usize],
					frame_tx,
					frame_recycle_rx,
					spare_frame: None,
					tee,
				}
				.run(Duration::from_nanos(1_000_000_000 / u64::from(clock_rate_hz)), &stop);
			})
			.map_err(|e| format!("cannot start the audio clock: {e}"))?;
		Ok(())
	}
}

struct Clock {
	/// Owned, so that the daemons run as long as the clock.
	audio: PipeWireAudio,
	/// The samples of one tick, in all channels.
	samples: usize,
	microphone: Option<Microphone>,
	microphone_samples: Vec<f32>,
	frame_tx: crossbeam_channel::Sender<AudioFrame>,
	frame_recycle_rx: crossbeam_channel::Receiver<AudioFrame>,
	spare_frame: Option<AudioFrame>,
	tee: AudioTee,
}

impl Clock {
	fn run(mut self, period: Duration, stop: &ShutdownManager<SessionShutdownReason>) {
		let epoch = Instant::now();
		let mut next = Instant::now();
		while !stop.is_shutdown_triggered() {
			next += period;
			let now = Instant::now();
			if next > now {
				std::thread::sleep(next - now);
			} else if now - next > period * 4 {
				// The thread was stopped (Quick Suspend): start again from now.
				next = now;
			}
			if !self.tick(epoch.elapsed().as_millis() as u64) {
				break;
			}
		}
		tracing::debug!("Moonshine's PipeWire clock stopped.");
	}

	/// One tick. `false` when the encoder is gone.
	fn tick(&mut self, capture_ts_ms: u64) -> bool {
		let mut frame = match self.frame_recycle_rx.try_recv() {
			Ok(frame) => frame,
			Err(crossbeam_channel::TryRecvError::Empty) => self.spare_frame.take().unwrap_or(AudioFrame {
				buf: Vec::new(),
				capture_ts_ms: 0,
			}),
			Err(crossbeam_channel::TryRecvError::Disconnected) => return false,
		};
		frame.buf.resize(self.samples, 0.0);
		self.audio.shared.sink.lock().unwrap().pop(&mut frame.buf);
		frame.capture_ts_ms = capture_ts_ms;

		if let Some(microphone) = &mut self.microphone {
			microphone.read(&mut self.microphone_samples);
			self.audio
				.shared
				.microphone
				.lock()
				.unwrap()
				.push(&self.microphone_samples);
			let recording = self.audio.shared.recording.lock().unwrap().clone();
			microphone.set_wanted(recording);
		}

		// The guests' encoders get a copy first; the owner's gets the frame itself.
		self.tee.copy(&frame);
		match self.frame_tx.try_send(frame) {
			Ok(()) => true,
			Err(crossbeam_channel::TrySendError::Full(frame)) => {
				self.spare_frame = Some(frame);
				true
			},
			Err(crossbeam_channel::TrySendError::Disconnected(_)) => false,
		}
	}
}

#[cfg(test)]
mod tests {
	use std::process::{Command, Stdio};

	use super::*;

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
				stop.clone(),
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
}
