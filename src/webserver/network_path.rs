//! `GET /api/network-path`: whether a device reaches this computer directly or through a relay.
//!
//! Tailscale tells it for the devices of its network. Any other address is `unknown`: a direct
//! path is not claimed where nothing says so.

use std::net::IpAddr;
use std::time::Duration;

use serde_json::{Value, json};

/// The path of the route.
pub(super) const PATH: &str = "/api/network-path";
/// The version in `/serverinfo`'s `NetworkPathVersion` and in the answer.
pub(super) const VERSION: u32 = 1;
/// How long Tailscale has to answer; the client waits four seconds.
const TIMEOUT: Duration = Duration::from_secs(2);

/// The answer for the device at `peer`.
pub(super) async fn answer(peer: Option<IpAddr>) -> Value {
	let kind = match peer.filter(is_tailscale) {
		Some(peer) => tailscale_status().await.and_then(|status| kind(&status, peer)),
		None => None,
	};
	json!({ "version": VERSION, "kind": kind.unwrap_or("unknown") })
}

/// Whether an address is of Tailscale's ranges: 100.64.0.0/10 or fd7a:115c:a1e0::/48.
fn is_tailscale(address: &IpAddr) -> bool {
	match address {
		IpAddr::V4(v4) => v4.octets()[0] == 100 && v4.octets()[1] & 0xc0 == 64,
		IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
	}
}

async fn tailscale_status() -> Option<Value> {
	let output = tokio::process::Command::new("tailscale")
		.args(["status", "--json"])
		.stdin(std::process::Stdio::null())
		.stderr(std::process::Stdio::null())
		.kill_on_drop(true)
		.output();
	let output = match tokio::time::timeout(TIMEOUT, output).await {
		Ok(Ok(output)) => output,
		Ok(Err(e)) => {
			tracing::debug!("Cannot run tailscale: {e}");
			return None;
		},
		Err(_) => {
			tracing::debug!("Tailscale did not answer in time.");
			return None;
		},
	};
	serde_json::from_slice(&output.stdout).ok()
}

/// How the peer at `address` is reached, by Tailscale's `status`.
fn kind(status: &Value, address: IpAddr) -> Option<&'static str> {
	let set = |peer: &Value, field: &str| peer[field].as_str().is_some_and(|value| !value.is_empty());
	let peer = status["Peer"].as_object()?.values().find(|peer| {
		peer["TailscaleIPs"].as_array().is_some_and(|addresses| {
			addresses
				.iter()
				.filter_map(Value::as_str)
				.any(|text| text.parse() == Ok(address))
		})
	})?;
	// `Relay` is the peer's home relay also while the path is direct.
	if set(peer, "CurAddr") {
		Some("direct")
	} else if set(peer, "PeerRelay") {
		Some("peer_relay")
	} else {
		set(peer, "Relay").then_some("relay")
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn tailscale_tells_the_path_of_its_peers() {
		let peer = |ip: &str, current: &str, peer_relay: &str| json!({ "TailscaleIPs": [ip, "fd7a:115c:a1e0::9"], "CurAddr": current, "PeerRelay": peer_relay, "Relay": "ams" });
		let status = json!({ "Peer": {
			"a": peer("100.64.0.1", "192.0.2.1:41641", ""),
			"b": peer("100.64.0.2", "", "192.0.2.7:7000:vni:3"),
			"c": peer("100.64.0.3", "", ""),
			"d": { "TailscaleIPs": ["100.64.0.4"], "CurAddr": "", "Relay": "" },
		} });
		let kind = |ip: &str| kind(&status, ip.parse().unwrap());
		assert_eq!(kind("100.64.0.1"), Some("direct"));
		assert_eq!(kind("100.64.0.2"), Some("peer_relay"));
		assert_eq!(kind("100.64.0.3"), Some("relay"));
		assert_eq!(kind("100.64.0.4"), None);
		assert_eq!(kind("100.64.0.5"), None);
	}

	#[tokio::test]
	async fn other_networks_are_unknown() {
		for ip in ["192.168.1.2", "100.128.0.1", "100.63.0.1", "fd00::1"] {
			assert!(!is_tailscale(&ip.parse().unwrap()), "{ip}");
			assert_eq!(answer(ip.parse().ok()).await["kind"], "unknown");
		}
		assert!(is_tailscale(&"100.127.0.1".parse().unwrap()));
		assert!(is_tailscale(&"fd7a:115c:a1e0:1::1".parse().unwrap()));
	}
}
