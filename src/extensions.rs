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

use crate::session::stream::control::extension::RECONFIGURE_MESSAGE;
use crate::session::stream::video::congestion::TRANSPORT_FEEDBACK_MESSAGE;
use crate::session::stream::video::rate::RATE_CHANGE_MESSAGE;

/// What a client asked for at launch, beyond the stock parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchExtensions {
	/// Changes to the bitrate and frame rate during the stream (`rlRateChange=1`, control
	/// message 0x553C).
	pub rate_change: bool,
}

impl LaunchExtensions {
	/// Takes the extension parameters out of a `/launch` or `/resume` query.
	pub fn from_params(params: &mut HashMap<String, String>) -> Self {
		Self {
			rate_change: params.remove("rlRateChange").is_some_and(|value| value == "1"),
		}
	}
}

/// Control message types the host accepts from any client, in `a=x-rl-control`.
const CONTROL_IDS: &[u16] = &[RECONFIGURE_MESSAGE, TRANSPORT_FEEDBACK_MESSAGE];

/// The control message types the host accepts for a session launched with `launch`.
pub fn control_ids(launch: &LaunchExtensions) -> Vec<u16> {
	let mut ids = CONTROL_IDS.to_vec();
	// Listed only for a launch that asked: the client then knows the host answers each request.
	if launch.rate_change {
		ids.push(RATE_CHANGE_MESSAGE);
	}
	ids
}

/// The extension lines of the DESCRIBE answer, each ending in a newline.
pub fn describe_lines(launch: &LaunchExtensions) -> String {
	// Client roaming, wire format version 1.
	let mut lines = String::from("a=x-rl-roaming:1\n");
	let ids = control_ids(launch);
	if !ids.is_empty() {
		let ids: Vec<String> = ids.iter().map(|id| format!("0x{id:04X}")).collect();
		lines.push_str(&format!("a=x-rl-control:{}\n", ids.join(",")));
	}
	lines
}

/// The protocol level Moonshine reports as `RustHostVersion`. Nightjar takes a host that sends
/// it for a Rubylight host and reads the extensions from the other fields; it compares the
/// version only for PyroWave (2.0.0 or later) and host display modes (2.2.1 or later).
const RUST_HOST_VERSION: &str = "3.0.0";

/// The extension fields of `/serverinfo`.
pub fn serverinfo_fields() -> String {
	format!(
		"<RustHostVersion>{RUST_HOST_VERSION}</RustHostVersion>\
		 <ControllerIdentityVersion>1</ControllerIdentityVersion>\
		 <AudioLayouts>15</AudioLayouts>"
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn every_launch_lists_roaming_and_its_messages() {
		assert_eq!(
			describe_lines(&LaunchExtensions::default()),
			"a=x-rl-roaming:1\na=x-rl-control:0x5532,0x5547\n"
		);
	}

	#[test]
	fn a_rate_change_launch_lists_its_message() {
		let mut params = HashMap::from([("rlRateChange".to_string(), "1".to_string())]);
		let launch = LaunchExtensions::from_params(&mut params);
		assert!(params.is_empty());
		assert_eq!(
			describe_lines(&launch),
			"a=x-rl-roaming:1\na=x-rl-control:0x5532,0x5547,0x553C\n"
		);
	}
}
