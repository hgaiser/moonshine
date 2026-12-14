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

/// What a client asked for at launch, beyond the stock parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchExtensions {}

impl LaunchExtensions {
	/// Takes the extension parameters out of a `/launch` or `/resume` query.
	pub fn from_params(_params: &mut HashMap<String, String>) -> Self {
		Self {}
	}
}

/// Control message types the host accepts from any client, in `a=x-rl-control`.
const CONTROL_IDS: &[u16] = &[];

/// The control message types the host accepts for a session launched with `launch`.
pub fn control_ids(_launch: &LaunchExtensions) -> Vec<u16> {
	CONTROL_IDS.to_vec()
}

/// The extension lines of the DESCRIBE answer, each ending in a newline.
pub fn describe_lines(launch: &LaunchExtensions) -> String {
	let mut lines = String::new();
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
	format!("<RustHostVersion>{RUST_HOST_VERSION}</RustHostVersion>")
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn no_control_line_without_ids() {
		assert_eq!(describe_lines(&LaunchExtensions::default()), "");
	}
}
