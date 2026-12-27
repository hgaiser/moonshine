use std::{
	collections::{HashMap, HashSet},
	path::PathBuf,
};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::{SourceFingerprint, source_fingerprint as fingerprint};
use crate::app_scanner::store::{Played, StoreGame};
use crate::session::application::ApplicationConfig;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LutrisApplicationScannerConfig {
	/// Path to the Lutris database (ie. `~/.local/share/lutris/pga.db`).
	#[serde(default = "default_pga_db")]
	pub pga_db: PathBuf,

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

fn default_pga_db() -> PathBuf {
	dirs::data_dir()
		.unwrap_or_else(|| PathBuf::from("."))
		.join("lutris")
		.join("pga.db")
}

fn is_valid_slug(slug: &str) -> bool {
	slug.chars()
		.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// Fingerprint of the Lutris database.
pub(crate) fn source_fingerprint(config: &LutrisApplicationScannerConfig) -> SourceFingerprint {
	let Ok(db_path) = super::resolve_path(&config.pga_db, config.profile.as_deref()) else {
		return SourceFingerprint::default();
	};

	fingerprint(&[db_path], usize::MAX, |_| true)
}

/// What the database says about the store and the play time of its games, by slug. Empty for a
/// database without these columns, which an old Lutris made.
fn store_games(conn: &Connection) -> HashMap<String, StoreGame> {
	let query = "SELECT slug, service, service_id, lastplayed, playtime FROM games WHERE installed = 1";
	let read = |row: &rusqlite::Row<'_>| {
		let slug: String = row.get(0)?;
		let service: Option<String> = row.get(1)?;
		let service_id: Option<String> = row.get(2)?;
		let last: Option<i64> = row.get(3)?;
		let hours: Option<f64> = row.get(4)?;
		let mut game = match (service.as_deref(), service_id) {
			(Some("steam"), Some(id)) => StoreGame::new("steam", id),
			(Some("gog"), Some(id)) => StoreGame::new("gog", id),
			_ => StoreGame::new("lutris", slug.as_str()),
		};
		game.played = Played {
			last: Some(last.and_then(|last| u64::try_from(last).ok()).unwrap_or(0)),
			minutes: Some((hours.unwrap_or(0.0).max(0.0) * 60.0).round() as u64),
		};
		Ok((slug, game))
	};
	conn.prepare(query)
		.and_then(|mut stmt| Ok(stmt.query_map([], read)?.filter_map(Result::ok).collect()))
		.inspect_err(|e| tracing::debug!("No play times in the Lutris database: {e}"))
		.unwrap_or_default()
}

pub(crate) fn scan_lutris_applications(config: &LutrisApplicationScannerConfig) -> Result<Vec<ApplicationConfig>, ()> {
	let db_path = super::resolve_path(&config.pga_db, config.profile.as_deref())?;

	if !db_path.exists() {
		tracing::warn!(
			"Lutris database not found at {:?}, no Lutris games will be scanned.",
			db_path
		);
		return Ok(Vec::new());
	}

	let conn = Connection::open(&db_path)
		.map_err(|e| tracing::warn!("Failed to open Lutris database at {:?}: {e}", db_path))?;

	conn.busy_timeout(std::time::Duration::from_secs(5))
		.map_err(|e| tracing::warn!("Failed to set busy timeout: {e}"))?;

	let mut stmt = conn
		.prepare("SELECT id, name, slug, directory FROM games WHERE installed = 1")
		.map_err(|e| tracing::warn!("Failed to prepare query: {e}"))?;

	let games: Vec<(i64, String, String, Option<String>)> = stmt
		.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
		.map_err(|e| tracing::warn!("Failed to query games: {e}"))?
		.filter_map(|r| r.ok())
		.collect();

	if games.is_empty() {
		tracing::debug!("No installed games found in Lutris database.");
		return Ok(Vec::new());
	}

	let mut stores = store_games(&conn);

	let coverart_dir = dirs::data_dir()
		.unwrap_or_else(|| PathBuf::from("."))
		.join("lutris")
		.join("coverart");

	let coverart_set = if coverart_dir.exists() {
		std::fs::read_dir(&coverart_dir)
			.ok()
			.map(|entries| {
				entries
					.filter_map(|e| e.ok())
					.map(|e| e.file_name().to_string_lossy().to_string())
					.collect::<HashSet<_>>()
			})
			.unwrap_or_default()
	} else {
		HashSet::new()
	};

	let mut applications = Vec::new();
	let mut skipped = 0;

	for (_id, name, slug, _directory) in games {
		if !is_valid_slug(&slug) {
			tracing::debug!("Skipping game '{}' with invalid slug '{}'.", name, slug);
			skipped += 1;
			continue;
		}

		let mut boxart_path = None;
		for ext in &["jpg", "png"] {
			let art_name = format!("{}.{}", slug, ext);
			if coverart_set.contains(&art_name) {
				boxart_path = Some(coverart_dir.join(art_name));
				break;
			}
		}

		let store = stores
			.remove(&slug)
			.unwrap_or_else(|| StoreGame::new("lutris", slug.as_str()));
		let application = ApplicationConfig {
			profile: config.profile.clone(),
			host_gamepads: false,
			stream_limits: Default::default(),
			store: Some(store),
			title: name,
			pre_command: config.pre_command.clone(),
			post_command: config.post_command.clone(),
			command: config.command.iter().map(|cmd| cmd.replace("{slug}", &slug)).collect(),
			boxart: boxart_path,
			stdout: config.stdout.clone(),
			stderr: config.stderr.clone(),
			launch_timeout_secs: config.launch_timeout_secs,
			env: config.env.clone(),
			steam_integration: false,
			compositor_scale: false,
			working_directory: None,
		};

		applications.push(application);
	}

	tracing::debug!("Scanned {} Lutris games ({} skipped).", applications.len(), skipped);

	Ok(applications)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn games_come_with_their_store_and_play_time() {
		let conn = Connection::open_in_memory().unwrap();
		conn.execute_batch("CREATE TABLE games (slug TEXT, installed INTEGER)")
			.unwrap();
		assert!(store_games(&conn).is_empty());
		conn.execute_batch(
			"DROP TABLE games;
			 CREATE TABLE games (slug TEXT, installed INTEGER, service TEXT, service_id TEXT, lastplayed INTEGER, playtime REAL);
			 INSERT INTO games VALUES ('a', 1, 'gog', '12', 1700000000, 1.51), ('b', 1, NULL, NULL, NULL, NULL), ('c', 0, 'steam', '3', 1, 1);",
		)
		.unwrap();
		let games = store_games(&conn);
		assert_eq!(games.len(), 2);
		assert_eq!((games["a"].source, games["a"].id.as_str()), ("gog", "12"));
		assert_eq!(
			games["a"].played,
			Played {
				last: Some(1_700_000_000),
				minutes: Some(91)
			}
		);
		assert_eq!((games["b"].source, games["b"].id.as_str()), ("lutris", "b"));
		assert_eq!(
			games["b"].played,
			Played {
				last: Some(0),
				minutes: Some(0)
			}
		);
	}
}
