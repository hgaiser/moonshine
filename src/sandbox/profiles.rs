//! Profiles: a home folder of its own for an application in the sandbox.
//!
//! A profile lives in `$XDG_DATA_HOME/moonshine/profiles/<name>` (by default
//! `~/.local/share/moonshine/profiles/<name>`). The sandbox mounts it over the user's home folder,
//! so the application (for example Steam) has its own settings, login and files.

use std::path::{Path, PathBuf};

/// The longest profile name.
const MAX_NAME_LENGTH: usize = 64;

/// Check a profile name. A name becomes a folder name, so it can only hold letters, digits, `_`,
/// `-` and `.`, and it cannot start with `.`.
pub fn validate_name(name: &str) -> Result<(), String> {
	if name.is_empty() {
		return Err("A profile name cannot be empty.".to_string());
	}
	if name.len() > MAX_NAME_LENGTH {
		return Err(format!(
			"The profile name \"{name}\" is too long (more than {MAX_NAME_LENGTH} characters)."
		));
	}
	if name.starts_with('.') {
		return Err(format!("The profile name \"{name}\" cannot start with a dot."));
	}
	if let Some(c) = name
		.chars()
		.find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
	{
		return Err(format!(
			"The profile name \"{name}\" contains \"{c}\". Use only letters, digits, \"_\", \"-\" and \".\"."
		));
	}
	Ok(())
}

/// The folder that holds all profiles.
pub fn profiles_dir() -> Option<PathBuf> {
	dirs::data_dir().map(|dir| dir.join("moonshine").join("profiles"))
}

/// The home folder of a profile. The name must be valid (see [`validate_name`]).
pub fn profile_dir(name: &str) -> Result<PathBuf, String> {
	validate_name(name)?;
	let dir =
		profiles_dir().ok_or_else(|| "Cannot find the data folder ($XDG_DATA_HOME or ~/.local/share).".to_string())?;
	Ok(dir.join(name))
}

/// A profile folder on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileOnDisk {
	pub name: String,
	pub path: PathBuf,
}

/// The profile folders that exist on disk, sorted by name.
pub fn list() -> Vec<ProfileOnDisk> {
	let Some(dir) = profiles_dir() else {
		return Vec::new();
	};
	list_in(&dir)
}

fn list_in(dir: &Path) -> Vec<ProfileOnDisk> {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return Vec::new();
	};
	let mut profiles: Vec<ProfileOnDisk> = entries
		.filter_map(Result::ok)
		.filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
		.filter_map(|entry| {
			let name = entry.file_name().into_string().ok()?;
			validate_name(&name).ok()?;
			Some(ProfileOnDisk {
				name,
				path: entry.path(),
			})
		})
		.collect();
	profiles.sort_by(|a, b| a.name.cmp(&b.name));
	profiles
}

/// The size of a folder in bytes, without following symbolic links. This can take long for a big
/// profile: call it on a blocking thread.
pub fn disk_usage(path: &Path) -> u64 {
	walkdir::WalkDir::new(path)
		.follow_links(false)
		.into_iter()
		.filter_map(Result::ok)
		.filter_map(|entry| entry.metadata().ok())
		.filter(|metadata| !metadata.is_dir())
		.map(|metadata| {
			use std::os::unix::fs::MetadataExt;
			// Blocks in use, so sparse files (such as Proton prefixes) count as on disk.
			metadata.blocks() * 512
		})
		.sum()
}

/// Delete a profile folder and everything in it. Blocking.
pub fn delete(name: &str) -> Result<(), String> {
	let path = profile_dir(name)?;
	if !path.is_dir() {
		return Err(format!("The profile \"{name}\" does not exist."));
	}
	let error = |e: std::io::Error| format!("Cannot delete the profile \"{name}\" ({}): {e}", path.display());
	match std::fs::remove_dir_all(&path) {
		Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
			// A folder without write permission (some runtimes make them) blocks the removal of
			// its files. The user owns them, so give the folders write permission and try again.
			make_folders_writable(&path);
			std::fs::remove_dir_all(&path).map_err(error)
		},
		result => result.map_err(error),
	}
}

fn make_folders_writable(path: &Path) {
	use std::os::unix::fs::PermissionsExt;
	for entry in walkdir::WalkDir::new(path)
		.follow_links(false)
		.into_iter()
		.filter_map(Result::ok)
	{
		if entry.file_type().is_dir()
			&& let Ok(metadata) = entry.metadata()
		{
			let mut permissions = metadata.permissions();
			permissions.set_mode(permissions.mode() | 0o700);
			let _ = std::fs::set_permissions(entry.path(), permissions);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn valid_names() {
		for name in ["alice", "Alice_2", "a.b-c", "x"] {
			assert_eq!(validate_name(name), Ok(()), "{name}");
		}
	}

	#[test]
	fn invalid_names() {
		for name in ["", ".", "..", ".hidden", "a/b", "../etc", "a b", "é", &"a".repeat(65)] {
			assert!(validate_name(name).is_err(), "{name:?}");
		}
	}

	#[test]
	fn profile_dir_is_under_the_profiles_folder() {
		let dir = profile_dir("alice").unwrap();
		assert!(dir.ends_with("moonshine/profiles/alice"));
		assert!(profile_dir("../alice").is_err());
	}

	#[test]
	fn list_skips_files_and_invalid_names() {
		let tempdir = tempfile::tempdir().unwrap();
		std::fs::create_dir(tempdir.path().join("bob")).unwrap();
		std::fs::create_dir(tempdir.path().join("alice")).unwrap();
		std::fs::create_dir(tempdir.path().join(".cache")).unwrap();
		std::fs::write(tempdir.path().join("file"), b"").unwrap();
		let names: Vec<String> = list_in(tempdir.path()).into_iter().map(|p| p.name).collect();
		assert_eq!(names, ["alice", "bob"]);
	}

	#[test]
	fn delete_removes_read_only_folders() {
		use std::os::unix::fs::PermissionsExt;
		let tempdir = tempfile::tempdir().unwrap();
		let locked = tempdir.path().join("profile/runtime/locked");
		std::fs::create_dir_all(&locked).unwrap();
		std::fs::write(locked.join("file"), b"x").unwrap();
		std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
		let path = tempdir.path().join("profile");
		assert!(std::fs::remove_dir_all(&path).is_err());
		make_folders_writable(&path);
		std::fs::remove_dir_all(&path).unwrap();
	}

	#[test]
	fn disk_usage_counts_files() {
		let tempdir = tempfile::tempdir().unwrap();
		std::fs::create_dir(tempdir.path().join("sub")).unwrap();
		std::fs::write(tempdir.path().join("sub/file"), vec![1u8; 10_000]).unwrap();
		assert!(disk_usage(tempdir.path()) >= 10_000);
	}
}
