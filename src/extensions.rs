//! Protocol extensions beyond stock Moonlight, as Nightjar and the hosts of the Sunshine family
//! define them.
//!
//! A client learns about them in three places, all built here so they cannot disagree:
//!
//! - fields in `/serverinfo` ([`serverinfo_fields`]),
//! - lines in the RTSP DESCRIBE answer, chiefly `a=x-rl-control` ([`describe_lines`]): the
//!   control messages the host takes, which a client sends only when they are listed,
//! - launch parameters a client sends with `/launch` ([`LaunchExtensions`]).
//!
//! An id is listed only when the host handles it: a client that sends a listed request may wait
//! for its answer.

use std::collections::HashMap;

use crate::network_link::NetworkLink;

use crate::session::stream::audio::pcm;
use crate::session::stream::cipher;
use crate::session::stream::control::clipboard::CLIPBOARD_MESSAGE;
use crate::session::stream::control::cursor::{CURSOR_POSITION_MESSAGE, CURSOR_REQUEST_MESSAGE, CURSOR_SHAPE_VERSION};
use crate::session::stream::control::display_caps::DISPLAY_CAPS_MESSAGE;
use crate::session::stream::control::extension::RECONFIGURE_MESSAGE;
use crate::session::stream::control::input::pad_sound;
use crate::session::stream::control::keyboard_layout::KEYBOARD_LAYOUT_MESSAGE;
use crate::session::stream::control::launch_curtain::LAUNCH_CURTAIN_MESSAGE;
use crate::session::stream::control::phase_lock::PHASE_REPORT_MESSAGE;
use crate::session::stream::control::repeat_input::{INPUT_REPEAT_MESSAGE, INPUT_REPEAT_VERSION};
use crate::session::stream::control::screen_change::{self, SCREEN_CHANGE_MESSAGE};
use crate::session::stream::control::text_field::TEXT_FIELD_MESSAGE;
use crate::session::stream::video::VideoFormat;
use crate::session::stream::video::client_fec::{FEC_REPORT_MESSAGE, FecChoice};
use crate::session::stream::video::congestion::TRANSPORT_FEEDBACK_MESSAGE;
use crate::session::stream::video::host_timing::{CLOCK_SYNC_MESSAGE, HOST_TIMING_MESSAGE};
use crate::session::stream::video::link_notice::LINK_NOTICE_MESSAGE;
use crate::session::stream::video::pipeline_rates::PIPELINE_RATES_MESSAGE;
use crate::session::stream::video::rate::RATE_CHANGE_MESSAGE;

/// What a client asked for at launch, beyond the stock parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchExtensions {
	/// Changes to the bitrate and frame rate during the stream (`rlRateChange=1`, control
	/// message 0x553C).
	pub rate_change: bool,
	/// Clipboard sync (`rlClipboardSync=1`, control message 0x5508).
	pub clipboard_sync: bool,
	/// The state of the app's start, so the client can cover the stream until the app's window is
	/// up (`rlLaunchCurtain=1`, control message 0x5548).
	pub launch_curtain: bool,
	/// The virtual pad for every pad of the client (`rlGamepad`); `None` for the pad each kind
	/// gets.
	pub(crate) gamepad: Option<crate::session::stream::control::input::virtual_pad::ProfileKind>,
	/// The stream starts with night mode on (`audioNightMode`).
	pub night_mode: bool,
	/// The session's sound also plays on the PC's speakers (`localAudioPlayMode=1`).
	pub play_on_pc: bool,
	/// The stream starts with headphone surround on, and a stereo stream's session captures 7.1
	/// (`audioHeadphoneSurround`).
	pub headphone_surround: bool,
	/// The share of video FEC (`rlFecPercentage`: `host`, `auto` or a percentage), with the
	/// client's loss reports for `auto` (control message 0x5539).
	pub fec: FecChoice,
	/// LTR frames the client acknowledges with control message 0x0350 (`rlLtrAck=1`): the
	/// encoder keeps the newest one it acknowledged, to recover from a loss longer than its
	/// reference window without a key frame.
	pub ltr_ack: bool,
	/// A foldable tells which of its screens it plays on (`rlScreenChange=1`, control message
	/// 0x555E).
	pub screen_change: bool,
	/// The size of text and controls in the app, in percent (`rlDisplayScale`, 100 to 500).
	pub display_scale: Option<u32>,
	/// Input that the client repeats until the host confirms it (`rlInputRepeat=1`, control
	/// message 0x5554), over direct datagrams beside ENet.
	pub input_repeat: bool,
	/// The luminance of the client's display, as the client measured it (`rlHdrPeakNits`,
	/// `rlHdrMaxFallNits`, `rlHdrMinMillinits`). Apps are told to target it.
	pub hdr_calibration: Option<HdrCalibration>,
	/// The client wants no HDR10+ (`rlHdrDynamic=0`), whatever the host's setting says.
	pub no_dynamic_hdr: bool,
	/// The client's controllers (`rlControllers`): the host makes their pads before the game
	/// starts, and each controller takes its pad when it arrives.
	pub controllers: Vec<PreparedController>,
}

/// A controller of `rlControllers` (`index:kind:capabilities:buttons`, decimal), as its arrival
/// (input packet 0x55000004) will describe it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreparedController {
	pub index: u8,
	pub kind: u8,
	pub capabilities: u16,
	pub buttons: u32,
}

impl PreparedController {
	/// The most controllers a launch prepares, one for each gamepad slot.
	const MAX: usize = 16;

	/// The controllers of an `rlControllers` value. Entries that do not parse, or name a slot past
	/// 15 or one already listed, are left out.
	pub fn parse_list(value: &str) -> Vec<Self> {
		let mut controllers: Vec<Self> = Vec::new();
		for entry in value.split(',').map(str::trim).filter(|entry| !entry.is_empty()) {
			let fields: Vec<&str> = entry.split(':').map(str::trim).collect();
			let [index, kind, capabilities, buttons] = fields[..] else {
				continue;
			};
			let (Ok(index), Ok(kind), Ok(capabilities), Ok(buttons)) = (
				index.parse::<u8>(),
				kind.parse::<u8>(),
				capabilities.parse::<u16>(),
				buttons.parse::<u32>(),
			) else {
				continue;
			};
			if usize::from(index) >= Self::MAX || controllers.iter().any(|known| known.index == index) {
				continue;
			}
			controllers.push(Self {
				index,
				kind,
				capabilities,
				buttons,
			});
		}
		controllers
	}
}

impl LaunchExtensions {
	/// Takes the extension parameters out of a `/launch` or `/resume` query.
	pub fn from_params(params: &mut HashMap<String, String>) -> Self {
		Self {
			rate_change: params.remove("rlRateChange").is_some_and(|value| value == "1"),
			clipboard_sync: params.remove("rlClipboardSync").is_some_and(|value| value == "1"),
			gamepad: gamepad_choice(params.remove("rlGamepad").as_deref()),
			play_on_pc: params.remove("localAudioPlayMode").as_deref() == Some("1"),
			night_mode: params
				.remove("audioNightMode")
				.is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true")),
			headphone_surround: params
				.remove("audioHeadphoneSurround")
				.is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true")),
			launch_curtain: params.remove("rlLaunchCurtain").is_some_and(|value| value == "1"),
			fec: params
				.remove("rlFecPercentage")
				.and_then(|value| FecChoice::parse(&value))
				.unwrap_or_default(),
			ltr_ack: params.remove("rlLtrAck").is_some_and(|value| value.trim() == "1"),
			screen_change: params.remove("rlScreenChange").is_some_and(|value| value == "1")
				&& params.remove("rlOtherScreen").is_some(),
			display_scale: params
				.remove("rlDisplayScale")
				.and_then(|value| value.parse().ok())
				.filter(|percent| (100..=500).contains(percent)),
			input_repeat: params.remove("rlInputRepeat").is_some_and(|value| value.trim() == "1"),
			hdr_calibration: HdrCalibration::from_params(params),
			no_dynamic_hdr: params.remove("rlHdrDynamic").as_deref() == Some("0"),
			controllers: params
				.remove("rlControllers")
				.map(|value| PreparedController::parse_list(&value))
				.unwrap_or_default(),
		}
	}
}

/// The luminance range of the client's HDR display, which the client measured with its own test
/// patterns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HdrCalibration {
	/// The darkest level the display shows, in thousandths of a nit (0 to 500).
	pub min_millinits: u16,
	/// The brightest level in a small window, in nits (200 to 4000).
	pub peak_nits: u16,
	/// The brightest level over the whole frame (MaxFALL), in nits (100 to 2000, and not more
	/// than the peak).
	pub max_fall_nits: u16,
}

impl HdrCalibration {
	/// Valid peaks are clamped into this range.
	const PEAK_NITS: std::ops::RangeInclusive<u16> = 200..=4000;
	/// The full-frame level is clamped into this range, and to the peak.
	const MAX_FALL_NITS: std::ops::RangeInclusive<u16> = 100..=2000;
	/// The black level is clamped to this.
	const MAX_MIN_MILLINITS: u16 = 500;
	/// The black level when the client sends none.
	const DEFAULT_MIN_MILLINITS: u16 = 50;
	/// The largest number the client may send for any of the three.
	const MAX_SENT: u32 = 10_000;

	/// Takes the three calibration parameters out of a `/launch` query.
	///
	/// The peak is required. A missing full-frame level is two fifths of the peak, a missing black
	/// level 0.05 nits. A value that is not a decimal number, or is out of the range a client may
	/// send (1 to 10000, 0 to 10000 for the black level), drops the whole set; the others are
	/// clamped into the range of a display.
	fn from_params(params: &mut HashMap<String, String>) -> Option<Self> {
		// Each is taken out, also when the set is dropped.
		let peak = params.remove("rlHdrPeakNits");
		let max_fall = params.remove("rlHdrMaxFallNits");
		let min = params.remove("rlHdrMinMillinits");

		let peak = Self::number(&peak?)?;
		let max_fall = match max_fall {
			Some(value) => Some(Self::number(&value)?),
			None => None,
		};
		let min = match min {
			Some(value) => Some(Self::number(&value)?),
			None => None,
		};
		Self::from_values(peak, max_fall, min)
	}

	/// The calibration of a display with a peak and, when known, a full-frame level (both in nits)
	/// and a black level (in thousandths of a nit), as the launch query and the display luminance
	/// message (0x5531) give them.
	///
	/// A missing full-frame level is two fifths of the peak, a missing black level 0.05 nits. A
	/// value out of the range a client may send (1 to 10000, 0 to 10000 for the black level) drops
	/// the whole set; the others are clamped into the range of a display.
	pub fn from_values(peak: u32, max_fall: Option<u32>, min_millinits: Option<u32>) -> Option<Self> {
		if !(1..=Self::MAX_SENT).contains(&peak) {
			return None;
		}
		let peak_nits = clamp(peak, Self::PEAK_NITS);
		let max_fall = match max_fall {
			Some(fall) if (1..=Self::MAX_SENT).contains(&fall) => fall,
			Some(_) => return None,
			None => u32::from(peak_nits) * 2 / 5,
		};
		let fall_limit = *Self::MAX_FALL_NITS.end();
		let max_fall_nits = clamp(max_fall, *Self::MAX_FALL_NITS.start()..=peak_nits.min(fall_limit));
		let min = match min_millinits {
			Some(min) if min <= Self::MAX_SENT => min,
			Some(_) => return None,
			None => u32::from(Self::DEFAULT_MIN_MILLINITS),
		};
		let min_millinits = clamp(min, 0..=Self::MAX_MIN_MILLINITS);
		Some(Self {
			min_millinits,
			peak_nits,
			max_fall_nits,
		})
	}

	/// A whole number of ASCII digits, spaces around it allowed.
	fn number(value: &str) -> Option<u32> {
		let value = value.trim();
		if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
			return None;
		}
		value.parse().ok()
	}

	/// The display's luminance as ferriscope reports it to apps.
	pub fn display_luminance(&self) -> ferriscope::DisplayLuminance {
		ferriscope::DisplayLuminance {
			// In 0.0001 nits.
			min: u32::from(self.min_millinits) * 10,
			max: u32::from(self.peak_nits),
			max_frame_average: u32::from(self.max_fall_nits),
		}
	}
}

/// `value` clamped into `range`.
fn clamp(value: u32, range: std::ops::RangeInclusive<u16>) -> u16 {
	value.clamp(u32::from(*range.start()), u32::from(*range.end())) as u16
}

/// The launch, resume, bitrate and cancel of the owner's device's second screen (Nightjar's dual
/// screen mode) carry `rlSecondScreen=1`.
pub(crate) const SECOND_SCREEN: &str = "rlSecondScreen";

/// The version of the second screen that `SecondScreenVersion` in `/serverinfo` offers.
pub(crate) const SECOND_SCREEN_VERSION: u32 = 1;

/// The virtual pad of an `rlGamepad` value: Rubylight's profiles, as the closest pad Moonshine
/// makes. `None` for `auto` and values the host does not know: each pad gets the pad for its
/// kind.
pub(crate) fn gamepad_choice(
	value: Option<&str>,
) -> Option<crate::session::stream::control::input::virtual_pad::ProfileKind> {
	use crate::session::stream::control::input::virtual_pad::ProfileKind;
	match value?.trim().to_ascii_lowercase().as_str() {
		"vhf_xbox" | "vhf_xbox_one" | "vigem_x360" => Some(ProfileKind::XboxOne),
		"vhf_ds4" | "vigem_ds4" => Some(ProfileKind::DualShock4),
		"vhf_ds5" | "usbip_ds5" => Some(ProfileKind::DualSense),
		"vhf_switch" | "usbip_switch2" => Some(ProfileKind::SwitchPro),
		"vhf_steam" => Some(ProfileKind::SteamController),
		_ => None,
	}
}

/// What the host's settings offer each client, beside what its launch asked for.
#[derive(Clone, Copy, Debug, Default)]
pub struct HostOffers {
	/// The host lowers the bitrate for the network, and tells the client that asks with link
	/// notices.
	pub adaptive_bitrate: bool,
	/// Quick Suspend (`[stream.control] quick_suspend`).
	pub quick_suspend: bool,
	/// Stream DVR (`[dvr] enabled`).
	pub stream_dvr: bool,
	/// USB forwarding (`[usb] enabled`), while the kernel's driver is there.
	pub usb: bool,
	/// The host measures each HDR picture (`[stream.video] dynamic_hdr`).
	pub dynamic_hdr: bool,
	/// The codecs that carry packed 4:4:4, see [`packed444_modes`].
	pub packed444_modes: u8,
}

/// Packed 4:4:4: a 4:2:0 stream whose samples are a 4:4:4 picture, for a client that has no 4:4:4
/// decoder. The modes that the GPU can encode (`codecs`, as in `ServerCodecModeSupport`).
pub fn packed444_modes(codecs: u32) -> u8 {
	use crate::healthcheck::{CODEC_AV1_MAIN8, CODEC_AV1_MAIN10, CODEC_HEVC, CODEC_HEVC_MAIN10};
	[
		(CODEC_HEVC, 1),
		(CODEC_HEVC_MAIN10, 2),
		(CODEC_AV1_MAIN8, 4),
		(CODEC_AV1_MAIN10, 8),
	]
	.into_iter()
	.filter(|(codec, _)| codecs & codec != 0)
	.fold(0, |modes, (_, mode)| modes | mode)
}

/// Control message types the host accepts from any client, in `a=x-rl-control`.
const CONTROL_IDS: &[u16] = &[
	RECONFIGURE_MESSAGE,
	TRANSPORT_FEEDBACK_MESSAGE,
	CURSOR_REQUEST_MESSAGE,
	CURSOR_POSITION_MESSAGE,
	PHASE_REPORT_MESSAGE,
	KEYBOARD_LAYOUT_MESSAGE,
	TEXT_FIELD_MESSAGE,
	PIPELINE_RATES_MESSAGE,
	HOST_TIMING_MESSAGE,
	CLOCK_SYNC_MESSAGE,
	FEC_REPORT_MESSAGE,
	DISPLAY_CAPS_MESSAGE,
	pad_sound::SPEAKER_MESSAGE,
	pad_sound::MICROPHONE_MESSAGE,
	pad_sound::AUDIO_CONTROL_MESSAGE,
];

/// The control message types the host accepts for a session launched with `launch`.
/// `adaptive_bitrate`: the host lowers the bitrate for the network, and tells the client that
/// asks with link notices.
pub fn control_ids(launch: &LaunchExtensions, offers: &HostOffers) -> Vec<u16> {
	let mut ids = CONTROL_IDS.to_vec();
	if offers.quick_suspend {
		ids.push(crate::session::quick_suspend::MESSAGE);
	}
	if offers.stream_dvr {
		ids.push(crate::dvr::message::MESSAGE);
	}
	if offers.usb {
		ids.push(crate::usb::message::MESSAGE);
	}
	if offers.adaptive_bitrate {
		ids.push(LINK_NOTICE_MESSAGE);
	}
	// Listed only for a launch that asked: the client then knows the host answers each request.
	if launch.rate_change {
		ids.push(RATE_CHANGE_MESSAGE);
	}
	if launch.clipboard_sync {
		ids.push(CLIPBOARD_MESSAGE);
	}
	if launch.launch_curtain {
		ids.push(LAUNCH_CURTAIN_MESSAGE);
	}
	if launch.screen_change {
		ids.push(SCREEN_CHANGE_MESSAGE);
	}
	if launch.input_repeat {
		ids.push(INPUT_REPEAT_MESSAGE);
	}
	ids
}

/// The extension lines of the DESCRIBE answer, each ending in a newline.
pub fn describe_lines(launch: &LaunchExtensions, offers: &HostOffers) -> String {
	// Client roaming, wire format version 1.
	let mut lines = String::from("a=x-rl-roaming:1\n");
	// SETUP requests together: each has a connection and an answer of its own.
	lines.push_str("a=x-rl-rtsp-parallel:1\n");
	lines.push_str(&format!(
		"a=x-rl-video.hdrFormats:{}\n",
		hdr_formats(offers.dynamic_hdr)
	));
	// Packed 4:4:4, for a client that asks with `x-rl-video[0].chromaPacking:1`; with HDR10+ when it
	// asks with `x-rl-video[0].packed444Hdr10Plus:1`.
	if offers.packed444_modes != 0 {
		lines.push_str("a=x-rl-video.packed444Version:1\n");
		lines.push_str(&format!("a=x-rl-video.packed444Modes:{}\n", offers.packed444_modes));
		if offers.dynamic_hdr {
			lines.push_str("a=x-rl-video.packed444Hdr10Plus:1\n");
		}
	}
	// GF(2^16) video FEC, for a client that asks with `x-rl-video[0].fecGf16:1`.
	lines.push_str("a=x-rl-video.fecGf16:1\n");
	// Wi-Fi keep-awake datagrams in video gaps, for a client that asks with
	// `x-rl-video[0].wifiKeepAwake:<ms>`.
	lines.push_str(&format!(
		"a=x-rl-video.wifiKeepAwake:{}\n",
		crate::session::stream::video::keep_awake::VERSION
	));
	// Session ciphers, picked with `x-rl-cipher.choice` and `x-rl-audio.aead`.
	lines.push_str(&format!("a=x-rl-cipher:{}\n", cipher::OFFERED));
	// PCM beside Opus, at 48 kHz 16-bit, for a client that asks with `x-rl-audio.codec:2`. The
	// PCM format also tells the client that the host repeats audio packets when it asks for them.
	lines.push_str(&format!("a=x-rl-audio.codecs:{}\n", pcm::OFFERED_CODECS));
	lines.push_str(&format!("a=x-rl-audio.pcmFormats:{}\n", pcm::OFFERED_PCM_FORMAT));
	// Direct input datagrams, for a client that repeats its input: without the repeats' numbers a
	// datagram that comes late could undo a release that came over ENet.
	if launch.input_repeat {
		lines.push_str("a=x-rl-direct-input:1\n");
	}
	let ids = control_ids(launch, offers);
	if !ids.is_empty() {
		let ids: Vec<String> = ids.iter().map(|id| format!("0x{id:04X}")).collect();
		lines.push_str(&format!("a=x-rl-control:{}\n", ids.join(",")));
	}
	lines
}

/// HDR formats, as bits of `HdrFormats` and `x-rl-video.hdrFormats`: PQ (HDR10), HLG, and HLG also
/// for PyroWave (0x80). A host that measures the pictures (`dynamic`) also offers Dolby Vision
/// profiles 8.1 (HEVC, 4) and 10.1 (AV1, 16). Not offered: profile 8.4 (8), with HLG below, and
/// full range for 8.1 (0x40).
fn hdr_formats(dynamic: bool) -> u8 {
	let formats = 1 | 2 | 0x80;
	if dynamic { formats | 4 | 16 } else { formats }
}

/// The HDR format a client picked with `x-rl-video[0].hdrFormat`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HdrFormat {
	/// HDR10.
	#[default]
	Pq,
	Hlg,
	/// HDR10, with Dolby Vision's data for each picture (profile 8.1 or 10.1).
	DolbyVision,
}

/// The format of an `x-rl-video[0].hdrFormat` value for a stream in `codec`: 0 (absent) and 1 are
/// PQ, 2 HLG. `None` for anything not offered.
pub fn hdr_format(value: u8, codec: VideoFormat, dynamic: bool) -> Option<HdrFormat> {
	match (value, codec) {
		(0 | 1, _) => Some(HdrFormat::Pq),
		(2, _) => Some(HdrFormat::Hlg),
		(4, VideoFormat::Hevc) | (16, VideoFormat::Av1) if dynamic => Some(HdrFormat::DolbyVision),
		_ => None,
	}
}

/// The protocol level Moonshine reports as `RustHostVersion`. Nightjar takes a host that sends
/// it for a Rubylight host and reads the extensions from the other fields; it compares the
/// version only for PyroWave (2.0.0 or later) and host display modes (2.2.1 or later).
const RUST_HOST_VERSION: &str = "3.0.0";

/// The extension fields of `/serverinfo`.
/// `dynamic_hdr`: see [`HostOffers::dynamic_hdr`].
pub fn serverinfo_fields(dynamic_hdr: bool) -> String {
	format!(
		"<RustHostVersion>{RUST_HOST_VERSION}</RustHostVersion>\
		 <ControllerIdentityVersion>1</ControllerIdentityVersion>\
		 <GamepadOverrideVersion>1</GamepadOverrideVersion>\
		 <AudioLayouts>15</AudioLayouts>\
		 <AudioCodecs>{}</AudioCodecs>\
		 <AudioHiResPcmVersion>{}</AudioHiResPcmVersion>\
		 <HdrFormats>{}</HdrFormats>\
		 <HdrDynamicControl>1</HdrDynamicControl>\
		 <CursorShapeVersion>{CURSOR_SHAPE_VERSION}</CursorShapeVersion>\
		 <FecGf16Version>1</FecGf16Version>\
		 <KeyboardLayoutVersion>1</KeyboardLayoutVersion>\
		 <TextInputVersion>1</TextInputVersion>\
		 <LaunchCurtainVersion>1</LaunchCurtainVersion>\
		 <PipelineRatesVersion>1</PipelineRatesVersion>\
		 <FecControlVersion>1</FecControlVersion>\
		 <LtrAckVersion>1</LtrAckVersion>\
		 <ScreenChangeVersion>{}</ScreenChangeVersion>\
		 <DisplayScaleVersion>1</DisplayScaleVersion>\
		 <InputRepeatVersion>{INPUT_REPEAT_VERSION}</InputRepeatVersion>\
		 <HdrCalibrationVersion>1</HdrCalibrationVersion>\
		 <SessionCiphers>{}</SessionCiphers>\
		 <PairingPakeVersion>{}</PairingPakeVersion>\
		 <WifiKeepAwakeVersion>{}</WifiKeepAwakeVersion>\
		 <HardwareMetricsVersion>{}</HardwareMetricsVersion>\
		 <BandwidthProbeVersion>{}</BandwidthProbeVersion>\
		 <PenBarrelRollVersion>1</PenBarrelRollVersion>\
		 <ControllerPreparation>1</ControllerPreparation>",
		pcm::OFFERED_CODECS,
		pcm::HIRES_PCM_VERSION,
		hdr_formats(dynamic_hdr),
		screen_change::VERSION,
		cipher::OFFERED,
		crate::pake::PAKE_VERSION,
		crate::session::stream::video::keep_awake::VERSION,
		crate::hardware_metrics::VERSION,
		crate::webserver::BANDWIDTH_PROBE_VERSION
	)
}

/// The fields of `/serverinfo` about the network: what the host's link carries, and the tests
/// that measure the way to the client.
pub fn network_fields(link: NetworkLink, packet_cap: usize, fec_percent: u8) -> String {
	let jumbo = link
		.jumbo_packet(packet_cap)
		.map_or_else(String::new, |size| format!("<MaxVideoPacket>{size}</MaxVideoPacket>"));
	format!(
		"{jumbo}\
		 <PyroWaveHostLinkMbps>{}</PyroWaveHostLinkMbps>\
		 <PyroWaveBandwidthProbeBytes>{}</PyroWaveBandwidthProbeBytes>\
		 <PyroWaveUdpProbeVersion>1</PyroWaveUdpProbeVersion>\
		 <PyroWaveUdpHandshakeVersion>1</PyroWaveUdpHandshakeVersion>\
		 <PyroWaveUdpProbeBurstVersion>1</PyroWaveUdpProbeBurstVersion>\
		 <PyroWaveWireBudgetVersion>1</PyroWaveWireBudgetVersion>\
		 <PyroWaveCriticalFecPercentage>{fec_percent}</PyroWaveCriticalFecPercentage>",
		link.mbps,
		crate::webserver::PYROWAVE_PROBE_BYTES,
	)
}

/// The virtual display fields of `/serverinfo`. Each session has a compositor of its own whose
/// output has the client's size and rate, which is what a virtual display gives on other hosts;
/// it shows HDR when the GPU encodes 10 bits.
pub fn virtual_display_fields(hdr: bool) -> String {
	format!(
		"<VirtualDisplayCapable>1</VirtualDisplayCapable>\
		 <VirtualDisplayDriverReady>1</VirtualDisplayDriverReady>\
		 <VirtualDisplayHDRCapable>{}</VirtualDisplayHDRCapable>",
		u8::from(hdr)
	)
}

#[cfg(test)]
mod tests {
	const ADAPTIVE: super::HostOffers = super::HostOffers {
		adaptive_bitrate: true,
		quick_suspend: false,
		stream_dvr: false,
		usb: false,
		dynamic_hdr: false,
		packed444_modes: 0,
	};

	#[test]
	fn repeated_input_is_offered_to_a_launch_that_asks() {
		let offers = super::HostOffers::default();
		let asked = super::LaunchExtensions::from_params(&mut [("rlInputRepeat".to_string(), "1".to_string())].into());
		let lines = super::describe_lines(&asked, &offers);
		assert!(lines.contains("a=x-rl-direct-input:1\n"));
		assert!(lines.contains("0x5554"));
		let lines = super::describe_lines(&super::LaunchExtensions::default(), &offers);
		assert!(!lines.contains("x-rl-direct-input") && !lines.contains("0x5554"));
	}

	#[test]
	fn gamepad_choices_are_rubylights_profiles() {
		use crate::session::stream::control::input::virtual_pad::ProfileKind;
		assert_eq!(super::gamepad_choice(Some(" VHF_DS4 ")), Some(ProfileKind::DualShock4));
		assert_eq!(super::gamepad_choice(Some("usbip_ds5")), Some(ProfileKind::DualSense));
		assert_eq!(super::gamepad_choice(Some("vigem_x360")), Some(ProfileKind::XboxOne));
		assert_eq!(
			super::gamepad_choice(Some("usbip_switch2")),
			Some(ProfileKind::SwitchPro)
		);
		assert_eq!(
			super::gamepad_choice(Some("vhf_steam")),
			Some(ProfileKind::SteamController)
		);
		for ignored in ["auto", "", "ds4", "xbox"] {
			assert_eq!(super::gamepad_choice(Some(ignored)), None);
		}
		assert_eq!(super::gamepad_choice(None), None);
		let launch =
			super::LaunchExtensions::from_params(&mut [("rlGamepad".to_string(), "vhf_switch".to_string())].into());
		assert_eq!(launch.gamepad, Some(ProfileKind::SwitchPro));
		assert!(!launch.night_mode);
		assert!(!launch.play_on_pc);
		for (value, plays) in [("1", true), ("0", false)] {
			let mut params = [("localAudioPlayMode".to_string(), value.to_string())].into();
			assert_eq!(super::LaunchExtensions::from_params(&mut params).play_on_pc, plays);
		}
		let launch =
			super::LaunchExtensions::from_params(&mut [("audioNightMode".to_string(), "1".to_string())].into());
		assert!(launch.night_mode);
	}

	#[test]
	fn prepared_controllers_skip_what_does_not_parse() {
		use super::PreparedController;
		let list = PreparedController::parse_list("0:1:3:65535, 2:2:255:0,x:1:0:0,16:1:0:0,0:2:0:0,1:1:0");
		assert_eq!(
			list,
			vec![
				PreparedController {
					index: 0,
					kind: 1,
					capabilities: 3,
					buttons: 65535
				},
				PreparedController {
					index: 2,
					kind: 2,
					capabilities: 255,
					buttons: 0
				},
			]
		);
		assert!(PreparedController::parse_list("").is_empty());
	}

	use super::*;

	#[test]
	fn every_session_is_a_virtual_display() {
		let fields = virtual_display_fields(true);
		assert!(fields.contains("<VirtualDisplayCapable>1</VirtualDisplayCapable>"));
		assert!(fields.contains("<VirtualDisplayDriverReady>1</VirtualDisplayDriverReady>"));
		assert!(fields.contains("<VirtualDisplayHDRCapable>1</VirtualDisplayHDRCapable>"));
		assert!(virtual_display_fields(false).contains("<VirtualDisplayHDRCapable>0</VirtualDisplayHDRCapable>"));
	}

	#[test]
	fn every_launch_lists_roaming_and_its_messages() {
		assert_eq!(
			describe_lines(&LaunchExtensions::default(), &ADAPTIVE),
			"a=x-rl-roaming:1\na=x-rl-rtsp-parallel:1\na=x-rl-video.hdrFormats:131\na=x-rl-video.fecGf16:1\na=x-rl-video.wifiKeepAwake:1\na=x-rl-cipher:7\na=x-rl-audio.codecs:3\na=x-rl-audio.pcmFormats:48000,16\na=x-rl-control:0x5532,0x5547,0x5540,0x5542,0x5530,0x553E,0x553B,0x553D,0x5536,0x5537,0x5539,0x5531,0x5533,0x5534,0x5535,0x5538\n"
		);
		assert!(!describe_lines(&LaunchExtensions::default(), &super::HostOffers::default()).contains("0x5538"));
	}

	#[test]
	fn a_rate_change_launch_lists_its_message() {
		let mut params = HashMap::from([("rlRateChange".to_string(), "1".to_string())]);
		let launch = LaunchExtensions::from_params(&mut params);
		assert!(params.is_empty());
		assert_eq!(
			describe_lines(&launch, &ADAPTIVE),
			"a=x-rl-roaming:1\na=x-rl-rtsp-parallel:1\na=x-rl-video.hdrFormats:131\na=x-rl-video.fecGf16:1\na=x-rl-video.wifiKeepAwake:1\na=x-rl-cipher:7\na=x-rl-audio.codecs:3\na=x-rl-audio.pcmFormats:48000,16\na=x-rl-control:0x5532,0x5547,0x5540,0x5542,0x5530,0x553E,0x553B,0x553D,0x5536,0x5537,0x5539,0x5531,0x5533,0x5534,0x5535,0x5538,0x553C\n"
		);
	}

	#[test]
	fn a_display_scale_is_a_percentage_of_100_to_500() {
		let scale = |value: &str| {
			LaunchExtensions::from_params(&mut HashMap::from([("rlDisplayScale".into(), value.into())])).display_scale
		};
		assert_eq!(scale("150"), Some(150));
		assert_eq!(scale("500"), Some(500));
		for wrong in ["0", "99", "501", "x", ""] {
			assert_eq!(scale(wrong), None, "{wrong}");
		}
	}

	#[test]
	fn only_a_one_asks_for_ltr_acknowledgements() {
		for (value, expected) in [("1", true), (" 1 ", true), ("0", false), ("true", false), ("", false)] {
			let mut params = HashMap::from([("rlLtrAck".to_string(), value.to_string())]);
			assert_eq!(
				LaunchExtensions::from_params(&mut params).ltr_ack,
				expected,
				"{value:?}"
			);
			assert!(params.is_empty());
		}
		assert!(!LaunchExtensions::from_params(&mut HashMap::new()).ltr_ack);
		assert!(serverinfo_fields(false).contains("<LtrAckVersion>1</LtrAckVersion>"));
	}

	#[test]
	fn pcm_and_its_format_are_offered() {
		let fields = serverinfo_fields(false);
		assert!(fields.contains("<AudioCodecs>3</AudioCodecs>"));
		assert!(fields.contains("<AudioHiResPcmVersion>1</AudioHiResPcmVersion>"));
	}

	#[test]
	fn only_offered_hdr_formats_are_taken() {
		assert_eq!(hdr_format(0, VideoFormat::Hevc, true), Some(HdrFormat::Pq));
		assert_eq!(hdr_format(1, VideoFormat::Hevc, true), Some(HdrFormat::Pq));
		assert_eq!(hdr_format(2, VideoFormat::Hevc, true), Some(HdrFormat::Hlg));
		// Dolby Vision, and the offer flags, are not offered.
		for value in [4, 8, 16, 0x40, 0x80] {
			assert_eq!(hdr_format(value, VideoFormat::Hevc, false), None);
		}
		assert!(serverinfo_fields(false).contains("<HdrFormats>131</HdrFormats>"));
	}

	#[test]
	fn pake_pairing_is_offered() {
		assert!(serverinfo_fields(false).contains("<PairingPakeVersion>1</PairingPakeVersion>"));
	}

	#[test]
	fn all_session_ciphers_are_offered() {
		assert!(serverinfo_fields(false).contains("<SessionCiphers>7</SessionCiphers>"));
		assert!(describe_lines(&LaunchExtensions::default(), &ADAPTIVE).contains("a=x-rl-cipher:7\n"));
	}

	/// The calibration of a launch with these parameters, checking they are all taken out.
	fn calibration(pairs: &[(&str, &str)]) -> Option<HdrCalibration> {
		let mut params: HashMap<String, String> = pairs
			.iter()
			.map(|(key, value)| (key.to_string(), value.to_string()))
			.collect();
		let launch = LaunchExtensions::from_params(&mut params);
		assert!(params.is_empty(), "{params:?}");
		launch.hdr_calibration
	}

	fn volume(min_millinits: u16, peak_nits: u16, max_fall_nits: u16) -> Option<HdrCalibration> {
		Some(HdrCalibration {
			min_millinits,
			peak_nits,
			max_fall_nits,
		})
	}

	#[test]
	fn dolby_vision_is_offered_by_a_host_that_measures() {
		assert!(serverinfo_fields(true).contains("<HdrFormats>151</HdrFormats>"));
		let offers = super::HostOffers {
			dynamic_hdr: true,
			..Default::default()
		};
		assert!(describe_lines(&LaunchExtensions::default(), &offers).contains("a=x-rl-video.hdrFormats:151\n"));
		// Profile 8.1 is HEVC, 10.1 is AV1.
		let dolby_vision = Some(HdrFormat::DolbyVision);
		assert_eq!(hdr_format(4, VideoFormat::Hevc, true), dolby_vision);
		assert_eq!(hdr_format(16, VideoFormat::Av1, true), dolby_vision);
		assert_eq!(hdr_format(4, VideoFormat::Av1, true), None);
		assert_eq!(hdr_format(16, VideoFormat::Hevc, true), None);
		assert_eq!(hdr_format(4, VideoFormat::Hevc, false), None);
		assert_eq!(hdr_format(8, VideoFormat::Hevc, true), None);
	}

	#[test]
	fn packed_444_is_offered_for_the_gpus_codecs() {
		// HEVC and HEVC Main10.
		let modes = super::packed444_modes(0x301);
		assert_eq!(modes, 3);
		let lines = |packed444_modes, dynamic_hdr| {
			let offers = super::HostOffers {
				packed444_modes,
				dynamic_hdr,
				..Default::default()
			};
			describe_lines(&LaunchExtensions::default(), &offers)
		};
		assert!(lines(modes, false).contains("a=x-rl-video.packed444Version:1\na=x-rl-video.packed444Modes:3\n"));
		assert!(lines(modes, true).contains("a=x-rl-video.packed444Hdr10Plus:1\n"));
		assert!(!lines(modes, false).contains("Hdr10Plus"));
		assert!(!lines(0, true).contains("packed444"));
	}

	#[test]
	fn a_client_turns_hdr10_plus_off() {
		let launch = |value: &str| {
			let mut params = [("rlHdrDynamic".to_string(), value.to_string())].into();
			LaunchExtensions::from_params(&mut params)
		};
		assert!(launch("0").no_dynamic_hdr);
		assert!(!launch("1").no_dynamic_hdr);
	}

	#[test]
	fn hdr_calibration_is_offered() {
		assert!(serverinfo_fields(false).contains("<HdrCalibrationVersion>1</HdrCalibrationVersion>"));
	}

	#[test]
	fn a_full_calibration_is_taken_as_sent() {
		assert_eq!(
			calibration(&[
				("rlHdrPeakNits", "600"),
				("rlHdrMaxFallNits", "240"),
				("rlHdrMinMillinits", "50")
			]),
			volume(50, 600, 240)
		);
		assert_eq!(
			calibration(&[
				("rlHdrPeakNits", " 1450 "),
				("rlHdrMaxFallNits", "620"),
				("rlHdrMinMillinits", "0")
			]),
			volume(0, 1450, 620)
		);
	}

	#[test]
	fn without_a_peak_there_is_no_calibration() {
		assert_eq!(calibration(&[]), None);
		assert_eq!(
			calibration(&[("rlHdrMaxFallNits", "240"), ("rlHdrMinMillinits", "50")]),
			None
		);
	}

	#[test]
	fn missing_levels_follow_the_peak() {
		// Two fifths of the peak, and 0.05 nits.
		assert_eq!(calibration(&[("rlHdrPeakNits", "1500")]), volume(50, 1500, 600));
		// Two fifths of a 200 nit peak is under the lowest full-frame level.
		assert_eq!(calibration(&[("rlHdrPeakNits", "200")]), volume(50, 200, 100));
		// From the clamped peak.
		assert_eq!(calibration(&[("rlHdrPeakNits", "9000")]), volume(50, 4000, 1600));
	}

	#[test]
	fn levels_are_clamped_to_a_display() {
		assert_eq!(calibration(&[("rlHdrPeakNits", "150")]), volume(50, 200, 100));
		assert_eq!(calibration(&[("rlHdrPeakNits", "1")]), volume(50, 200, 100));
		assert_eq!(calibration(&[("rlHdrPeakNits", "10000")]), volume(50, 4000, 1600));
		// The full-frame level is never more than the peak, nor 2000.
		assert_eq!(
			calibration(&[("rlHdrPeakNits", "300"), ("rlHdrMaxFallNits", "350")]),
			volume(50, 300, 300)
		);
		assert_eq!(
			calibration(&[("rlHdrPeakNits", "4000"), ("rlHdrMaxFallNits", "3000")]),
			volume(50, 4000, 2000)
		);
		assert_eq!(
			calibration(&[("rlHdrPeakNits", "600"), ("rlHdrMaxFallNits", "1")]),
			volume(50, 600, 100)
		);
		assert_eq!(
			calibration(&[("rlHdrPeakNits", "600"), ("rlHdrMinMillinits", "501")]),
			volume(500, 600, 240)
		);
		assert_eq!(
			calibration(&[("rlHdrPeakNits", "600"), ("rlHdrMinMillinits", "10000")]),
			volume(500, 600, 240)
		);
	}

	#[test]
	fn a_bad_value_drops_the_whole_calibration() {
		for peak in ["0", "10001", "+600", "-600", "6e2", "600.0", "", "abc", "99999999999"] {
			assert_eq!(calibration(&[("rlHdrPeakNits", peak)]), None, "{peak:?}");
		}
		for fall in ["0", "10001", "abc", ""] {
			assert_eq!(
				calibration(&[("rlHdrPeakNits", "600"), ("rlHdrMaxFallNits", fall)]),
				None,
				"{fall:?}"
			);
		}
		for min in ["10001", "-1", "0.05", ""] {
			assert_eq!(
				calibration(&[("rlHdrPeakNits", "600"), ("rlHdrMinMillinits", min)]),
				None,
				"{min:?}"
			);
		}
	}

	#[test]
	fn apps_get_the_calibration_in_protocol_units() {
		let display = volume(50, 600, 240).unwrap().display_luminance();
		assert_eq!(
			display,
			ferriscope::DisplayLuminance {
				min: 500,
				max: 600,
				max_frame_average: 240,
			}
		);
	}
}
