use std::ffi::CStr;
use std::fmt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_shutdown::ShutdownManager;
use pulseaudio::protocol as pulse;
use serde::{Deserialize, Serialize};
use strum_macros::Display;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};

use crate::session::SessionKeysReceiver;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::ping_routes::{ClientAddress, PingRoutes, Port, Routed};
use crate::session::stream::{StartSignal, StartWaiter};
use tee::AudioTee;

use self::encoder::AudioEncoder;
use self::microphone::Microphone;
pub(crate) use self::microphone::{MicrophoneHandle, MicrophonePacket};
pub(crate) use self::pcm::AudioCodec;
use self::pulse_server::PulseServer;
use self::redundancy::Repeater;

/// Where the audio stream sends its packets.
#[derive(Clone, Debug, Default)]
pub(crate) enum AudioSink {
	/// The GameStream client, at the address its PINGs come from: RTP packets with FEC.
	#[default]
	GameStream,
	/// A browser: the Opus packets alone. When this channel is full, packets are dropped; the
	/// encoder never waits for a browser.
	Browser(mpsc::Sender<Vec<u8>>),
}

/// Changes where a running audio stream sends its packets.
#[derive(Clone)]
pub(crate) struct AudioHandle {
	sink: Arc<watch::Sender<AudioSink>>,
	/// Set while the sink is a browser: the encoder then does not encrypt.
	plain: Arc<AtomicBool>,
	/// The microphone source, when it is on.
	microphone: Option<MicrophoneHandle>,
}

impl AudioHandle {
	pub fn microphone(&self) -> Option<&MicrophoneHandle> {
		self.microphone.as_ref()
	}

	pub fn set_sink(&self, sink: AudioSink) {
		self.plain
			.store(matches!(sink, AudioSink::Browser(_)), Ordering::Relaxed);
		self.sink.send_replace(sink);
	}
}

/// Size of the RTP header in front of each audio packet.
const RTP_HEADER_SIZE: usize = 12;

/// The RTP payload type of Opus (and PCM) data packets; FEC packets have another type.
const OPUS_PAYLOAD_TYPE: u8 = 97;

mod buffer;
mod encoder;
pub(crate) mod headphones;
mod log;
mod microphone;
pub(crate) mod microphone_stream;
mod night;
pub(crate) mod pcm;
mod pulse_server;
mod record;
mod redundancy;
mod tee;

/// Configuration for the audio stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioStreamConfig {
	/// Port to use for streaming audio data.
	pub port: u16,

	/// Give the applications a microphone source. A browser stream sends the browser's microphone
	/// to it while an application records; the browser asks for permission first.
	pub microphone: bool,

	/// Port on which a Moonlight-protocol client (such as Nightjar) sends its microphone.
	pub microphone_port: u16,

	/// A stereo stream's session captures 7.1, so each device that streams it in stereo can turn
	/// headphone surround on in Nightjar. Without it, a launch asks for it with
	/// `audioHeadphoneSurround=1`.
	pub headphone_surround: bool,
}

impl Default for AudioStreamConfig {
	fn default() -> Self {
		Self {
			port: 48000,
			microphone: true,
			microphone_port: 48001,
			headphone_surround: false,
		}
	}
}

/// Number of audio channels requested by the client.
#[derive(Clone, Copy, Debug, Default, Display, PartialEq, Eq, PartialOrd)]
pub enum AudioChannels {
	#[default]
	Stereo = 2,
	Surround51 = 6,
	Surround71 = 8,
	/// 7.1 with four height speakers, for clients that list it.
	Surround714 = 12,
}

/// The client asked for a channel count the sink does not support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioChannelError(pub u8);

impl fmt::Display for AudioChannelError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "Unsupported number of channels: {}", self.0)
	}
}

impl std::error::Error for AudioChannelError {}

impl TryFrom<u8> for AudioChannels {
	type Error = AudioChannelError;

	fn try_from(val: u8) -> Result<Self, Self::Error> {
		match val {
			2 => Ok(Self::Stereo),
			6 => Ok(Self::Surround51),
			8 => Ok(Self::Surround71),
			12 => Ok(Self::Surround714),
			_ => Err(AudioChannelError(val)),
		}
	}
}

impl AudioChannels {
	/// Parse the channel count a client asked for, warning and falling back to stereo when the
	/// sink does not support it.
	pub fn from_wire_or_stereo(count: u8) -> Self {
		Self::try_from(count).unwrap_or_else(|err| {
			tracing::warn!("{err}, falling back to stereo");
			Self::Stereo
		})
	}

	pub fn map(&self) -> pulse::ChannelMap {
		match self {
			AudioChannels::Surround51 => pulse::ChannelMap::new([
				pulse::ChannelPosition::FrontLeft,
				pulse::ChannelPosition::FrontRight,
				pulse::ChannelPosition::FrontCenter,
				pulse::ChannelPosition::Lfe,
				pulse::ChannelPosition::RearLeft,
				pulse::ChannelPosition::RearRight,
			]),
			AudioChannels::Surround71 => pulse::ChannelMap::new([
				pulse::ChannelPosition::FrontLeft,
				pulse::ChannelPosition::FrontRight,
				pulse::ChannelPosition::FrontCenter,
				pulse::ChannelPosition::Lfe,
				pulse::ChannelPosition::RearLeft,
				pulse::ChannelPosition::RearRight,
				pulse::ChannelPosition::SideLeft,
				pulse::ChannelPosition::SideRight,
			]),
			AudioChannels::Surround714 => pulse::ChannelMap::new([
				pulse::ChannelPosition::FrontLeft,
				pulse::ChannelPosition::FrontRight,
				pulse::ChannelPosition::FrontCenter,
				pulse::ChannelPosition::Lfe,
				pulse::ChannelPosition::RearLeft,
				pulse::ChannelPosition::RearRight,
				pulse::ChannelPosition::SideLeft,
				pulse::ChannelPosition::SideRight,
				pulse::ChannelPosition::TopFrontLeft,
				pulse::ChannelPosition::TopFrontRight,
				pulse::ChannelPosition::TopRearLeft,
				pulse::ChannelPosition::TopRearRight,
			]),
			AudioChannels::Stereo => pulse::ChannelMap::stereo(),
		}
	}

	pub fn map_cstr(&self) -> &CStr {
		match self {
			AudioChannels::Surround51 => c"front-left,front-right,front-center,lfe,rear-left,rear-right",
			AudioChannels::Surround71 => {
				c"front-left,front-right,front-center,lfe,rear-left,rear-right,side-left,side-right"
			},
			AudioChannels::Surround714 => {
				c"front-left,front-right,front-center,lfe,rear-left,rear-right,side-left,side-right,top-front-left,top-front-right,top-rear-left,top-rear-right"
			},
			AudioChannels::Stereo => c"front-left,front-right",
		}
	}

	pub fn port_as_cstr(&self) -> &CStr {
		match self {
			AudioChannels::Surround51 => c"Surround 5.1 Output",
			AudioChannels::Surround71 => c"Surround 7.1 Output",
			AudioChannels::Surround714 => c"Surround 7.1.4 Output",
			AudioChannels::Stereo => c"Stereo Output",
		}
	}

	pub fn count_as_cstr(&self) -> &CStr {
		match self {
			AudioChannels::Surround51 => c"6",
			AudioChannels::Surround71 => c"8",
			AudioChannels::Surround714 => c"12",
			AudioChannels::Stereo => c"2",
		}
	}
}

/// The rate the sink runs at, and the one the encoder expects. Streams at any other rate are
/// resampled to it.
pub(crate) const SINK_SAMPLE_RATE: u32 = 48_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SinkSpec {
	/// Format / Encoding of individual samples.
	pub format: pulse::SampleFormat,
	/// Number of independent channels.
	pub channels: AudioChannels,
	/// Number of samples per second (and per channel).
	pub sample_rate: u32,
}

impl SinkSpec {
	pub fn new(channels: AudioChannels) -> Self {
		Self {
			format: pulse::SampleFormat::Float32Le,
			channels,
			sample_rate: SINK_SAMPLE_RATE,
		}
	}

	pub fn as_pulse_spec(&self) -> pulse::SampleSpec {
		pulse::SampleSpec {
			format: self.format,
			channels: self.channels as u8,
			sample_rate: self.sample_rate,
		}
	}
}

/// Opus multistream configuration for a specific channel layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpusStreamConfig {
	pub channels: AudioChannels,
	pub streams: u8,
	pub coupled_streams: u8,
	pub mapping: [u8; 12],
	pub bitrate: u32,
}

/// Error returned when parsing a client `surroundParams` query string fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurroundParamsError {
	/// Input was not composed exclusively of ASCII digits or had an invalid length.
	InvalidFormat,
	/// Requested channel count is not supported by Moonshine.
	UnsupportedChannels(AudioChannelError),
	/// Stream / coupled stream counts violate Opus multistream constraints.
	InvalidStreamLayout {
		channels: u8,
		streams: u8,
		coupled_streams: u8,
	},
	/// A channel mapping digit was out of bounds or left a coded channel unmapped.
	InvalidMapping,
}

impl fmt::Display for SurroundParamsError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::InvalidFormat => write!(f, "invalid surroundParams format"),
			Self::UnsupportedChannels(err) => write!(f, "{err}"),
			Self::InvalidStreamLayout {
				channels,
				streams,
				coupled_streams,
			} => write!(
				f,
				"invalid Opus stream layout: channels={channels}, streams={streams}, coupled_streams={coupled_streams}"
			),
			Self::InvalidMapping => write!(f, "invalid channel mapping in surroundParams"),
		}
	}
}

impl std::error::Error for SurroundParamsError {}

/// Client-requested Opus multistream layout from the `surroundParams` HTTP query parameter.
///
/// Format: `<channels><streams><coupled_streams><mapping[0..channels]>`, packed as single ASCII
/// digits (e.g. `"642014523"` for 5.1 surround with 4 streams, 2 coupled streams, mapping
/// `[0, 1, 4, 5, 2, 3]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurroundParams {
	pub channels: AudioChannels,
	pub streams: u8,
	pub coupled_streams: u8,
	pub mapping: [u8; 12],
}

impl SurroundParams {
	/// Parse and strictly validate a `surroundParams` query string.
	pub fn parse(raw: &str) -> Result<Self, SurroundParamsError> {
		let bytes = raw.as_bytes();
		if bytes.len() < 3 || !bytes.iter().all(u8::is_ascii_digit) {
			return Err(SurroundParamsError::InvalidFormat);
		}

		let channels_raw = bytes[0] - b'0';
		let channels = AudioChannels::try_from(channels_raw).map_err(SurroundParamsError::UnsupportedChannels)?;
		let channel_count = channels as usize;
		if bytes.len() != 3 + channel_count {
			return Err(SurroundParamsError::InvalidFormat);
		}

		let streams = bytes[1] - b'0';
		let coupled_streams = bytes[2] - b'0';
		let total_coded_channels = streams + coupled_streams;
		if streams == 0 || coupled_streams > streams || total_coded_channels > channels_raw {
			return Err(SurroundParamsError::InvalidStreamLayout {
				channels: channels_raw,
				streams,
				coupled_streams,
			});
		}

		let mut mapping = [0u8; 12];
		let mut seen_mask: u16 = 0;
		for (dst, &byte) in mapping.iter_mut().zip(&bytes[3..]) {
			let idx = byte - b'0';
			if idx >= total_coded_channels {
				return Err(SurroundParamsError::InvalidMapping);
			}
			*dst = idx;
			seen_mask |= 1u16 << idx;
		}

		let expected_mask = (1u16 << total_coded_channels) - 1;
		if seen_mask != expected_mask {
			return Err(SurroundParamsError::InvalidMapping);
		}

		Ok(Self {
			channels,
			streams,
			coupled_streams,
			mapping,
		})
	}

	/// Parse an optional `surroundParams` query parameter, logging a warning and returning `None`
	/// if the value is malformed.
	pub fn parse_optional(raw: Option<&str>) -> Option<Self> {
		let raw = raw?;
		match Self::parse(raw) {
			Ok(params) => Some(params),
			Err(err) => {
				tracing::warn!("Ignoring malformed surroundParams '{raw}': {err}");
				None
			},
		}
	}
}

/// Pre-defined Opus stream configurations matching Sunshine's behavior.
pub(crate) const OPUS_STEREO: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Stereo,
	streams: 1,
	coupled_streams: 1,
	mapping: [0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
	bitrate: 96_000,
};

pub(crate) const OPUS_HIGH_STEREO: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Stereo,
	streams: 1,
	coupled_streams: 1,
	mapping: [0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
	bitrate: 512_000,
};

pub(crate) const OPUS_SURROUND51: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround51,
	streams: 4,
	coupled_streams: 2,
	mapping: [0, 1, 4, 5, 2, 3, 0, 0, 0, 0, 0, 0],
	bitrate: 256_000,
};

pub(crate) const OPUS_HIGH_SURROUND51: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround51,
	streams: 6,
	coupled_streams: 0,
	mapping: [0, 1, 2, 3, 4, 5, 0, 0, 0, 0, 0, 0],
	bitrate: 1_536_000,
};

pub(crate) const OPUS_SURROUND71: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround71,
	streams: 5,
	coupled_streams: 3,
	mapping: [0, 1, 4, 5, 6, 7, 2, 3, 0, 0, 0, 0],
	bitrate: 450_000,
};

pub(crate) const OPUS_HIGH_SURROUND71: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround71,
	streams: 8,
	coupled_streams: 0,
	mapping: [0, 1, 2, 3, 4, 5, 6, 7, 0, 0, 0, 0],
	bitrate: 2_048_000,
};

/// 7.1.4: front, center and LFE, rear and side pairs coupled, the four heights mono.
pub(crate) const OPUS_SURROUND714: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround714,
	streams: 8,
	coupled_streams: 4,
	mapping: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
	bitrate: 600_000,
};

/// 7.1.4 at high quality: a mono stream per channel, at 176 kb/s each. More does not fit: a 5 ms
/// packet must stay within the encoder's packet limit, and at a constant bitrate the encoder
/// fills the first streams and starves the last ones when it does not.
pub(crate) const OPUS_HIGH_SURROUND714: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround714,
	streams: 12,
	coupled_streams: 0,
	mapping: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
	bitrate: 2_112_000,
};

impl OpusStreamConfig {
	/// The configuration as `channels,streams,coupled,mapping...`, the comma form that also
	/// carries channel numbers above 9.
	pub(crate) fn comma_params(&self) -> String {
		let mut values = vec![self.channels as u8, self.streams, self.coupled_streams];
		values.extend_from_slice(&self.mapping[..self.channels as usize]);
		values.iter().map(u8::to_string).collect::<Vec<_>>().join(",")
	}
}

/// All standard configurations, ordered for RTSP DESCRIBE emission.
pub(crate) const ALL_AUDIO_CONFIGS: [&OpusStreamConfig; 6] = [
	&OPUS_STEREO,
	&OPUS_HIGH_STEREO,
	&OPUS_SURROUND51,
	&OPUS_HIGH_SURROUND51,
	&OPUS_SURROUND71,
	&OPUS_HIGH_SURROUND71,
];

/// Audio configuration negotiated between client and server.
#[derive(Clone, Debug)]
pub struct AudioConfig {
	pub channels: AudioChannels,
	pub channel_mask: u32,
	pub high_quality: bool,
	pub stream_config: OpusStreamConfig,
}

impl Default for AudioConfig {
	fn default() -> Self {
		Self {
			channels: AudioChannels::default(),
			channel_mask: 0x3,
			high_quality: true,
			stream_config: OPUS_HIGH_STEREO,
		}
	}
}

impl AudioConfig {
	/// Select the appropriate OpusStreamConfig based on channel count and quality.
	pub fn from_channels(channels: AudioChannels, channel_mask: u32, high_quality: bool) -> Self {
		let stream_config = match (channels, high_quality) {
			(AudioChannels::Surround51, false) => OPUS_SURROUND51,
			(AudioChannels::Surround51, true) => OPUS_HIGH_SURROUND51,
			(AudioChannels::Surround71, false) => OPUS_SURROUND71,
			(AudioChannels::Surround71, true) => OPUS_HIGH_SURROUND71,
			(AudioChannels::Surround714, false) => OPUS_SURROUND714,
			(AudioChannels::Surround714, true) => OPUS_HIGH_SURROUND714,
			(_, false) => OPUS_STEREO,
			(_, true) => OPUS_HIGH_STEREO,
		};
		Self {
			channels,
			channel_mask,
			high_quality,
			stream_config,
		}
	}

	/// Select the appropriate OpusStreamConfig based on channel count and quality,
	/// honoring a client-supplied `surroundParams` layout when its channel count matches.
	pub fn from_channels_with_surround_params(
		channels: AudioChannels,
		channel_mask: u32,
		high_quality: bool,
		surround_params: Option<SurroundParams>,
	) -> Self {
		let mut config = Self::from_channels(channels, channel_mask, high_quality);
		if let Some(sp) = surround_params
			&& sp.channels == channels
		{
			config.stream_config.streams = sp.streams;
			config.stream_config.coupled_streams = sp.coupled_streams;
			config.stream_config.mapping = sp.mapping;
		}
		config
	}
}

#[derive(Clone, Default)]
pub struct AudioStreamContext {
	/// Duration of each audio packet in milliseconds, typically 20ms for Opus.
	pub packet_duration_ms: u32,
	/// Whether to enable QoS on the audio socket.
	pub qos: bool,
	/// Negotiated audio configuration for the stream.
	pub audio_config: AudioConfig,
	/// Whether the client has enabled audio encryption.
	pub encrypt_audio: bool,
	/// Whether the client's microphone packets use single PKCS#7 framing (`x-rl-mic.framing:1`).
	pub microphone_single_framing: bool,
	/// The codec the client picked (`x-rl-audio.codec`).
	pub codec: AudioCodec,
	/// Repeat audio packets while the client reports loss (`x-rl-audio.redundancy:1`, when the
	/// repeats fit in the client's bitrate).
	pub redundancy: bool,
	/// The DVR's tap on the owner's stream, while the DVR is on.
	pub dvr: Option<Arc<crate::dvr::Tap>>,
}

impl AudioStreamContext {
	/// The audio in each packet, in microseconds.
	pub fn packet_us(&self) -> u32 {
		match self.codec {
			AudioCodec::Opus => match self.packet_duration_ms {
				5 | 10 => self.packet_duration_ms * 1000,
				_ => 1_000_000 / pulse_server::DEFAULT_CLOCK_RATE_HZ,
			},
			AudioCodec::Pcm(framing) => framing.packet_us(self.audio_config.channels),
		}
	}

	/// The bits per second of one copy of each audio data packet, on the wire.
	pub fn data_wire_bps(&self) -> u64 {
		let payload = match self.codec {
			AudioCodec::Opus => {
				(u64::from(self.audio_config.stream_config.bitrate) * u64::from(self.packet_us()) / 8_000_000) as usize
			},
			AudioCodec::Pcm(framing) => framing.payload_bytes(self.audio_config.channels),
		};
		redundancy::wire_bps(payload, self.packet_us(), self.encrypt_audio)
	}

	/// Whether one more copy of each audio packet fits in the client's bitrate.
	pub fn repeats_fit(&self, client_kbps: u32) -> bool {
		redundancy::repeats_fit(self.data_wire_bps(), client_kbps)
	}
}

pub(crate) struct AudioStream {
	pulse_socket: UnixListener,
	pub pulse_socket_path: PathBuf,
	udp_socket: tokio::net::UdpSocket,
	microphone: bool,
	/// Where a Moonlight-protocol client sends its microphone, when the port could be bound.
	microphone_socket: Option<UdpSocket>,
	/// The owner's stream starts with night mode on (`audioNightMode`).
	pub night_mode: bool,
	/// The owner's stream starts with headphone surround on (`audioHeadphoneSurround`).
	pub headphone_surround: bool,
	/// A stereo session captures 7.1, so its streams can turn headphone surround on
	/// (`[stream.audio] headphone_surround`, or the owner's launch).
	pub surround_capture: bool,
	stop: ShutdownManager<SessionShutdownReason>,
}

impl AudioStream {
	/// The channels the session captures for a stream in `channels`.
	fn capture_channels(&self, channels: AudioChannels) -> AudioChannels {
		if (self.surround_capture || self.headphone_surround) && channels == AudioChannels::Stereo {
			AudioChannels::Surround71
		} else {
			channels
		}
	}

	/// `session_name` names the PulseAudio socket directory
	/// (`$XDG_RUNTIME_DIR/<session_name>/pulse`), so two session managers in
	/// one user session (Moonshine and `moonshine-bench`) do not share it.
	pub async fn new(
		config: AudioStreamConfig,
		address: String,
		session_name: &str,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, ()> {
		tracing::debug!("Initializing audio stream.");

		let udp_socket = UdpSocket::bind((address.as_str(), config.port))
			.await
			.map_err(|e| tracing::error!("Failed to bind to UDP socket: {e}"))?;

		let microphone_socket = match config.microphone {
			true => UdpSocket::bind((address.as_str(), config.microphone_port))
				.await
				.map_err(|e| tracing::warn!("Failed to bind the microphone port {}: {e}", config.microphone_port))
				.ok(),
			false => None,
		};

		// Create the socket directory for the PulseAudio server.
		let pulse_socket_dir = dirs::runtime_dir()
			.ok_or_else(|| tracing::error!("Failed to get runtime directory for PulseAudio socket"))?
			.join(session_name)
			.join("pulse");
		std::fs::create_dir_all(&pulse_socket_dir)
			.map_err(|e| tracing::error!("Failed to create pulse socket directory: {e}"))?;
		let pulse_socket_path = pulse_socket_dir.join("native");

		// Remove any stale socket file from a previous session.
		let _ = std::fs::remove_file(&pulse_socket_path);

		// Bind the PulseAudio socket before launching the application so that
		// the app can connect as soon as it starts.
		let pulse_socket = UnixListener::bind(&pulse_socket_path)
			.map_err(|e| tracing::error!("Failed to bind PulseAudio socket: {e}"))?;

		tracing::debug!("Listening for audio messages on {}", pulse_socket_path.display());

		Ok(AudioStream {
			pulse_socket,
			pulse_socket_path,
			udp_socket,
			microphone: config.microphone,
			microphone_socket,
			night_mode: false,
			headphone_surround: false,
			surround_capture: config.headphone_surround,
			stop,
		})
	}

	/// `repeats` says when the rate controller wants each audio packet sent twice, for a client
	/// that takes repeats.
	pub fn start(
		self,
		context: AudioStreamContext,
		keys_rx: SessionKeysReceiver,
		repeats: Arc<AtomicBool>,
	) -> Result<(StartSignal, AudioHandle, AudioPort), ()> {
		let capture = self.capture_channels(context.audio_config.channels);
		log::stream_start(&context);

		// Apply QoS to UDP socket.
		if context.qos {
			let _ = self.udp_socket.set_tos_v4(224);
		}

		// Gate for encoder and packet handler.
		let start = StartSignal::new();

		// Create packet channel and spawn handler — gated behind start. PCM in 1 ms packets makes
		// about eight datagrams for each 5 ms of audio.
		let (packet_tx, packet_rx) = mpsc::channel::<Vec<u8>>(64);
		let (sink_tx, sink_rx) = watch::channel(AudioSink::GameStream);
		let (microphone, microphone_handle) = if self.microphone {
			let (microphone, handle) = Microphone::new();
			(Some(microphone), Some(handle))
		} else {
			(None, None)
		};
		let handle = AudioHandle {
			sink: Arc::new(sink_tx),
			plain: Arc::new(AtomicBool::new(false)),
			microphone: microphone_handle,
		};
		let repeats = context.redundancy.then(|| {
			let distance = redundancy::repeat_distance(context.packet_us());
			tracing::info!("Audio packets go out twice, {distance} packet(s) apart, while the client reports loss.");
			(Repeater::new(distance), repeats)
		});
		// The port gives each client's PINGs to its sender.
		let socket = Arc::new(self.udp_socket);
		let routes = PingRoutes::new(Port::Audio);
		let address = routes.add(keys_rx.clone(), true);
		spawn_audio_port(socket.clone(), routes.clone(), self.stop.clone());
		// The microphones: the owner's, and the guests' as they join.
		let microphones = match (self.microphone_socket, handle.microphone.clone()) {
			(Some(socket), Some(microphone)) => {
				let senders = microphone_stream::MicrophoneSenders::default();
				senders.add(
					keys_rx.clone(),
					context.microphone_single_framing,
					"the client".to_string(),
				);
				microphone_stream::spawn(socket, microphone, senders.clone(), self.stop.clone());
				Some(senders)
			},
			_ => None,
		};
		// Night mode and headphone surround: the owner's switches, from its launch.
		let nights = NightSwitches::default();
		let owner_night = nights.add(
			OWNER_SLOT,
			self.night_mode,
			self.headphone_surround,
			context.audio_config.channels as u8,
			capture as u8,
		);
		let port = AudioPort {
			nights,
			socket: socket.clone(),
			routes,
			tee: AudioTee::default(),
			owner_context: context.clone(),
			microphones,
			capture_channels: capture,
		};
		spawn_handle_audio_packets(
			packet_rx,
			socket,
			address,
			start.waiter(),
			self.stop.clone(),
			sink_rx,
			repeats,
		);

		// Create frame channels for PulseServer and encoder communication.
		let (frame_tx, frame_rx) = crossbeam_channel::bounded(3);
		let (frame_recycle_tx, frame_recycle_rx) = crossbeam_channel::bounded(3);

		// Spawn PulseServer immediately (no gating — it just mixes audio, no network impact).
		PulseServer::spawn(
			self.pulse_socket,
			capture,
			context.packet_duration_ms,
			frame_tx,
			frame_recycle_rx,
			port.tee.clone(),
			microphone,
			self.stop.clone(),
		)
		.map_err(|e| tracing::error!("Failed to create PulseServer: {e}"))?;

		// Spawn audio encoder — gated behind start.
		AudioEncoder::spawn(
			SINK_SAMPLE_RATE,
			context.packet_duration_ms,
			context.codec,
			&context.audio_config.stream_config,
			frame_rx,
			frame_recycle_tx,
			keys_rx,
			context.encrypt_audio,
			handle.plain.clone(),
			packet_tx,
			self.stop.clone(),
			start.waiter(),
			encoder::ClientMix {
				night: owner_night,
				dvr: context.dvr.clone(),
			},
		)?;

		Ok((start, handle, port))
	}
}

/// What a client's audio shares with the session's other clients: the port and the mixed sound.
#[derive(Clone)]
pub(crate) struct AudioPort {
	socket: Arc<UdpSocket>,
	routes: PingRoutes,
	tee: AudioTee,
	/// The owner's stream: the sound comes in its layout and packet duration.
	owner_context: AudioStreamContext,
	/// The clients whose microphones the session takes, when it takes any.
	microphones: Option<microphone_stream::MicrophoneSenders>,
	/// Each stream's night mode and headphone surround, by its slot.
	nights: NightSwitches,
	/// The channels the session captures: 7.1 for a stereo owner with headphone surround.
	capture_channels: AudioChannels,
}

/// A stream's audio settings, and the channels they work with.
pub(crate) struct StreamAudio {
	/// Night mode is on.
	pub night: AtomicBool,
	/// Headphone surround is on: 7.1 capture is rendered for headphones.
	pub headphones: AtomicBool,
	/// The stream's channels.
	pub stream_channels: u8,
	/// The session's capture's channels.
	pub capture_channels: u8,
}

impl StreamAudio {
	/// Stereo settings with night mode `night`, for tests.
	#[cfg(test)]
	pub(crate) fn stereo(night: bool) -> Self {
		Self {
			night: AtomicBool::new(night),
			headphones: AtomicBool::new(false),
			stream_channels: 2,
			capture_channels: 2,
		}
	}
}

/// The owner's slot. Guests are numbered from 1.
pub(crate) const OWNER_SLOT: u32 = 0x8000_0000;

/// The audio settings of a session's streams, by their slot: [`OWNER_SLOT`], or the guest's number.
#[derive(Clone, Default)]
pub(crate) struct NightSwitches(Arc<std::sync::Mutex<std::collections::HashMap<u32, Arc<StreamAudio>>>>);

impl NightSwitches {
	fn add(
		&self,
		slot: u32,
		night: bool,
		headphones: bool,
		stream_channels: u8,
		capture_channels: u8,
	) -> Arc<StreamAudio> {
		let switch = Arc::new(StreamAudio {
			night: AtomicBool::new(night),
			headphones: AtomicBool::new(headphones),
			stream_channels,
			capture_channels,
		});
		self.0.lock().unwrap().insert(slot, switch.clone());
		switch
	}

	fn remove(&self, slot: u32) {
		self.0.lock().unwrap().remove(&slot);
	}

	/// The switch of the stream in `slot`, while it streams.
	pub fn get(&self, slot: u32) -> Option<Arc<StreamAudio>> {
		self.0.lock().unwrap().get(&slot).cloned()
	}
}

impl AudioPort {
	/// Take a guest's microphone until `stop`: returns its number among the microphones, or
	/// `None` when the session takes none.
	pub fn add_guest_microphone(
		&self,
		context: &AudioStreamContext,
		keys_rx: SessionKeysReceiver,
		name: &str,
		stop: &ShutdownManager<SessionShutdownReason>,
	) -> Option<u64> {
		let senders = self.microphones.clone()?;
		let id = senders.add(keys_rx, context.microphone_single_framing, format!("guest {name}"));
		let stop = stop.clone();
		let removed = senders.clone();
		tokio::spawn(async move {
			stop.wait_shutdown_triggered().await;
			removed.remove(id);
		});
		Some(id)
	}

	/// The streams' night mode switches.
	pub fn nights(&self) -> NightSwitches {
		self.nights.clone()
	}

	/// Whether microphone `id` reaches the host while another plays.
	pub fn microphone_busy(&self, id: u64) -> bool {
		self.microphones.as_ref().is_some_and(|senders| senders.busy(id))
	}

	/// Start a guest's encoder and sender, on the session's sound. A guest gets the owner's layout
	/// and packet duration, which the PulseAudio server mixes for; its encryption is its own. They
	/// wait for the returned start signal.
	pub fn start_guest(
		&self,
		context: &AudioStreamContext,
		keys_rx: SessionKeysReceiver,
		slot: u32,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<StartSignal, ()> {
		let owner = &self.owner_context;
		let start = StartSignal::new();
		let (packet_tx, packet_rx) = mpsc::channel::<Vec<u8>>(64);
		let address = self.routes.add(keys_rx.clone(), false);
		spawn_handle_audio_packets(
			packet_rx,
			self.socket.clone(),
			address,
			start.waiter(),
			stop.clone(),
			watch::channel(AudioSink::GameStream).1,
			None,
		);
		let (frame_rx, frame_recycle_tx) = self.tee.add();
		let night = self.nights.add(
			slot,
			false,
			false,
			owner.audio_config.channels as u8,
			self.capture_channels as u8,
		);
		let (nights, ended) = (self.nights.clone(), stop.clone());
		tokio::spawn(async move {
			ended.wait_shutdown_triggered().await;
			nights.remove(slot);
		});
		AudioEncoder::spawn(
			SINK_SAMPLE_RATE,
			owner.packet_duration_ms,
			owner.codec,
			&owner.audio_config.stream_config,
			frame_rx,
			frame_recycle_tx,
			keys_rx,
			context.encrypt_audio,
			Arc::new(AtomicBool::new(false)),
			packet_tx,
			stop,
			start.waiter(),
			encoder::ClientMix { night, dvr: None },
		)?;
		Ok(start)
	}
}

/// `repeats`: repeat data packets while the client reports loss.
/// Read the PINGs on the audio port and give each to its client's sender.
fn spawn_audio_port(socket: Arc<UdpSocket>, routes: PingRoutes, stop: ShutdownManager<SessionShutdownReason>) {
	tokio::spawn(async move {
		let _stop_token = stop.trigger_shutdown_token(SessionShutdownReason::AudioPacketHandlerStopped);
		// The session finishes stopping once the port's socket is closed, so the next one can bind it.
		let _delay_stop = stop.delay_shutdown_token();
		let mut buf = [0; 1024];
		while !stop.is_shutdown_triggered() {
			let (len, address) = match stop.wrap_cancel(socket.recv_from(&mut buf)).await {
				Ok(Ok(message)) => message,
				Ok(Err(e)) => {
					tracing::warn!("Failed to receive message: {e}");
					break;
				},
				Err(_) => break,
			};
			match routes.route(&buf[..len], address) {
				Routed::Client => tracing::trace!("Received audio stream PING message from {address}."),
				// A client from an earlier connection, which still pings: its stream ended.
				Routed::Stale => tracing::trace!("Ignoring an audio PING for another client from {address}."),
				Routed::Unknown => tracing::warn!("Received unknown message on audio stream of length {len}."),
			}
		}
		tracing::debug!("Audio port stopped.");
	});
}

fn spawn_handle_audio_packets(
	mut packet_rx: mpsc::Receiver<Vec<u8>>,
	socket: Arc<UdpSocket>,
	mut address: ClientAddress,
	mut start: StartWaiter,
	stop: ShutdownManager<SessionShutdownReason>,
	sink: watch::Receiver<AudioSink>,
	mut repeats: Option<(Repeater, Arc<AtomicBool>)>,
) {
	tokio::spawn(async move {
		if !start.wait(&stop).await {
			return;
		}

		// A PING may have come before the start.
		let mut client_address = address.current();

		// Trigger session shutdown when the audio packet stream stops.
		let _stop_token = stop.trigger_shutdown_token(SessionShutdownReason::AudioPacketHandlerStopped);
		let _delay_stop = stop.delay_shutdown_token();

		while !stop.is_shutdown_triggered() {
			tokio::select! {
				packet = stop.wrap_cancel(packet_rx.recv()) => {
					match packet {
						Ok(Some(packet)) => {
							let browser = match &*sink.borrow() {
								AudioSink::Browser(browser) => Some(browser.clone()),
								AudioSink::GameStream => None,
							};
							if let Some(browser) = browser {
								// The browser gets the Opus data: no RTP header, no FEC packets.
								if packet.len() > RTP_HEADER_SIZE && packet[1] & 0x7f == OPUS_PAYLOAD_TYPE {
									let _ = browser.try_send(packet[RTP_HEADER_SIZE..].to_vec());
								}
							} else if let Some(client_address) = client_address {
								if let Err(e) = socket.send_to(packet.as_slice(), client_address).await {
									tracing::warn!("Failed to send packet to client: {e}");
								}
								// Parity packets are not repeated: a data packet is worth more.
								if let Some((repeater, loss)) = repeats.as_mut()
									&& packet.len() > RTP_HEADER_SIZE
									&& packet[1] & 0x7f == OPUS_PAYLOAD_TYPE
									&& let Some(repeat) = repeater.sent(packet, loss.load(Ordering::Relaxed))
									&& let Err(e) = socket.send_to(repeat.as_slice(), client_address).await
								{
									tracing::warn!("Failed to send a repeated packet to client: {e}");
								}
							}
						},
						_ => {
							tracing::debug!("Audio packet channel closed.");
							break;
						},
					}
				},

				ping = address.next_ping() => {
					let Some(ping_address) = ping else {
						break;
					};
					client_address = Some(ping_address);
				},
			}
		}

		tracing::debug!("Audio packet stream stopped.");
	});
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn surround_714_is_described_in_the_comma_form() {
		assert_eq!(OPUS_SURROUND714.comma_params(), "12,8,4,0,1,2,3,4,5,6,7,8,9,10,11");
		assert_eq!(
			OPUS_HIGH_SURROUND714.comma_params(),
			"12,12,0,0,1,2,3,4,5,6,7,8,9,10,11"
		);
		assert_eq!(AudioChannels::try_from(12), Ok(AudioChannels::Surround714));
		assert_eq!(AudioChannels::Surround714.map().num_channels(), 12);
	}

	#[test]
	fn every_layout_fits_a_packet() {
		// The shortest packets Moonlight asks for are 5 ms. A stream adds up to 2 bytes of framing.
		for config in ALL_AUDIO_CONFIGS
			.into_iter()
			.chain([&OPUS_SURROUND714, &OPUS_HIGH_SURROUND714])
		{
			let bytes = config.bitrate as usize * 5 / 8000 + 2 * config.streams as usize;
			assert!(bytes <= encoder::MAX_OPUS_PACKET_SIZE, "{config:?} needs {bytes} bytes");
			// An AEAD packet adds its tag.
			assert!(
				bytes <= encoder::MAX_AEAD_OPUS_PACKET_SIZE,
				"{config:?} needs {bytes} bytes"
			);
		}
	}

	/// Writes surround test packets for a browser channel-order check: for each surround
	/// configuration and each input channel (in the sink's order), Opus packets with a tone in that
	/// channel only. `SURROUND_VECTORS=<file> cargo test --lib surround_vectors`.
	#[test]
	fn surround_vectors() {
		let Ok(path) = std::env::var("SURROUND_VECTORS") else {
			return;
		};
		let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
		let mut out = Vec::new();
		for config in [
			OPUS_SURROUND51,
			OPUS_HIGH_SURROUND51,
			OPUS_SURROUND71,
			OPUS_HIGH_SURROUND71,
		] {
			let channels = config.channels as usize;
			for loud in 0..channels {
				let mut encoder = opus::MSEncoder::new(
					48_000,
					config.streams,
					config.coupled_streams,
					&config.mapping[..channels],
					opus::Application::LowDelay,
				)
				.unwrap();
				encoder.set_bitrate(opus::Bitrate::Bits(config.bitrate as i32)).unwrap();
				let packets: Vec<String> = (0..30)
					.map(|packet| {
						let mut pcm = vec![0f32; 480 * channels];
						for i in 0..480 {
							let t = (packet * 480 + i) as f32 / 48_000.0;
							pcm[i * channels + loud] = 0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
						}
						hex(&encoder.encode_vec_float(&pcm, 4000).unwrap())
					})
					.collect();
				out.push(serde_json::json!({
					"channels": channels,
					"streams": config.streams,
					"coupled": config.coupled_streams,
					"mapping": &config.mapping[..channels],
					"loud": loud,
					"packets": packets,
				}));
			}
		}
		std::fs::write(path, serde_json::to_vec(&out).unwrap()).unwrap();
	}

	#[tokio::test]
	async fn shutdown_before_start_releases_packet_handler() {
		let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let (packet_tx, packet_rx) = mpsc::channel(1);
		let start = StartSignal::new();
		let stop = ShutdownManager::new();
		spawn_handle_audio_packets(
			packet_rx,
			Arc::new(socket),
			PingRoutes::new(Port::Audio).add(
				watch::channel(crate::session::SessionKeyData::new(vec![0; 16], 1)).1,
				true,
			),
			start.waiter(),
			stop.clone(),
			watch::channel(AudioSink::GameStream).1,
			None,
		);

		stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown).unwrap();
		tokio::time::timeout(std::time::Duration::from_secs(1), packet_tx.closed())
			.await
			.expect("packet handler kept its socket after shutdown");
	}

	#[test]
	fn parse_valid_surround_params_51_passthrough() {
		let parsed = SurroundParams::parse("642014523").expect("should parse webOS 5.1 surroundParams");
		assert_eq!(parsed.channels, AudioChannels::Surround51);
		assert_eq!(parsed.streams, 4);
		assert_eq!(parsed.coupled_streams, 2);
		assert_eq!(parsed.mapping[..6], [0, 1, 4, 5, 2, 3]);
	}

	#[test]
	fn parse_valid_surround_params_stereo_and_71() {
		let stereo = SurroundParams::parse("21101").expect("should parse stereo surroundParams");
		assert_eq!(stereo.channels, AudioChannels::Stereo);
		assert_eq!(stereo.streams, 1);
		assert_eq!(stereo.coupled_streams, 1);
		assert_eq!(&stereo.mapping[..2], &[0, 1]);

		let surround71 = SurroundParams::parse("85301456723").expect("should parse 7.1 surroundParams");
		assert_eq!(surround71.channels, AudioChannels::Surround71);
		assert_eq!(surround71.streams, 5);
		assert_eq!(surround71.coupled_streams, 3);
		assert_eq!(surround71.mapping[..8], [0, 1, 4, 5, 6, 7, 2, 3]);
	}

	#[test]
	fn parse_rejects_malformed_surround_params() {
		// Empty or too short
		assert!(SurroundParams::parse("").is_err());
		assert!(SurroundParams::parse("64").is_err());
		assert!(SurroundParams::parse("64201452").is_err());
		// Too long
		assert!(SurroundParams::parse("6420145230").is_err());
		// Non-digit characters
		assert!(SurroundParams::parse("64201452x").is_err());
		assert!(SurroundParams::parse("642-14523").is_err());
		// Unsupported channel count
		assert!(SurroundParams::parse("4220123").is_err());
		// Invalid stream / coupled stream counts
		assert!(SurroundParams::parse("600000000").is_err());
		assert!(SurroundParams::parse("623012345").is_err()); // coupled > streams
		assert!(SurroundParams::parse("654012345").is_err()); // streams + coupled > channels
		// Mapping index out of bounds (>= streams + coupled_streams)
		assert!(SurroundParams::parse("642014526").is_err());
		// Unmapped coded channel (duplicate index leaves channel 5 unmapped)
		assert!(SurroundParams::parse("642014423").is_err());
		// parse_optional falls back safely to None
		assert_eq!(SurroundParams::parse_optional(Some("bad")), None);
		assert_eq!(SurroundParams::parse_optional(None), None);
	}

	#[test]
	fn audio_config_honors_surround_params_even_when_high_quality() {
		let sp = SurroundParams::parse("642014523").unwrap();
		let config = AudioConfig::from_channels_with_surround_params(AudioChannels::Surround51, 0x3f, true, Some(sp));
		assert_eq!(config.channels, AudioChannels::Surround51);
		assert!(config.high_quality);
		assert_eq!(config.stream_config.streams, 4);
		assert_eq!(config.stream_config.coupled_streams, 2);
		assert_eq!(config.stream_config.mapping[..6], [0, 1, 4, 5, 2, 3]);

		// Verify libopus accepts the resulting configuration with CBR and high-quality bitrate.
		let mut encoder = opus::MSEncoder::new(
			SINK_SAMPLE_RATE,
			config.stream_config.streams,
			config.stream_config.coupled_streams,
			&config.stream_config.mapping[..config.stream_config.channels as usize],
			opus::Application::LowDelay,
		)
		.expect("libopus should accept 4-stream 2-coupled 5.1 layout");
		encoder.set_vbr(false).expect("set_vbr(false) should succeed");
		encoder
			.set_bitrate(opus::Bitrate::Bits(config.stream_config.bitrate as i32))
			.expect("set_bitrate should succeed");
	}

	#[test]
	fn audio_config_without_surround_params_preserves_default_behavior() {
		let high_51 = AudioConfig::from_channels_with_surround_params(AudioChannels::Surround51, 0x3f, true, None);
		assert_eq!(high_51.stream_config, OPUS_HIGH_SURROUND51);

		let normal_51 = AudioConfig::from_channels_with_surround_params(AudioChannels::Surround51, 0x3f, false, None);
		assert_eq!(normal_51.stream_config, OPUS_SURROUND51);

		// Mismatched channel count in surround_params is ignored.
		let sp = SurroundParams::parse("642014523").unwrap();
		let stereo = AudioConfig::from_channels_with_surround_params(AudioChannels::Stereo, 0x3, true, Some(sp));
		assert_eq!(stereo.stream_config, OPUS_HIGH_STEREO);
	}
}
