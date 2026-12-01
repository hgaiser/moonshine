use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

/// What Moonshine remembers about a paired device, keyed by its certificate fingerprint.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceRecord {
	/// Name the user gave the device. Empty until the user names it.
	pub name: String,

	/// When the device paired, in seconds since the Unix epoch. Zero when unknown.
	pub paired_at: u64,

	/// When the device last made a request, in seconds since the Unix epoch. Zero when unknown.
	pub last_seen: u64,

	/// Pace outgoing video packets for this device to avoid microburst drops on
	/// shallow-buffered links (such as USB Ethernet adapters or 100 Mb/s ports).
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub packet_pacing: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StateData {
	unique_id: String,
	#[serde(default)]
	clients: HashSet<String>,
	#[serde(default)]
	paired_certs: HashSet<String>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	devices: BTreeMap<String, DeviceRecord>,
	/// Whether the control panel opens its guide at start. Kept here, not in the browser, so one
	/// choice holds for every browser.
	#[serde(default = "show_guide_default")]
	show_guide: bool,
}

fn show_guide_default() -> bool {
	true
}

impl StateData {
	fn new() -> Self {
		Self {
			unique_id: uuid::Uuid::new_v4().to_string(),
			clients: Default::default(),
			paired_certs: Default::default(),
			devices: Default::default(),
			show_guide: show_guide_default(),
		}
	}
}

#[derive(Clone)]
pub struct PersistentState {
	data: Arc<RwLock<StateData>>,
	path: PathBuf,
}

impl PersistentState {
	pub(crate) fn new() -> Result<Self, ()> {
		let path = dirs::data_dir()
			.ok_or_else(|| tracing::error!("Failed to get data directory."))?
			.join("moonshine")
			.join("state.toml");
		Self::open(path)
	}

	fn open(path: PathBuf) -> Result<Self, ()> {
		let data = if path.exists() {
			let serialized =
				std::fs::read_to_string(&path).map_err(|e| tracing::error!("Failed to read state file: {e}"))?;
			let data: StateData = toml::from_str(&serialized)
				.map_err(|e| tracing::error!("Failed to parse state file at '{}': {e}", path.display()))?;

			tracing::debug!("Successfully loaded state from {:?}", path);
			tracing::trace!("State: {data:?}");

			data
		} else {
			StateData::new()
		};

		let state = Self {
			data: Arc::new(RwLock::new(data)),
			path,
		};
		state.save()?;

		Ok(state)
	}

	pub fn get_uuid(&self) -> Result<String, ()> {
		let data = self
			.data
			.read()
			.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
		Ok(data.unique_id.clone())
	}

	pub(crate) fn save(&self) -> Result<(), ()> {
		let data = self
			.data
			.read()
			.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
		let parent_dir = self
			.path
			.parent()
			.ok_or_else(|| tracing::warn!("Failed to get state dir for file {:?}", self.path))?;
		std::fs::create_dir_all(parent_dir).map_err(|e| tracing::warn!("Failed to create state dir: {e}"))?;

		std::fs::write(
			&self.path,
			toml::to_string_pretty(&*data).map_err(|e| tracing::warn!("Failed to serialize state: {e}"))?,
		)
		.map_err(|e| tracing::warn!("Failed to save state file: {e}"))
	}

	pub(crate) fn has_client(&self, client: String) -> Result<bool, ()> {
		let data = self
			.data
			.read()
			.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
		Ok(data.clients.contains(&client))
	}

	pub(crate) fn add_client(&self, client: String) -> Result<bool, ()> {
		let has_client = {
			let mut data = self
				.data
				.write()
				.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
			if data.clients.contains(&client) {
				tracing::warn!("Failed to add client ('{client}'), client already exists.");
				false
			} else {
				data.clients.insert(client);
				true
			}
		};
		if has_client {
			self.save()?;
		}
		Ok(has_client)
	}

	pub(crate) fn has_paired_cert(&self, fingerprint: String) -> Result<bool, ()> {
		let data = self
			.data
			.read()
			.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
		Ok(data.paired_certs.contains(&fingerprint))
	}

	pub(crate) fn add_paired_cert(&self, fingerprint: String) -> Result<bool, ()> {
		let inserted = {
			let mut data = self
				.data
				.write()
				.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
			data.paired_certs.insert(fingerprint)
		};
		if inserted {
			self.save()?;
		} else {
			tracing::warn!("Failed to add paired cert, already exists.");
		}
		Ok(inserted)
	}

	/// What is known about one paired certificate, or `None` when it is not paired.
	pub(crate) fn device(&self, fingerprint: &str) -> Result<Option<DeviceRecord>, ()> {
		let data = self
			.data
			.read()
			.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
		if !data.paired_certs.contains(fingerprint) {
			return Ok(None);
		}
		Ok(Some(data.devices.get(fingerprint).cloned().unwrap_or_default()))
	}

	/// The paired certificates and what is known about each of them.
	pub(crate) fn paired_devices(&self) -> Result<Vec<(String, DeviceRecord)>, ()> {
		let data = self
			.data
			.read()
			.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
		let mut devices: Vec<(String, DeviceRecord)> = data
			.paired_certs
			.iter()
			.map(|fingerprint| {
				let record = data.devices.get(fingerprint).cloned().unwrap_or_default();
				(fingerprint.clone(), record)
			})
			.collect();
		devices.sort_by(|a, b| b.1.paired_at.cmp(&a.1.paired_at).then_with(|| a.0.cmp(&b.0)));
		Ok(devices)
	}

	/// Change what is known about a paired certificate, then save when anything changed and
	/// `persist` returns true for the old and new record.
	pub(crate) fn update_device(
		&self,
		fingerprint: &str,
		update: impl FnOnce(&mut DeviceRecord),
		persist: impl FnOnce(&DeviceRecord, &DeviceRecord) -> bool,
	) -> Result<bool, ()> {
		let save = {
			let mut data = self
				.data
				.write()
				.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
			if !data.paired_certs.contains(fingerprint) {
				return Ok(false);
			}
			let record = data.devices.entry(fingerprint.to_string()).or_default();
			let old = record.clone();
			update(record);
			*record != old && persist(&old, record)
		};
		if save {
			self.save()?;
		}
		Ok(true)
	}

	/// Whether the control panel opens its guide at start.
	pub(crate) fn show_guide(&self) -> Result<bool, ()> {
		let data = self
			.data
			.read()
			.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
		Ok(data.show_guide)
	}

	/// Set whether the control panel opens its guide at start, and save when it changed.
	pub(crate) fn set_show_guide(&self, show: bool) -> Result<(), ()> {
		let changed = {
			let mut data = self
				.data
				.write()
				.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
			std::mem::replace(&mut data.show_guide, show) != show
		};
		if changed {
			self.save()?;
		}
		Ok(())
	}

	/// Forget a paired certificate. Returns whether it was paired.
	pub(crate) fn remove_paired_cert(&self, fingerprint: &str) -> Result<bool, ()> {
		let removed = {
			let mut data = self
				.data
				.write()
				.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
			data.devices.remove(fingerprint);
			data.paired_certs.remove(fingerprint)
		};
		if removed {
			self.save()?;
		}
		Ok(removed)
	}

	// pub fn remove_client(&self, client: String) -> Result<bool, ()> {
	// 	let mut data = self.data.write().map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
	// 	if !data.clients.contains(&client) {
	// 		tracing::error!("Failed to remove client ('{client}'), client doesn't exist.");
	// 		return Ok(false);
	// 	}
	// 	data.clients.shift_remove(&client);
	// 	self.save()?;
	// 	Ok(true)
	// }
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn device_record_packet_pacing_defaults_off_and_omits_when_false() {
		let legacy: DeviceRecord = toml::from_str(
			r#"
			name = "Living room TV"
			paired_at = 100
			last_seen = 200
			"#,
		)
		.unwrap();
		assert!(!legacy.packet_pacing);

		let serialized = toml::to_string(&legacy).unwrap();
		assert!(!serialized.contains("packet_pacing"), "{serialized}");

		let paced = DeviceRecord {
			packet_pacing: true,
			..legacy
		};
		let serialized = toml::to_string(&paced).unwrap();
		assert!(serialized.contains("packet_pacing = true"), "{serialized}");
		let round_tripped: DeviceRecord = toml::from_str(&serialized).unwrap();
		assert_eq!(round_tripped, paced);
	}

	#[test]
	fn device_packet_pacing_persists_across_reloads() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("state.toml");
		let fp = "deadbeef";

		let state = PersistentState::open(path.clone()).unwrap();
		assert_eq!(state.device(fp).unwrap(), None);
		assert!(
			!state
				.update_device(fp, |r| r.packet_pacing = true, |_, _| true)
				.unwrap()
		);

		assert!(state.add_paired_cert(fp.to_string()).unwrap());
		assert!(!state.device(fp).unwrap().unwrap().packet_pacing);

		assert!(
			state
				.update_device(fp, |r| r.packet_pacing = true, |_, _| true)
				.unwrap()
		);
		assert!(state.device(fp).unwrap().unwrap().packet_pacing);

		let reloaded = PersistentState::open(path).unwrap();
		assert!(reloaded.device(fp).unwrap().unwrap().packet_pacing);
	}
}
