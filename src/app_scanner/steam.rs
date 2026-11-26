use std::{
	path::{Path, PathBuf},
	str::FromStr,
};

use serde::{Deserialize, Serialize};
use steamlocate::SteamDir;
use walkdir::WalkDir;

use super::{SourceFingerprint, source_fingerprint as fingerprint};
use crate::session::application::ApplicationConfig;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SteamApplicationScannerConfig {
	/// Path to a Steam library (ie. `~/.local/share/Steam`).
	pub library: PathBuf,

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

	/// The profile of the scanned applications (see `ApplicationConfig::profile`).
	/// The library is then the profile's Steam: `~` and `$HOME` in `library`
	/// mean the profile's home folder.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub profile: Option<String>,
}

/// The library path with `~` and variables expanded. With a profile, `~` and `$HOME` are the
/// profile's home folder.
fn library_path(config: &SteamApplicationScannerConfig) -> Result<String, ()> {
	let library_str = config.library.to_string_lossy();
	if let Some(profile) = &config.profile {
		let home = crate::sandbox::profiles::profile_dir(profile).map_err(|e| tracing::warn!("{e}"))?;
		let home = home.to_string_lossy();
		let relative = ["~/", "$HOME/", "${HOME}/"]
			.iter()
			.find_map(|prefix| library_str.strip_prefix(prefix));
		if let Some(relative) = relative {
			return Ok(format!("{home}/{relative}"));
		}
	}
	shellexpand::full(&library_str)
		.map(|library| library.into_owned())
		.map_err(|e| tracing::warn!("Failed to expand library path {:?}: {e}", config.library))
}

pub(crate) fn scan_steam_applications(config: &SteamApplicationScannerConfig) -> Result<Vec<ApplicationConfig>, ()> {
	let library_root = library_path(config)?;

	// Create SteamDir from the expanded path.
	let steam_dir = SteamDir::from_dir(Path::new(&library_root))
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

			// Build the ApplicationConfig.
			let mut application = ApplicationConfig {
				title,
				pre_command: config.pre_command.clone(),
				post_command: config.post_command.clone(),
				command: config
					.command
					.iter()
					.map(|cmd| cmd.replace("{game_id}", &app.app_id.to_string()))
					.collect(),
				boxart: None,
				stdout: config.stdout.clone(),
				stderr: config.stderr.clone(),
				launch_timeout_secs: config.launch_timeout_secs,
				env: config.env.clone(),
				// Steam launches these, so Steam's focus contract applies.
				steam_integration: true,
				working_directory: None,
				profile: config.profile.clone(),
				host_gamepads: false,
			};

			// Search for boxart.
			let game_dir = Path::new(&library_root)
				.join("appcache/librarycache")
				.join(app.app_id.to_string());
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

	Ok(applications)
}

/// Fingerprint of the files the scan reads.
///
/// That is the library list (`steamapps/libraryfolders.vdf`) and every game
/// manifest (`steamapps/appmanifest_*.acf`) in each library. The steamapps
/// directories are only searched one level deep, so game data and Proton
/// prefixes are never walked.
pub(crate) fn source_fingerprint(config: &SteamApplicationScannerConfig) -> SourceFingerprint {
	let Ok(library) = library_path(config) else {
		return SourceFingerprint::default();
	};
	let Ok(steam_dir) = SteamDir::from_dir(Path::new(&*library)) else {
		return SourceFingerprint::default();
	};

	let mut steamapps_directories = vec![steam_dir.path().join("steamapps")];
	if let Ok(libraries) = steam_dir.libraries() {
		steamapps_directories.extend(libraries.flatten().map(|library| library.path().join("steamapps")));
	}

	fingerprint(&steamapps_directories, 1, |path| {
		let filename = path.file_name().and_then(|filename| filename.to_str());
		filename.is_some_and(|filename| {
			filename == "libraryfolders.vdf" || (filename.starts_with("appmanifest_") && filename.ends_with(".acf"))
		})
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
			"{library}"
		);
		config.library = "/mnt/games/Steam".into();
		assert_eq!(library_path(&config).unwrap(), "/mnt/games/Steam");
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

	#[test]
	fn source_fingerprint_notices_an_uninstalled_game() {
		let tempdir = tempdir().unwrap();
		let steam_dir = tempdir.path().join("Steam");
		write_library_folders(&steam_dir);
		let config = scanner_config(steam_dir.clone());

		let steamapps = steam_dir.join("steamapps");
		fs::write(steamapps.join("appmanifest_400.acf"), "old").unwrap();
		sleep(Duration::from_millis(10));
		fs::write(steamapps.join("appmanifest_500.acf"), "new").unwrap();
		let both = source_fingerprint(&config);

		// Uninstalling the older game leaves the newest timestamp untouched.
		fs::remove_file(steamapps.join("appmanifest_400.acf")).unwrap();
		assert_ne!(source_fingerprint(&config), both);
	}

	#[test]
	fn source_fingerprint_is_empty_without_a_steam_directory() {
		let tempdir = tempdir().unwrap();
		let config = scanner_config(tempdir.path().join("missing"));

		assert_eq!(source_fingerprint(&config), SourceFingerprint::default());
	}
}
