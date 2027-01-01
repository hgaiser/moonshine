//! The client's RTSP ANNOUNCE: what it asks for ([`Announce`]), and what the host makes of it
//! ([`Announce::negotiate`]).

use std::str::FromStr;

use sdp_types::Session as Sdp;

use super::EncryptionFlags;
use crate::extensions::{HdrFormat, hdr_format};
use crate::network_link::{self, NetworkLink};
use crate::session::SessionContext;
use crate::session::stream::audio::{AudioChannels, AudioConfig, AudioStreamContext, microphone_stream, pcm};
use crate::session::stream::cipher::{self, Cipher, SessionCiphers};
use crate::session::stream::video::{
	VideoChromaSampling, VideoDynamicRange, VideoFormat, VideoStreamConfig, VideoStreamContext, keep_awake, pacing,
	video_bitrate_within,
};

/// Why the host does not start the stream. The log has the details.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
	Invalid,
	/// With a reason in the answer, so that the client can tell the player.
	Reason(&'static str),
}

/// What the client asks for, with the protocol's values for what it leaves out.
pub(super) struct Announce {
	width: u32,
	height: u32,
	fps: u32,
	packet_size: usize,
	bitrate_kbps: usize,
	minimum_fec_packets: u32,
	video_qos: bool,
	video_format: VideoFormat,
	dynamic_range: VideoDynamicRange,
	/// The HDR format a Nightjar client picked from `x-rl-video.hdrFormats`.
	hdr_format: u8,
	/// Record framing lets a PyroWave frame with lost packets still be shown.
	pyrowave_records: bool,
	capture_timing: bool,
	fec_gf16: bool,
	/// The rates of the client's link and of its PyroWave stream, in Mb/s; 0 when it has none.
	link_mbps: u32,
	pyrowave_pace_mbps: u32,
	wifi_keep_awake: Option<std::time::Duration>,
	chroma_sampling: VideoChromaSampling,
	/// The version of packed 4:4:4, 0 for none.
	chroma_packing: u8,
	/// The client takes HDR10+ with packed 4:4:4.
	packed_hdr10_plus: bool,
	reference_frames: u32,
	csc_mode: Option<u32>,
	encryption_flags: u8,
	ciphers: SessionCiphers,
	audio_packet_ms: u32,
	audio_qos: bool,
	/// The channels and their mask, when ANNOUNCE gives them. Otherwise the launch does.
	surround: Option<(AudioChannels, u32)>,
	high_quality_audio: bool,
	audio: pcm::AudioChoice,
	microphone_single_framing: bool,
}

/// What the host and the client agree on.
#[derive(Debug)]
pub(super) struct Streams {
	pub video: VideoStreamContext,
	pub audio: AudioStreamContext,
	pub ciphers: SessionCiphers,
}

impl Announce {
	pub fn parse(sdp: &Sdp) -> Result<Self, Refusal> {
		let fps = required(sdp, "x-nv-video[0].maxFPS")?;
		if fps == 0 {
			tracing::warn!("Rejected zero client video frame rate");
			return Err(Refusal::Invalid);
		}
		let video_format: u32 = required(sdp, "x-nv-vqos[0].bitStreamFormat")?;
		let video_format = VideoFormat::try_from(video_format).map_err(|()| {
			tracing::warn!("Invalid video format: {video_format}");
			Refusal::Invalid
		})?;
		// A choice the host did not offer is refused: the client would decrypt with it, and every
		// packet would fail.
		let choice = text(sdp, cipher::CHOICE_ATTRIBUTE);
		let Some(cipher) = Cipher::from_choice(choice) else {
			tracing::warn!("Client asked for session cipher {choice:?}, which is not offered.");
			return Err(Refusal::Invalid);
		};
		let audio = pcm::negotiate(
			text(sdp, pcm::CODEC_ATTRIBUTE),
			text(sdp, pcm::PCM_FORMAT_ATTRIBUTE),
			text(sdp, pcm::REDUNDANCY_ATTRIBUTE),
		)
		.map_err(|reason| {
			// The client does not wait for an answer to its choice: it would misread any other
			// audio, so the stream does not start.
			tracing::warn!("Refusing the stream: {reason}.");
			Refusal::Invalid
		})?;
		let number = |name| optional::<u32>(sdp, name).unwrap_or(0);

		Ok(Self {
			width: required(sdp, "x-nv-video[0].clientViewportWd")?,
			height: required(sdp, "x-nv-video[0].clientViewportHt")?,
			fps,
			packet_size: required(sdp, "x-nv-video[0].packetSize")?,
			bitrate_kbps: required(sdp, "x-ml-video.configuredBitrateKbps")?,
			minimum_fec_packets: required(sdp, "x-nv-vqos[0].fec.minRequiredFecPackets")?,
			video_qos: required::<String>(sdp, "x-nv-vqos[0].qosTrafficType")? != "0",
			video_format,
			dynamic_range: VideoDynamicRange::try_from(number("x-nv-video[0].dynamicRangeMode")).unwrap_or_default(),
			hdr_format: optional(sdp, "x-rl-video[0].hdrFormat").unwrap_or(0),
			pyrowave_records: number("x-ss-video[0].pyrowaveFeatures") & 1 != 0,
			capture_timing: number("x-ml-video.captureTiming") == 1,
			fec_gf16: number("x-rl-video[0].fecGf16") == 1,
			link_mbps: number("x-ss-video[0].pyrowaveLinkMbps"),
			pyrowave_pace_mbps: number("x-ss-video[0].pyrowavePaceMbps"),
			wifi_keep_awake: keep_awake::interval(optional(sdp, "x-rl-video[0].wifiKeepAwake").unwrap_or(0)),
			chroma_sampling: VideoChromaSampling::try_from(number("x-ss-video[0].chromaSamplingType"))
				.unwrap_or_default(),
			chroma_packing: optional(sdp, "x-rl-video[0].chromaPacking").unwrap_or(0),
			packed_hdr10_plus: optional(sdp, "x-rl-video[0].packed444Hdr10Plus") == Some(1u8),
			reference_frames: optional(sdp, "x-nv-video[0].maxNumReferenceFrames").unwrap_or(1),
			csc_mode: optional(sdp, "x-nv-video[0].encoderCscMode"),
			encryption_flags: optional(sdp, "x-ss-general.encryptionEnabled").unwrap_or(0),
			ciphers: SessionCiphers {
				cipher,
				audio_aead: cipher::audio_aead_requested(text(sdp, cipher::AUDIO_AEAD_ATTRIBUTE)),
			},
			audio_packet_ms: required(sdp, "x-nv-aqos.packetDuration")?,
			audio_qos: required::<String>(sdp, "x-nv-aqos.qosTrafficType")? != "0",
			surround: (optional(sdp, "x-nv-audio.surround.enable").unwrap_or(0u8) != 0).then(|| {
				(
					AudioChannels::from_wire_or_stereo(optional(sdp, "x-nv-audio.surround.numChannels").unwrap_or(2)),
					optional(sdp, "x-nv-audio.surround.channelMask").unwrap_or(0x3),
				)
			}),
			high_quality_audio: optional(sdp, "x-nv-audio.surround.AudioQuality").unwrap_or(1u8) != 0,
			audio,
			microphone_single_framing: optional(sdp, microphone_stream::FRAMING_ATTRIBUTE) == Some(1u8),
		})
	}

	/// The streams for a client on `link`, whose session was launched with `launch`.
	pub fn negotiate(
		&self,
		config: &VideoStreamConfig,
		link: NetworkLink,
		launch: Option<&SessionContext>,
	) -> Result<Streams, Refusal> {
		let packet_size = self.packet_size(config)?;
		let (fps, bitrate_kbps) = self.within_limits(launch);
		let Some(bitrate) = video_bitrate_bps(bitrate_kbps) else {
			tracing::warn!("Client video bitrate {bitrate_kbps} kbps overflows bits per second");
			return Err(Refusal::Invalid);
		};
		let (dynamic_range, hdr_format) = self.hdr(config, launch);
		let packed_444 = self.packed_444(hdr_format)?;
		let extensions = launch.map(|launch| &launch.extensions);
		let hdr10_plus = config.dynamic_hdr
			&& !extensions.is_some_and(|extensions| extensions.no_dynamic_hdr)
			&& dynamic_range == VideoDynamicRange::Hdr
			&& hdr_format == HdrFormat::Pq
			&& matches!(self.video_format, VideoFormat::Hevc | VideoFormat::Av1)
			&& (!packed_444 || self.packed_hdr10_plus);
		let pyrowave = self.video_format == VideoFormat::PyroWave;

		let audio_config = self.audio_config(launch);
		let audio_bitrate = self.audio.codec.bitrate(&audio_config) as usize;
		let mut audio = AudioStreamContext {
			packet_duration_ms: self.audio_packet_ms,
			qos: self.audio_qos,
			audio_config,
			encrypt_audio: self.encryption_flags & EncryptionFlags::Audio as u8 != 0,
			microphone_single_framing: self.microphone_single_framing,
			codec: self.audio.codec,
			redundancy: false,
			dvr: None,
		};
		audio.redundancy = self.audio.redundancy && audio.repeats_fit(bitrate_kbps as u32);

		let fec_choice = extensions.map(|extensions| extensions.fec).unwrap_or_default();
		let fec_percent = fec_choice.launch_percent(config.fec_percentage);
		let video = VideoStreamContext {
			width: self.width,
			height: self.height,
			fps,
			fps_millihz: exact_frame_rate(fps, launch.map(|launch| launch.refresh_rate_millihz)),
			packet_size,
			// Moonlight sends the bitrate the user picked so the host can fit the stream's FEC and
			// other traffic inside it.
			bitrate: video_bitrate_within(bitrate, fec_percent, audio_bitrate),
			minimum_fec_packets: self.minimum_fec_packets,
			qos: self.video_qos,
			video_format: self.video_format,
			dynamic_range,
			hdr_format,
			hdr10_plus,
			packed_444,
			pace: pacing::pace(
				self.link_mbps,
				if pyrowave { self.pyrowave_pace_mbps } else { 0 },
				link.mbps,
				bitrate,
			),
			jumbo_packets: network_link::is_jumbo(packet_size) && link.jumbo_packet(config.max_packet_size).is_some(),
			pyrowave_records: pyrowave && self.pyrowave_records,
			capture_timing: self.capture_timing,
			fec_gf16: self.fec_gf16,
			wifi_keep_awake: self.wifi_keep_awake,
			chroma_sampling_type: self.chroma_sampling,
			max_reference_frames: reference_frames(self.reference_frames, fps),
			full_range: self.full_range(hdr_format),
			rec601: self.rec601(),
			encrypt_video: config.encrypt && self.encryption_flags & EncryptionFlags::Video as u8 != 0,
			launch_bitrate_kbps: bitrate_kbps as u32,
			bitrate_limit_kbps: launch.and_then(|launch| launch.application.stream_limits.max_bitrate_kbps),
			audio_bitrate: Some(audio_bitrate),
			audio_repeat_bps: audio.redundancy.then(|| audio.data_wire_bps()),
			fec_choice,
			acknowledged_references: extensions.is_some_and(|extensions| extensions.ltr_ack),
			display_luminance: extensions
				.and_then(|extensions| extensions.hdr_calibration.as_ref())
				.map(|calibration| calibration.display_luminance()),
			dvr: None,
		};
		let streams = Streams {
			video,
			audio,
			ciphers: self.ciphers,
		};
		self.log(&streams);
		Ok(streams)
	}

	fn packet_size(&self, config: &VideoStreamConfig) -> Result<usize, Refusal> {
		let packet_size = config.clamp_packet_size(self.packet_size);
		if !VideoStreamConfig::valid_packet_size(packet_size) {
			tracing::warn!("Rejected invalid client video packet size: {packet_size}");
			return Err(Refusal::Invalid);
		}
		if packet_size != self.packet_size {
			tracing::info!(
				"Clamping client video packet size from {} to {packet_size} bytes.",
				self.packet_size
			);
		}
		Ok(packet_size)
	}

	/// The frame rate and the bitrate within the application's limits, whatever the client asks for.
	fn within_limits(&self, launch: Option<&SessionContext>) -> (u32, usize) {
		let asked = (self.fps, self.bitrate_kbps);
		let Some(limits) = launch.map(|launch| &launch.application.stream_limits) else {
			return asked;
		};
		let limited = (limits.fps(self.fps), limits.bitrate_kbps(self.bitrate_kbps));
		if limited != asked {
			tracing::info!(
				"The application's limits hold the stream to {} fps and {} kb/s (the client asked for {} fps and {} kb/s).",
				limited.0,
				limited.1,
				asked.0,
				asked.1
			);
		}
		limited
	}

	fn hdr(&self, config: &VideoStreamConfig, launch: Option<&SessionContext>) -> (VideoDynamicRange, HdrFormat) {
		let allowed = launch.is_none_or(|launch| launch.application.stream_limits.hdr);
		if !allowed || self.dynamic_range == VideoDynamicRange::Sdr {
			return (VideoDynamicRange::Sdr, HdrFormat::default());
		}
		let format = hdr_format(self.hdr_format, self.video_format, config.dynamic_hdr).unwrap_or_else(|| {
			tracing::warn!(
				"Client asked for HDR format {}, which is not offered; using PQ.",
				self.hdr_format
			);
			HdrFormat::default()
		});
		(self.dynamic_range, format)
	}

	/// Whether the stream is packed 4:4:4, which has one version. A refusal that names it lets the
	/// client tell why.
	fn packed_444(&self, hdr_format: HdrFormat) -> Result<bool, Refusal> {
		match self.chroma_packing {
			0 => Ok(false),
			1 if self.chroma_sampling == VideoChromaSampling::Yuv420
				&& matches!(self.video_format, VideoFormat::Hevc | VideoFormat::Av1)
				&& hdr_format == HdrFormat::Pq =>
			{
				Ok(true)
			},
			version => {
				tracing::warn!(
					"Client asked for packed 4:4:4 version {version} in {:?}, which is not offered.",
					self.video_format
				);
				Err(Refusal::Reason("packed 4:4:4 is not offered for this stream"))
			},
		}
	}

	/// Whether the client asks for SDR in Rec.601: the bits of its colour mode above bit 0, as in
	/// Sunshine's `colorspace_from_client_config()`. A client that sends no mode gets Rec.709.
	fn rec601(&self) -> bool {
		const CSC_COLORSPACE_REC601: u32 = 0;
		const CSC_COLORSPACE_REC709: u32 = 1;
		match self.csc_mode.map(|mode| mode >> 1) {
			Some(CSC_COLORSPACE_REC601) => true,
			None | Some(CSC_COLORSPACE_REC709) => false,
			Some(colorspace) => {
				tracing::warn!(
					"Client requested SDR colorspace {colorspace} via encoderCscMode, encoding Rec.709 instead."
				);
				false
			},
		}
	}

	/// Whether the client asks for full-range luma: bit 0 of its colour mode.
	fn full_range(&self, hdr_format: HdrFormat) -> bool {
		// Dolby Vision is offered in limited range only.
		self.csc_mode.unwrap_or_default() & 0x1 != 0 && hdr_format != HdrFormat::DolbyVision
	}

	fn audio_config(&self, launch: Option<&SessionContext>) -> AudioConfig {
		let (channels, mask) = self
			.surround
			.or_else(|| launch.map(|launch| (launch.audio_channels, launch.audio_channel_mask)))
			.unwrap_or((AudioChannels::Stereo, 0x3));
		let surround_params = launch.and_then(|launch| launch.surround_params);
		AudioConfig::from_channels_with_surround_params(channels, mask, self.high_quality_audio, surround_params)
	}

	fn log(&self, streams: &Streams) {
		let (video, audio, ciphers) = (&streams.video, &streams.audio, &streams.ciphers);
		if video.fec_gf16 {
			tracing::info!("Client asks for GF(2^16) video FEC.");
		}
		if video.packed_444 {
			tracing::info!("Client asks for packed 4:4:4 in {:?}.", video.video_format);
		}
		if video.video_format == VideoFormat::PyroWave {
			tracing::info!(
				"Client asks for PyroWave: {:?}, {:?}, record framing {}.",
				video.chroma_sampling_type,
				video.dynamic_range,
				video.pyrowave_records
			);
		}
		tracing::info!(
			"Requesting {} reference frames (the encoder may hold fewer).",
			video.max_reference_frames
		);
		tracing::debug!(
			"Client requested {} range video, SDR in {}.",
			if video.full_range { "full" } else { "limited" },
			if video.rec601 { "Rec.601" } else { "Rec.709" }
		);
		if ciphers.cipher != Cipher::default() || ciphers.audio_aead {
			tracing::info!(
				"Client asks for {:?} video and control, AEAD audio and microphone {}.",
				ciphers.cipher,
				ciphers.audio_aead
			);
		}
		tracing::debug!(
			"Audio config: {} channels, mask=0x{:x}, high_quality={}, config={:?}",
			audio.audio_config.channels,
			audio.audio_config.channel_mask,
			audio.audio_config.high_quality,
			audio.audio_config.stream_config
		);
		tracing::info!(
			"Encoding video at {} kb/s to keep the stream, with FEC, audio and packet overhead, within the client's {} kb/s.",
			video.bitrate / 1_000,
			video.launch_bitrate_kbps
		);
		if self.audio.redundancy && !audio.redundancy {
			tracing::info!(
				"The client takes repeated audio packets, but {} kb/s of repeats do not fit in its {} kb/s.",
				audio.data_wire_bps() / 1000,
				video.launch_bitrate_kbps
			);
		}
	}
}

/// The text of an SDP attribute, or `None` when it is absent or has no value.
fn text<'a>(sdp: &'a Sdp, attribute: &str) -> Option<&'a str> {
	sdp.get_first_attribute_value(attribute).ok().flatten()
}

fn optional<F: FromStr>(sdp: &Sdp, attribute: &str) -> Option<F> {
	text(sdp, attribute)?.trim().parse().ok()
}

fn required<F: FromStr>(sdp: &Sdp, attribute: &str) -> Result<F, Refusal> {
	optional(sdp, attribute).ok_or_else(|| {
		tracing::warn!("The client's ANNOUNCE has no valid {attribute}.");
		Refusal::Invalid
	})
}

fn video_bitrate_bps(kbps: usize) -> Option<usize> {
	kbps.checked_mul(1_000).filter(|bps| u32::try_from(*bps).is_ok())
}

/// The exact frame rate in thousandths of a frame per second: the launch's when it rounds to
/// `fps`, the stream's frame rate, and `fps` itself otherwise. The launch's `mode` may carry the
/// exact rate (59.94); ANNOUNCE carries it rounded.
fn exact_frame_rate(fps: u32, launch_millihz: Option<u32>) -> u32 {
	match launch_millihz {
		Some(millihz) if millihz.saturating_add(500) / 1000 == fps => millihz,
		_ => fps.saturating_mul(1000),
	}
}

/// How long ago a lost frame can be and still be recovered by invalidation when the host
/// chooses the count. It has to cover the round trip, the client's loss detection and the
/// frames already in flight.
const INVALIDATION_WINDOW_MS: u32 = 150;
/// Fewest references held for invalidation, for low frame rates.
const MIN_INVALIDATION_REFERENCES: u32 = 4;
/// Most references the codecs can hold (H.264 `max_num_ref_frames`).
pub(crate) const MAX_REFERENCES: u32 = 16;

/// The reference frames to hold for a client's `maxNumReferenceFrames`.
///
/// moonlight-common-c sends 0, "host's choice", when its decoder supports reference frame
/// invalidation, and 1 otherwise. The encoder predicts from one; the rest let invalidation
/// reach back to a frame before the loss.
fn reference_frames(requested: u32, fps: u32) -> u32 {
	match requested {
		0 => fps
			.saturating_mul(INVALIDATION_WINDOW_MS)
			.div_ceil(1000)
			.clamp(MIN_INVALIDATION_REFERENCES, MAX_REFERENCES),
		n => n,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A Moonlight client's ANNOUNCE, with `changes` to it; an empty value leaves the line out.
	fn announce(changes: &[(&str, &str)]) -> Result<Announce, Refusal> {
		let mut lines = vec![
			("x-nv-video[0].clientViewportWd", "1920"),
			("x-nv-video[0].clientViewportHt", "1080"),
			("x-nv-video[0].maxFPS", "60"),
			("x-nv-video[0].packetSize", "1392"),
			("x-ml-video.configuredBitrateKbps", "20000"),
			("x-nv-vqos[0].fec.minRequiredFecPackets", "2"),
			("x-nv-vqos[0].qosTrafficType", "5"),
			("x-nv-vqos[0].bitStreamFormat", "1"),
			("x-nv-aqos.packetDuration", "5"),
			("x-nv-aqos.qosTrafficType", "0"),
		];
		lines.retain(|(name, _)| changes.iter().all(|(changed, _)| changed != name));
		lines.extend(changes.iter().filter(|(_, value)| !value.is_empty()));
		let mut sdp = "v=0\r\no=android 0 14 IN IPv4 0.0.0.0\r\ns=NVIDIA Streaming Client\r\n".to_string();
		for (name, value) in lines {
			sdp += &format!("a={name}:{value} \r\n");
		}
		Announce::parse(&Sdp::parse(sdp.as_bytes()).unwrap())
	}

	fn streams(changes: &[(&str, &str)]) -> Result<Streams, Refusal> {
		announce(changes)?.negotiate(&VideoStreamConfig::default(), NetworkLink::default(), None)
	}

	#[test]
	fn the_launch_bitrate_reserves_the_negotiated_fec_share() {
		let config = VideoStreamConfig {
			fec_percentage: 25,
			..Default::default()
		};
		let mut launch = SessionContext {
			application: Default::default(),
			application_id: 1,
			resolution: (1920, 1080),
			refresh_rate: 60,
			refresh_rate_millihz: 60_000,
			keys: crate::session::SessionKeys::new(vec![0; 16], 1),
			audio_channels: Default::default(),
			audio_channel_mask: 0,
			surround_params: None,
			hdr: false,
			gamepads: 0,
			extensions: Default::default(),
		};
		launch.application.stream_limits.max_bitrate_kbps = Some(15_000);
		for (choice, share) in [("host", 25), ("auto", 25), ("10", 10), ("40", 40)] {
			let mut params = [("rlFecPercentage".into(), choice.into())].into();
			launch.extensions = crate::extensions::LaunchExtensions::from_params(&mut params);
			let streams = announce(&[])
				.unwrap()
				.negotiate(&config, NetworkLink::default(), Some(&launch))
				.unwrap();
			let video = streams.video;
			assert_eq!(video.launch_bitrate_kbps, 15_000);
			let expected = video_bitrate_within(15_000_000, share, video.audio_bitrate.unwrap());
			assert_eq!(video.bitrate, expected, "rlFecPercentage={choice}");
		}
	}

	#[test]
	fn a_moonlight_client_gets_what_it_asks_for() {
		let Streams { video, audio, .. } = streams(&[]).unwrap();
		assert_eq!((video.width, video.height, video.fps_millihz), (1920, 1080, 60_000));
		assert_eq!(video.video_format, VideoFormat::Hevc);
		assert_eq!(video.dynamic_range, VideoDynamicRange::Sdr);
		assert_eq!(video.launch_bitrate_kbps, 20_000);
		assert!(video.bitrate < 20_000_000, "FEC and audio fit in the client's bitrate");
		assert!(video.qos && !audio.qos);
		assert_eq!(audio.packet_duration_ms, 5);
		assert_eq!(audio.audio_config.channels, AudioChannels::Stereo);
	}

	#[test]
	fn the_colour_mode_picks_the_range_and_the_sdr_colorspace() {
		for (mode, full_range, rec601) in [
			("", false, false),
			("0", false, true),
			("1", true, true),
			("2", false, false),
			("3", true, false),
			("4", false, false),
		] {
			let video = streams(&[("x-nv-video[0].encoderCscMode", mode)]).unwrap().video;
			assert_eq!((video.full_range, video.rec601), (full_range, rec601), "mode {mode:?}");
		}
	}

	#[test]
	fn a_missing_or_invalid_value_refuses_the_stream() {
		for change in [
			("x-nv-video[0].clientViewportWd", ""),
			("x-nv-video[0].maxFPS", "0"),
			("x-nv-video[0].packetSize", "7"),
			("x-ml-video.configuredBitrateKbps", "many"),
			("x-ml-video.configuredBitrateKbps", "4294968"),
			("x-nv-vqos[0].bitStreamFormat", "9"),
			("x-nv-aqos.packetDuration", ""),
			(cipher::CHOICE_ATTRIBUTE, "99"),
			(pcm::CODEC_ATTRIBUTE, "9"),
		] {
			assert_eq!(streams(&[change]).unwrap_err(), Refusal::Invalid, "{change:?}");
		}
	}

	#[test]
	fn packed_444_is_for_420_streams_of_hevc_and_av1() {
		const PACKED: (&str, &str) = ("x-rl-video[0].chromaPacking", "1");
		assert!(streams(&[PACKED]).unwrap().video.packed_444);
		for change in [
			("x-nv-vqos[0].bitStreamFormat", "0"),
			("x-ss-video[0].chromaSamplingType", "1"),
		] {
			let refusal = streams(&[PACKED, change]).unwrap_err();
			assert!(matches!(refusal, Refusal::Reason(_)), "{change:?}");
		}
	}

	#[test]
	fn exact_frame_rate_follows_a_matching_launch() {
		assert_eq!(exact_frame_rate(60, Some(59_940)), 59_940);
		assert_eq!(exact_frame_rate(120, Some(119_880)), 119_880);
		// The stream runs at another rate than the launch asked for.
		assert_eq!(exact_frame_rate(30, Some(59_940)), 30_000);
		assert_eq!(exact_frame_rate(60, None), 60_000);
	}
}
