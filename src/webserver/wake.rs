//! `GET wake` of the native API: the network adapters a magic packet can wake this computer
//! through, and how the computer sleeps.
//!
//! The wake-on-LAN mode of an adapter takes root to read. Its driver also marks the device as one
//! that may wake the computer while the mode is on, and everyone can read that mark.

use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;

use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

const NET: &str = "/sys/class/net";
const POWER: &str = "/sys/power";
/// `ARPHRD_ETHER`, which Wi-Fi adapters have too.
const ETHERNET: &str = "1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Target {
	mac: String,
	kind: &'static str,
	connected: bool,
	/// The device came in through this adapter.
	route: bool,
	/// The broadcast addresses of its IPv4 networks.
	broadcasts: Vec<Ipv4Addr>,
	state: &'static str,
	checks: Vec<Check>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct Check {
	id: &'static str,
	state: &'static str,
}

/// An address of an adapter and its network's broadcast address.
struct Address {
	adapter: String,
	ip: IpAddr,
	broadcast: Option<Ipv4Addr>,
}

/// The answer to a device that reached this computer at `local`.
pub(super) fn status(local: Option<IpAddr>) -> serde_json::Value {
	let addresses: Vec<Address> = if_addrs::get_if_addrs()
		.unwrap_or_default()
		.into_iter()
		.map(|interface| Address {
			ip: interface.ip(),
			broadcast: match &interface.addr {
				if_addrs::IfAddr::V4(v4) => v4.broadcast,
				if_addrs::IfAddr::V6(_) => None,
			},
			adapter: interface.name,
		})
		.collect();
	report(
		targets(Path::new(NET), &addresses, local),
		&read(&Path::new(POWER).join("state")),
		&read(&Path::new(POWER).join("mem_sleep")),
	)
}

fn report(targets: Vec<Target>, states: &str, suspend: &str) -> serde_json::Value {
	let has = |list: &str, name: &str| {
		list.split_whitespace()
			.any(|word| word.trim_matches(['[', ']']) == name)
	};
	// A computer that suspends without S3 stays in a light sleep, as Modern Standby does.
	let s3 = has(states, "mem") && has(suspend, "deep");
	let primary = targets
		.iter()
		.find(|target| target.route)
		.or_else(|| targets.iter().find(|target| target.connected))
		.map(|target| target.mac.clone());
	let mut answer = json!({
		"primary": primary,
		"targets": targets,
		"system": {
			"sleep": if s3 { "s3" } else { "none" },
			"modern_standby": !s3 && has(suspend, "s2idle"),
			"hibernate": has(states, "disk"),
			"fast_startup": "off",
			"shutdown_wake": "firmware_unknown",
		},
		// The desktop puts the computer to sleep, not Moonshine.
		"idle_sleep": { "state": "off", "minutes": 0, "reason": null },
	});
	let digest = Sha256::digest(answer.to_string().as_bytes());
	// JavaScript's exact integers, for clients that read a number as a double.
	let revision = u64::from_be_bytes(digest[..8].try_into().expect("eight bytes")) >> 11;
	answer["revision"] = revision.into();
	answer
}

/// The physical adapters in `net`, by name.
fn targets(net: &Path, addresses: &[Address], local: Option<IpAddr>) -> Vec<Target> {
	let Ok(adapters) = std::fs::read_dir(net) else {
		return Vec::new();
	};
	let mut names: Vec<String> = adapters
		.filter_map(|adapter| adapter.ok()?.file_name().into_string().ok())
		.collect();
	names.sort();
	names
		.into_iter()
		.filter_map(|name| {
			let adapter = net.join(&name);
			// Virtual adapters have no device.
			if !adapter.join("device").exists() || read(&adapter.join("type")) != ETHERNET {
				return None;
			}
			let wifi = adapter.join("wireless").exists() || adapter.join("phy80211").exists();
			// The adapter's own address: a connection can use a random one.
			let mac = Some(read(&adapter.join("perm_address")))
				.filter(|mac| !mac.is_empty())
				.unwrap_or_else(|| read(&adapter.join("address")));
			let may_wake = read(&adapter.join("device/power/wakeup"));
			let (check, state) = match (may_wake.as_str(), wifi) {
				("enabled", false) => ("ok", "ready"),
				("enabled", true) => ("ok", "experimental"),
				("disabled", _) => ("error", "needs_setup"),
				_ => ("unknown", "unknown"),
			};
			let own = |address: &&Address| address.adapter == name;
			Some(Target {
				mac,
				kind: if wifi { "wifi" } else { "ethernet" },
				connected: read(&adapter.join("operstate")) == "up",
				route: local.is_some_and(|local| addresses.iter().filter(own).any(|address| address.ip == local)),
				broadcasts: addresses
					.iter()
					.filter(own)
					.filter_map(|address| address.broadcast)
					.collect(),
				state,
				checks: vec![Check {
					id: "wake_enabled",
					state: check,
				}],
			})
		})
		.collect()
}

fn read(path: &Path) -> String {
	std::fs::read_to_string(path).unwrap_or_default().trim().to_string()
}

#[cfg(test)]
mod tests {
	use super::*;

	fn adapter(net: &Path, name: &str, files: &[(&str, &str)]) {
		for (file, text) in files {
			let path = net.join(name).join(file);
			std::fs::create_dir_all(path.parent().unwrap()).unwrap();
			std::fs::write(path, format!("{text}\n")).unwrap();
		}
	}

	#[test]
	fn physical_adapters_are_targets() {
		let dir = tempfile::tempdir().unwrap();
		let net = dir.path();
		adapter(
			net,
			"enp2s0",
			&[
				("type", "1"),
				("address", "aa:bb:cc:dd:ee:01"),
				("operstate", "up"),
				("device/power/wakeup", "enabled"),
			],
		);
		adapter(
			net,
			"wlan0",
			&[
				("type", "1"),
				("address", "aa:bb:cc:dd:ee:02"),
				("operstate", "down"),
				("wireless/x", ""),
				("device/power/wakeup", "disabled"),
			],
		);
		adapter(net, "tailscale0", &[("type", "65534"), ("address", "")]);
		adapter(net, "docker0", &[("type", "1"), ("address", "aa:bb:cc:dd:ee:03")]);
		let addresses = [
			Address {
				adapter: "enp2s0".into(),
				ip: "192.168.1.5".parse().unwrap(),
				broadcast: Some("192.168.1.255".parse().unwrap()),
			},
			Address {
				adapter: "tailscale0".into(),
				ip: "100.64.0.1".parse().unwrap(),
				broadcast: None,
			},
		];
		let found = targets(net, &addresses, "192.168.1.5".parse().ok());
		assert_eq!(found.len(), 2);
		assert_eq!((found[0].kind, found[0].state), ("ethernet", "ready"));
		assert!(found[0].connected && found[0].route);
		assert_eq!(found[0].broadcasts, ["192.168.1.255".parse::<Ipv4Addr>().unwrap()]);
		assert_eq!((found[1].kind, found[1].state), ("wifi", "needs_setup"));
		assert!(!found[1].connected && !found[1].route);

		// Through a VPN, no adapter is the route, and the connected one is still the primary.
		let found = targets(net, &addresses, "100.64.0.1".parse().ok());
		assert!(found.iter().all(|target| !target.route));
		let answer = report(found, "freeze mem disk", "s2idle [deep]");
		assert_eq!(answer["primary"], "aa:bb:cc:dd:ee:01");
		assert_eq!(answer["system"]["sleep"], "s3");
		assert_eq!(answer["system"]["modern_standby"], false);
		assert_eq!(answer["system"]["hibernate"], true);
		assert_ne!(answer["revision"], 0);
	}

	#[test]
	fn a_computer_without_s3_has_a_light_sleep_only() {
		let answer = report(Vec::new(), "freeze mem", "[s2idle]");
		assert_eq!(answer["primary"], serde_json::Value::Null);
		assert_eq!(answer["system"]["sleep"], "none");
		assert_eq!(answer["system"]["modern_standby"], true);
		assert_eq!(answer["system"]["hibernate"], false);
	}
}
