//! What a client asks for in `/launch` and `/resume`, read from the query's parameters.
//!
//! An `Err` is the message for the client: a required parameter is missing or malformed.

use std::collections::HashMap;
use std::fmt::Display;
use std::str::FromStr;

use crate::extensions::{LaunchExtensions, SECOND_SCREEN, gamepad_choice};
use crate::session::SessionKeyData;
use crate::session::manager::GuestChoices;
use crate::session::stream::audio::{AudioChannels, SurroundParams};
use crate::session::stream::control::guests::GuestMedia;

type Params = HashMap<String, String>;

/// Stereo: two channels, front left and front right.
const STEREO: u32 = 0x30002;

/// A `/launch` that starts an application.
pub(super) struct LaunchRequest {
	pub application_id: i32,
	/// The application's UUID, from a client that knows it. It wins over the ID.
	pub application_uuid: Option<String>,
	pub resolution: (u32, u32),
	pub refresh_rate_millihz: u32,
	pub key: Vec<u8>,
	pub key_id: i64,
	pub audio_channels: AudioChannels,
	pub audio_channel_mask: u32,
	pub surround_params: Option<SurroundParams>,
	pub hdr: bool,
	/// The number of gamepads the client has (`gcmap`, a bit for each).
	pub gamepads: usize,
	pub extensions: LaunchExtensions,
	/// Whether the user agreed to close the running game, from a client that asks them.
	pub replace: Option<bool>,
}

impl LaunchRequest {
	pub fn parse(mut params: Params) -> Result<Self, String> {
		let application_id = parsed(&required(&mut params, "appid", "launch")?, "application ID")?;
		let application_uuid = params.remove("appuuid");
		let mode = required(&mut params, "mode", "launch")?;
		let parts: Vec<&str> = mode.split('x').collect();
		let [width, height, rate] = parts[..] else {
			return Err(format!("Expected mode in format WxHxR, but got '{mode}'."));
		};
		let resolution = (parsed(width, "width")?, parsed(height, "height")?);
		// Apollo-family clients send a fractional rate, such as 59.94.
		let refresh_rate_millihz =
			parse_refresh_rate(rate).ok_or_else(|| format!("Failed to parse refresh rate '{rate}'."))?;
		let (key, key_id) = input_key(&mut params, "launch")?;
		let audio = number(&params, "surroundAudioInfo").unwrap_or(STEREO);
		Ok(Self {
			application_id,
			application_uuid,
			resolution,
			refresh_rate_millihz,
			key,
			key_id,
			audio_channels: channels(audio),
			audio_channel_mask: audio >> 16,
			surround_params: SurroundParams::parse_optional(params.remove("surroundParams").as_deref()),
			hdr: number(&params, "hdrMode").is_some_and(|mode| mode != 0),
			gamepads: number(&params, "gcmap").map_or(0, |mask| mask.count_ones() as usize),
			replace: params.get("rlConfirmReplace").map(|value| value == "1"),
			extensions: LaunchExtensions::from_params(&mut params),
		})
	}
}

/// A `/resume`, or a `/launch` that joins the running game.
pub(super) struct ResumeRequest {
	pub keys: SessionKeyData,
	/// The audio layout and dynamic range it can play, when it says so.
	pub audio_channels: Option<AudioChannels>,
	pub hdr: Option<bool>,
	/// What it picked, for when it joins as a guest.
	pub choices: GuestChoices,
}

impl ResumeRequest {
	/// Whether a `/launch` joins the running game: input only, microphone only and a second screen
	/// start no application.
	pub fn joins(params: &Params) -> bool {
		flag(params, "input_only") || flag(params, SECOND_SCREEN)
	}

	pub fn parse(mut params: Params) -> Result<Self, String> {
		let (key, key_id) = input_key(&mut params, "resume")?;
		Ok(Self {
			keys: SessionKeyData::new(key, key_id),
			audio_channels: number(&params, "surroundAudioInfo").map(channels),
			hdr: number(&params, "hdrMode").map(|mode| mode != 0),
			choices: GuestChoices {
				media: GuestMedia::of(flag(&params, "input_only"), flag(&params, "rlMicOnly")),
				gamepad: gamepad_choice(params.get("rlGamepad").map(String::as_str)),
				second_screen: flag(&params, SECOND_SCREEN),
			},
		})
	}
}

fn required(params: &mut Params, name: &str, request: &str) -> Result<String, String> {
	params
		.remove(name)
		.ok_or_else(|| format!("Expected '{name}' in {request} request, got {:?}.", params.keys()))
}

fn parsed<T: FromStr<Err: Display>>(value: &str, what: &str) -> Result<T, String> {
	value.parse().map_err(|e| format!("Failed to parse {what}: {e}"))
}

/// A number that a client may leave out. One that does not parse counts as left out.
fn number(params: &Params, name: &str) -> Option<u32> {
	params.get(name)?.parse().ok()
}

fn flag(params: &Params, name: &str) -> bool {
	params.get(name).is_some_and(|value| value == "1")
}

/// The key of the streams and its ID.
fn input_key(params: &mut Params, request: &str) -> Result<(Vec<u8>, i64), String> {
	let key = hex::decode(required(params, "rikey", request)?)
		.map_err(|e| format!("Failed to decode remote input key: {e}"))?;
	let key_id = parsed(&required(params, "rikeyid", request)?, "remote input key ID")?;
	Ok((key, key_id))
}

fn channels(audio: u32) -> AudioChannels {
	AudioChannels::from_wire_or_stereo((audio & 0xFFFF) as u8)
}

/// Bind a TCP listener for the webserver. When the address is IPv6 we disable
/// `IPV6_V6ONLY` so the single socket also accepts IPv4-mapped connections. This
/// lets clients reach us over whichever family mDNS advertised (avahi publishes
/// both an A and AAAA record), avoiding the "online/offline" flip-flop that
/// happens when one family has no listener.
/// A refresh rate in hertz, such as `60` or `59.94`, in thousandths of a hertz. Digits after
/// the third decimal are ignored. `None` outside 1 to 1000 Hz.
fn parse_refresh_rate(value: &str) -> Option<u32> {
	let (whole, fraction) = value.trim().split_once('.').unwrap_or((value.trim(), ""));
	if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) || !fraction.bytes().all(|b| b.is_ascii_digit()) {
		return None;
	}
	let whole: u32 = whole.parse().ok().filter(|hz| *hz <= 1000)?;
	let mut thousandths = 0;
	for (i, digit) in fraction.bytes().take(3).enumerate() {
		thousandths += u32::from(digit - b'0') * 10u32.pow(2 - i as u32);
	}
	Some(whole * 1000 + thousandths).filter(|millihz| (1000..=1_000_000).contains(millihz))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn refresh_rates_parse_to_millihertz() {
		assert_eq!(parse_refresh_rate("60"), Some(60_000));
		assert_eq!(parse_refresh_rate("59.94"), Some(59_940));
		assert_eq!(parse_refresh_rate("119.880"), Some(119_880));
		assert_eq!(parse_refresh_rate("23.9761"), Some(23_976));
		assert_eq!(parse_refresh_rate("0"), None);
		assert_eq!(parse_refresh_rate("1001"), None);
		assert_eq!(parse_refresh_rate("-60"), None);
		assert_eq!(parse_refresh_rate("60."), Some(60_000));
		assert_eq!(parse_refresh_rate(".5"), None);
		assert_eq!(parse_refresh_rate("6O"), None);
	}

	fn params(query: &str) -> Params {
		url::form_urlencoded::parse(query.as_bytes()).into_owned().collect()
	}

	#[test]
	fn a_launch_needs_an_app_a_mode_and_a_key() {
		let query = "appid=7&mode=1920x1080x59.94&rikey=00ff&rikeyid=-5";
		let launch = LaunchRequest::parse(params(query)).unwrap();
		assert_eq!((launch.application_id, launch.resolution), (7, (1920, 1080)));
		assert_eq!((launch.refresh_rate_millihz, launch.key_id), (59_940, -5));
		assert_eq!((launch.key, launch.hdr, launch.replace), (vec![0, 255], false, None));
		assert_eq!(
			(launch.audio_channels, launch.audio_channel_mask),
			(AudioChannels::Stereo, 3)
		);
		for missing in ["appid", "mode", "rikey", "rikeyid"] {
			let mut params = params(query);
			params.remove(missing);
			let message = LaunchRequest::parse(params).err().unwrap();
			assert!(message.contains(missing), "{message}");
		}
		for wrong in ["mode=1920x1080", "mode=ax1080x60", "rikey=0", "appid=x"] {
			let (name, value) = wrong.split_once('=').unwrap();
			let mut params = params(query);
			params.insert(name.into(), value.into());
			assert!(LaunchRequest::parse(params).is_err(), "{wrong}");
		}
	}

	#[test]
	fn a_resume_says_what_it_joins_with() {
		let resume = ResumeRequest::parse(params("rikey=00&rikeyid=1")).unwrap();
		assert_eq!((resume.audio_channels, resume.hdr), (None, None));
		assert_eq!(resume.choices.media, GuestMedia::Full);
		let query = params("rikey=00&rikeyid=1&input_only=1&rlMicOnly=1&hdrMode=1");
		assert!(ResumeRequest::joins(&query));
		let resume = ResumeRequest::parse(query).unwrap();
		assert_eq!((resume.choices.media, resume.hdr), (GuestMedia::MicOnly, Some(true)));
	}
}
