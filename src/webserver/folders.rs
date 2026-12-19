//! Shared folders over the native API: folders on this computer that paired devices browse and
//! move files in and out of (`[[files.shared_folder]]`).
//!
//! - `GET folders`: the folders the device has a grant for: `id` (a hash of the folder's path,
//!   so it stays when the name changes), `name` and `access` (`read` or `write`).
//! - `GET folders/{id}/entries?path=`: a directory of the folder (`path` relative, `/` between
//!   names, empty for the folder itself): its plain files and directories.
//! - `GET folders/{id}/content?path=`: a file's bytes.
//! - `PUT folders/{id}/content?path=`: an upload into an existing directory, as `POST files`
//!   takes and answers it. Needs a `write` grant.
//! - `folders/{id}/dav/`: the folder over WebDAV, to mount it (see [`super::dav`]).
//!
//! A device has a grant for a folder that lists it (by name or fingerprint) or lists no device,
//! while it has the permission to take files (and for `write`, to send them too, on a folder
//! with `write = true`). A path never leaves its folder: its names are plain, and the path it
//! resolves to must be in the folder, so a link that points out is refused.

use std::path::{Path, PathBuf};

use bytes::Bytes;
use hyper::{Request, Response, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::Digest;

use super::files::{self, FileResponse, FileTransfer, FilesConfig};
use super::native::{Refusal, json_response};
use crate::clients::Permissions;

/// The route under the native API's prefix.
pub const PATH: &str = "folders";
/// The most names in a path.
const MAX_DEPTH: usize = 64;

/// A folder shared with paired devices (`[[files.shared_folder]]`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SharedFolderConfig {
	/// What devices call the folder.
	pub name: String,
	/// The folder on this computer.
	pub path: PathBuf,
	/// Devices with the permission to send files may also write to it.
	#[serde(default)]
	pub write: bool,
	/// The devices it is shared with, by name or certificate fingerprint. Empty: every paired
	/// device with the permission to take files.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub devices: Vec<String>,
}

impl SharedFolderConfig {
	/// The folder's id: the start of its path's SHA-256, in hex.
	pub fn id(&self) -> String {
		let digest = sha2::Sha256::digest(self.path.as_os_str().as_encoded_bytes());
		digest[..8].iter().map(|byte| format!("{byte:02x}")).collect()
	}

	/// What a device may do in the folder: `None` without a grant, else whether it may write.
	pub fn access(&self, fingerprint: &str, device_name: &str, permissions: Permissions) -> Option<bool> {
		let listed = self.devices.is_empty()
			|| self
				.devices
				.iter()
				.any(|device| device.eq_ignore_ascii_case(fingerprint) || device == device_name);
		(listed && permissions.allows(Permissions::FILE_DOWNLOAD))
			.then(|| self.write && permissions.allows(Permissions::FILE_UPLOAD))
	}
}

/// The folders a device has a grant for, with whether it may write.
pub(super) fn granted<'a>(
	config: &'a FilesConfig,
	fingerprint: &str,
	device_name: &str,
	permissions: Permissions,
) -> Vec<(&'a SharedFolderConfig, bool)> {
	config
		.shared_folders
		.iter()
		.filter_map(|folder| Some((folder, folder.access(fingerprint, device_name, permissions)?)))
		.collect()
}

/// A route under `folders`: `route` is the path after the native API's prefix.
pub(super) async fn serve(
	transfer: &FileTransfer,
	request: Request<hyper::body::Incoming>,
	route: &str,
	fingerprint: &str,
	device_name: &str,
	permissions: Permissions,
) -> FileResponse {
	let config = transfer.config();
	if config.shared_folders.is_empty() {
		return files::whole(
			Refusal::new(StatusCode::FORBIDDEN, "folders_disabled", "This PC shares no folders.").response(),
		);
	}
	let grants = granted(&config, fingerprint, device_name, permissions);
	let not_found = || Refusal::new(StatusCode::NOT_FOUND, "not_found", "This PC does not offer that.");
	let rest = route.strip_prefix(PATH).unwrap_or_default();
	if rest.is_empty() {
		if request.method() != hyper::Method::GET {
			return files::whole(not_found().response());
		}
		let folders: Vec<serde_json::Value> = grants
			.iter()
			.map(|(folder, write)| {
				serde_json::json!({
					"id": folder.id(),
					"name": folder.name,
					"access": if *write { "write" } else { "read" },
				})
			})
			.collect();
		return files::whole(json_response(
			StatusCode::OK,
			&serde_json::json!({ "folders": folders }),
		));
	}
	let Some((id, action)) = rest.strip_prefix('/').and_then(|rest| rest.split_once('/')) else {
		return files::whole(not_found().response());
	};
	let Some((folder, write)) = grants.into_iter().find(|(folder, _)| folder.id() == id) else {
		return files::whole(not_found().response());
	};
	if let Some(rest) = action
		.strip_prefix("dav")
		.filter(|rest| rest.is_empty() || rest.starts_with('/'))
	{
		return super::dav::serve(&config, folder, write, request, rest).await;
	}
	let path = files::query_value(request.uri().query(), "path").unwrap_or_default();
	let result = match (request.method().clone(), action) {
		(hyper::Method::GET, "entries") => resolve(folder, &path).and_then(|dir| entries(&dir, &path)),
		(hyper::Method::GET, "content") => match resolve(folder, &path) {
			Ok(file) => {
				return files::download(&file)
					.await
					.unwrap_or_else(|refusal| files::whole(refusal.response()));
			},
			Err(refusal) => Err(refusal),
		},
		(hyper::Method::PUT, "content") if !write => Err(Refusal::new(
			StatusCode::FORBIDDEN,
			"forbidden",
			"This device may not write to this folder.",
		)),
		(hyper::Method::PUT, "content") => {
			let (parent, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
			match resolve(folder, parent) {
				Ok(dir) if dir.is_dir() => {
					files::upload(transfer, &config, &dir, request, Some(name.to_string()), fingerprint).await
				},
				Ok(_) => Err(not_found()),
				Err(refusal) => Err(refusal),
			}
		},
		_ => Err(not_found()),
	};
	files::whole(result.unwrap_or_else(Refusal::response))
}

/// The names of a path in a folder, or `None` for one that is not plain.
fn names(path: &str) -> Option<Vec<&str>> {
	if path.is_empty() {
		return Some(Vec::new());
	}
	let names: Vec<&str> = path.split('/').collect();
	(names.len() <= MAX_DEPTH
		&& names
			.iter()
			.all(|name| !name.is_empty() && *name != "." && *name != ".." && !name.contains('\0')))
	.then_some(names)
}

/// Where `path` of `folder` is on this computer: in the folder, after links.
pub(super) fn resolve(folder: &SharedFolderConfig, path: &str) -> Result<PathBuf, Refusal> {
	let names = names(path).ok_or_else(files::invalid_name)?;
	let root = folder.path.canonicalize().map_err(|e| {
		tracing::warn!("Failed to open the shared folder {}: {e}", folder.path.display());
		Refusal::new(
			StatusCode::FORBIDDEN,
			"folder_unreadable",
			"The PC cannot read this folder.",
		)
	})?;
	let target = names.iter().fold(root.clone(), |target, name| target.join(name));
	let resolved = target
		.canonicalize()
		.map_err(|_| Refusal::new(StatusCode::NOT_FOUND, "not_found", "No such file."))?;
	if !resolved.starts_with(&root) {
		return Err(Refusal::new(StatusCode::NOT_FOUND, "not_found", "No such file."));
	}
	Ok(resolved)
}

fn entries(dir: &Path, path: &str) -> Result<Response<http_body_util::Full<Bytes>>, Refusal> {
	let read = std::fs::read_dir(dir).map_err(|e| match e.kind() {
		std::io::ErrorKind::NotADirectory | std::io::ErrorKind::NotFound => {
			Refusal::new(StatusCode::NOT_FOUND, "not_found", "No such folder.")
		},
		_ => Refusal::new(
			StatusCode::FORBIDDEN,
			"folder_unreadable",
			"The PC cannot read this folder.",
		),
	})?;
	let mut entries: Vec<serde_json::Value> = read
		.filter_map(Result::ok)
		.filter_map(|entry| {
			let name = entry.file_name().into_string().ok()?;
			// Plain files and directories: no links, and no uploads that run.
			let metadata = entry.path().symlink_metadata().ok()?;
			let kind = if metadata.is_dir() {
				"dir"
			} else if metadata.is_file() && !name.ends_with(".moonshine-part") {
				"file"
			} else {
				return None;
			};
			Some(serde_json::json!({
				"name": name,
				"kind": kind,
				"size": if kind == "dir" { 0 } else { metadata.len() },
				"modified_unix_ms": files::modified_unix_ms(&metadata),
			}))
		})
		.collect();
	entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
	Ok(json_response(
		StatusCode::OK,
		&serde_json::json!({ "path": path, "entries": entries }),
	))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn folder(path: PathBuf, write: bool, devices: &[&str]) -> SharedFolderConfig {
		SharedFolderConfig {
			name: "Music".into(),
			path,
			write,
			devices: devices.iter().map(|device| device.to_string()).collect(),
		}
	}

	#[test]
	fn grants_need_the_permissions_and_a_listing() {
		let both = Permissions(Permissions::FILE_DOWNLOAD | Permissions::FILE_UPLOAD);
		let read = Permissions(Permissions::FILE_DOWNLOAD);
		let everyone = folder("/m".into(), true, &[]);
		assert_eq!(everyone.access("ab", "TV", both), Some(true));
		assert_eq!(everyone.access("ab", "TV", read), Some(false));
		assert_eq!(everyone.access("ab", "TV", Permissions(Permissions::FILE_UPLOAD)), None);
		let listed = folder("/m".into(), false, &["TV", "CDEF"]);
		assert_eq!(listed.access("ab", "TV", both), Some(false));
		assert_eq!(listed.access("cdef", "Phone", both), Some(false));
		assert_eq!(listed.access("ab", "Phone", both), None);
		// The id comes from the path, not the name.
		let mut renamed = everyone.clone();
		renamed.name = "Songs".into();
		assert_eq!(renamed.id(), everyone.id());
		assert_eq!(everyone.id().len(), 16);
		assert_ne!(folder("/n".into(), true, &[]).id(), everyone.id());
	}

	#[test]
	fn paths_stay_in_their_folder() {
		assert_eq!(names(""), Some(vec![]));
		assert_eq!(names("a/b.txt"), Some(vec!["a", "b.txt"]));
		assert_eq!(names("a//b"), None);
		assert_eq!(names("../x"), None);
		assert_eq!(names("a/./b"), None);
		assert_eq!(names("/a"), None);
		assert_eq!(names(&vec!["a"; MAX_DEPTH + 1].join("/")), None);

		let dir = std::env::temp_dir().join(format!("moonshine-folders-{}", std::process::id()));
		let outside = std::env::temp_dir().join(format!("moonshine-outside-{}", std::process::id()));
		std::fs::create_dir_all(dir.join("sub")).unwrap();
		std::fs::create_dir_all(&outside).unwrap();
		std::fs::write(dir.join("sub/a.txt"), "a").unwrap();
		std::fs::write(outside.join("secret"), "s").unwrap();
		std::os::unix::fs::symlink(&outside, dir.join("out")).unwrap();
		let shared = folder(dir.clone(), false, &[]);
		assert!(resolve(&shared, "sub/a.txt").unwrap().ends_with("sub/a.txt"));
		assert!(resolve(&shared, "out/secret").is_err());
		assert!(resolve(&shared, "missing").is_err());
		// The link is not listed.
		let listing = entries(&dir, "").unwrap();
		let body = futures_util::FutureExt::now_or_never(http_body_util::BodyExt::collect(listing.into_body()))
			.unwrap()
			.unwrap()
			.to_bytes();
		let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
		assert_eq!(json["entries"].as_array().unwrap().len(), 1);
		assert_eq!(json["entries"][0]["kind"], "dir");
		std::fs::remove_dir_all(&dir).unwrap();
		std::fs::remove_dir_all(&outside).unwrap();
	}
}
