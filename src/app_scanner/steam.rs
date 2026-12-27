use std::{
	path::{Path, PathBuf},
	str::FromStr,
};

use serde::{Deserialize, Serialize};
use steamlocate::SteamDir;
use walkdir::WalkDir;

use super::store::{Played, SteamFiles, StoreGame};
use super::{SourceFingerprint, source_fingerprint as fingerprint};
use crate::session::application::ApplicationConfig;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SteamApplicationScannerConfig {
	/// Path to a Steam library (ie. `~/.local/share/Steam`).
	pub library: PathBuf,

	/// The command to run.
	pub command: Vec<String>,

	/// Also scan the non-Steam games that the user added to Steam.
	#[serde(default = "default_true")]
	pub include_shortcuts: bool,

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

fn default_true() -> bool {
	true
}

/// The library path with `~` and variables expanded, in the profile's home folder with a profile.
fn library_path(config: &SteamApplicationScannerConfig) -> Result<PathBuf, ()> {
	super::resolve_path(&config.library, config.profile.as_deref())
}

pub(crate) fn scan_steam_applications(config: &SteamApplicationScannerConfig) -> Result<Vec<ApplicationConfig>, ()> {
	let library_root = library_path(config)?;

	// Create SteamDir from the expanded path.
	let steam_dir = SteamDir::from_dir(&library_root)
		.map_err(|e| tracing::warn!("Failed to locate Steam directory at {:?}: {e}", library_root))?;

	// Iterate over all libraries.
	let mut applications = Vec::new();
	for library_result in steam_dir
		.libraries()
		.map_err(|e| tracing::warn!("Failed to list Steam libraries: {e}"))?
	{
		let library = match library_result {
			Ok(lib) => lib,
			Err(e) => {
				tracing::warn!("Failed to read library: {e}");
				continue;
			},
		};

		// Iterate over all installed apps in this library.
		for app_result in library.apps() {
			let app = match app_result {
				Ok(app) => app,
				Err(e) => {
					tracing::warn!("Failed to read app manifest: {e}");
					continue;
				},
			};

			// Skip apps without a name.
			let title = match &app.name {
				Some(name) => name.clone(),
				None => {
					tracing::debug!("Skipping app {} without a name.", app.app_id);
					continue;
				},
			};

			// Skip Proton, Steam Linux Runtime, and Steamworks Common Redistributables.
			if title.starts_with("Proton")
				|| title.starts_with("Steam Linux Runtime")
				|| title.starts_with("Steamworks Common Redistributables")
			{
				continue;
			}

			let game_dir = Path::new(&library_root)
				.join("appcache/librarycache")
				.join(app.app_id.to_string());
			let store = StoreGame {
				hero: search_file(&game_dir, "library_hero.jpg"),
				steam: Some(SteamFiles {
					root: library_root.clone(),
					manifest: library
						.path()
						.join("steamapps")
						.join(format!("appmanifest_{}.acf", app.app_id)),
				}),
				..StoreGame::new("steam", app.app_id.to_string())
			};

			let mut application = steam_application(config, title, app.app_id.into(), store);

			// Search for boxart.
			if let Some(boxart) =
				search_file(&game_dir, "library_600x900.jpg").or_else(|| search_file(&game_dir, "library_capsule.jpg"))
			{
				if boxart.exists() {
					application.boxart = Some(boxart);
				} else {
					tracing::warn!("No boxart for game '{}' at '{}'.", application.title, boxart.display());
				}
			} else {
				tracing::debug!(
					"No boxart found for game '{}' in directory '{}'.",
					application.title,
					game_dir.display()
				);
			}

			applications.push(application);
		}
	}

	if config.include_shortcuts {
		applications.extend(scan_shortcuts(config, steam_dir.path()));
	}

	Ok(applications)
}

/// The application that starts `game_id` through Steam.
fn steam_application(
	config: &SteamApplicationScannerConfig,
	title: String,
	game_id: u64,
	store: StoreGame,
) -> ApplicationConfig {
	ApplicationConfig {
		title,
		pre_command: config.pre_command.clone(),
		post_command: config.post_command.clone(),
		command: config
			.command
			.iter()
			.map(|cmd| cmd.replace("{game_id}", &game_id.to_string()))
			.collect(),
		boxart: None,
		stdout: config.stdout.clone(),
		stderr: config.stderr.clone(),
		launch_timeout_secs: config.launch_timeout_secs,
		env: config.env.clone(),
		// Steam launches these, so Steam's focus contract applies.
		steam_integration: true,
		compositor_scale: false,
		working_directory: None,
		profile: config.profile.clone(),
		host_gamepads: false,
		stream_limits: Default::default(),
		store: Some(store),
	}
}

/// The non-Steam games in the `shortcuts.vdf` of each Steam user.
fn scan_shortcuts(config: &SteamApplicationScannerConfig, steam_dir: &Path) -> Vec<ApplicationConfig> {
	let mut applications = Vec::new();
	for user in user_configs(steam_dir) {
		let path = user.join("shortcuts.vdf");
		// Steam writes the file once the user adds a game.
		if !path.is_file() {
			continue;
		}
		let shortcuts = match std::fs::read(&path) {
			Ok(contents) => parse_shortcuts(&contents),
			Err(e) => {
				tracing::warn!("Failed to read the non-Steam games in {path:?}: {e}");
				continue;
			},
		};
		let Some(shortcuts) = shortcuts else {
			tracing::warn!("Failed to read the non-Steam games in {path:?}: the file is not valid.");
			continue;
		};

		let grid = user.join("grid");
		for shortcut in shortcuts {
			let id = shortcut.app_id.to_string();
			let store = StoreGame {
				played: Played {
					last: Some(shortcut.last_played),
					minutes: None,
				},
				hero: find_grid_image(&grid, &format!("{id}_hero")),
				steam: Some(SteamFiles {
					root: steam_dir.to_path_buf(),
					// Steam writes no manifest for a shortcut. The path only tells the games apart.
					manifest: steam_dir.join("steamapps").join(format!("appmanifest_{id}.acf")),
				}),
				..StoreGame::new("steam", id.as_str())
			};
			let mut application = steam_application(config, shortcut.name, shortcut_game_id(shortcut.app_id), store);
			application.boxart = find_grid_image(&grid, &format!("{id}p"));
			applications.push(application);
		}
	}
	applications
}

/// A non-Steam game that the user added to Steam.
#[derive(Debug, PartialEq, Eq)]
struct Shortcut {
	app_id: u32,
	name: String,
	/// In seconds since the epoch, 0 for never.
	last_played: u64,
}

/// Read `shortcuts.vdf`, which is in Valve's binary format. An entry without a name or an id is
/// skipped. `None` when the file is cut short or not in this format.
///
/// `steamlocate` reads these files too, but leaves out when a game was played.
fn parse_shortcuts(mut data: &[u8]) -> Option<Vec<Shortcut>> {
	const BLOCK: u8 = 0;
	const STRING: u8 = 1;
	const INT32: u8 = 2;
	const END: u8 = 8;
	/// The depth of a game's fields: the file's block, then the game's.
	const GAME: usize = 2;

	fn text(data: &mut &[u8]) -> Option<String> {
		let end = data.iter().position(|byte| *byte == 0)?;
		let text = String::from_utf8_lossy(&data[..end]).into_owned();
		*data = &data[end + 1..];
		Some(text)
	}

	let mut shortcuts = Vec::new();
	let (mut app_id, mut name, mut last_played) = (None, String::new(), 0);
	let mut depth = 0;
	loop {
		let kind = *data.split_off_first()?;
		if kind == END {
			if depth == GAME {
				let name = std::mem::take(&mut name);
				let last_played = std::mem::take(&mut last_played);
				match app_id.take() {
					Some(app_id) if !name.trim().is_empty() => shortcuts.push(Shortcut {
						app_id,
						name,
						last_played,
					}),
					_ => tracing::debug!("Skipping a non-Steam game without a name or an id."),
				}
			}
			depth = usize::checked_sub(depth, 1)?;
			if depth == 0 {
				return Some(shortcuts);
			}
			continue;
		}

		let key = text(&mut data)?;
		match kind {
			BLOCK => depth += 1,
			STRING => {
				let value = text(&mut data)?;
				if depth == GAME && key.eq_ignore_ascii_case("appname") {
					name = value;
				}
			},
			INT32 => {
				let (value, rest) = data.split_first_chunk()?;
				data = rest;
				let value = u32::from_le_bytes(*value);
				if depth == GAME && key.eq_ignore_ascii_case("appid") {
					app_id = Some(value);
				} else if depth == GAME && key.eq_ignore_ascii_case("lastplaytime") {
					last_played = value.into();
				}
			},
			_ => return None,
		}
	}
}

/// The id that `steam://rungameid/` takes for a shortcut.
fn shortcut_game_id(app_id: u32) -> u64 {
	const SHORTCUT: u64 = 0x0200_0000;
	u64::from(app_id) << 32 | SHORTCUT
}

/// The `config` folder of each Steam user.
fn user_configs(steam_dir: &Path) -> Vec<PathBuf> {
	std::fs::read_dir(steam_dir.join("userdata"))
		.into_iter()
		.flatten()
		.flatten()
		.map(|user| user.path().join("config"))
		.collect()
}

/// Artwork that the user set in Steam.
fn find_grid_image(grid: &Path, name: &str) -> Option<PathBuf> {
	["png", "jpg", "jpeg"]
		.into_iter()
		.map(|extension| grid.join(format!("{name}.{extension}")))
		.find(|path| path.is_file())
}

/// Fingerprint of the files the scan reads.
///
/// That is the library list (`steamapps/libraryfolders.vdf`) and every game
/// manifest (`steamapps/appmanifest_*.acf`) in each library. The steamapps
/// directories are only searched one level deep, so game data and Proton
/// prefixes are never walked. With `include_shortcuts`, it is also each user's
/// `shortcuts.vdf` and artwork.
pub(crate) fn source_fingerprint(config: &SteamApplicationScannerConfig) -> SourceFingerprint {
	let Ok(library) = library_path(config) else {
		return SourceFingerprint::default();
	};
	let Ok(steam_dir) = SteamDir::from_dir(&library) else {
		return SourceFingerprint::default();
	};

	let mut directories = vec![steam_dir.path().join("steamapps")];
	if let Ok(libraries) = steam_dir.libraries() {
		directories.extend(libraries.flatten().map(|library| library.path().join("steamapps")));
	}

	if config.include_shortcuts {
		for user in user_configs(steam_dir.path()) {
			directories.push(user.join("grid"));
			directories.push(user);
		}
	}

	fingerprint(&directories, 1, |path| {
		let filename = path.file_name().and_then(|filename| filename.to_str());
		filename.is_some_and(|filename| {
			filename == "libraryfolders.vdf"
				|| (filename.starts_with("appmanifest_") && filename.ends_with(".acf"))
				|| filename == "shortcuts.vdf"
		}) || path
			.parent()
			.is_some_and(|directory| directory.ends_with("config/grid"))
	})
}

fn search_file(directory: &Path, filename: &str) -> Option<PathBuf> {
	let binding = directory.to_string_lossy();
	let directory = match shellexpand::full(&binding) {
		Ok(directory) => directory,
		Err(_) => return None,
	};

	let directory = match PathBuf::from_str(&directory) {
		Ok(directory) => directory,
		Err(_) => return None,
	};

	for entry in WalkDir::new(&directory)
		.follow_links(true)
		.into_iter()
		.filter_map(|e| e.ok())
	{
		let entry_filename = entry.file_name().to_string_lossy();

		if entry_filename == filename {
			return Some(entry.into_path());
		}
	}

	None
}

#[cfg(test)]
mod tests {
	use std::fs;
	use std::thread::sleep;
	use std::time::Duration;

	use tempfile::tempdir;

	use super::*;

	fn scanner_config(library: PathBuf) -> SteamApplicationScannerConfig {
		SteamApplicationScannerConfig {
			library,
			command: vec!["/usr/bin/steam".to_string(), "steam://rungameid/{game_id}".to_string()],
			include_shortcuts: false,
			pre_command: vec![],
			post_command: vec![],
			stdout: None,
			stderr: None,
			launch_timeout_secs: 2,
			env: Default::default(),
			profile: None,
		}
	}

	#[test]
	fn a_profile_moves_the_library_into_the_profile() {
		let mut config = scanner_config("~/.local/share/Steam".into());
		config.profile = Some("alice".to_string());
		let library = library_path(&config).unwrap();
		assert!(
			library.ends_with("moonshine/profiles/alice/.local/share/Steam"),
			"{library:?}"
		);
		config.library = "/mnt/games/Steam".into();
		assert_eq!(library_path(&config).unwrap(), PathBuf::from("/mnt/games/Steam"));
	}

	fn write_library_folders(steam_dir: &Path) {
		let steamapps = steam_dir.join("steamapps");
		fs::create_dir_all(&steamapps).unwrap();
		fs::write(
			steamapps.join("libraryfolders.vdf"),
			format!(
				"\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n}}\n",
				steam_dir.display()
			),
		)
		.unwrap();
	}

	#[test]
	fn source_fingerprint_tracks_manifest_changes() {
		let tempdir = tempdir().unwrap();
		let steam_dir = tempdir.path().join("Steam");
		write_library_folders(&steam_dir);

		let config = scanner_config(steam_dir.clone());

		// With only the library list present, that file decides the fingerprint.
		let initial = source_fingerprint(&config);

		let manifest = steam_dir.join("steamapps").join("appmanifest_400.acf");
		fs::write(&manifest, "manifest").unwrap();
		let installed = source_fingerprint(&config);
		assert_ne!(installed, initial);

		sleep(Duration::from_millis(10));
		fs::write(&manifest, "changed").unwrap();
		assert_ne!(source_fingerprint(&config), installed);
	}

	/// Write `shortcuts.vdf` for `games`, in Steam's binary format.
	fn write_shortcuts(steam_dir: &Path, games: &[(u32, &str)]) -> PathBuf {
		let config = steam_dir.join("userdata/1234/config");
		fs::create_dir_all(config.join("grid")).unwrap();
		let mut vdf = b"\0shortcuts\0".to_vec();
		for (index, (app_id, name)) in games.iter().enumerate() {
			vdf.extend(format!("\0{index}\0\x02appid\0").bytes());
			vdf.extend(app_id.to_le_bytes());
			vdf.extend(format!("\x01AppName\0{name}\0\x01Exe\0\"/games/run\"\0\x01StartDir\0/games\0").bytes());
			vdf.extend(b"\x02LastPlayTime\0");
			vdf.extend(1_700_000_000u32.to_le_bytes());
			vdf.extend(b"\0tags\0\x010\0Racing\0\x08\x08");
		}
		vdf.extend(b"\x08\x08");
		fs::write(config.join("shortcuts.vdf"), vdf).unwrap();
		config
	}

	#[test]
	fn scans_shortcuts_unless_told_not_to() {
		let tempdir = tempdir().unwrap();
		let steam_dir = tempdir.path().join("Steam");
		write_library_folders(&steam_dir);
		let user = write_shortcuts(
			&steam_dir,
			&[(3633799759, "Most Wanted"), (2539098746, "Shift 2"), (7, " ")],
		);
		fs::write(user.join("grid/3633799759p.png"), "cover").unwrap();
		fs::write(user.join("grid/3633799759_hero.jpg"), "hero").unwrap();
		// The wide picture is no cover.
		fs::write(user.join("grid/2539098746.png"), "wide").unwrap();

		let mut config = scanner_config(steam_dir);
		assert!(scan_steam_applications(&config).unwrap().is_empty());

		config.include_shortcuts = true;
		let games = scan_steam_applications(&config).unwrap();
		let titles: Vec<_> = games.iter().map(|game| game.title.as_str()).collect();
		assert_eq!(titles, ["Most Wanted", "Shift 2"]);
		assert_eq!(games[0].command[1], "steam://rungameid/15607051125151236096");
		assert_eq!(games[0].boxart, Some(user.join("grid/3633799759p.png")));
		let store = games[0].store.as_ref().unwrap();
		assert_eq!(store.id, "3633799759");
		assert_eq!(store.played.last, Some(1_700_000_000));
		assert_eq!(store.hero, Some(user.join("grid/3633799759_hero.jpg")));
		assert_eq!(games[1].boxart, None);
	}

	#[test]
	fn shortcuts_are_on_by_default_and_off_stays_off() {
		let mut config: SteamApplicationScannerConfig =
			toml::from_str("library = \"/steam\"\ncommand = [\"steam\"]").unwrap();
		assert!(config.include_shortcuts);
		config.include_shortcuts = false;
		let saved = toml::to_string(&config).unwrap();
		let config: SteamApplicationScannerConfig = toml::from_str(&saved).unwrap();
		assert!(!config.include_shortcuts);
	}

	#[test]
	fn a_shortcuts_file_cut_short_is_not_read() {
		let tempdir = tempdir().unwrap();
		let user = write_shortcuts(tempdir.path(), &[(1, "One"), (2, "Two")]);
		let whole = fs::read(user.join("shortcuts.vdf")).unwrap();
		assert_eq!(parse_shortcuts(&whole).unwrap().len(), 2);
		// The last byte closes the file, after the list of games.
		for end in 0..whole.len() - 1 {
			assert_eq!(parse_shortcuts(&whole[..end]), None, "{end}");
		}
	}

	#[test]
	fn a_steam_without_shortcuts_still_scans() {
		let tempdir = tempdir().unwrap();
		let steam_dir = tempdir.path().join("Steam");
		write_library_folders(&steam_dir);
		let mut config = scanner_config(steam_dir.clone());
		config.include_shortcuts = true;
		assert!(scan_steam_applications(&config).unwrap().is_empty());

		// A user without non-Steam games has no `shortcuts.vdf`.
		fs::create_dir_all(steam_dir.join("userdata/1234/config")).unwrap();
		assert!(scan_steam_applications(&config).unwrap().is_empty());
	}

	#[test]
	fn source_fingerprint_tracks_shortcuts_unless_told_not_to() {
		let tempdir = tempdir().unwrap();
		let steam_dir = tempdir.path().join("Steam");
		write_library_folders(&steam_dir);
		let without = scanner_config(steam_dir.clone());
		let mut with = without.clone();
		with.include_shortcuts = true;
		let initial = source_fingerprint(&without);

		let user = write_shortcuts(&steam_dir, &[(1, "Game")]);
		let added = source_fingerprint(&with);
		assert_ne!(added, initial);
		fs::write(user.join("grid/1p.png"), "cover").unwrap();
		let artwork = source_fingerprint(&with);
		assert_ne!(artwork, added);

		// Steam writes its other files all the time.
		fs::write(user.join("localconfig.vdf"), "").unwrap();
		assert_eq!(source_fingerprint(&with), artwork);
		assert_eq!(source_fingerprint(&without), initial);
	}
}
