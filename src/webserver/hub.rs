//! Hub Sync: stream profiles that a user's devices keep on this computer, so each device finds
//! the others' (`hub/snapshot`, `hub/profiles/{id}`), and digests of the apps' covers
//! (`hub/covers/{app_id}`), so a device fetches a cover only when it changed.
//!
//! A profile belongs to one device (scope `device`: only it changes it) or to every device
//! (scope `shared`). Each change names the revision it starts from (`If-Match`, 0 for a new
//! profile); a change from another revision is refused with the current one, so the device
//! merges and tries again instead of overwriting what another device saved. The profiles live
//! in `hub.json` beside the paired devices' state.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The snapshot's schema.
pub const SCHEMA_VERSION: u32 = 1;
/// The largest profile a device may send.
pub const MAX_PROFILE_BYTES: usize = 64 * 1024;
/// The header with the current revision, on a refused change.
pub const CURRENT_REVISION_HEADER: &str = "x-hub-current-revision";

/// A stored profile, as the snapshot gives it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Profile {
	pub id: String,
	pub revision: u64,
	pub scope: Scope,
	/// The device it belongs to (its certificate fingerprint); empty for a shared profile.
	pub owner_device_uuid: String,
	pub name: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub network_matcher: Option<serde_json::Value>,
	/// The stream's settings, as the device sent them: Moonshine keeps fields it does not know.
	pub stream: serde_json::Map<String, serde_json::Value>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub input_deck_id: Option<String>,
	pub updated_unix_ms: u64,
	/// The device that saved this revision.
	pub updated_by_device: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
	Device,
	Shared,
}

/// `PUT hub/profiles/{id}`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileWrite {
	scope: Scope,
	#[serde(default)]
	owner_device_uuid: Option<String>,
	name: String,
	#[serde(default)]
	network_matcher: Option<serde_json::Value>,
	#[serde(default)]
	stream: serde_json::Map<String, serde_json::Value>,
	#[serde(default)]
	input_deck_id: Option<String>,
}

/// Why a change was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
	/// The profile is at this revision (0: it does not exist).
	Conflict(u64),
	/// It belongs to another device.
	NotOwner,
	/// The write is not valid: why.
	Invalid(&'static str),
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
	/// Counts the changes of the profiles.
	revision: u64,
	profiles: BTreeMap<String, Profile>,
}

/// The profiles, and the covers' digests.
pub struct Hub {
	/// Where the profiles are kept; `None` keeps them in memory only.
	path: Option<PathBuf>,
	store: Mutex<Store>,
	covers: Mutex<HashMap<PathBuf, (CoverKey, Cover)>>,
}

/// What tells that a cover file changed.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CoverKey {
	len: u64,
	modified_ms: u64,
}

/// A cover's digest and facts.
#[derive(Clone, Debug, Serialize)]
pub struct Cover {
	/// `sha256:<hex>`, the cover's `ETag` without its quotes.
	pub etag: String,
	pub bytes: u64,
	pub width: u32,
	pub height: u32,
	pub mime: String,
	pub updated_unix_ms: u64,
}

impl Hub {
	/// The profiles in `hub.json` in Moonshine's data folder.
	pub fn new() -> Self {
		Self::at(dirs::data_dir().map(|dir| dir.join("moonshine").join("hub.json")))
	}

	/// The profiles in the file at `path`.
	pub fn at(path: Option<PathBuf>) -> Self {
		let store = path
			.as_deref()
			.and_then(|path| match std::fs::read(path) {
				Ok(data) => serde_json::from_slice(&data)
					.map_err(|e| tracing::warn!("Failed to read the synced profiles in {}: {e}", path.display()))
					.ok(),
				Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
				Err(e) => {
					tracing::warn!("Failed to read the synced profiles in {}: {e}", path.display());
					None
				},
			})
			.unwrap_or_default();
		Self {
			path,
			store: Mutex::new(store),
			covers: Mutex::default(),
		}
	}

	/// The profiles `caller` sees, and the store's revision: its own and the shared ones, or with
	/// `all_devices`, every device's.
	pub fn profiles(&self, caller: &str, all_devices: bool) -> (Vec<Profile>, u64) {
		let store = self.store.lock().unwrap();
		let profiles = store
			.profiles
			.values()
			.filter(|profile| all_devices || profile.scope == Scope::Shared || profile.owner_device_uuid == caller)
			.cloned()
			.collect();
		(profiles, store.revision)
	}

	/// Save `write` as profile `id`, from revision `base`, for device `caller`.
	pub fn put(&self, id: &str, base: u64, write: ProfileWrite, caller: &str, now_ms: u64) -> Result<Profile, Refused> {
		if write.name.trim().is_empty() || write.name.len() > 256 {
			return Err(Refused::Invalid("A profile needs a name of at most 256 bytes."));
		}
		if write
			.network_matcher
			.as_ref()
			.is_some_and(|matcher| !matcher.is_object() && !matcher.is_null())
		{
			return Err(Refused::Invalid("The network matcher is an object."));
		}
		let owner = match write.scope {
			Scope::Shared => String::new(),
			Scope::Device => match write.owner_device_uuid.as_deref() {
				None | Some("") => caller.to_string(),
				Some(owner) if owner.eq_ignore_ascii_case(caller) => caller.to_string(),
				Some(_) => return Err(Refused::NotOwner),
			},
		};
		let mut store = self.store.lock().unwrap();
		let current = store.profiles.get(id);
		if current.is_some_and(|profile| profile.scope == Scope::Device && profile.owner_device_uuid != caller) {
			return Err(Refused::NotOwner);
		}
		let revision = current.map_or(0, |profile| profile.revision);
		if base != revision {
			return Err(Refused::Conflict(revision));
		}
		let profile = Profile {
			id: id.to_string(),
			revision: revision + 1,
			scope: write.scope,
			owner_device_uuid: owner,
			name: write.name,
			network_matcher: write.network_matcher.filter(|matcher| !matcher.is_null()),
			stream: write.stream,
			input_deck_id: write.input_deck_id,
			updated_unix_ms: now_ms,
			updated_by_device: caller.to_string(),
		};
		store.profiles.insert(id.to_string(), profile.clone());
		store.revision += 1;
		self.save(&store);
		Ok(profile)
	}

	/// Delete profile `id` at revision `base`: whether it existed, and the store's revision.
	pub fn delete(&self, id: &str, base: u64, caller: &str) -> Result<(bool, u64), Refused> {
		let mut store = self.store.lock().unwrap();
		let Some(current) = store.profiles.get(id) else {
			return Ok((false, store.revision));
		};
		if current.scope == Scope::Device && current.owner_device_uuid != caller {
			return Err(Refused::NotOwner);
		}
		if base != current.revision {
			return Err(Refused::Conflict(current.revision));
		}
		store.profiles.remove(id);
		store.revision += 1;
		self.save(&store);
		Ok((true, store.revision))
	}

	fn save(&self, store: &Store) {
		let Some(path) = &self.path else {
			return;
		};
		let result = serde_json::to_vec_pretty(store)
			.map_err(std::io::Error::other)
			.and_then(|data| {
				if let Some(dir) = path.parent() {
					std::fs::create_dir_all(dir)?;
				}
				let part = path.with_extension("json.part");
				std::fs::write(&part, data)?;
				std::fs::rename(&part, path)
			});
		if let Err(e) = result {
			tracing::warn!("Failed to save the synced profiles in {}: {e}", path.display());
		}
	}

	/// The digest of the cover at `path`, read again only when the file changed.
	pub fn cover(&self, path: &Path) -> Option<Cover> {
		let metadata = std::fs::metadata(path).ok().filter(|metadata| metadata.is_file())?;
		let key = CoverKey {
			len: metadata.len(),
			modified_ms: modified_ms(&metadata),
		};
		if let Some((known, cover)) = self.covers.lock().unwrap().get(path)
			&& *known == key
		{
			return Some(cover.clone());
		}
		let data = std::fs::read(path).ok()?;
		let cover = describe_cover(&data, key.modified_ms)?;
		self.covers
			.lock()
			.unwrap()
			.insert(path.to_path_buf(), (key, cover.clone()));
		Some(cover)
	}
}

/// The digest and facts of a cover's bytes; `None` for a file that is not an image.
pub fn describe_cover(data: &[u8], modified_ms: u64) -> Option<Cover> {
	let format = image::guess_format(data).ok()?;
	let (width, height) = image::ImageReader::with_format(std::io::Cursor::new(data), format)
		.into_dimensions()
		.ok()?;
	Some(Cover {
		etag: format!("sha256:{}", hex::encode(Sha256::digest(data))),
		bytes: data.len() as u64,
		width,
		height,
		mime: format.to_mime_type().to_string(),
		updated_unix_ms: modified_ms,
	})
}

fn modified_ms(metadata: &std::fs::Metadata) -> u64 {
	metadata
		.modified()
		.ok()
		.and_then(|time| time.duration_since(UNIX_EPOCH).ok())
		.map_or(0, |time| time.as_millis() as u64)
}

/// Whether `id` names a profile: 1 to 64 lowercase letters, digits, `-` and `_`, starting with a
/// letter or digit.
pub fn valid_id(id: &str) -> bool {
	!id.is_empty()
		&& id.len() <= 64
		&& id
			.bytes()
			.enumerate()
			.all(|(i, b)| b.is_ascii_lowercase() || b.is_ascii_digit() || (i > 0 && (b == b'-' || b == b'_')))
}

/// The revision in an `If-Match` header: `"5"`, `5` or `W/"5"`.
pub fn parse_if_match(value: &str) -> Option<u64> {
	let value = value.trim();
	let value = value.strip_prefix("W/").unwrap_or(value);
	let value = value
		.strip_prefix('"')
		.and_then(|value| value.strip_suffix('"'))
		.unwrap_or(value);
	value.parse().ok()
}

/// Whether an `If-None-Match` header names `etag` (with its quotes).
pub fn none_match(header: Option<&str>, etag: &str) -> bool {
	header.is_some_and(|header| {
		header
			.split(',')
			.any(|tag| tag.trim() == "*" || tag.trim().trim_start_matches("W/") == etag)
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	fn write(scope: Scope, name: &str) -> ProfileWrite {
		serde_json::from_value(serde_json::json!({
			"scope": scope,
			"name": name,
			"stream": { "width": 1920, "fps": 60, "future_field": true },
		}))
		.unwrap()
	}

	#[test]
	fn changes_start_from_the_current_revision() {
		let hub = Hub::at(None);
		let saved = hub.put("couch", 0, write(Scope::Device, "Couch"), "aa", 1).unwrap();
		assert_eq!((saved.revision, saved.owner_device_uuid.as_str()), (1, "aa"));
		assert_eq!(saved.stream["future_field"], true);
		// A second device that saw nothing of it.
		assert_eq!(
			hub.put("couch", 0, write(Scope::Device, "X"), "aa", 2),
			Err(Refused::Conflict(1))
		);
		let saved = hub.put("couch", 1, write(Scope::Device, "Couch 2"), "aa", 3).unwrap();
		assert_eq!(saved.revision, 2);
		assert_eq!(hub.delete("couch", 1, "aa"), Err(Refused::Conflict(2)));
		assert_eq!(hub.delete("couch", 2, "aa"), Ok((true, 3)));
		assert_eq!(hub.delete("couch", 2, "aa"), Ok((false, 3)));
	}

	#[test]
	fn a_device_profile_is_its_owners() {
		let hub = Hub::at(None);
		hub.put("mine", 0, write(Scope::Device, "Mine"), "aa", 1).unwrap();
		hub.put("ours", 0, write(Scope::Shared, "Ours"), "aa", 1).unwrap();
		assert_eq!(
			hub.put("mine", 1, write(Scope::Device, "Taken"), "bb", 2),
			Err(Refused::NotOwner)
		);
		assert_eq!(hub.delete("mine", 1, "bb"), Err(Refused::NotOwner));
		// Anyone changes a shared profile.
		assert_eq!(
			hub.put("ours", 1, write(Scope::Shared, "Ours 2"), "bb", 2)
				.unwrap()
				.revision,
			2
		);
		let mut other = write(Scope::Device, "Other");
		other.owner_device_uuid = Some("cc".into());
		assert_eq!(hub.put("new", 0, other, "bb", 2), Err(Refused::NotOwner));
		let names = |caller, all| {
			hub.profiles(caller, all)
				.0
				.into_iter()
				.map(|profile| profile.id)
				.collect::<Vec<_>>()
		};
		assert_eq!(names("bb", false), vec!["ours"]);
		assert_eq!(names("aa", false), vec!["mine", "ours"]);
		assert_eq!(names("bb", true), vec!["mine", "ours"]);
	}

	#[test]
	fn profiles_stay_in_their_file() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("hub.json");
		Hub::at(Some(path.clone()))
			.put("couch", 0, write(Scope::Shared, "Couch"), "aa", 1)
			.unwrap();
		let (profiles, revision) = Hub::at(Some(path)).profiles("bb", false);
		assert_eq!((profiles.len(), revision), (1, 1));
		assert_eq!(profiles[0].name, "Couch");
	}

	#[test]
	fn writes_and_headers_are_checked() {
		assert!(valid_id("couch-1_a"));
		assert!(!valid_id("-couch"));
		assert!(!valid_id("Couch"));
		assert!(!valid_id(&"a".repeat(65)));
		assert_eq!(parse_if_match("\"5\""), Some(5));
		assert_eq!(parse_if_match("W/\"7\""), Some(7));
		assert_eq!(parse_if_match("0"), Some(0));
		assert_eq!(parse_if_match("\"x\""), None);
		assert!(none_match(Some("\"sha256:ab\""), "\"sha256:ab\""));
		assert!(!none_match(Some("\"sha256:cd\""), "\"sha256:ab\""));
		assert!(!none_match(None, "\"sha256:ab\""));
		assert!(serde_json::from_str::<ProfileWrite>(r#"{"scope":"device","name":"a","x":1}"#).is_err());
		assert!(serde_json::from_str::<ProfileWrite>(r#"{"scope":"other","name":"a"}"#).is_err());
		let hub = Hub::at(None);
		assert!(matches!(
			hub.put("a", 0, write(Scope::Device, " "), "aa", 1),
			Err(Refused::Invalid(_))
		));
	}

	#[test]
	fn covers_are_described_by_their_bytes() {
		let mut png = Vec::new();
		image::RgbImage::new(3, 2)
			.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
			.unwrap();
		let cover = describe_cover(&png, 5).unwrap();
		assert_eq!((cover.width, cover.height, cover.mime.as_str()), (3, 2, "image/png"));
		assert!(cover.etag.starts_with("sha256:") && cover.etag.len() == 71);
		assert!(describe_cover(b"not an image", 5).is_none());
	}
}
