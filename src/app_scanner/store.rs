//! What a game's store says about it: which store and id, when and how long it was played, the
//! collections the user keeps it in, and the update it waits for. Nightjar shows these in its
//! library.
//!
//! Lutris and Heroic write them when a game ends, so the scan reads them. Steam writes its files
//! all the time while it runs, so those are read for each request ([`steam_games`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Serialize;

/// A game as its store knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreGame {
	/// `steam`, `epic`, `gog`, `amazon` or `lutris`: Nightjar's names for them.
	pub source: &'static str,
	/// The game's id in the store.
	pub id: String,
	/// When and how long the game was played, when the scan knows it.
	pub played: Played,
	/// A wide picture of the game.
	pub hero: Option<PathBuf>,
	/// Steam's own files about the game.
	pub steam: Option<SteamFiles>,
}

impl StoreGame {
	pub fn new(source: &'static str, id: impl Into<String>) -> Self {
		Self {
			source,
			id: id.into(),
			played: Played::default(),
			hero: None,
			steam: None,
		}
	}

	/// The store's name for the user.
	pub fn store_name(&self) -> &'static str {
		match self.source {
			"steam" => "Steam",
			"epic" => "Epic Games Store",
			"gog" => "GOG.com",
			"amazon" => "Amazon Games",
			"lutris" => "Lutris",
			other => other,
		}
	}
}

/// When a game was played last, in seconds since the epoch, and how many minutes in total. 0 means
/// never, `None` that the store does not say.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Played {
	pub last: Option<u64>,
	pub minutes: Option<u64>,
}

/// Where Steam keeps what it knows about a game.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteamFiles {
	/// Steam's folder, which has the `userdata` folder.
	pub root: PathBuf,
	/// The game's `appmanifest_<id>.acf`.
	pub manifest: PathBuf,
}

/// An installed game's update.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct GameUpdate {
	pub state: UpdateState,
	/// The size of the download, once Steam knows it.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub bytes_total: Option<u64>,
	/// How much of it is there; only with the size.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub bytes_done: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
	Waiting,
	Updating,
	Paused,
}

/// What Steam's files say about a game now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SteamGame {
	pub played: Played,
	pub collections: Vec<String>,
	pub update: Option<GameUpdate>,
}

/// What Steam's files say now about each of `games` (an id and its files), by manifest. Reads
/// files, so call it where blocking is allowed.
pub fn steam_games<'a>(games: impl Iterator<Item = (&'a str, &'a SteamFiles)>) -> HashMap<PathBuf, SteamGame> {
	let mut users: HashMap<&Path, SteamUser> = HashMap::new();
	let mut found = HashMap::new();
	for (id, files) in games {
		let user = users
			.entry(&files.root)
			.or_insert_with(|| SteamUser::read(&files.root).unwrap_or_default());
		let update = std::fs::read_to_string(&files.manifest)
			.ok()
			.and_then(|text| Vdf::parse(&text))
			.and_then(|manifest| manifest_update(manifest.at(&["AppState"])?));
		found.insert(
			files.manifest.clone(),
			SteamGame {
				played: user.played.get(id).copied().unwrap_or_default(),
				collections: user.collections.get(id).cloned().unwrap_or_default(),
				update,
			},
		);
	}
	found
}

/// What the Steam user who signed in last did with the games, by app id.
#[derive(Default)]
struct SteamUser {
	played: HashMap<String, Played>,
	collections: HashMap<String, Vec<String>>,
}

impl SteamUser {
	fn read(root: &Path) -> Option<Self> {
		// Steam writes the file of the user who is signed in, so the newest one is that user's.
		let config = std::fs::read_dir(root.join("userdata"))
			.ok()?
			.flatten()
			.map(|user| user.path().join("config"))
			.filter_map(|config| {
				let modified = std::fs::metadata(config.join("localconfig.vdf"))
					.and_then(|metadata| metadata.modified())
					.ok()?;
				Some((modified, config))
			})
			.max_by_key(|(modified, _): &(SystemTime, PathBuf)| *modified)?
			.1;
		let local = std::fs::read(config.join("localconfig.vdf")).ok()?;
		let collections = std::fs::read(config.join("cloudstorage/cloud-storage-namespace-1.json"))
			.map(|json| collections(&json))
			.unwrap_or_default();
		Some(Self {
			played: played(&String::from_utf8_lossy(&local)),
			collections,
		})
	}
}

/// The times of `localconfig.vdf`, by app id.
fn played(text: &str) -> HashMap<String, Played> {
	/// Steam's date for games played before it kept dates.
	const UNKNOWN_DATE: u64 = 86400;

	let Some(config) = Vdf::parse(text) else {
		return HashMap::new();
	};
	let Some(Vdf::Block(apps)) = config.at(&["UserLocalConfigStore", "Software", "Valve", "Steam", "apps"]) else {
		return HashMap::new();
	};
	apps.iter()
		.map(|(id, app)| {
			let last = app.number("LastPlayed");
			let played = Played {
				// Steam lists the apps of the library; one without the fields was never played.
				last: (last != Some(UNKNOWN_DATE)).then_some(last.unwrap_or(0)),
				minutes: Some(app.number("Playtime").unwrap_or(0)),
			};
			(id.clone(), played)
		})
		.collect()
}

/// The user's collections from Steam's cloud storage file, by app id. The file is a list of pairs
/// of a key and an object, whose value is JSON in a string.
fn collections(json: &[u8]) -> HashMap<String, Vec<String>> {
	#[derive(serde::Deserialize)]
	struct Item {
		#[serde(default)]
		is_deleted: bool,
		#[serde(default)]
		value: Option<String>,
	}
	#[derive(serde::Deserialize)]
	struct Collection {
		id: String,
		name: String,
		#[serde(default)]
		added: Vec<u64>,
	}

	let items: Vec<(String, serde_json::Value)> = serde_json::from_slice(json).unwrap_or_default();
	let mut found: HashMap<String, Vec<String>> = HashMap::new();
	for (key, item) in items {
		if !key.starts_with("user-collections.") {
			continue;
		}
		let Some(collection) = serde_json::from_value::<Item>(item)
			.ok()
			.filter(|item| !item.is_deleted)
			.and_then(|item| serde_json::from_str::<Collection>(&item.value?).ok())
		else {
			continue;
		};
		// The user hid the games of this one.
		if collection.id == "hidden" || collection.name.trim().is_empty() {
			continue;
		}
		for app in collection.added {
			let names = found.entry(app.to_string()).or_default();
			if !names.contains(&collection.name) {
				names.push(collection.name.clone());
			}
		}
	}
	for names in found.values_mut() {
		names.sort_by_cached_key(|name| name.to_lowercase());
	}
	found
}

/// The update of a game's manifest, for a game that is installed.
fn manifest_update(manifest: &Vdf) -> Option<GameUpdate> {
	// Steam's `EAppState` flags.
	const UPDATE_REQUIRED: u64 = 1 << 1;
	const FULLY_INSTALLED: u64 = 1 << 2;
	const UPDATE_RUNNING: u64 = 1 << 8;
	const UPDATE_PAUSED: u64 = 1 << 9;
	const UPDATE_STARTED: u64 = 1 << 10;
	/// It prepares, downloads, unpacks or moves the files.
	const WORKING: u64 = 1 << 19 | 1 << 20 | 1 << 21 | 1 << 22;

	let flags = manifest.number("StateFlags")?;
	if flags & FULLY_INSTALLED == 0 {
		return None;
	}
	let state = if flags & UPDATE_PAUSED != 0 {
		UpdateState::Paused
	} else if flags & (UPDATE_RUNNING | WORKING) != 0 {
		UpdateState::Updating
	} else if flags & UPDATE_STARTED != 0 {
		// Started before, and nothing runs now.
		UpdateState::Paused
	} else if flags & UPDATE_REQUIRED != 0 {
		UpdateState::Waiting
	} else {
		return None;
	};
	let bytes_total = manifest.number("BytesToDownload").filter(|bytes| *bytes > 0);
	Some(GameUpdate {
		state,
		bytes_total,
		bytes_done: bytes_total.map(|total| manifest.number("BytesDownloaded").unwrap_or(0).min(total)),
	})
}

/// Valve's text format: names with a text or a block of more names.
#[derive(Debug, PartialEq, Eq)]
enum Vdf {
	Text(String),
	Block(Vec<(String, Vdf)>),
}

enum Token {
	Text(String),
	Open,
	Close,
}

impl Vdf {
	/// The deepest nesting taken; Steam's files have less than ten levels.
	const MAX_DEPTH: usize = 32;

	/// The file as a block. `None` when it is cut short, as while Steam writes it.
	fn parse(text: &str) -> Option<Self> {
		let mut blocks: Vec<(String, Vec<(String, Vdf)>)> = vec![(String::new(), Vec::new())];
		let mut name: Option<String> = None;
		let mut chars = text.chars();
		while let Some(token) = Self::token(&mut chars)? {
			match (token, name.take()) {
				(Token::Text(text), None) => name = Some(text),
				(Token::Text(text), Some(name)) => blocks.last_mut()?.1.push((name, Self::Text(text))),
				(Token::Open, Some(name)) if blocks.len() < Self::MAX_DEPTH => blocks.push((name, Vec::new())),
				(Token::Close, None) if blocks.len() > 1 => {
					let (name, block) = blocks.pop()?;
					blocks.last_mut()?.1.push((name, Self::Block(block)));
				},
				_ => return None,
			}
		}
		let (_, root) = blocks.pop()?;
		(blocks.is_empty() && name.is_none()).then_some(Self::Block(root))
	}

	/// The next token, or `Some(None)` at the end. `None` for a text without its end.
	#[allow(clippy::option_option)]
	fn token(chars: &mut std::str::Chars<'_>) -> Option<Option<Token>> {
		loop {
			match chars.next() {
				None => return Some(None),
				Some('{') => return Some(Some(Token::Open)),
				Some('}') => return Some(Some(Token::Close)),
				Some('"') => {
					let mut text = String::new();
					loop {
						match chars.next()? {
							'"' => return Some(Some(Token::Text(text))),
							'\\' => text.push(match chars.next()? {
								'n' => '\n',
								't' => '\t',
								other => other,
							}),
							other => text.push(other),
						}
					}
				},
				Some('/') => {
					// A comment, to the end of the line.
					chars.find(|c| *c == '\n');
				},
				Some(_) => {},
			}
		}
	}

	/// The entry under `path`. Steam changes the case of some names, so it does not count.
	fn at(&self, path: &[&str]) -> Option<&Self> {
		path.iter().try_fold(self, |at, name| match at {
			Self::Block(entries) => entries
				.iter()
				.find(|(known, _)| known.eq_ignore_ascii_case(name))
				.map(|(_, entry)| entry),
			Self::Text(_) => None,
		})
	}

	fn number(&self, name: &str) -> Option<u64> {
		match self.at(&[name])? {
			Self::Text(text) => text.parse().ok(),
			Self::Block(_) => None,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn manifest(flags: u32, total: u64, done: u64) -> Option<GameUpdate> {
		let text = format!(
			"\"AppState\"\n{{\n\t\"appid\"\t\t\"400\"\n\t\"StateFlags\"\t\t\"{flags}\"\n\t\"BytesToDownload\"\t\t\"{total}\"\n\t\
			 \"BytesDownloaded\"\t\t\"{done}\"\n\t\"InstalledDepots\"\n\t{{\n\t}}\n}}\n"
		);
		manifest_update(Vdf::parse(&text).unwrap().at(&["appstate"]).unwrap())
	}

	#[test]
	fn a_manifest_says_what_is_left_of_an_update() {
		// Steam leaves the sizes of the last download in the manifest.
		assert_eq!(manifest(4, 100, 100), None);
		// Not installed yet: its download is no update.
		assert_eq!(manifest(1026, 100, 10), None);
		let update = |state, bytes_total, bytes_done| {
			Some(GameUpdate {
				state,
				bytes_total,
				bytes_done,
			})
		};
		assert_eq!(manifest(6, 0, 0), update(UpdateState::Waiting, None, None));
		assert_eq!(manifest(6, 100, 0), update(UpdateState::Waiting, Some(100), Some(0)));
		assert_eq!(
			manifest(4 | 2 | 256 | 1024 | 1 << 20, 100, 40),
			update(UpdateState::Updating, Some(100), Some(40))
		);
		assert_eq!(
			manifest(4 | 2 | 512 | 1024, 100, 140),
			update(UpdateState::Paused, Some(100), Some(100))
		);
		assert_eq!(
			manifest(1030, 100, 40),
			update(UpdateState::Paused, Some(100), Some(40))
		);
	}

	#[test]
	fn a_file_cut_short_is_not_read() {
		for text in ["\"a\" {", "\"a\" \"b", "\"a\"", "}", "{ }", "\"a\" { \"b\" }"] {
			assert_eq!(Vdf::parse(text), None, "{text}");
		}
		let deep = "\"a\" {".repeat(1000) + &"}".repeat(1000);
		assert_eq!(Vdf::parse(&deep), None);
		let parsed = Vdf::parse("\"a\" { \"b\\\"c\" \"d\\\\e\" // a \"comment\n }").unwrap();
		assert_eq!(parsed.at(&["A", "b\"c"]), Some(&Vdf::Text("d\\e".to_string())));
	}

	#[test]
	fn the_newest_users_files_say_how_a_game_was_played() {
		let folder = tempfile::tempdir().unwrap();
		let root = folder.path();
		let write = |user: &str, minutes: u32| {
			let config = root.join("userdata").join(user).join("config");
			std::fs::create_dir_all(config.join("cloudstorage")).unwrap();
			std::fs::write(
				config.join("localconfig.vdf"),
				format!(
					"\"UserLocalConfigStore\" {{ \"Software\" {{ \"valve\" {{ \"Steam\" {{ \"apps\" {{\n\
					 \"400\" {{ \"LastPlayed\" \"1700000000\" \"Playtime\" \"{minutes}\" }}\n\
					 \"500\" {{ \"LastPlayed\" \"86400\" \"Playtime\" \"4\" }}\n\
					 \"600\" {{ \"cloud\" {{ }} }}\n}} }} }} }} }}"
				),
			)
			.unwrap();
			std::fs::write(
				config.join("cloudstorage/cloud-storage-namespace-1.json"),
				r#"[["showcases.2",{"key":"showcases.2","value":"{}"}],
				["user-collections.b",{"value":"{\"id\":\"b\",\"name\":\"Puzzles\",\"added\":[400,500],\"removed\":[]}"}],
				["user-collections.a",{"value":"{\"id\":\"a\",\"name\":\"best\",\"added\":[400]}"}],
				["user-collections.hidden",{"value":"{\"id\":\"hidden\",\"name\":\"Hidden\",\"added\":[400]}"}],
				["user-collections.c",{"is_deleted":true}]]"#,
			)
			.unwrap();
		};
		write("1", 10);
		std::thread::sleep(std::time::Duration::from_millis(10));
		write("2", 20);

		let files = |id: &str| SteamFiles {
			root: root.to_path_buf(),
			manifest: root.join(format!("appmanifest_{id}.acf")),
		};
		let ids = ["400", "500", "600", "700"];
		let files: Vec<_> = ids.iter().map(|id| files(id)).collect();
		let games = steam_games(ids.into_iter().zip(&files));
		let played = |at: usize| games[&files[at].manifest].played;
		let known = |last, minutes| Played { last, minutes };
		assert_eq!(played(0), known(Some(1_700_000_000), Some(20)));
		assert_eq!(played(1), known(None, Some(4)));
		assert_eq!(played(2), known(Some(0), Some(0)));
		assert_eq!(played(3), known(None, None));
		assert_eq!(games[&files[0].manifest].collections, ["best", "Puzzles"]);
		assert_eq!(games[&files[1].manifest].collections, ["Puzzles"]);
	}
}
