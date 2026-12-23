//! File transfer over the native API: a paired device sends files to the transfer folder on
//! this computer and takes them back (`[files] transfer`).
//!
//! - `GET files`: the folder, its free space, the largest upload and its plain files. Needs the
//!   device's download permission.
//! - `POST files?name=`: an upload of exactly `Content-Length` bytes; `201` with the name it got
//!   (` (n)` added when the name was taken) and its size. Needs the upload permission. The bytes
//!   go to a hidden part file, which becomes the file once all of them came.
//! - `GET files/content?name=`: a file's bytes. Needs the download permission.
//!
//! Refusals are Rubylight's: 403 `forbidden` and `file_transfer_disabled`, 400 `invalid_name` and
//! `incomplete_upload`, 411 `length_required`, 413 `too_large`, 507 `insufficient_storage`,
//! 409 `transfer_busy` (one upload at a time from each device) and 404 `not_found`.

use std::collections::HashSet;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};
use std::time::UNIX_EPOCH;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::{Body, Frame, SizeHint};
use hyper::{Request, Response, StatusCode, header};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWriteExt, ReadBuf};

use super::native::{Refusal, json_response};
use crate::clients::Permissions;

/// The routes, under the native API's prefix.
pub const LIST_PATH: &str = "files";
pub const CONTENT_PATH: &str = "files/content";

/// The bytes a download reads at a time.
const CHUNK: usize = 64 * 1024;
/// What the name of a part file starts and ends with.
const PART_PREFIX: &str = ".";
const PART_SUFFIX: &str = ".moonshine-part";
/// The longest name, in bytes, as Linux file systems take it.
const MAX_NAME: usize = 255;

/// File transfer (`[files]`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct FilesConfig {
	/// Let paired devices with the file permissions send files to the transfer folder and take
	/// them from it. A device gets the permissions on the Clients page; new devices do not.
	pub transfer: bool,

	/// The transfer folder. Without it, `Moonshine` in the user's download folder.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub folder: Option<PathBuf>,

	/// The largest file a device may send, in MiB.
	pub max_file_mib: u64,

	/// Folders shared with paired devices (`[[files.shared_folder]]`): `name`, `path`, `write`
	/// and `devices` (names or fingerprints; empty for every device). A device also needs its
	/// permission to take files, and to write, the permission to send them.
	#[serde(rename = "shared_folder", skip_serializing_if = "Vec::is_empty")]
	pub shared_folders: Vec<super::folders::SharedFolderConfig>,
}

impl Default for FilesConfig {
	fn default() -> Self {
		Self {
			transfer: false,
			folder: None,
			max_file_mib: 4096,
			shared_folders: Vec::new(),
		}
	}
}

impl FilesConfig {
	/// The transfer folder.
	pub fn folder(&self) -> PathBuf {
		self.folder.clone().unwrap_or_else(|| {
			dirs::download_dir()
				.or_else(|| dirs::home_dir().map(|home| home.join("Downloads")))
				.unwrap_or_else(std::env::temp_dir)
				.join("Moonshine")
		})
	}

	fn max_bytes(&self) -> u64 {
		self.max_file_mib.saturating_mul(1024 * 1024)
	}
}

/// The transfer folder and the uploads that run.
#[derive(Default)]
pub(crate) struct FileTransfer {
	config: RwLock<FilesConfig>,
	/// The devices whose upload runs.
	uploads: Mutex<HashSet<String>>,
}

impl FileTransfer {
	pub fn new(config: FilesConfig) -> Self {
		Self {
			config: RwLock::new(config),
			uploads: Mutex::default(),
		}
	}

	pub fn set_config(&self, config: FilesConfig) {
		*self.config.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = config;
	}

	pub fn config(&self) -> FilesConfig {
		self.config
			.read()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.clone()
	}

	pub fn enabled(&self) -> bool {
		self.config().transfer
	}
}

/// A response with a whole body, or a file's bytes.
pub(super) type FileResponse = Response<http_body_util::Either<http_body_util::Full<Bytes>, FileBody>>;

pub(super) fn whole(response: Response<http_body_util::Full<Bytes>>) -> FileResponse {
	response.map(http_body_util::Either::Left)
}

/// A route under `files`: `route` is the path after the native API's prefix.
pub(super) async fn serve(
	transfer: &Arc<FileTransfer>,
	request: Request<hyper::body::Incoming>,
	route: &str,
	fingerprint: &str,
	permissions: Permissions,
) -> FileResponse {
	let config = transfer.config();
	let result = if !config.transfer {
		Err(Refusal::new(
			StatusCode::FORBIDDEN,
			"file_transfer_disabled",
			"File transfer is off on this PC.",
		))
	} else {
		let name = query_name(request.uri().query());
		match (request.method().clone(), route) {
			(hyper::Method::GET, LIST_PATH) => {
				may(permissions, Permissions::FILE_DOWNLOAD).and_then(|()| list(&config))
			},
			(hyper::Method::POST, LIST_PATH) => {
				match may(permissions, Permissions::FILE_UPLOAD).and_then(|()| ensure_folder(&config)) {
					Ok(folder) => upload(transfer, &config, &folder, request, name, fingerprint).await,
					Err(refusal) => Err(refusal),
				}
			},
			(hyper::Method::GET, CONTENT_PATH) => match may(permissions, Permissions::FILE_DOWNLOAD) {
				Ok(()) => {
					let name = name.filter(|name| valid_name(name)).ok_or_else(invalid_name);
					return match name {
						Ok(name) => download(&config.folder().join(name)).await,
						Err(refusal) => Err(refusal),
					}
					.unwrap_or_else(|refusal| whole(refusal.response()));
				},
				Err(refusal) => Err(refusal),
			},
			_ => Err(Refusal::new(
				StatusCode::NOT_FOUND,
				"not_found",
				"This PC does not offer that.",
			)),
		}
	};
	whole(result.unwrap_or_else(Refusal::response))
}

pub(super) fn may(permissions: Permissions, needed: u32) -> Result<(), Refusal> {
	if permissions.allows(needed) {
		return Ok(());
	}
	Err(Refusal::new(
		StatusCode::FORBIDDEN,
		"forbidden",
		"This device may not do that.",
	))
}

/// The `name` of a query, decoded.
pub(super) fn query_value(query: Option<&str>, key: &str) -> Option<String> {
	url::form_urlencoded::parse(query?.as_bytes())
		.find(|(name, _)| name == key)
		.map(|(_, value)| value.into_owned())
}

fn query_name(query: Option<&str>) -> Option<String> {
	query_value(query, "name")
}

/// Whether `name` names a file in the folder: one component, not hidden (part files are), no
/// control characters.
pub(super) fn valid_name(name: &str) -> bool {
	!name.is_empty()
		&& name.len() <= MAX_NAME
		&& !name.starts_with('.')
		&& !name.contains('/')
		&& !name.chars().any(char::is_control)
}

pub(super) fn invalid_name() -> Refusal {
	Refusal::new(
		StatusCode::BAD_REQUEST,
		"invalid_name",
		"That is not a valid file name.",
	)
}

/// The folder, made when it is not there yet.
fn ensure_folder(config: &FilesConfig) -> Result<PathBuf, Refusal> {
	let folder = config.folder();
	std::fs::create_dir_all(&folder).map_err(|e| {
		tracing::warn!("Failed to make the transfer folder {}: {e}", folder.display());
		Refusal::new(
			StatusCode::INTERNAL_SERVER_ERROR,
			"internal",
			"The PC could not open its transfer folder.",
		)
	})?;
	Ok(folder)
}

/// What the user may still write to the volume of `path`.
fn free_bytes(path: &Path) -> u64 {
	rustix::fs::statvfs(path).map_or(0, |stat| stat.f_bavail.saturating_mul(stat.f_frsize))
}

pub(super) fn modified_unix_ms(metadata: &std::fs::Metadata) -> u64 {
	metadata
		.modified()
		.ok()
		.and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
		.map_or(0, |since| since.as_millis() as u64)
}

#[derive(Serialize)]
struct FileEntry {
	name: String,
	size: u64,
	modified_unix_ms: u64,
}

fn list(config: &FilesConfig) -> Result<Response<http_body_util::Full<Bytes>>, Refusal> {
	let folder = ensure_folder(config)?;
	let mut files: Vec<FileEntry> = std::fs::read_dir(&folder)
		.map_err(|e| {
			tracing::warn!("Failed to read the transfer folder: {e}");
			Refusal::new(
				StatusCode::INTERNAL_SERVER_ERROR,
				"internal",
				"The PC could not read its transfer folder.",
			)
		})?
		.filter_map(Result::ok)
		.filter_map(|entry| {
			let name = entry.file_name().into_string().ok()?;
			// Plain files only: no folders, links, or uploads that run.
			let metadata = entry.path().symlink_metadata().ok()?;
			(valid_name(&name) && metadata.is_file()).then(|| FileEntry {
				size: metadata.len(),
				modified_unix_ms: modified_unix_ms(&metadata),
				name,
			})
		})
		.collect();
	files.sort_by(|a, b| a.name.cmp(&b.name));
	Ok(json_response(
		StatusCode::OK,
		&serde_json::json!({
			"folder": folder.display().to_string(),
			"free_bytes": free_bytes(&folder),
			"max_file_bytes": config.max_bytes(),
			"files": files,
		}),
	))
}

/// Holds a device's place among the uploads that run.
struct Uploading<'a> {
	transfer: &'a FileTransfer,
	fingerprint: String,
}

impl Drop for Uploading<'_> {
	fn drop(&mut self) {
		self.transfer
			.uploads
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.remove(&self.fingerprint);
	}
}

/// Removes a part file unless it became the file.
struct PartFile(Option<PathBuf>);

impl Drop for PartFile {
	fn drop(&mut self) {
		if let Some(path) = self.0.take() {
			let _ = std::fs::remove_file(path);
		}
	}
}

/// An upload of `name` into `folder`, which exists.
pub(super) async fn upload(
	transfer: &FileTransfer,
	config: &FilesConfig,
	folder: &Path,
	request: Request<hyper::body::Incoming>,
	name: Option<String>,
	fingerprint: &str,
) -> Result<Response<http_body_util::Full<Bytes>>, Refusal> {
	let name = name.filter(|name| valid_name(name)).ok_or_else(invalid_name)?;
	let length = request
		.headers()
		.get(header::CONTENT_LENGTH)
		.and_then(|value| value.to_str().ok())
		.and_then(|value| value.parse::<u64>().ok())
		.ok_or_else(|| {
			Refusal::new(
				StatusCode::LENGTH_REQUIRED,
				"length_required",
				"The upload needs a Content-Length.",
			)
		})?;
	if length > config.max_bytes() {
		return Err(Refusal::new(
			StatusCode::PAYLOAD_TOO_LARGE,
			"too_large",
			format!("The PC takes files of up to {} MiB.", config.max_file_mib),
		));
	}
	if length > free_bytes(folder) {
		return Err(Refusal::new(
			StatusCode::INSUFFICIENT_STORAGE,
			"insufficient_storage",
			"The PC does not have room for the file.",
		));
	}
	if !transfer
		.uploads
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner())
		.insert(fingerprint.to_string())
	{
		return Err(Refusal::new(
			StatusCode::CONFLICT,
			"transfer_busy",
			"Another upload from this device runs.",
		));
	}
	let _uploading = Uploading {
		transfer,
		fingerprint: fingerprint.to_string(),
	};

	let failed = |e: std::io::Error| {
		tracing::warn!("Failed to write an upload: {e}");
		if e.raw_os_error() == Some(libc::ENOSPC) {
			return Refusal::new(
				StatusCode::INSUFFICIENT_STORAGE,
				"insufficient_storage",
				"The PC does not have room for the file.",
			);
		}
		Refusal::new(
			StatusCode::INTERNAL_SERVER_ERROR,
			"internal",
			"The PC could not write the file.",
		)
	};
	let part_path = folder.join(format!("{PART_PREFIX}{name}.{}{PART_SUFFIX}", std::process::id()));
	let mut part = PartFile(Some(part_path.clone()));
	let mut file = tokio::fs::OpenOptions::new()
		.write(true)
		.create_new(true)
		.open(&part_path)
		.await
		.map_err(failed)?;
	let mut body = request.into_body();
	let mut received = 0u64;
	while let Some(frame) = body.frame().await {
		let Ok(frame) = frame else {
			break;
		};
		if let Ok(data) = frame.into_data() {
			received += data.len() as u64;
			file.write_all(&data).await.map_err(failed)?;
		}
	}
	if received != length {
		return Err(Refusal::new(
			StatusCode::BAD_REQUEST,
			"incomplete_upload",
			"The upload ended before all of the file came.",
		));
	}
	file.sync_all().await.map_err(failed)?;
	drop(file);

	// The name, or the first free one with ` (n)`.
	let mut number = 1;
	let final_name = loop {
		let candidate = numbered(&name, number);
		match rustix::fs::renameat_with(
			rustix::fs::CWD,
			&part_path,
			rustix::fs::CWD,
			folder.join(&candidate),
			rustix::fs::RenameFlags::NOREPLACE,
		) {
			Ok(()) => break candidate,
			Err(rustix::io::Errno::EXIST) if number < 1000 => number += 1,
			Err(e) => return Err(failed(e.into())),
		}
	};
	part.0 = None;
	tracing::info!("A device sent {final_name} ({received} bytes) to the transfer folder.");
	Ok(json_response(
		StatusCode::CREATED,
		&serde_json::json!({ "name": final_name, "size": received }),
	))
}

/// `name`, or with ` (n)` before its extension for `number` above 1.
fn numbered(name: &str, number: u32) -> String {
	if number <= 1 {
		return name.to_string();
	}
	match name.rsplit_once('.') {
		Some((stem, extension)) if !stem.is_empty() => format!("{stem} ({number}).{extension}"),
		_ => format!("{name} ({number})"),
	}
}

/// The bytes of the file at `path`.
pub(super) async fn download(path: &Path) -> Result<FileResponse, Refusal> {
	download_range(path, "application/octet-stream", None).await
}

/// A file's bytes, or the part that a `Range` header asks for (RFC 9110).
pub(super) async fn download_range(
	path: &Path,
	content_type: &'static str,
	range: Option<&str>,
) -> Result<FileResponse, Refusal> {
	let not_found = || Refusal::new(StatusCode::NOT_FOUND, "not_found", "No such file.");
	let mut file = tokio::fs::OpenOptions::new()
		.read(true)
		.custom_flags(libc::O_NOFOLLOW)
		.open(path)
		.await
		.map_err(|_| not_found())?;
	let metadata = file.metadata().await.map_err(|_| not_found())?;
	if !metadata.is_file() {
		return Err(not_found());
	}
	let size = metadata.len();
	let part = match range.map_or(ByteRange::Whole, |range| ByteRange::parse(range, size)) {
		ByteRange::Whole => None,
		ByteRange::Part { first, last } => {
			use tokio::io::AsyncSeekExt;
			file.seek(std::io::SeekFrom::Start(first))
				.await
				.map_err(|_| not_found())?;
			Some((first, last))
		},
		ByteRange::Outside => {
			let refusal = Refusal::new(
				StatusCode::RANGE_NOT_SATISFIABLE,
				"invalid_range",
				"The file ends before that part.",
			);
			let mut response = whole(refusal.response());
			let range = format!("bytes */{size}").parse().expect("valid");
			response.headers_mut().insert(header::CONTENT_RANGE, range);
			return Ok(response);
		},
	};
	let length = part.map_or(size, |(first, last)| last - first + 1);
	let mut response = Response::new(http_body_util::Either::Right(FileBody::new(file, length)));
	let headers = response.headers_mut();
	headers.insert(header::CONTENT_TYPE, header::HeaderValue::from_static(content_type));
	headers.insert(header::CONTENT_LENGTH, length.into());
	headers.insert(header::ACCEPT_RANGES, header::HeaderValue::from_static("bytes"));
	if let Some((first, last)) = part {
		let range = format!("bytes {first}-{last}/{size}").parse().expect("valid");
		headers.insert(header::CONTENT_RANGE, range);
		*response.status_mut() = StatusCode::PARTIAL_CONTENT;
	}
	Ok(response)
}

/// What a `Range` header asks for.
#[derive(Debug, PartialEq, Eq)]
enum ByteRange {
	/// All of it: also for a header the host does not read, such as one with several parts.
	Whole,
	/// The bytes `first` to `last`, both included.
	Part { first: u64, last: u64 },
	/// Nothing the file has.
	Outside,
}

impl ByteRange {
	fn parse(header: &str, size: u64) -> Self {
		let Some((first, last)) = header
			.trim()
			.strip_prefix("bytes=")
			.and_then(|range| range.trim().split_once('-'))
		else {
			return Self::Whole;
		};
		// `parse` takes a sign, which a range does not have.
		let number = |text: &str| {
			(!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
				.then(|| text.parse().unwrap_or(u64::MAX))
		};
		match (number(first), number(last)) {
			(Some(first), Some(last)) if last < first => Self::Whole,
			(Some(first), end) if end.is_some() || last.is_empty() => {
				if first >= size {
					return Self::Outside;
				}
				Self::Part {
					first,
					last: end.unwrap_or(u64::MAX).min(size - 1),
				}
			},
			// The last bytes of the file.
			(None, Some(count)) if first.is_empty() => {
				if count == 0 || size == 0 {
					return Self::Outside;
				}
				Self::Part {
					first: size.saturating_sub(count),
					last: size - 1,
				}
			},
			_ => Self::Whole,
		}
	}
}

/// A file's bytes, as a body. A read error ends it early, which the client sees as a body
/// shorter than its length.
pub(crate) struct FileBody {
	file: tokio::fs::File,
	remaining: u64,
	buf: Vec<u8>,
}

impl FileBody {
	pub fn new(file: tokio::fs::File, length: u64) -> Self {
		Self {
			file,
			remaining: length,
			buf: vec![0; CHUNK],
		}
	}
}

impl Body for FileBody {
	type Data = Bytes;
	type Error = Infallible;

	fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
		let this = &mut *self;
		if this.remaining == 0 {
			return Poll::Ready(None);
		}
		let want = (CHUNK as u64).min(this.remaining) as usize;
		let mut read = ReadBuf::new(&mut this.buf[..want]);
		match Pin::new(&mut this.file).poll_read(cx, &mut read) {
			Poll::Pending => Poll::Pending,
			Poll::Ready(Err(e)) => {
				tracing::warn!("Failed to read a file for a device: {e}");
				this.remaining = 0;
				Poll::Ready(None)
			},
			Poll::Ready(Ok(())) => {
				let filled = read.filled();
				if filled.is_empty() {
					// The file got shorter.
					this.remaining = 0;
					return Poll::Ready(None);
				}
				this.remaining -= filled.len() as u64;
				Poll::Ready(Some(Ok(Frame::data(Bytes::copy_from_slice(filled)))))
			},
		}
	}

	fn is_end_stream(&self) -> bool {
		self.remaining == 0
	}

	fn size_hint(&self) -> SizeHint {
		SizeHint::with_exact(self.remaining)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn names_are_one_plain_component() {
		assert!(valid_name("photo.jpg"));
		assert!(valid_name("a b (2).txt"));
		assert!(!valid_name(""));
		assert!(!valid_name(".hidden"));
		assert!(!valid_name(".."));
		assert!(!valid_name("a/b"));
		assert!(!valid_name("a\nb"));
		assert!(!valid_name(&"x".repeat(256)));
	}

	#[test]
	fn a_range_names_a_part_of_the_file() {
		let part = |first, last| ByteRange::Part { first, last };
		for (header, expected) in [
			("bytes=0-", part(0, 99)),
			("bytes=10-19", part(10, 19)),
			("bytes=90-500", part(90, 99)),
			("bytes=-10", part(90, 99)),
			("bytes=-500", part(0, 99)),
			("bytes=99999999999999999999999-", ByteRange::Outside),
			("bytes=100-", ByteRange::Outside),
			("bytes=-0", ByteRange::Outside),
			("bytes=20-10", ByteRange::Whole),
			("bytes=0-1,5-6", ByteRange::Whole),
			("bytes=-", ByteRange::Whole),
			("bytes=+1-2", ByteRange::Whole),
			("bytes=a-b", ByteRange::Whole),
			("lines=1-2", ByteRange::Whole),
		] {
			assert_eq!(ByteRange::parse(header, 100), expected, "{header}");
		}
		assert_eq!(ByteRange::parse("bytes=0-", 0), ByteRange::Outside);
	}

	#[tokio::test]
	async fn a_part_of_a_file_is_sent() {
		use http_body_util::BodyExt;
		let folder = tempfile::tempdir().unwrap();
		let path = folder.path().join("clip.mp4");
		std::fs::write(&path, b"0123456789").unwrap();
		for (range, status, content_range, body) in [
			(None, 200, None, "0123456789"),
			(Some("bytes=3-5"), 206, Some("bytes 3-5/10"), "345"),
			(Some("bytes=7-"), 206, Some("bytes 7-9/10"), "789"),
		] {
			let response = download_range(&path, "video/mp4", range).await.ok().unwrap();
			assert_eq!(response.status(), status);
			let headers = response.headers().clone();
			assert_eq!(headers[header::CONTENT_LENGTH], body.len().to_string().as_str());
			assert_eq!(
				headers.get(header::CONTENT_RANGE).map(|v| v.to_str().unwrap()),
				content_range
			);
			assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
			assert_eq!(response.into_body().collect().await.unwrap().to_bytes(), body);
		}
		let response = download_range(&path, "video/mp4", Some("bytes=10-"))
			.await
			.ok()
			.unwrap();
		assert_eq!(response.status(), 416);
		assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes */10");
	}

	#[test]
	fn a_taken_name_gets_a_number_before_its_extension() {
		assert_eq!(numbered("photo.jpg", 1), "photo.jpg");
		assert_eq!(numbered("photo.jpg", 2), "photo (2).jpg");
		assert_eq!(numbered("archive.tar.gz", 3), "archive.tar (3).gz");
		assert_eq!(numbered("README", 2), "README (2)");
	}

	#[test]
	fn the_name_comes_from_the_query() {
		assert_eq!(query_name(Some("name=a%20b.txt")), Some("a b.txt".to_string()));
		assert_eq!(query_name(Some("other=1")), None);
		assert_eq!(query_name(None), None);
	}

	#[test]
	fn the_listing_has_plain_files_only() {
		let dir = std::env::temp_dir().join(format!("moonshine-files-{}", std::process::id()));
		std::fs::create_dir_all(dir.join("sub")).unwrap();
		std::fs::write(dir.join("b.txt"), "bb").unwrap();
		std::fs::write(dir.join("a.txt"), "a").unwrap();
		std::fs::write(dir.join(".part.moonshine-part"), "x").unwrap();
		std::os::unix::fs::symlink(dir.join("a.txt"), dir.join("link")).unwrap();
		let config = FilesConfig {
			transfer: true,
			folder: Some(dir.clone()),
			max_file_mib: 1,
			shared_folders: Vec::new(),
		};
		let response = list(&config).unwrap();
		let body = futures_util::FutureExt::now_or_never(response.into_body().collect())
			.unwrap()
			.unwrap()
			.to_bytes();
		let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
		let names: Vec<&str> = json["files"]
			.as_array()
			.unwrap()
			.iter()
			.map(|file| file["name"].as_str().unwrap())
			.collect();
		assert_eq!(names, ["a.txt", "b.txt"]);
		assert_eq!(json["files"][1]["size"], 2);
		assert_eq!(json["max_file_bytes"], 1024 * 1024);
		std::fs::remove_dir_all(&dir).unwrap();
	}
}
