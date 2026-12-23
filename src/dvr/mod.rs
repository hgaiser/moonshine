//! Stream DVR: instant replay and recordings of the game's stream, as MP4 files on this computer.
//!
//! While it is on (`[dvr] enabled`), the owner's stream keeps its last seconds in memory (the
//! replay buffer), as the encoder wrote them: the video from a keyframe, and the Opus audio. The
//! encoder writes a keyframe every [`DvrConfig::keyframe_seconds`] so a clip can start close to
//! where it was asked to. A clip writes the buffer's last seconds to a file; a recording writes
//! the stream to a file as it runs, until it is stopped or the stream ends. Each file has a
//! summary beside it (`<id>.json`), which the clip list reads.
//!
//! A recording also writes a journal (`<id>.journal`) of its samples, and its summary to be
//! (`<id>.pending`); both go when it finishes. When the host stopped before (it crashed, or the
//! computer lost power), the DVR finishes such a recording from its journal when it starts
//! ([`recover_folder`]): the clip is `recovered`.

pub mod message;
pub mod mp4;

use std::collections::VecDeque;
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use self::mp4::{Codec, OpusLayout};
use crate::session::stream::audio::{AudioCodec, AudioStreamContext};
use crate::session::stream::video::VideoStreamContext;

/// The shortest clip.
pub const MIN_CLIP_SECS: u32 = 5;

/// The DVR's settings (`[dvr]`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DvrConfig {
	/// Keep a replay buffer of the game's stream, and save clips and recordings of it.
	pub enabled: bool,
	/// The replay buffer's length, in seconds.
	pub ring_seconds: u32,
	/// The most the clips may take together, in GB; a new clip or recording is refused above it.
	pub quota_gb: u32,
	/// Where the clips go: `Moonshine` in the user's video folder by default.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub folder: Option<PathBuf>,
	/// The encoder writes a keyframe at least this often, in seconds, while the DVR is on.
	pub keyframe_seconds: u32,
}

impl Default for DvrConfig {
	fn default() -> Self {
		Self {
			enabled: false,
			ring_seconds: 30,
			quota_gb: 20,
			folder: None,
			keyframe_seconds: 2,
		}
	}
}

impl DvrConfig {
	/// The clips folder.
	pub fn folder(&self) -> Option<PathBuf> {
		self.folder
			.clone()
			.or_else(|| dirs::video_dir().map(|dir| dir.join("Moonshine")))
	}

	fn quota_bytes(&self) -> u64 {
		u64::from(self.quota_gb) * 1_000_000_000
	}
}

/// The DVR's state, as the native API and control message 0x554A name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum State {
	Off = 0,
	Armed = 1,
	Recording = 2,
	Saving = 3,
	Unsupported = 4,
	Error = 5,
}

/// Why a clip was refused or failed, or why the DVR is off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum Reason {
	None = 0,
	Disabled = 1,
	Pyrowave = 2,
	DiskFull = 3,
	QuotaExceeded = 4,
	NoKeyframeYet = 5,
	Busy = 6,
	PermissionDenied = 7,
	AudioCodecUnsupported = 8,
	IoError = 9,
	NotStreaming = 10,
}

impl Reason {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::None => "none",
			Self::Disabled => "disabled",
			Self::Pyrowave => "pyrowave",
			Self::DiskFull => "disk_full",
			Self::QuotaExceeded => "quota_exceeded",
			Self::NoKeyframeYet => "no_keyframe_yet",
			Self::Busy => "busy",
			Self::PermissionDenied => "permission_denied",
			Self::AudioCodecUnsupported => "audio_codec_unsupported",
			Self::IoError => "io_error",
			Self::NotStreaming => "not_streaming",
		}
	}

	fn of(error: &std::io::Error) -> Self {
		match error.raw_os_error() {
			Some(libc::ENOSPC) | Some(libc::EDQUOT) => Self::DiskFull,
			Some(libc::EACCES) | Some(libc::EPERM) | Some(libc::EROFS) => Self::PermissionDenied,
			_ => Self::IoError,
		}
	}
}

/// The DVR's state for the stream (`GET dvr`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Status {
	pub state: State,
	pub reason: Reason,
	pub ring_buffered_secs: u32,
	pub ring_capacity_secs: u32,
	pub recording: bool,
	pub recording_elapsed_secs: u32,
	pub quota_used_bytes: u64,
	pub quota_limit_bytes: u64,
	pub clips_dir_available: bool,
	pub container: &'static str,
	pub settings_note: String,
}

/// A saved clip, as its summary file keeps it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Clip {
	pub id: String,
	pub app_title: String,
	pub created_unix_ms: u64,
	pub duration_ms: u64,
	pub width: u32,
	pub height: u32,
	pub fps: f64,
	pub codec: String,
	pub hdr: bool,
	pub container: String,
	pub size_bytes: u64,
	/// `replay` or `manual`.
	pub kind: String,
	pub recovered: bool,
}

/// The stream a tap takes.
#[derive(Clone, Debug)]
pub struct StreamFacts {
	pub codec: Codec,
	pub width: u32,
	pub height: u32,
	pub fps: u32,
	pub hdr: bool,
	pub app_title: String,
}

#[derive(Clone)]
struct VideoFrame {
	at: Instant,
	key: bool,
	data: Arc<[u8]>,
}

#[derive(Clone)]
struct AudioPacket {
	at: Instant,
	data: Arc<[u8]>,
}

/// A sample on its way to a recording.
enum Sample {
	Video(VideoFrame),
	Audio(AudioPacket),
}

/// A recording that runs: its writer thread takes the samples.
struct Recording {
	id: String,
	started: Instant,
	samples: std::sync::mpsc::Sender<Sample>,
	done: std::sync::mpsc::Receiver<Result<Clip, Reason>>,
}

/// The owner's stream's replay buffer and recording.
pub struct Tap {
	facts: StreamFacts,
	audio: Mutex<Option<(OpusLayout, u32)>>,
	buffer: Mutex<Buffer>,
	keyframe_interval: Duration,
	dvr: std::sync::Weak<Dvr>,
}

impl std::fmt::Debug for Tap {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Tap")
			.field("facts", &self.facts)
			.finish_non_exhaustive()
	}
}

#[derive(Default)]
struct Buffer {
	video: VecDeque<VideoFrame>,
	audio: VecDeque<AudioPacket>,
	last_key: Option<Instant>,
	recording: Option<Recording>,
	saving: bool,
}

impl Tap {
	/// The DVR this tap feeds.
	pub fn dvr(&self) -> Option<Arc<Dvr>> {
		self.dvr.upgrade()
	}

	/// The stream's Opus audio: its layout and the ticks (48 kHz) of a packet.
	pub fn set_audio(&self, layout: OpusLayout, packet_ticks: u32) {
		*self.audio.lock().unwrap() = Some((layout, packet_ticks));
	}

	/// An encoded video frame, captured `at`. Returns whether the encoder should write a
	/// keyframe now.
	pub fn video(&self, at: Instant, key: bool, data: &[u8]) -> bool {
		let ring = self
			.dvr
			.upgrade()
			.map_or(30, |dvr| dvr.config.read().unwrap().ring_seconds);
		let frame = VideoFrame {
			at,
			key,
			data: Arc::from(data),
		};
		let mut buffer = self.buffer.lock().unwrap();
		if let Some(recording) = &buffer.recording {
			let _ = recording.samples.send(Sample::Video(frame.clone()));
		}
		if key {
			buffer.last_key = Some(at);
		}
		buffer.video.push_back(frame);
		trim(&mut buffer, at, Duration::from_secs(ring.into()));
		buffer
			.last_key
			.is_none_or(|last| at.saturating_duration_since(last) >= self.keyframe_interval)
	}

	/// An encoded Opus packet, made `at`.
	pub fn audio(&self, at: Instant, data: &[u8]) {
		let packet = AudioPacket {
			at,
			data: Arc::from(data),
		};
		let mut buffer = self.buffer.lock().unwrap();
		if buffer.video.is_empty() {
			return;
		}
		if let Some(recording) = &buffer.recording {
			let _ = recording.samples.send(Sample::Audio(packet.clone()));
		}
		buffer.audio.push_back(packet);
	}

	/// Seconds of video from a keyframe in the buffer.
	fn buffered_secs(&self, now: Instant) -> u32 {
		let buffer = self.buffer.lock().unwrap();
		buffer
			.video
			.iter()
			.find(|frame| frame.key)
			.map_or(0, |first| now.saturating_duration_since(first.at).as_secs() as u32)
	}
}

/// Drop what is older than `ring`, keeping the buffer's start on a keyframe.
fn trim(buffer: &mut Buffer, now: Instant, ring: Duration) {
	// The newest keyframe that is at least `ring` old: everything before it goes.
	let cut = buffer
		.video
		.iter()
		.rposition(|frame| frame.key && now.saturating_duration_since(frame.at) >= ring);
	if let Some(cut) = cut.filter(|&cut| cut > 0) {
		buffer.video.drain(..cut);
	}
	// Frames before the first keyframe cannot be shown.
	while buffer.video.front().is_some_and(|frame| !frame.key) {
		buffer.video.pop_front();
	}
	let start = buffer.video.front().map(|frame| frame.at);
	while buffer
		.audio
		.front()
		.is_some_and(|packet| start.is_none_or(|start| packet.at < start))
	{
		buffer.audio.pop_front();
	}
}

/// The DVR: its settings, the stream's tap, and the clips folder.
pub struct Dvr {
	config: RwLock<DvrConfig>,
	tap: Mutex<Option<Arc<Tap>>>,
	/// Why the running stream has no tap, when it has none.
	untapped: Mutex<Option<Reason>>,
	/// Counts the changes of the state, for the control stream's pushes.
	changes: watch::Sender<u64>,
}

impl Dvr {
	pub fn new(config: DvrConfig) -> Arc<Self> {
		// Recordings a stopped host left are finished first: it takes a moment per file.
		if let Some(folder) = config.folder().filter(|folder| folder.is_dir()) {
			recover_folder(&folder);
		}
		Arc::new(Self {
			config: RwLock::new(config),
			tap: Mutex::default(),
			untapped: Mutex::default(),
			changes: watch::channel(0).0,
		})
	}

	pub fn set_config(&self, config: DvrConfig) {
		*self.config.write().unwrap() = config;
		self.changed();
	}

	pub fn config(&self) -> DvrConfig {
		self.config.read().unwrap().clone()
	}

	/// Changes of the state.
	pub fn subscribe(&self) -> watch::Receiver<u64> {
		self.changes.subscribe()
	}

	fn changed(&self) {
		self.changes.send_modify(|count| *count += 1);
	}

	/// Record the owner's streams, for the application `title`, when they can be recorded.
	pub(crate) fn tap_streams(
		self: &Arc<Self>,
		title: &str,
		video: &mut VideoStreamContext,
		audio: &mut AudioStreamContext,
	) {
		// A player cannot show the samples of a packed 4:4:4 stream.
		if video.packed_444 {
			tracing::debug!("Stream DVR does not record this stream: it is packed 4:4:4.");
			return;
		}
		let tap = self.tap(facts(video, title));
		if let Some(tap) = &tap
			&& matches!(audio.codec, AudioCodec::Opus)
		{
			let config = &audio.audio_config.stream_config;
			let channels = config.channels as u8;
			tap.set_audio(
				OpusLayout {
					channels,
					streams: config.streams,
					coupled_streams: config.coupled_streams,
					mapping: config.mapping[..usize::from(channels)].to_vec(),
				},
				audio.packet_duration_ms * 48,
			);
		}
		video.dvr = tap.clone();
		audio.dvr = tap;
	}

	/// A tap for the owner's new stream, while the DVR is on and the stream can be clipped.
	pub fn tap(self: &Arc<Self>, facts: Option<StreamFacts>) -> Option<Arc<Tap>> {
		let config = self.config();
		let previous = self.tap.lock().unwrap().take();
		if let Some(previous) = previous {
			finish_recording(&previous);
		}
		*self.untapped.lock().unwrap() = None;
		if !config.enabled {
			self.changed();
			return None;
		}
		let Some(facts) = facts else {
			*self.untapped.lock().unwrap() = Some(Reason::Pyrowave);
			self.changed();
			return None;
		};
		let tap = Arc::new(Tap {
			facts,
			audio: Mutex::default(),
			buffer: Mutex::default(),
			keyframe_interval: Duration::from_secs(config.keyframe_seconds.max(1).into()),
			dvr: Arc::downgrade(self),
		});
		*self.tap.lock().unwrap() = Some(tap.clone());
		self.changed();
		Some(tap)
	}

	/// The stream ended: a recording that runs is finished.
	pub fn untap(&self) {
		let tap = self.tap.lock().unwrap().take();
		*self.untapped.lock().unwrap() = None;
		if let Some(tap) = tap {
			finish_recording(&tap);
		}
		self.changed();
	}

	fn current(&self) -> Option<Arc<Tap>> {
		self.tap.lock().unwrap().clone()
	}

	/// The state now.
	pub fn status(&self) -> Status {
		let config = self.config();
		let folder = config.folder();
		let quota_used_bytes = folder.as_deref().map_or(0, used_bytes);
		let clips_dir_available = folder.as_deref().is_some_and(writable);
		let tap = self.current();
		let now = Instant::now();
		let (state, reason, buffered, recording) = match (&tap, config.enabled) {
			(_, false) => (State::Off, Reason::Disabled, 0, None),
			(None, true) => match *self.untapped.lock().unwrap() {
				Some(reason) => (State::Unsupported, reason, 0, None),
				None => (State::Off, Reason::NotStreaming, 0, None),
			},
			(Some(tap), true) => {
				let buffer = tap.buffer.lock().unwrap();
				let recording = buffer.recording.as_ref().map(|recording| recording.started);
				let state = if buffer.saving {
					State::Saving
				} else if recording.is_some() {
					State::Recording
				} else {
					State::Armed
				};
				drop(buffer);
				(state, Reason::None, tap.buffered_secs(now), recording)
			},
		};
		Status {
			state,
			reason,
			ring_buffered_secs: buffered.min(config.ring_seconds),
			ring_capacity_secs: config.ring_seconds,
			recording: recording.is_some(),
			recording_elapsed_secs: recording
				.map_or(0, |started| now.saturating_duration_since(started).as_secs() as u32),
			quota_used_bytes,
			quota_limit_bytes: config.quota_bytes(),
			clips_dir_available,
			container: "mp4",
			settings_note: String::new(),
		}
	}

	/// Why a new clip or recording cannot start now, if it cannot.
	fn refusal(&self) -> Result<(Arc<Tap>, PathBuf), Reason> {
		let config = self.config();
		if !config.enabled {
			return Err(Reason::Disabled);
		}
		let Some(tap) = self.current() else {
			return Err(self.untapped.lock().unwrap().unwrap_or(Reason::NotStreaming));
		};
		let folder = config.folder().ok_or(Reason::PermissionDenied)?;
		std::fs::create_dir_all(&folder).map_err(|e| Reason::of(&e))?;
		if used_bytes(&folder) >= config.quota_bytes() {
			return Err(Reason::QuotaExceeded);
		}
		Ok((tap, folder))
	}

	/// Save the buffer's last `seconds` (`None`: all of it) as a clip.
	pub async fn save_clip(&self, seconds: Option<u32>) -> Result<Clip, Reason> {
		let (tap, folder) = self.refusal()?;
		let ring = self.config().ring_seconds;
		let seconds = seconds.unwrap_or(ring).clamp(MIN_CLIP_SECS, ring.max(MIN_CLIP_SECS));
		let (video, audio) = {
			let mut buffer = tap.buffer.lock().unwrap();
			if buffer.saving {
				return Err(Reason::Busy);
			}
			let now = Instant::now();
			let from = now.checked_sub(Duration::from_secs(seconds.into())).unwrap_or(now);
			// The newest keyframe at or before the start, else the oldest one.
			let start = buffer
				.video
				.iter()
				.rposition(|frame| frame.key && frame.at <= from)
				.or_else(|| buffer.video.iter().position(|frame| frame.key))
				.ok_or(Reason::NoKeyframeYet)?;
			let video: Vec<VideoFrame> = buffer.video.iter().skip(start).cloned().collect();
			let first = video[0].at;
			let audio: Vec<AudioPacket> = buffer
				.audio
				.iter()
				.filter(|packet| packet.at >= first)
				.cloned()
				.collect();
			buffer.saving = true;
			(video, audio)
		};
		self.changed();
		let audio_layout = tap.audio.lock().unwrap().clone();
		let facts = tap.facts.clone();
		let result = tokio::task::spawn_blocking(move || {
			let id = format!("clip-{}", unix_ms());
			write_clip(&folder, &id, "replay", &facts, audio_layout, &video, &audio)
		})
		.await
		.unwrap_or(Err(Reason::IoError));
		tap.buffer.lock().unwrap().saving = false;
		self.changed();
		result
	}

	/// Start a recording of the stream, from its newest keyframe.
	pub fn start_recording(&self) -> Result<(), Reason> {
		let (tap, folder) = self.refusal()?;
		let mut buffer = tap.buffer.lock().unwrap();
		if buffer.recording.is_some() {
			return Err(Reason::Busy);
		}
		let start = buffer
			.video
			.iter()
			.rposition(|frame| frame.key)
			.ok_or(Reason::NoKeyframeYet)?;
		let (samples, received) = std::sync::mpsc::channel();
		let (finished, done) = std::sync::mpsc::channel();
		for frame in buffer.video.iter().skip(start) {
			let _ = samples.send(Sample::Video(frame.clone()));
		}
		let first = buffer.video[start].at;
		for packet in buffer.audio.iter().filter(|packet| packet.at >= first) {
			let _ = samples.send(Sample::Audio(packet.clone()));
		}
		let id = format!("rec-{}", unix_ms());
		let facts = tap.facts.clone();
		let audio_layout = tap.audio.lock().unwrap().clone();
		let thread_id = id.clone();
		std::thread::Builder::new()
			.name("dvr-record".into())
			.spawn(move || {
				let _ = finished.send(record(&folder, &thread_id, &facts, audio_layout, received));
			})
			.map_err(|_| Reason::IoError)?;
		buffer.recording = Some(Recording {
			id,
			started: Instant::now(),
			samples,
			done,
		});
		drop(buffer);
		self.changed();
		Ok(())
	}

	/// Stop the recording: the clip it made.
	pub async fn stop_recording(&self) -> Result<Clip, Reason> {
		let tap = self.current().ok_or(Reason::NotStreaming)?;
		let recording = tap
			.buffer
			.lock()
			.unwrap()
			.recording
			.take()
			.ok_or(Reason::NotStreaming)?;
		self.changed();
		let Recording { id, samples, done, .. } = recording;
		tracing::debug!("Stopping the recording {id}.");
		drop(samples);
		let result = tokio::task::spawn_blocking(move || done.recv().unwrap_or(Err(Reason::IoError)))
			.await
			.unwrap_or(Err(Reason::IoError));
		self.changed();
		result
	}

	/// The saved clips, newest first.
	pub fn clips(&self) -> Vec<Clip> {
		let Some(folder) = self.config().folder() else {
			return Vec::new();
		};
		let mut clips: Vec<Clip> = std::fs::read_dir(folder)
			.into_iter()
			.flatten()
			.filter_map(Result::ok)
			.filter(|entry| entry.path().extension().is_some_and(|extension| extension == "json"))
			.filter_map(|entry| serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok())
			.collect();
		clips.sort_by(|a: &Clip, b| b.created_unix_ms.cmp(&a.created_unix_ms).then(b.id.cmp(&a.id)));
		clips
	}

	/// The file of the saved clip `id`.
	pub fn clip_file(&self, id: &str) -> Option<PathBuf> {
		if !valid_id(id) {
			return None;
		}
		let folder = self.config().folder()?;
		// The summary comes last, so a clip that has one is complete.
		folder
			.join(format!("{id}.json"))
			.is_file()
			.then(|| folder.join(format!("{id}.mp4")))
	}

	/// Delete clip `id`: whether it existed.
	pub fn delete(&self, id: &str) -> bool {
		if !valid_id(id) {
			return false;
		}
		let Some(folder) = self.config().folder() else {
			return false;
		};
		let summary = std::fs::remove_file(folder.join(format!("{id}.json"))).is_ok();
		let file = std::fs::remove_file(folder.join(format!("{id}.mp4"))).is_ok();
		if summary || file {
			self.changed();
		}
		summary || file
	}
}

/// What the DVR needs of a stream; `None` for one it cannot take (PyroWave).
pub fn facts(context: &VideoStreamContext, app_title: &str) -> Option<StreamFacts> {
	use crate::session::stream::video::{VideoDynamicRange, VideoFormat};
	let codec = match context.video_format {
		VideoFormat::H264 => Codec::H264,
		VideoFormat::Hevc => Codec::Hevc,
		VideoFormat::Av1 => Codec::Av1,
		VideoFormat::PyroWave => return None,
	};
	Some(StreamFacts {
		codec,
		width: context.width,
		height: context.height,
		fps: context.fps,
		hdr: context.dynamic_range == VideoDynamicRange::Hdr,
		app_title: app_title.to_string(),
	})
}

/// A recording that runs on `tap` stops, and its file is finished.
fn finish_recording(tap: &Tap) {
	let recording = tap.buffer.lock().unwrap().recording.take();
	if let Some(recording) = recording {
		drop(recording.samples);
		match recording.done.recv() {
			Ok(Ok(clip)) => tracing::info!("The stream ended: saved its recording as {}.", clip.id),
			_ => tracing::warn!("The stream ended: its recording {} failed.", recording.id),
		}
	}
}

/// Whether `id` names a clip.
pub fn valid_id(id: &str) -> bool {
	(8..=64).contains(&id.len())
		&& id
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn unix_ms() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |time| time.as_millis() as u64)
}

/// The bytes the clips in `folder` take.
fn used_bytes(folder: &Path) -> u64 {
	std::fs::read_dir(folder)
		.into_iter()
		.flatten()
		.filter_map(Result::ok)
		.filter(|entry| entry.path().extension().is_some_and(|extension| extension == "mp4"))
		.filter_map(|entry| entry.metadata().ok())
		.map(|metadata| metadata.len())
		.sum()
}

fn writable(folder: &Path) -> bool {
	std::fs::metadata(folder).is_ok_and(|metadata| metadata.is_dir() && !metadata.permissions().readonly())
}

/// How often a recording's file and journal go to disk.
const JOURNAL_FLUSH: Duration = Duration::from_secs(1);

/// A recording's journal.
struct Journal {
	out: BufWriter<std::fs::File>,
	flushed: Instant,
}

/// Writes samples to an MP4 file, as they come.
struct ClipWriter {
	writer: mp4::Writer<BufWriter<std::fs::File>>,
	journal: Option<Journal>,
	path: PathBuf,
	first: Instant,
	last: Option<VideoFrame>,
	frame_ticks: u32,
	audio_ticks: u32,
	audio_started: bool,
}

impl ClipWriter {
	fn new(
		folder: &Path,
		id: &str,
		facts: &StreamFacts,
		audio: Option<(OpusLayout, u32)>,
		first: &VideoFrame,
	) -> Result<Self, Reason> {
		let path = folder.join(format!("{id}.mp4"));
		let file = std::fs::File::create_new(&path).map_err(|e| Reason::of(&e))?;
		let (layout, audio_ticks) = audio.map_or((None, 0), |(layout, ticks)| (Some(layout), ticks));
		let writer = mp4::Writer::new(
			BufWriter::new(file),
			facts.codec,
			facts.width,
			facts.height,
			&first.data,
			layout,
		)
		.map_err(|e| {
			let _ = std::fs::remove_file(&path);
			Reason::of(&e)
		})?;
		Ok(Self {
			writer,
			journal: None,
			path,
			first: first.at,
			last: None,
			frame_ticks: mp4::VIDEO_TIMESCALE / facts.fps.max(1),
			audio_ticks,
			audio_started: false,
		})
	}

	/// Keep a journal at `path`, with the summary `pending` beside it.
	fn keep_journal(&mut self, path: &Path, pending: &Clip) -> std::io::Result<()> {
		let summary = serde_json::to_vec_pretty(pending).map_err(std::io::Error::other)?;
		std::fs::write(path.with_extension("pending"), summary)?;
		let mut out = BufWriter::new(std::fs::File::create_new(path)?);
		out.write_all(&self.writer.journal_header()?)?;
		out.flush()?;
		self.journal = Some(Journal {
			out,
			flushed: Instant::now(),
		});
		Ok(())
	}

	/// The journal's new records, and the file and journal to disk now and then.
	fn journal(&mut self) -> std::io::Result<()> {
		let records = self.writer.take_journal();
		let Some(journal) = &mut self.journal else {
			return Ok(());
		};
		journal.out.write_all(&records)?;
		if journal.flushed.elapsed() >= JOURNAL_FLUSH {
			journal.flushed = Instant::now();
			// The file first: the journal may name samples the file lacks, never the other way.
			self.writer.flush()?;
			journal.out.flush()?;
		}
		Ok(())
	}

	fn video(&mut self, frame: VideoFrame) -> std::io::Result<()> {
		if let Some(last) = self.last.take() {
			let ticks = frame.at.saturating_duration_since(last.at).as_micros() as u64 * 9 / 100;
			self.writer
				.video(&last.data, last.key, ticks.clamp(1, u64::from(u32::MAX)) as u32)?;
			self.journal()?;
		}
		self.last = Some(frame);
		Ok(())
	}

	fn audio(&mut self, packet: &AudioPacket) -> std::io::Result<()> {
		if self.audio_ticks == 0 {
			return Ok(());
		}
		let delay = if self.audio_started {
			0
		} else {
			self.audio_started = true;
			packet.at.saturating_duration_since(self.first).as_micros() as u64 * 48 / 1000
		};
		self.writer.audio(&packet.data, self.audio_ticks, delay)?;
		self.journal()
	}

	/// Finish the file: its size and length.
	fn finish(mut self) -> std::io::Result<(u64, u64, PathBuf)> {
		if let Some(last) = self.last.take() {
			self.writer.video(&last.data, last.key, self.frame_ticks)?;
		}
		let duration_ms = self.writer.video_duration() * 1000 / u64::from(mp4::VIDEO_TIMESCALE);
		let size = self.writer.finish()?;
		Ok((size, duration_ms, self.path))
	}
}

/// The summary of a finished file, written beside it.
fn summarize(
	folder: &Path,
	id: &str,
	kind: &str,
	facts: &StreamFacts,
	size: u64,
	duration_ms: u64,
) -> Result<Clip, Reason> {
	let clip = summary(id, kind, facts, size, duration_ms);
	let data = serde_json::to_vec_pretty(&clip).map_err(|_| Reason::IoError)?;
	std::fs::write(folder.join(format!("{id}.json")), data).map_err(|e| Reason::of(&e))?;
	Ok(clip)
}

fn summary(id: &str, kind: &str, facts: &StreamFacts, size: u64, duration_ms: u64) -> Clip {
	Clip {
		id: id.to_string(),
		app_title: facts.app_title.clone(),
		created_unix_ms: unix_ms(),
		duration_ms,
		width: facts.width,
		height: facts.height,
		fps: f64::from(facts.fps),
		codec: match facts.codec {
			Codec::H264 => "h264",
			Codec::Hevc => "hevc",
			Codec::Av1 => "av1",
		}
		.to_string(),
		hdr: facts.hdr,
		container: "mp4".to_string(),
		size_bytes: size,
		kind: kind.to_string(),
		recovered: false,
	}
}

/// Finish the recordings in `folder` that a stopped host left without their index, from their
/// journals: the clips recovered.
pub fn recover_folder(folder: &Path) -> Vec<Clip> {
	let journals: Vec<PathBuf> = std::fs::read_dir(folder)
		.into_iter()
		.flatten()
		.filter_map(Result::ok)
		.map(|entry| entry.path())
		.filter(|path| path.extension().is_some_and(|extension| extension == "journal"))
		.collect();
	let mut recovered = Vec::new();
	for journal in journals {
		let (pending, video) = (journal.with_extension("pending"), journal.with_extension("mp4"));
		let result = (|| -> Result<Clip, String> {
			let mut clip: Clip = serde_json::from_slice(&std::fs::read(&pending).map_err(|e| e.to_string())?)
				.map_err(|e| e.to_string())?;
			let records = std::fs::read(&journal).map_err(|e| e.to_string())?;
			let file = std::fs::OpenOptions::new()
				.read(true)
				.write(true)
				.open(&video)
				.map_err(|e| e.to_string())?;
			let (size, ticks) = mp4::recover(file, &records).map_err(|e| e.to_string())?;
			clip.size_bytes = size;
			clip.duration_ms = ticks * 1000 / u64::from(mp4::VIDEO_TIMESCALE);
			clip.recovered = true;
			let data = serde_json::to_vec_pretty(&clip).map_err(|e| e.to_string())?;
			std::fs::write(journal.with_extension("json"), data).map_err(|e| e.to_string())?;
			Ok(clip)
		})();
		match result {
			Ok(clip) => {
				tracing::info!("Recovered the recording {} ({} ms).", clip.id, clip.duration_ms);
				recovered.push(clip);
			},
			Err(e) => {
				tracing::warn!("Could not recover the recording {}: {e}", journal.display());
				// A file with nothing to keep goes too.
				if !journal.with_extension("json").exists() {
					let _ = std::fs::remove_file(&video);
				}
			},
		}
		let _ = std::fs::remove_file(&journal);
		let _ = std::fs::remove_file(&pending);
	}
	recovered
}

fn write_clip(
	folder: &Path,
	id: &str,
	kind: &str,
	facts: &StreamFacts,
	audio_layout: Option<(OpusLayout, u32)>,
	video: &[VideoFrame],
	audio: &[AudioPacket],
) -> Result<Clip, Reason> {
	let mut writer = ClipWriter::new(folder, id, facts, audio_layout, &video[0])?;
	let path = writer.path.clone();
	let written = (|| {
		// Video and audio interleaved by time.
		let mut audio = audio.iter().peekable();
		for frame in video {
			while let Some(packet) = audio.next_if(|packet| packet.at <= frame.at) {
				writer.audio(packet)?;
			}
			writer.video(frame.clone())?;
		}
		for packet in audio {
			writer.audio(packet)?;
		}
		writer.finish()
	})();
	match written {
		Ok((size, duration_ms, _)) => summarize(folder, id, kind, facts, size, duration_ms),
		Err(e) => {
			let _ = std::fs::remove_file(&path);
			Err(Reason::of(&e))
		},
	}
}

/// A recording's thread: write the samples until the channel closes.
fn record(
	folder: &Path,
	id: &str,
	facts: &StreamFacts,
	audio_layout: Option<(OpusLayout, u32)>,
	samples: std::sync::mpsc::Receiver<Sample>,
) -> Result<Clip, Reason> {
	let first = loop {
		match samples.recv() {
			Ok(Sample::Video(frame)) if frame.key => break frame,
			Ok(_) => continue,
			Err(_) => return Err(Reason::NoKeyframeYet),
		}
	};
	let mut writer = ClipWriter::new(folder, id, facts, audio_layout, &first)?;
	let path = writer.path.clone();
	let journal = folder.join(format!("{id}.journal"));
	let written = (|| {
		writer.keep_journal(&journal, &summary(id, "manual", facts, 0, 0))?;
		writer.video(first)?;
		for sample in samples {
			match sample {
				Sample::Video(frame) => writer.video(frame)?,
				Sample::Audio(packet) => writer.audio(&packet)?,
			}
		}
		writer.finish()
	})();
	let result = match written {
		Ok((size, duration_ms, _)) => summarize(folder, id, "manual", facts, size, duration_ms),
		Err(e) => {
			let _ = std::fs::remove_file(&path);
			Err(Reason::of(&e))
		},
	};
	let _ = std::fs::remove_file(&journal);
	let _ = std::fs::remove_file(journal.with_extension("pending"));
	result
}

#[cfg(test)]
mod tests {
	use super::*;

	const KEY: &[u8] = &[
		0, 0, 0, 1, 0x67, 0x64, 0x00, 0x29, 0xAC, 0x2B, 0x40, 0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80, 0, 0, 1, 0x65, 0x88,
	];
	const DELTA: &[u8] = &[0, 0, 1, 0x41, 0x9A];

	fn facts() -> StreamFacts {
		StreamFacts {
			codec: Codec::H264,
			width: 1280,
			height: 720,
			fps: 60,
			hdr: false,
			app_title: "Game".into(),
		}
	}

	fn dvr(folder: &Path) -> Arc<Dvr> {
		Dvr::new(DvrConfig {
			enabled: true,
			ring_seconds: 10,
			folder: Some(folder.to_path_buf()),
			..DvrConfig::default()
		})
	}

	#[test]
	fn the_buffer_starts_on_a_keyframe_and_keeps_its_length() {
		let mut buffer = Buffer::default();
		let start = Instant::now();
		let frame = |seconds: u64, key| VideoFrame {
			at: start + Duration::from_secs(seconds),
			key,
			data: Arc::from(&[][..]),
		};
		for second in 0..30 {
			buffer.video.push_back(frame(second, second % 4 == 0));
			trim(
				&mut buffer,
				start + Duration::from_secs(second),
				Duration::from_secs(10),
			);
		}
		// At 29 s: the newest keyframe at least 10 s old is at 16 s.
		assert!(buffer.video.front().unwrap().key);
		assert_eq!(buffer.video.front().unwrap().at, start + Duration::from_secs(16));
		assert_eq!(buffer.video.len(), 14);
	}

	#[tokio::test]
	async fn clips_and_recordings_become_files() {
		let folder = tempfile::tempdir().unwrap();
		let dvr = dvr(folder.path());
		assert_eq!(dvr.status().reason, Reason::NotStreaming);
		let tap = dvr.tap(Some(facts())).unwrap();
		tap.set_audio(
			OpusLayout {
				channels: 2,
				streams: 1,
				coupled_streams: 1,
				mapping: vec![0, 1],
			},
			480,
		);
		assert_eq!(dvr.save_clip(None).await, Err(Reason::NoKeyframeYet));
		let start = Instant::now();
		for n in 0..120u64 {
			let at = start + Duration::from_millis(n * 1000 / 60);
			let wants_key = tap.video(at, n % 60 == 0, if n % 60 == 0 { KEY } else { DELTA });
			assert!(!wants_key);
			tap.audio(at, &[0xFC, 0xFF, 0xFE]);
		}
		assert_eq!(dvr.status().state, State::Armed);
		let clip = dvr.save_clip(Some(5)).await.unwrap();
		assert_eq!(clip.kind, "replay");
		assert_eq!(clip.codec, "h264");
		assert!(clip.duration_ms >= 1000, "{}", clip.duration_ms);
		let file = std::fs::read(folder.path().join(format!("{}.mp4", clip.id))).unwrap();
		assert_eq!(file.len() as u64, clip.size_bytes);
		dvr.start_recording().unwrap();
		assert_eq!(dvr.start_recording(), Err(Reason::Busy));
		assert_eq!(dvr.status().state, State::Recording);
		for n in 120..180u64 {
			let at = start + Duration::from_millis(n * 1000 / 60);
			tap.video(at, n % 60 == 0, if n % 60 == 0 { KEY } else { DELTA });
		}
		let recording = dvr.stop_recording().await.unwrap();
		assert_eq!(recording.kind, "manual");
		let clips = dvr.clips();
		assert_eq!(clips.len(), 2);
		assert!(dvr.status().quota_used_bytes > 0);
		assert!(dvr.delete(&clips[0].id));
		assert!(!dvr.delete(&clips[0].id));
		assert!(!dvr.delete("../../etc"));
		assert_eq!(dvr.clips().len(), 1);
		dvr.untap();
		assert_eq!(dvr.status().reason, Reason::NotStreaming);
	}

	#[test]
	fn a_recording_the_host_left_is_recovered() {
		let folder = tempfile::tempdir().unwrap();
		let start = Instant::now();
		let frame = |n: u64| VideoFrame {
			at: start + Duration::from_millis(n * 1000 / 60),
			key: n.is_multiple_of(60),
			data: Arc::from(if n.is_multiple_of(60) { KEY } else { DELTA }),
		};
		let id = "rec-1234567890";
		let mut writer = ClipWriter::new(folder.path(), id, &facts(), None, &frame(0)).unwrap();
		let journal = folder.path().join(format!("{id}.journal"));
		writer
			.keep_journal(&journal, &summary(id, "manual", &facts(), 0, 0))
			.unwrap();
		for n in 0..90 {
			writer.video(frame(n)).unwrap();
		}
		// The host stops without the index; what was buffered reaches the disk.
		drop(writer);
		assert!(journal.exists());
		let recovered = recover_folder(folder.path());
		assert_eq!(recovered.len(), 1);
		assert!(recovered[0].recovered);
		assert_eq!(recovered[0].kind, "manual");
		// 89 whole frames: the last waited for the next one's time.
		assert!(
			(1450..=1490).contains(&recovered[0].duration_ms),
			"{}",
			recovered[0].duration_ms
		);
		assert!(!journal.exists());
		assert!(!folder.path().join(format!("{id}.pending")).exists());
		let clips = dvr(folder.path()).clips();
		assert_eq!(clips, recovered);
		let size = std::fs::metadata(folder.path().join(format!("{id}.mp4")))
			.unwrap()
			.len();
		assert_eq!(size, clips[0].size_bytes);
		// A finished recording leaves no journal.
		assert!(recover_folder(folder.path()).is_empty());
	}
}
