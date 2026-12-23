use std::collections::HashMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{SourceFingerprint, source_fingerprint as fingerprint};
use crate::app_scanner::store::StoreGame;
use crate::session::application::ApplicationConfig;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EpicApplicationScannerConfig {
	/// Path to the Epic Games Launcher data directory (ie. `~/.local/share/com.epicgames.eglv2`).
	#[serde(default = "default_data_dir")]
	pub data_dir: PathBuf,

	/// Path to the launcher's cache directory, which holds its image cache (ie.
	/// `~/.cache/com.epicgames.eglv2`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cache_dir: Option<PathBuf>,

	/// The command to run.
	pub command: Vec<String>,

	/// Commands to run before launching each scanned application.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub pre_command: Vec<Vec<String>>,

	/// Commands to run after each scanned application's session ends.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub post_command: Vec<Vec<String>>,

	/// systemd StandardOutput value for launched applications.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stdout: Option<String>,

	/// systemd StandardError value for launched applications.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stderr: Option<String>,

	/// Seconds to wait for each scanned application to reach an active state after launch.
	#[serde(default = "crate::session::application::default_launch_timeout")]
	pub launch_timeout_secs: u64,

	/// Extra environment variables for each scanned application.
	#[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
	pub env: std::collections::BTreeMap<String, String>,

	/// The profile of the scanned applications (see `ApplicationConfig::profile`). A path in the
	/// home folder then means the same path in the profile's home folder.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub profile: Option<String>,
}

/// The log of installed games, one JSON object per line.
const INSTALLATIONS_FILE: &str = "installations.jsonl";

/// The file name of the catalog cache the launcher keeps for each environment.
const CATALOG_FILE: &str = "catalog-cache.json";

/// Image types that make good box art, most suitable first.
const BOXART_TYPES: [&str; 5] = [
	"DieselGameBoxTall",
	"DieselGameBox",
	"OfferImageTall",
	"OfferImageWide",
	"Thumbnail",
];

/// Image formats the launcher caches box art in.
const BOXART_EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "webp", "bmp", "ico"];

fn default_data_dir() -> PathBuf {
	dirs::data_dir()
		.unwrap_or_else(|| PathBuf::from("."))
		.join("com.epicgames.eglv2")
}

fn default_cache_dir() -> PathBuf {
	dirs::cache_dir()
		.unwrap_or_else(|| PathBuf::from("."))
		.join("com.epicgames.eglv2")
}

/// A line of `installations.jsonl`.
///
/// The launcher appends a line on every install, update and uninstall, so the
/// last line for an installation wins. An uninstall leaves a tombstone.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Installation {
	#[serde(default)]
	installation_id: Option<String>,

	#[serde(default)]
	complete: bool,

	#[serde(default)]
	deleted: bool,

	#[serde(default)]
	namespace: Option<String>,

	#[serde(default)]
	item_id: Option<String>,

	#[serde(default)]
	artifact_id: Option<String>,

	#[serde(default)]
	platform: Option<String>,

	/// Set on add-ons (DLC), which the launcher launches through their base game.
	#[serde(default)]
	parent_installation_id: Option<String>,

	/// Set on Fab content, which is not a launchable game.
	#[serde(default)]
	is_fab: bool,

	/// The time the launcher wrote this line, used to pick the newest install.
	#[serde(default)]
	written_at: Option<String>,

	#[serde(default)]
	dir: Option<String>,
}

/// The parts of `catalog-cache.json` Moonshine needs.
#[derive(Debug, Deserialize)]
struct CatalogCache {
	#[serde(default)]
	items: HashMap<String, CatalogEntry>,
}

#[derive(Debug, Deserialize)]
struct CatalogEntry {
	#[serde(default)]
	item: Option<CatalogItem>,
}

#[derive(Debug, Deserialize)]
struct CatalogItem {
	#[serde(default)]
	title: Option<String>,

	#[serde(default, rename = "keyImages")]
	key_images: Vec<KeyImage>,

	/// The launcher names an installed game by its release `appId`, which is not the artifact id.
	#[serde(default, rename = "releaseInfo")]
	release_info: Vec<ReleaseInfo>,

	/// Set on add-ons (DLC) to the item they belong to.
	#[serde(default, rename = "mainGameItem")]
	main_game_item: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct ReleaseInfo {
	#[serde(default, rename = "appId")]
	app_id: Option<String>,

	#[serde(default)]
	platform: Vec<String>,
}

/// A catalog image. The launcher caches the ones its UI has shown, keyed by their md5.
#[derive(Debug, Deserialize)]
struct KeyImage {
	#[serde(default, rename = "type")]
	kind: String,

	#[serde(default)]
	md5: Option<String>,
}

/// Fingerprint of the files the scan reads.
pub(crate) fn source_fingerprint(config: &EpicApplicationScannerConfig) -> SourceFingerprint {
	let Ok(data_dir) = super::resolve_path(&config.data_dir, config.profile.as_deref()) else {
		return SourceFingerprint::default();
	};

	// The catalog is included as well: a catalog refresh can change a title
	// without touching the installations log. The launcher keeps one per
	// environment, so the cache directory is walked instead of a fixed path.
	// The image cache is included too: the launcher downloads box art after the
	// first scan, and the new art has to show up without waiting for an install.
	fingerprint(
		&[
			data_dir.join(INSTALLATIONS_FILE),
			data_dir.join("cache"),
			cache_images_dir(config),
		],
		2,
		|path| {
			path.file_name()
				.and_then(|name| name.to_str())
				.is_some_and(|name| name == INSTALLATIONS_FILE || name == CATALOG_FILE)
				|| is_boxart(path)
		},
	)
}

pub(crate) fn scan_epic_applications(config: &EpicApplicationScannerConfig) -> Result<Vec<ApplicationConfig>, ()> {
	let data_dir = super::resolve_path(&config.data_dir, config.profile.as_deref())?;

	let installations_path = data_dir.join(INSTALLATIONS_FILE);
	if !installations_path.exists() {
		tracing::warn!(
			"Epic Games Launcher data not found at {:?}, no Epic games will be scanned.",
			data_dir
		);
		return Ok(Vec::new());
	}

	let installations = read_installations(&installations_path);
	let catalog = read_catalogs(&catalog_paths(&data_dir));
	let images = index_images(&cache_images_dir(config));

	let mut applications = Vec::new();
	let mut seen = HashSet::new();

	// Read the log in a stable order, newest first, so the install that wins a
	// duplicate is the same on every scan.
	let mut installations: Vec<Installation> = installations.into_values().collect();
	installations.sort_by(|left, right| {
		right
			.written_at
			.cmp(&left.written_at)
			.then_with(|| left.installation_id.cmp(&right.installation_id))
	});

	for installation in installations {
		if !installation.complete || installation.parent_installation_id.is_some() || installation.is_fab {
			continue;
		}

		let (Some(namespace), Some(item_id), Some(artifact_id)) = (
			installation.namespace.as_deref(),
			installation.item_id.as_deref(),
			installation.artifact_id.as_deref(),
		) else {
			continue;
		};

		let catalog_item = catalog.get(item_id);

		// A catalog add-on is launched through its base game as well.
		if catalog_item.is_some_and(|item| !item.main_game_item.is_null()) {
			continue;
		}

		// The launcher names a release by its own app id (the `releaseInfo`
		// entry for the installed platform), which is not the artifact id.
		let app_name = release_app_name(catalog_item, installation.platform.as_deref()).unwrap_or_else(|| {
			// The artifact id is a last resort: it is not the launcher's name for
			// the release, so the deep link may not start the game. The catalog
			// cache is part of the fingerprint, so the next scan after the
			// launcher refreshes it corrects the link.
			tracing::warn!(
				"The Epic catalog cache has no app name for {namespace}:{item_id}; its deep link uses the artifact id \
				 {artifact_id:?}, which may not start the game."
			);
			artifact_id.to_string()
		});

		// The same game can be recorded under more than one installation id
		// (for example after a move), so keep the first one only.
		let identity = format!("{namespace}:{item_id}:{app_name}");
		if !seen.insert(identity) {
			continue;
		}

		let app_id = format!(
			"{}%3A{}%3A{}",
			encode_component(namespace),
			encode_component(item_id),
			encode_component(&app_name)
		);

		let install_dir = installation.dir.as_deref().unwrap_or_default();
		let title = catalog_item
			.and_then(|item| item.title.as_deref())
			.map(str::trim)
			.filter(|title| !title.is_empty())
			.map(str::to_string)
			.or_else(|| {
				Path::new(install_dir)
					.file_name()
					.and_then(|name| name.to_str())
					.map(str::to_string)
			})
			.unwrap_or_else(|| "Epic game".to_string());
		let boxart = catalog_item.and_then(|item| find_boxart(&images, item));

		let command = config
			.command
			.iter()
			.map(|arg| {
				arg.replace("{app_id}", &app_id)
					.replace("{namespace}", namespace)
					.replace("{item_id}", item_id)
					.replace("{artifact_id}", artifact_id)
					.replace("{app_name}", &app_name)
					.replace("{install_dir}", install_dir)
					.replace("{name}", &title)
			})
			.collect();

		applications.push(ApplicationConfig {
			profile: config.profile.clone(),
			host_gamepads: false,
			stream_limits: Default::default(),
			store: Some(StoreGame::new("epic", app_name.as_str())),
			title,
			boxart,
			command,
			working_directory: None,
			pre_command: config.pre_command.clone(),
			post_command: config.post_command.clone(),
			stdout: config.stdout.clone(),
			stderr: config.stderr.clone(),
			launch_timeout_secs: config.launch_timeout_secs,
			env: config.env.clone(),
			steam_integration: false,
		});
	}

	// The log order depends on install history, so sort for a stable list.
	applications.sort_by_cached_key(|application| (application.title.to_lowercase(), application.title.clone()));

	tracing::debug!("Scanned {} installed Epic games.", applications.len());

	Ok(applications)
}

/// Read the installations log, keeping the last line for each installation.
fn read_installations(path: &Path) -> HashMap<String, Installation> {
	let mut installations: HashMap<String, Installation> = HashMap::new();

	let contents = match std::fs::read_to_string(path) {
		Ok(contents) => contents,
		Err(e) => {
			tracing::warn!("Failed to read Epic installations log {:?}: {e}", path);
			return installations;
		},
	};

	for (index, line) in contents.lines().enumerate() {
		let line = line.trim();
		if line.is_empty() {
			continue;
		}

		let installation: Installation = match serde_json::from_str(line) {
			Ok(installation) => installation,
			Err(e) => {
				// The first line is a header, and a torn write leaves a partial
				// line behind; neither is a reason to drop the other games.
				tracing::debug!(
					"Skipping line {} of the Epic installations log {:?}: {e}",
					index + 1,
					path
				);
				continue;
			},
		};

		let Some(installation_id) = &installation.installation_id else {
			continue;
		};

		if installation.deleted {
			installations.remove(installation_id);
		} else {
			installations.insert(installation_id.clone(), installation);
		}
	}

	installations
}

/// Find the catalog cache of each launcher environment.
fn catalog_paths(data_dir: &Path) -> Vec<PathBuf> {
	let mut paths = Vec::new();

	let Ok(entries) = std::fs::read_dir(data_dir.join("cache")) else {
		return paths;
	};

	for entry in entries.flatten() {
		let path = entry.path().join(CATALOG_FILE);
		if path.is_file() {
			paths.push(path);
		}
	}

	// Directory order is arbitrary, so sort for a stable catalog.
	paths.sort();
	paths
}

/// Read the catalog entries that have a title or art to offer.
///
/// An item in more than one environment's catalog takes the entry of the last
/// one, unless that entry has no releases and an earlier one has: the releases
/// give the deep link its app name.
fn read_catalogs(paths: &[PathBuf]) -> HashMap<String, CatalogItem> {
	let mut items: HashMap<String, CatalogItem> = HashMap::new();

	for path in paths {
		let contents = match std::fs::read_to_string(path) {
			Ok(contents) => contents,
			Err(e) => {
				tracing::warn!("Failed to read Epic catalog cache {:?}: {e}", path);
				continue;
			},
		};

		let cache: CatalogCache = match serde_json::from_str(&contents) {
			Ok(cache) => cache,
			Err(e) => {
				tracing::warn!("Failed to parse Epic catalog cache {:?}: {e}", path);
				continue;
			},
		};

		for (item_id, entry) in cache.items {
			let Some(item) = entry.item else {
				continue;
			};
			let useful =
				item.title.as_deref().is_some_and(|title| !title.trim().is_empty()) || !item.key_images.is_empty();
			let loses_releases = item.release_info.is_empty()
				&& items
					.get(&item_id)
					.is_some_and(|earlier| !earlier.release_info.is_empty());
			if useful && !loses_releases {
				items.insert(item_id, item);
			}
		}
	}

	items
}

/// The launcher's own name for an installed release, or `None` when the catalog
/// has none.
///
/// This is the `appId` of the matching `releaseInfo` entry, not the artifact id
/// from the installations log. The deep link needs the former: Fortnite, for
/// example, is `fn:4fe75bbc…:Fortnite`, while its artifact id is a hash. When no
/// release lists the installed platform, the first release with an app id is
/// the best guess.
fn release_app_name(item: Option<&CatalogItem>, platform: Option<&str>) -> Option<String> {
	let item = item?;

	let matching = platform.and_then(|platform| {
		item.release_info.iter().find(|release| {
			release
				.platform
				.iter()
				.any(|release| release.eq_ignore_ascii_case(platform))
		})
	});
	if matching.is_none() && !item.release_info.is_empty() {
		tracing::debug!(
			"No Epic release of {:?} lists the installed platform {platform:?}; using the first release with an app id.",
			item.title
		);
	}

	matching
		.into_iter()
		.chain(item.release_info.iter())
		.filter_map(|release| release.app_id.as_deref())
		.find(|app_name| !app_name.is_empty())
		.map(str::to_string)
}

/// Percent-encode one component of a deep link.
fn encode_component(value: &str) -> String {
	let mut encoded = String::with_capacity(value.len());

	for byte in value.bytes() {
		match byte {
			b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => encoded.push(byte as char),
			_ => encoded.push_str(&format!("%{byte:02X}")),
		}
	}

	encoded
}

/// The directory in which the launcher caches the images its UI has shown.
fn cache_images_dir(config: &EpicApplicationScannerConfig) -> PathBuf {
	let cache = config.cache_dir.clone().unwrap_or_else(default_cache_dir);
	// With a profile, the launcher keeps its cache in the profile's home too.
	super::resolve_path(&cache, config.profile.as_deref())
		.unwrap_or(cache)
		.join("images")
}

/// Whether a path is an image the launcher caches box art in.
fn is_boxart(path: &Path) -> bool {
	path.extension()
		.and_then(|extension| extension.to_str())
		.is_some_and(|extension| {
			BOXART_EXTENSIONS
				.iter()
				.any(|supported| supported.eq_ignore_ascii_case(extension))
		})
}

/// Index the cached images by their file name, which is the md5 from the catalog.
fn index_images(directory: &Path) -> HashMap<String, PathBuf> {
	let mut images = HashMap::new();

	let Ok(entries) = std::fs::read_dir(directory) else {
		return images;
	};

	for entry in entries.flatten() {
		let path = entry.path();
		if !is_boxart(&path) {
			continue;
		}
		let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
			continue;
		};
		images.insert(stem.to_ascii_lowercase(), path);
	}

	images
}

/// Find the most box art like image the launcher has already cached for an item.
///
/// Portrait art fits Moonlight's box art area best, so it is preferred. The
/// launcher only caches what its UI has shown, so a miss is normal; the client
/// then falls back to an icon or the title.
fn find_boxart(images: &HashMap<String, PathBuf>, item: &CatalogItem) -> Option<PathBuf> {
	for kind in BOXART_TYPES {
		for image in &item.key_images {
			if image.kind != kind {
				continue;
			}
			if let Some(path) = cached_image(images, image) {
				return Some(path);
			}
		}
	}

	// An image type this list does not know about is still better than none.
	item.key_images.iter().find_map(|image| cached_image(images, image))
}

fn cached_image(images: &HashMap<String, PathBuf>, image: &KeyImage) -> Option<PathBuf> {
	let md5 = image.md5.as_deref()?;
	images.get(&md5.to_ascii_lowercase()).cloned()
}

#[cfg(test)]
mod tests {
	use std::fs;
	use std::thread::sleep;
	use std::time::Duration;

	use tempfile::tempdir;

	use super::*;

	/// A scanner for `data_dir`, with its image cache next to it, so no test
	/// reads the real cache or changes the environment.
	fn scanner_config(data_dir: PathBuf) -> EpicApplicationScannerConfig {
		EpicApplicationScannerConfig {
			cache_dir: Some(data_dir.join("launcher-cache")),
			data_dir,
			command: vec![
				"epic-games-launcher".to_string(),
				"com.epicgames.launcher://apps/{app_id}?action=launch&silent=true".to_string(),
			],
			pre_command: vec![],
			post_command: vec![],
			stdout: None,
			stderr: None,
			launch_timeout_secs: 2,
			env: Default::default(),
			profile: None,
		}
	}

	fn write_installations(data_dir: &Path, lines: &[&str]) {
		let path = data_dir.join(INSTALLATIONS_FILE);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		fs::write(path, lines.join("\n")).unwrap();
	}

	fn write_catalog(data_dir: &Path, contents: &str) {
		let path = data_dir.join("cache/prod").join(CATALOG_FILE);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		fs::write(path, contents).unwrap();
	}

	#[test]
	fn scans_complete_installations_with_their_title() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"version":1,"writtenAt":"2026-01-01T00:00:00Z","entries":2}"#,
				r#"{"installationId":"a","complete":true,"dir":"/games/NobodyWantsToDie","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art"}"#,
				r#"{"installationId":"b","complete":false,"dir":"/games/Downloading","platform":"Windows","namespace":"ns2","itemId":"item2","artifactId":"art2"}"#,
			],
		);
		write_catalog(
			data_dir,
			r#"{"items":{"item":{"item":{"id":"item","title":"Nobody Wants to Die"}}}}"#,
		);

		let applications = scan_epic_applications(&scanner_config(data_dir.to_path_buf())).unwrap();

		assert_eq!(applications.len(), 1);
		assert_eq!(applications[0].title, "Nobody Wants to Die");
		assert_eq!(
			applications[0].command,
			vec![
				"epic-games-launcher".to_string(),
				"com.epicgames.launcher://apps/ns%3Aitem%3Aart?action=launch&silent=true".to_string(),
			]
		);
	}

	#[test]
	fn falls_back_to_the_install_folder_for_a_missing_title() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/NobodyWantsToDie","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art"}"#,
			],
		);

		let applications = scan_epic_applications(&scanner_config(data_dir.to_path_buf())).unwrap();

		assert_eq!(applications.len(), 1);
		assert_eq!(applications[0].title, "NobodyWantsToDie");
	}

	#[test]
	fn uses_the_release_app_name_for_the_deep_link() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/Fortnite","platform":"Windows","namespace":"fn","itemId":"item","artifactId":"artifact-hash"}"#,
			],
		);
		write_catalog(
			data_dir,
			r#"{"items":{"item":{"item":{"title":"Fortnite","releaseInfo":[{"appId":"Fortnite","platform":["Windows","Android"]}]}}}}"#,
		);

		let applications = scan_epic_applications(&scanner_config(data_dir.to_path_buf())).unwrap();

		assert_eq!(
			applications[0].command[1],
			"com.epicgames.launcher://apps/fn%3Aitem%3AFortnite?action=launch&silent=true"
		);
	}

	#[test]
	fn picks_the_release_for_the_installed_platform() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/Game","platform":"Linux","namespace":"ns","itemId":"item","artifactId":"artifact-hash"}"#,
			],
		);
		write_catalog(
			data_dir,
			r#"{"items":{"item":{"item":{"title":"Game","releaseInfo":[{"appId":"WindowsApp","platform":["Windows"]},{"appId":"LinuxApp","platform":["Linux"]}]}}}}"#,
		);

		let applications = scan_epic_applications(&scanner_config(data_dir.to_path_buf())).unwrap();

		assert_eq!(
			applications[0].command[1],
			"com.epicgames.launcher://apps/ns%3Aitem%3ALinuxApp?action=launch&silent=true"
		);
	}

	#[test]
	fn encodes_reserved_characters_in_the_deep_link() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/Game","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"artifact"}"#,
			],
		);
		write_catalog(
			data_dir,
			r#"{"items":{"item":{"item":{"title":"Game","releaseInfo":[{"appId":"My Game/2","platform":["Windows"]}]}}}}"#,
		);

		let applications = scan_epic_applications(&scanner_config(data_dir.to_path_buf())).unwrap();

		assert_eq!(
			applications[0].command[1],
			"com.epicgames.launcher://apps/ns%3Aitem%3AMy%20Game%2F2?action=launch&silent=true"
		);
	}

	#[test]
	fn finds_cached_box_art_by_md5() {
		let tempdir = tempdir().unwrap();
		let images_dir = tempdir.path();

		fs::write(images_dir.join("aabbcc.jpg"), b"jpeg").unwrap();

		let images = index_images(images_dir);
		let item = CatalogItem {
			title: Some("Game".to_string()),
			key_images: vec![
				KeyImage {
					kind: "DieselGameBox".to_string(),
					md5: Some("missing".to_string()),
				},
				KeyImage {
					kind: "DieselGameBoxTall".to_string(),
					md5: Some("AABBCC".to_string()),
				},
			],
			release_info: vec![],
			main_game_item: serde_json::Value::Null,
		};

		assert_eq!(find_boxart(&images, &item), Some(images_dir.join("aabbcc.jpg")));
	}

	#[test]
	fn discovers_the_catalog_of_each_environment() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		for environment in ["dev", "prod"] {
			let path = data_dir.join("cache").join(environment).join(CATALOG_FILE);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, "{}").unwrap();
		}

		let paths = catalog_paths(data_dir);

		assert_eq!(
			paths,
			vec![
				data_dir.join("cache/dev").join(CATALOG_FILE),
				data_dir.join("cache/prod").join(CATALOG_FILE),
			]
		);
	}

	#[test]
	fn skips_add_ons_and_fab_content() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"base","complete":true,"dir":"/games/Base","platform":"Windows","namespace":"ns","itemId":"base-item","artifactId":"base-art","writtenAt":"2026-01-01T00:00:00Z"}"#,
				r#"{"installationId":"dlc","complete":true,"parentInstallationId":"base","dir":"/games/Base/DLC","platform":"Windows","namespace":"ns","itemId":"dlc-item","artifactId":"dlc-art","writtenAt":"2026-01-01T00:00:00Z"}"#,
				r#"{"installationId":"fab","complete":true,"isFab":true,"dir":"/games/Fab","platform":"Windows","namespace":"ns","itemId":"fab-item","artifactId":"fab-art","writtenAt":"2026-01-01T00:00:00Z"}"#,
				r#"{"installationId":"catalog-dlc","complete":true,"dir":"/games/CatalogDlc","platform":"Windows","namespace":"ns","itemId":"catalog-dlc-item","artifactId":"catalog-dlc-art","writtenAt":"2026-01-01T00:00:00Z"}"#,
			],
		);
		write_catalog(
			data_dir,
			r#"{"items":{
				"base-item":{"item":{"title":"Base Game"}},
				"dlc-item":{"item":{"title":"Add-on"}},
				"fab-item":{"item":{"title":"Fab Asset"}},
				"catalog-dlc-item":{"item":{"title":"Other Add-on","mainGameItem":{"id":"base-item"}}}
			}}"#,
		);

		let applications = scan_epic_applications(&scanner_config(data_dir.to_path_buf())).unwrap();

		assert_eq!(applications.len(), 1);
		assert_eq!(applications[0].title, "Base Game");
	}

	#[test]
	fn an_empty_catalog_title_falls_back_to_the_folder() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/NobodyWantsToDie","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art"}"#,
			],
		);
		write_catalog(
			data_dir,
			r#"{"items":{"item":{"item":{"title":"   ","keyImages":[{"type":"DieselGameBoxTall","md5":"missing"}]}}}}"#,
		);

		let applications = scan_epic_applications(&scanner_config(data_dir.to_path_buf())).unwrap();

		assert_eq!(applications.len(), 1);
		assert_eq!(applications[0].title, "NobodyWantsToDie");
	}

	#[test]
	fn prefers_the_newest_installation_of_the_same_game() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"old","complete":true,"dir":"/games/Old","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art","writtenAt":"2026-01-01T00:00:00Z"}"#,
				r#"{"installationId":"new","complete":true,"dir":"/games/Newest","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art","writtenAt":"2026-02-01T00:00:00Z"}"#,
			],
		);

		let applications = scan_epic_applications(&scanner_config(data_dir.to_path_buf())).unwrap();

		assert_eq!(applications.len(), 1);
		assert_eq!(applications[0].title, "Newest");
	}

	#[test]
	fn the_fingerprint_tracks_cached_box_art() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path().join("data");
		let cache_dir = tempdir.path().join("cache");

		write_installations(
			&data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/Game","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art"}"#,
			],
		);

		let config = EpicApplicationScannerConfig {
			cache_dir: Some(cache_dir.clone()),
			..scanner_config(data_dir)
		};
		let before = source_fingerprint(&config);

		sleep(Duration::from_millis(10));
		let images = cache_dir.join("images");
		fs::create_dir_all(&images).unwrap();
		fs::write(images.join("aabbcc.jpg"), b"jpeg").unwrap();

		assert_ne!(source_fingerprint(&config), before);
	}

	#[test]
	fn scans_box_art_from_the_cache_dir() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/Game","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art"}"#,
			],
		);
		write_catalog(
			data_dir,
			r#"{"items":{"item":{"item":{"title":"Game","keyImages":[{"type":"DieselGameBoxTall","md5":"AABBCC"}]}}}}"#,
		);
		let config = scanner_config(data_dir.to_path_buf());
		let images = config.cache_dir.clone().unwrap().join("images");
		fs::create_dir_all(&images).unwrap();
		fs::write(images.join("aabbcc.png"), b"png").unwrap();

		let applications = scan_epic_applications(&config).unwrap();

		assert_eq!(applications[0].boxart, Some(images.join("aabbcc.png")));
	}

	#[test]
	fn a_later_catalog_does_not_drop_the_releases_of_an_earlier_one() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/Game","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"artifact-hash"}"#,
			],
		);
		// `dev` sorts before `prod`, so the `prod` entry comes last.
		for (environment, item) in [
			(
				"dev",
				r#"{"title":"Game","releaseInfo":[{"appId":"GameApp","platform":["Windows"]}]}"#,
			),
			("prod", r#"{"title":"Game (renamed)"}"#),
		] {
			let path = data_dir.join("cache").join(environment).join(CATALOG_FILE);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, format!(r#"{{"items":{{"item":{{"item":{item}}}}}}}"#)).unwrap();
		}

		let applications = scan_epic_applications(&scanner_config(data_dir.to_path_buf())).unwrap();

		assert_eq!(applications[0].title, "Game");
		assert_eq!(
			applications[0].command[1],
			"com.epicgames.launcher://apps/ns%3Aitem%3AGameApp?action=launch&silent=true"
		);
	}

	#[test]
	fn an_uninstall_tombstone_drops_the_game() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/Game","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art"}"#,
				r#"{"installationId":"a","deleted":true,"dir":"/games/Game","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art"}"#,
			],
		);

		let applications = scan_epic_applications(&scanner_config(data_dir.to_path_buf())).unwrap();

		assert!(applications.is_empty());
	}

	#[test]
	fn a_missing_data_directory_scans_nothing() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path().join("missing");

		let applications = scan_epic_applications(&scanner_config(data_dir)).unwrap();

		assert!(applications.is_empty());
	}

	#[test]
	fn the_fingerprint_tracks_the_installations_log() {
		let tempdir = tempdir().unwrap();
		let data_dir = tempdir.path();

		write_installations(
			data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/Game","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art"}"#,
			],
		);

		let config = scanner_config(data_dir.to_path_buf());
		let before = source_fingerprint(&config);

		sleep(Duration::from_millis(10));
		write_installations(
			data_dir,
			&[
				r#"{"installationId":"a","complete":true,"dir":"/games/Game","platform":"Windows","namespace":"ns","itemId":"item","artifactId":"art"}"#,
				r#"{"installationId":"b","complete":true,"dir":"/games/Other","platform":"Windows","namespace":"ns","itemId":"item2","artifactId":"art2"}"#,
			],
		);

		assert_ne!(source_fingerprint(&config), before);
	}
}
