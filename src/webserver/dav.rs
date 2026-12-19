//! Shared folders over WebDAV, class 1 (`folders.mount`): `folders/{id}/dav/` serves a shared
//! folder so that the device's operating system can mount it as a drive.
//!
//! The grants are those of the native routes: a device sees only the folders it has a grant
//! for, and changes one (`PUT`, `DELETE`, `MKCOL`, `COPY`, `MOVE`, `PROPPATCH`) only with a
//! `write` grant. A path never leaves its folder: each name is plain, the directory it is in
//! must resolve into the folder, and a link is neither listed nor changed. Uploads that run
//! (`*.moonshine-part`) are not listed and cannot be named.
//!
//! - `OPTIONS`: `DAV: 1` and the methods the device may use.
//! - `PROPFIND` with `Depth` 0 or 1 (`infinity` is refused with `propfind-finite-depth`), and
//!   `allprop`, `propname` or `prop`: `resourcetype`, `displayname`, `getlastmodified`,
//!   `creationdate`, and for a file `getcontentlength`, `getcontenttype` and `getetag`.
//! - `GET` and `HEAD` of a file.
//! - `PUT`: a new file, or a new version of one, written beside it and renamed over it once all
//!   of it came. Up to the transfer's `max_file_mib`.
//! - `DELETE`, `MKCOL`, `COPY` (`Depth` 0 or infinity) and `MOVE`, with `Overwrite`.
//! - `PROPPATCH`: no property can be changed (each is `403`).
//!
//! No locks (that is class 2): a client that needs them mounts the folder read-only.

use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, StatusCode, header};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use tokio::io::AsyncWriteExt;

use super::files::{self, FileResponse, FilesConfig};
use super::folders::{self, SharedFolderConfig};

/// The largest `PROPFIND` or `PROPPATCH` body.
const MAX_XML: usize = 64 * 1024;
const DAV_NS: &str = "DAV:";
/// What a name in an href escapes.
const SEGMENT: &AsciiSet = &CONTROLS
	.add(b' ')
	.add(b'"')
	.add(b'#')
	.add(b'%')
	.add(b'&')
	.add(b'\'')
	.add(b'/')
	.add(b'<')
	.add(b'>')
	.add(b'?')
	.add(b'[')
	.add(b'\\')
	.add(b']')
	.add(b'^')
	.add(b'`')
	.add(b'{')
	.add(b'|')
	.add(b'}');
const READ_METHODS: &str = "OPTIONS, GET, HEAD, PROPFIND";
const WRITE_METHODS: &str = "OPTIONS, GET, HEAD, PROPFIND, PROPPATCH, PUT, DELETE, MKCOL, COPY, MOVE";

/// Names the part files of uploads that run at the same time.
static NEXT_PART: AtomicU64 = AtomicU64::new(0);

type Whole = Response<Full<Bytes>>;

/// A WebDAV request for `folder`: `rest` is the request's path after `dav` (empty, or `/` and
/// the names, percent-encoded).
pub(super) async fn serve<B>(
	config: &FilesConfig,
	folder: &SharedFolderConfig,
	write: bool,
	request: Request<B>,
	rest: &str,
) -> FileResponse
where
	B: hyper::body::Body<Data = Bytes> + Unpin,
	B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
	let base = format!("{}{}/{}/dav/", super::native::PREFIX, folders::PATH, folder.id());
	let Some(path) = decode(rest) else {
		return files::whole(empty(StatusCode::BAD_REQUEST));
	};
	let method = request.method().as_str().to_string();
	let changes = matches!(
		method.as_str(),
		"PUT" | "DELETE" | "MKCOL" | "COPY" | "MOVE" | "PROPPATCH"
	);
	if changes && !write {
		return files::whole(empty(StatusCode::FORBIDDEN));
	}
	let result = match method.as_str() {
		"OPTIONS" => Ok(options(write)),
		"GET" | "HEAD" => return get(folder, &path, method == "HEAD").await,
		"PROPFIND" => propfind(folder, &base, &path, request).await,
		"PROPPATCH" => proppatch(folder, &base, &path, request).await,
		"PUT" => put(config, folder, &path, request).await,
		"DELETE" => delete(folder, &path).await,
		"MKCOL" => mkcol(folder, &path, &request),
		"COPY" | "MOVE" => copy_or_move(folder, &base, &path, &request, method == "MOVE").await,
		_ => {
			let mut response = empty(StatusCode::METHOD_NOT_ALLOWED);
			let allow = if write { WRITE_METHODS } else { READ_METHODS };
			response
				.headers_mut()
				.insert(header::ALLOW, allow.parse().expect("valid"));
			Ok(response)
		},
	};
	files::whole(result.unwrap_or_else(empty))
}

fn empty(status: StatusCode) -> Whole {
	let mut response = Response::new(Full::default());
	*response.status_mut() = status;
	response
}

/// The path of the names in `rest`, joined with `/`; `None` for a name that is not plain.
fn decode(rest: &str) -> Option<String> {
	let trimmed = rest.strip_prefix('/').unwrap_or(rest);
	let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
	if trimmed.is_empty() {
		return Some(String::new());
	}
	let mut names = Vec::new();
	for segment in trimmed.split('/') {
		let name = percent_decode_str(segment).decode_utf8().ok()?;
		if !valid_name(&name) {
			return None;
		}
		names.push(name.into_owned());
	}
	Some(names.join("/"))
}

/// A name a folder can hold: hidden files too, but no part file of an upload.
fn valid_name(name: &str) -> bool {
	!name.is_empty()
		&& name.len() <= files::MAX_NAME
		&& name != "."
		&& name != ".."
		&& !name.contains('/')
		&& !name.chars().any(char::is_control)
		&& !name.ends_with(files::PART_SUFFIX)
}

/// The href of `path` (a collection's ends with `/`).
fn href(base: &str, path: &str, collection: bool) -> String {
	let mut href = base.to_string();
	if !path.is_empty() {
		let names: Vec<String> = path
			.split('/')
			.map(|name| utf8_percent_encode(name, SEGMENT).to_string())
			.collect();
		href.push_str(&names.join("/"));
		if collection {
			href.push('/');
		}
	}
	href
}

fn escape(text: &str) -> String {
	let mut escaped = String::with_capacity(text.len());
	for c in text.chars() {
		match c {
			'&' => escaped.push_str("&amp;"),
			'<' => escaped.push_str("&lt;"),
			'>' => escaped.push_str("&gt;"),
			'"' => escaped.push_str("&quot;"),
			'\'' => escaped.push_str("&apos;"),
			c => escaped.push(c),
		}
	}
	escaped
}

/// An error of the file system, as a status.
fn io_status(e: &std::io::Error) -> StatusCode {
	if e.raw_os_error() == Some(libc::ENOSPC) {
		return StatusCode::INSUFFICIENT_STORAGE;
	}
	match e.kind() {
		std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
		std::io::ErrorKind::PermissionDenied => StatusCode::FORBIDDEN,
		std::io::ErrorKind::AlreadyExists => StatusCode::METHOD_NOT_ALLOWED,
		std::io::ErrorKind::DirectoryNotEmpty => StatusCode::CONFLICT,
		_ => {
			tracing::warn!("A shared folder's WebDAV request failed: {e}");
			StatusCode::INTERNAL_SERVER_ERROR
		},
	}
}

/// An entry that exists: where it is, after links in the folder.
fn existing(folder: &SharedFolderConfig, path: &str) -> Result<(PathBuf, Metadata), StatusCode> {
	let target = folders::resolve(folder, path).map_err(|_| StatusCode::NOT_FOUND)?;
	let metadata = std::fs::metadata(&target).map_err(|_| StatusCode::NOT_FOUND)?;
	Ok((target, metadata))
}

/// The place of an entry to make, change or remove: in its directory, which must exist (409
/// otherwise), and not a link (403). The folder itself is 403.
fn place(folder: &SharedFolderConfig, path: &str) -> Result<(PathBuf, Option<Metadata>), StatusCode> {
	let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
	if name.is_empty() {
		return Err(StatusCode::FORBIDDEN);
	}
	let dir = folders::resolve(folder, parent).map_err(|_| StatusCode::CONFLICT)?;
	if !dir.is_dir() {
		return Err(StatusCode::CONFLICT);
	}
	let target = dir.join(name);
	let metadata = target.symlink_metadata().ok();
	if metadata
		.as_ref()
		.is_some_and(|metadata| metadata.file_type().is_symlink())
	{
		return Err(StatusCode::FORBIDDEN);
	}
	Ok((target, metadata))
}

/// The same, for an entry that must exist.
fn present(folder: &SharedFolderConfig, path: &str) -> Result<(PathBuf, Metadata), StatusCode> {
	match place(folder, path) {
		Ok((target, Some(metadata))) => Ok((target, metadata)),
		Ok((_, None)) | Err(StatusCode::CONFLICT) => Err(StatusCode::NOT_FOUND),
		Err(status) => Err(status),
	}
}

fn options(write: bool) -> Whole {
	let mut response = empty(StatusCode::OK);
	let headers = response.headers_mut();
	headers.insert("DAV", "1".parse().expect("valid"));
	headers.insert("MS-Author-Via", "DAV".parse().expect("valid"));
	let allow = if write { WRITE_METHODS } else { READ_METHODS };
	headers.insert(header::ALLOW, allow.parse().expect("valid"));
	headers.insert(header::CONTENT_LENGTH, 0.into());
	response
}

fn etag(metadata: &Metadata) -> String {
	let modified = metadata
		.modified()
		.ok()
		.and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
		.map_or(0, |since| since.as_nanos());
	format!("\"{:x}-{modified:x}\"", metadata.len())
}

async fn get(folder: &SharedFolderConfig, path: &str, head: bool) -> FileResponse {
	let (target, metadata) = match existing(folder, path) {
		Ok(found) => found,
		Err(status) => return files::whole(empty(status)),
	};
	if metadata.is_dir() {
		let mut response = empty(StatusCode::METHOD_NOT_ALLOWED);
		response
			.headers_mut()
			.insert(header::ALLOW, READ_METHODS.parse().expect("valid"));
		return files::whole(response);
	}
	let mut response = match files::download(&target).await {
		Ok(response) => response,
		Err(refusal) => return files::whole(refusal.response()),
	};
	let headers = response.headers_mut();
	if let Ok(modified) = metadata.modified() {
		headers.insert(
			header::LAST_MODIFIED,
			httpdate::fmt_http_date(modified).parse().expect("valid"),
		);
	}
	headers.insert(header::ETAG, etag(&metadata).parse().expect("valid"));
	if head {
		let (parts, _) = response.into_parts();
		return Response::from_parts(parts, http_body_util::Either::Left(Full::default()));
	}
	response
}

/// The body of a `PROPFIND` or `PROPPATCH`.
async fn read_xml<B>(request: Request<B>) -> Result<String, StatusCode>
where
	B: hyper::body::Body<Data = Bytes> + Unpin,
	B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
	let body = http_body_util::Limited::new(request.into_body(), MAX_XML)
		.collect()
		.await
		.map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?
		.to_bytes();
	String::from_utf8(body.to_vec()).map_err(|_| StatusCode::BAD_REQUEST)
}

/// What a `PROPFIND` asks for.
#[derive(Debug, PartialEq, Eq)]
enum Wanted {
	All,
	Names,
	/// These properties, by namespace and name.
	Props(Vec<(String, String)>),
}

fn parse_propfind(body: &str) -> Result<Wanted, StatusCode> {
	if body.trim().is_empty() {
		return Ok(Wanted::All);
	}
	let document = roxmltree::Document::parse(body).map_err(|_| StatusCode::BAD_REQUEST)?;
	let root = document.root_element();
	if root.tag_name().namespace() != Some(DAV_NS) || root.tag_name().name() != "propfind" {
		return Err(StatusCode::BAD_REQUEST);
	}
	let Some(kind) = root
		.children()
		.find(|node| node.is_element() && node.tag_name().namespace() == Some(DAV_NS))
	else {
		return Ok(Wanted::All);
	};
	match kind.tag_name().name() {
		"allprop" => Ok(Wanted::All),
		"propname" => Ok(Wanted::Names),
		"prop" => Ok(Wanted::Props(property_names(kind))),
		_ => Err(StatusCode::BAD_REQUEST),
	}
}

fn property_names(prop: roxmltree::Node) -> Vec<(String, String)> {
	prop.children()
		.filter(roxmltree::Node::is_element)
		.map(|property| {
			let name = property.tag_name();
			(
				name.namespace().unwrap_or_default().to_string(),
				name.name().to_string(),
			)
		})
		.collect()
}

/// `time` in RFC 3339, in UTC.
fn rfc3339(time: SystemTime) -> String {
	let seconds = time.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs()) as i64;
	let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
	// Days to a civil date (Howard Hinnant's algorithm).
	let z = days + 719_468;
	let era = z.div_euclid(146_097);
	let day_of_era = z.rem_euclid(146_097);
	let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
	let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
	let shifted_month = (5 * day_of_year + 2) / 153;
	let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
	let month = if shifted_month < 10 {
		shifted_month + 3
	} else {
		shifted_month - 9
	};
	let year = year_of_era + era * 400 + i64::from(month <= 2);
	format!(
		"{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
		rest / 3600,
		rest % 3600 / 60,
		rest % 60
	)
}

/// The properties of an entry, in the `DAV:` namespace: name and value (XML).
fn properties(name: &str, metadata: &Metadata) -> Vec<(&'static str, String)> {
	let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
	let mut properties = vec![
		(
			"resourcetype",
			if metadata.is_dir() {
				"<D:collection/>".to_string()
			} else {
				String::new()
			},
		),
		("displayname", escape(name)),
		("getlastmodified", httpdate::fmt_http_date(modified)),
		("creationdate", rfc3339(metadata.created().unwrap_or(modified))),
	];
	if !metadata.is_dir() {
		properties.push(("getcontentlength", metadata.len().to_string()));
		properties.push(("getcontenttype", "application/octet-stream".to_string()));
		properties.push(("getetag", escape(&etag(metadata))));
	}
	properties
}

/// An empty element for a property by namespace and name.
fn element(namespace: &str, name: &str) -> String {
	match namespace {
		DAV_NS => format!("<D:{name}/>"),
		"" => format!("<{name} xmlns=\"\"/>"),
		namespace => format!("<X:{name} xmlns:X=\"{}\"/>", escape(namespace)),
	}
}

fn propstat(xml: &mut String, elements: &[String], status: &str) {
	if elements.is_empty() {
		return;
	}
	xml.push_str("<D:propstat><D:prop>");
	for element in elements {
		xml.push_str(element);
	}
	xml.push_str(&format!("</D:prop><D:status>HTTP/1.1 {status}</D:status></D:propstat>"));
}

/// One `response` of a `PROPFIND`'s multistatus.
fn propfind_response(xml: &mut String, href: &str, name: &str, metadata: &Metadata, wanted: &Wanted) {
	xml.push_str(&format!("<D:response><D:href>{}</D:href>", escape(href)));
	let properties = properties(name, metadata);
	match wanted {
		Wanted::All => {
			let found: Vec<String> = properties
				.iter()
				.map(|(name, value)| format!("<D:{name}>{value}</D:{name}>"))
				.collect();
			propstat(xml, &found, "200 OK");
		},
		Wanted::Names => {
			let names: Vec<String> = properties.iter().map(|(name, _)| element(DAV_NS, name)).collect();
			propstat(xml, &names, "200 OK");
		},
		Wanted::Props(asked) => {
			let mut found = Vec::new();
			let mut missing = Vec::new();
			for (namespace, asked_name) in asked {
				match properties
					.iter()
					.find(|(name, _)| namespace == DAV_NS && name == asked_name)
				{
					Some((name, value)) => found.push(format!("<D:{name}>{value}</D:{name}>")),
					None => missing.push(element(namespace, asked_name)),
				}
			}
			propstat(xml, &found, "200 OK");
			propstat(xml, &missing, "404 Not Found");
		},
	}
	xml.push_str("</D:response>");
}

fn multistatus(body: String) -> Whole {
	let mut response = Response::new(Full::new(Bytes::from(body)));
	*response.status_mut() = StatusCode::MULTI_STATUS;
	response.headers_mut().insert(
		header::CONTENT_TYPE,
		"application/xml; charset=utf-8".parse().expect("valid"),
	);
	response
}

/// The entries of a directory that a device sees: plain files and directories, by name.
fn children(dir: &Path) -> Result<Vec<(String, Metadata)>, StatusCode> {
	let read = std::fs::read_dir(dir).map_err(|e| io_status(&e))?;
	let mut children: Vec<(String, Metadata)> = read
		.filter_map(Result::ok)
		.filter_map(|entry| {
			let name = entry.file_name().into_string().ok()?;
			let metadata = entry.path().symlink_metadata().ok()?;
			((metadata.is_dir() || metadata.is_file()) && valid_name(&name)).then_some((name, metadata))
		})
		.collect();
	children.sort_by(|a, b| a.0.cmp(&b.0));
	Ok(children)
}

async fn propfind<B>(
	folder: &SharedFolderConfig,
	base: &str,
	path: &str,
	request: Request<B>,
) -> Result<Whole, StatusCode>
where
	B: hyper::body::Body<Data = Bytes> + Unpin,
	B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
	let depth = request
		.headers()
		.get("Depth")
		.and_then(|value| value.to_str().ok())
		.unwrap_or("infinity")
		.trim()
		.to_ascii_lowercase();
	let listed = match depth.as_str() {
		"0" => false,
		"1" => true,
		_ => {
			let mut response = Response::new(Full::new(Bytes::from_static(
				b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:error xmlns:D=\"DAV:\"><D:propfind-finite-depth/></D:error>",
			)));
			*response.status_mut() = StatusCode::FORBIDDEN;
			return Ok(response);
		},
	};
	let wanted = parse_propfind(&read_xml(request).await?)?;
	let (target, metadata) = existing(folder, path)?;
	let name = path
		.rsplit('/')
		.next()
		.filter(|name| !name.is_empty())
		.unwrap_or(&folder.name);
	let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:multistatus xmlns:D=\"DAV:\">");
	propfind_response(&mut xml, &href(base, path, metadata.is_dir()), name, &metadata, &wanted);
	if listed && metadata.is_dir() {
		for (child, child_metadata) in children(&target)? {
			let child_path = if path.is_empty() {
				child.clone()
			} else {
				format!("{path}/{child}")
			};
			let child_href = href(base, &child_path, child_metadata.is_dir());
			propfind_response(&mut xml, &child_href, &child, &child_metadata, &wanted);
		}
	}
	xml.push_str("</D:multistatus>");
	Ok(multistatus(xml))
}

async fn proppatch<B>(
	folder: &SharedFolderConfig,
	base: &str,
	path: &str,
	request: Request<B>,
) -> Result<Whole, StatusCode>
where
	B: hyper::body::Body<Data = Bytes> + Unpin,
	B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
	let body = read_xml(request).await?;
	let (_, metadata) = existing(folder, path)?;
	let document = roxmltree::Document::parse(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
	let root = document.root_element();
	if root.tag_name().namespace() != Some(DAV_NS) || root.tag_name().name() != "propertyupdate" {
		return Err(StatusCode::BAD_REQUEST);
	}
	let names: Vec<String> = root
		.descendants()
		.filter(|node| {
			node.is_element() && node.tag_name().namespace() == Some(DAV_NS) && node.tag_name().name() == "prop"
		})
		.flat_map(property_names)
		.map(|(namespace, name)| element(&namespace, &name))
		.collect();
	let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:multistatus xmlns:D=\"DAV:\">");
	xml.push_str(&format!(
		"<D:response><D:href>{}</D:href>",
		escape(&href(base, path, metadata.is_dir()))
	));
	propstat(&mut xml, &names, "403 Forbidden");
	xml.push_str("</D:response></D:multistatus>");
	Ok(multistatus(xml))
}

/// Removes a part file unless it became the file.
struct Part(Option<PathBuf>);

impl Drop for Part {
	fn drop(&mut self) {
		if let Some(path) = self.0.take() {
			let _ = std::fs::remove_file(path);
		}
	}
}

async fn put<B>(
	config: &FilesConfig,
	folder: &SharedFolderConfig,
	path: &str,
	request: Request<B>,
) -> Result<Whole, StatusCode>
where
	B: hyper::body::Body<Data = Bytes> + Unpin,
	B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
	let (target, metadata) = place(folder, path)?;
	if metadata.as_ref().is_some_and(Metadata::is_dir) {
		return Err(StatusCode::METHOD_NOT_ALLOWED);
	}
	let length = request
		.headers()
		.get(header::CONTENT_LENGTH)
		.and_then(|value| value.to_str().ok())
		.and_then(|value| value.parse::<u64>().ok());
	let max = config.max_bytes();
	if length.is_some_and(|length| length > max) {
		return Err(StatusCode::PAYLOAD_TOO_LARGE);
	}
	let dir = target.parent().ok_or(StatusCode::FORBIDDEN)?.to_path_buf();
	if length.unwrap_or(0) > files::free_bytes(&dir) {
		return Err(StatusCode::INSUFFICIENT_STORAGE);
	}
	let name = target.file_name().unwrap_or_default().to_string_lossy();
	let part_path = dir.join(format!(
		"{}{name}.{}.{}{}",
		files::PART_PREFIX,
		std::process::id(),
		NEXT_PART.fetch_add(1, Ordering::Relaxed),
		files::PART_SUFFIX
	));
	let mut part = Part(Some(part_path.clone()));
	let mut file = tokio::fs::OpenOptions::new()
		.write(true)
		.create_new(true)
		.open(&part_path)
		.await
		.map_err(|e| io_status(&e))?;
	let mut body = request.into_body();
	let mut received = 0u64;
	while let Some(frame) = body.frame().await {
		let frame = frame.map_err(|_| StatusCode::BAD_REQUEST)?;
		if let Ok(data) = frame.into_data() {
			received += data.len() as u64;
			if received > max {
				return Err(StatusCode::PAYLOAD_TOO_LARGE);
			}
			file.write_all(&data).await.map_err(|e| io_status(&e))?;
		}
	}
	if length.is_some_and(|length| length != received) {
		return Err(StatusCode::BAD_REQUEST);
	}
	file.sync_all().await.map_err(|e| io_status(&e))?;
	drop(file);
	tokio::fs::rename(&part_path, &target)
		.await
		.map_err(|e| io_status(&e))?;
	part.0 = None;
	tracing::info!(
		"A device wrote {path} ({received} bytes) in the shared folder {}.",
		folder.name
	);
	Ok(empty(if metadata.is_some() {
		StatusCode::NO_CONTENT
	} else {
		StatusCode::CREATED
	}))
}

/// Remove the entry at `target`, a directory with all it holds.
fn remove(target: &Path, metadata: &Metadata) -> std::io::Result<()> {
	if metadata.is_dir() {
		std::fs::remove_dir_all(target)
	} else {
		std::fs::remove_file(target)
	}
}

/// Run `work` (on the file system) on a blocking thread.
async fn blocking<T: Send + 'static>(
	work: impl FnOnce() -> Result<T, StatusCode> + Send + 'static,
) -> Result<T, StatusCode> {
	tokio::task::spawn_blocking(work)
		.await
		.unwrap_or(Err(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn delete(folder: &SharedFolderConfig, path: &str) -> Result<Whole, StatusCode> {
	let (target, metadata) = present(folder, path)?;
	blocking(move || remove(&target, &metadata).map_err(|e| io_status(&e))).await?;
	tracing::info!("A device removed {path} from the shared folder {}.", folder.name);
	Ok(empty(StatusCode::NO_CONTENT))
}

fn mkcol<B: hyper::body::Body>(
	folder: &SharedFolderConfig,
	path: &str,
	request: &Request<B>,
) -> Result<Whole, StatusCode> {
	let has_body = request.headers().contains_key(header::TRANSFER_ENCODING)
		|| request
			.headers()
			.get(header::CONTENT_LENGTH)
			.and_then(|value| value.to_str().ok())
			.is_some_and(|value| value.trim() != "0");
	if has_body {
		return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
	}
	let (target, metadata) = place(folder, path)?;
	if metadata.is_some() {
		return Err(StatusCode::METHOD_NOT_ALLOWED);
	}
	std::fs::create_dir(&target).map_err(|e| io_status(&e))?;
	Ok(empty(StatusCode::CREATED))
}

/// Copy the directory `from` to `to`: only the directory with `shallow`, else all the plain
/// files and directories it holds.
fn copy_dir(from: &Path, to: &Path, shallow: bool) -> std::io::Result<()> {
	std::fs::create_dir(to)?;
	if shallow {
		return Ok(());
	}
	for entry in walkdir::WalkDir::new(from).min_depth(1) {
		let entry = entry.map_err(std::io::Error::other)?;
		let name = entry.file_name().to_string_lossy();
		if !valid_name(&name) {
			continue;
		}
		let relative = entry.path().strip_prefix(from).map_err(std::io::Error::other)?;
		let destination = to.join(relative);
		if entry.file_type().is_dir() {
			std::fs::create_dir(&destination)?;
		} else if entry.file_type().is_file() {
			std::fs::copy(entry.path(), &destination)?;
		}
	}
	Ok(())
}

async fn copy_or_move<B>(
	folder: &SharedFolderConfig,
	base: &str,
	path: &str,
	request: &Request<B>,
	moving: bool,
) -> Result<Whole, StatusCode> {
	let header_value = |name: &str| request.headers().get(name).and_then(|value| value.to_str().ok());
	let destination = header_value("Destination").ok_or(StatusCode::BAD_REQUEST)?;
	let destination_path = if destination.starts_with('/') {
		destination.split(['?', '#']).next().unwrap_or_default().to_string()
	} else {
		url::Url::parse(destination)
			.map_err(|_| StatusCode::BAD_REQUEST)?
			.path()
			.to_string()
	};
	// Another folder, or not a folder at all.
	let root = base.trim_end_matches('/');
	let rest = destination_path
		.strip_prefix(root)
		.filter(|rest| rest.is_empty() || rest.starts_with('/'))
		.ok_or(StatusCode::BAD_GATEWAY)?;
	let destination = decode(rest).ok_or(StatusCode::BAD_REQUEST)?;
	let overwrite = !header_value("Overwrite").is_some_and(|value| value.trim().eq_ignore_ascii_case("F"));
	let shallow = header_value("Depth").is_some_and(|value| value.trim() == "0");

	let (source, source_metadata) = if moving {
		present(folder, path)?
	} else {
		existing(folder, path)?
	};
	let (target, target_metadata) = place(folder, &destination)?;
	if target == source || (source_metadata.is_dir() && target.starts_with(&source)) {
		return Err(StatusCode::FORBIDDEN);
	}
	let replaced = target_metadata.is_some();
	if replaced && !overwrite {
		return Err(StatusCode::PRECONDITION_FAILED);
	}
	blocking(move || {
		if let Some(metadata) = &target_metadata {
			remove(&target, metadata).map_err(|e| io_status(&e))?;
		}
		let done = if moving {
			std::fs::rename(&source, &target)
		} else if source_metadata.is_dir() {
			copy_dir(&source, &target, shallow)
		} else {
			std::fs::copy(&source, &target).map(|_| ())
		};
		done.map_err(|e| io_status(&e))
	})
	.await?;
	tracing::info!(
		"A device {} {path} to {destination} in the shared folder {}.",
		if moving { "moved" } else { "copied" },
		folder.name
	);
	Ok(empty(if replaced {
		StatusCode::NO_CONTENT
	} else {
		StatusCode::CREATED
	}))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A shared folder in a new temporary directory, with `a.txt` ("hello") and `sub/b.txt`.
	fn shared() -> (tempfile::TempDir, SharedFolderConfig) {
		let dir = tempfile::tempdir().unwrap();
		std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
		std::fs::create_dir(dir.path().join("sub")).unwrap();
		std::fs::write(dir.path().join("sub/b.txt"), "b").unwrap();
		let folder = SharedFolderConfig {
			name: "Music".into(),
			path: dir.path().to_path_buf(),
			write: true,
			devices: Vec::new(),
		};
		(dir, folder)
	}

	struct Answer {
		status: StatusCode,
		headers: hyper::HeaderMap,
		body: String,
	}

	async fn call(
		folder: &SharedFolderConfig,
		write: bool,
		method: &str,
		rest: &str,
		headers: &[(&str, &str)],
		body: &str,
	) -> Answer {
		let mut request = Request::builder().method(method).uri(format!("/x{rest}"));
		for (name, value) in headers {
			request = request.header(*name, *value);
		}
		let request = request.body(Full::new(Bytes::from(body.to_string()))).unwrap();
		let response = serve(&FilesConfig::default(), folder, write, request, rest).await;
		let (parts, body) = response.into_parts();
		let body = body.collect().await.unwrap().to_bytes();
		Answer {
			status: parts.status,
			headers: parts.headers,
			body: String::from_utf8_lossy(&body).into_owned(),
		}
	}

	#[test]
	fn paths_and_names() {
		assert_eq!(decode(""), Some(String::new()));
		assert_eq!(decode("/"), Some(String::new()));
		assert_eq!(decode("/a%20b/c.txt"), Some("a b/c.txt".into()));
		assert_eq!(decode("/sub/"), Some("sub".into()));
		assert_eq!(decode("/.hidden"), Some(".hidden".into()));
		assert_eq!(decode("/a%2Fb"), None);
		assert_eq!(decode("/../x"), None);
		assert_eq!(decode("/a//b"), None);
		assert_eq!(decode("/x.moonshine-part"), None);
		assert_eq!(decode("/%ff"), None);
		assert_eq!(href("/d/", "a b/c#1", false), "/d/a%20b/c%231");
		assert_eq!(href("/d/", "sub", true), "/d/sub/");
		assert_eq!(href("/d/", "", true), "/d/");
		assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
		assert_eq!(
			rfc3339(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)),
			"2023-11-14T22:13:20Z"
		);
		assert_eq!(
			rfc3339(UNIX_EPOCH + std::time::Duration::from_secs(951_782_400)),
			"2000-02-29T00:00:00Z"
		);
	}

	#[test]
	fn propfind_bodies() {
		assert_eq!(parse_propfind(""), Ok(Wanted::All));
		assert_eq!(
			parse_propfind(r#"<?xml version="1.0"?><propfind xmlns="DAV:"><allprop/></propfind>"#),
			Ok(Wanted::All)
		);
		assert_eq!(
			parse_propfind(r#"<D:propfind xmlns:D="DAV:"><D:propname/></D:propfind>"#),
			Ok(Wanted::Names)
		);
		assert_eq!(
			parse_propfind(
				r#"<D:propfind xmlns:D="DAV:" xmlns:Z="urn:z"><D:prop><D:getetag/><Z:color/></D:prop></D:propfind>"#
			),
			Ok(Wanted::Props(vec![
				("DAV:".into(), "getetag".into()),
				("urn:z".into(), "color".into())
			]))
		);
		assert_eq!(parse_propfind("<propfind/>"), Err(StatusCode::BAD_REQUEST));
		assert_eq!(parse_propfind("<"), Err(StatusCode::BAD_REQUEST));
	}

	#[tokio::test]
	async fn browse() {
		let (_dir, folder) = shared();
		let options = call(&folder, false, "OPTIONS", "/", &[], "").await;
		assert_eq!(options.headers["DAV"], "1");
		assert_eq!(options.headers["Allow"], READ_METHODS);

		let listing = call(&folder, false, "PROPFIND", "/", &[("Depth", "1")], "").await;
		assert_eq!(listing.status, StatusCode::MULTI_STATUS);
		let base = format!("/api/native/v1/folders/{}/dav/", folder.id());
		for href in [base.clone(), format!("{base}a.txt"), format!("{base}sub/")] {
			assert!(
				listing.body.contains(&format!("<D:href>{href}</D:href>")),
				"{}",
				listing.body
			);
		}
		assert!(listing.body.contains("<D:displayname>Music</D:displayname>"));
		assert!(listing.body.contains("<D:getcontentlength>5</D:getcontentlength>"));
		assert!(!listing.body.contains("b.txt"));

		let asked =
			r#"<D:propfind xmlns:D="DAV:"><D:prop><D:getcontentlength/><D:quota-used-bytes/></D:prop></D:propfind>"#;
		let one = call(&folder, false, "PROPFIND", "/a.txt", &[("Depth", "0")], asked).await;
		assert!(one.body.contains("<D:getcontentlength>5</D:getcontentlength>"));
		assert!(
			one.body
				.contains("<D:quota-used-bytes/></D:prop><D:status>HTTP/1.1 404 Not Found")
		);
		assert!(!one.body.contains("displayname"));

		let infinite = call(&folder, false, "PROPFIND", "/", &[], "").await;
		assert_eq!(infinite.status, StatusCode::FORBIDDEN);
		assert!(infinite.body.contains("propfind-finite-depth"));
		assert_eq!(
			call(&folder, false, "PROPFIND", "/none", &[("Depth", "0")], "")
				.await
				.status,
			StatusCode::NOT_FOUND
		);

		let get = call(&folder, false, "GET", "/a.txt", &[], "").await;
		assert_eq!(get.body, "hello");
		assert!(get.headers.contains_key("ETag"));
		let head = call(&folder, false, "HEAD", "/a.txt", &[], "").await;
		assert_eq!((head.status, head.body.as_str()), (StatusCode::OK, ""));
		assert_eq!(head.headers["Content-Length"], "5");
		assert_eq!(
			call(&folder, false, "GET", "/sub", &[], "").await.status,
			StatusCode::METHOD_NOT_ALLOWED
		);
		// Without a write grant, nothing changes.
		for method in ["PUT", "DELETE", "MKCOL", "MOVE", "PROPPATCH"] {
			assert_eq!(
				call(&folder, false, method, "/a.txt", &[], "").await.status,
				StatusCode::FORBIDDEN
			);
		}
		assert_eq!(
			call(&folder, true, "LOCK", "/a.txt", &[], "").await.status,
			StatusCode::METHOD_NOT_ALLOWED
		);
	}

	#[tokio::test]
	async fn change() {
		let (dir, folder) = shared();
		let root = dir.path();
		let base = format!("/api/native/v1/folders/{}/dav", folder.id());

		let put = call(&folder, true, "PUT", "/new.txt", &[], "new").await;
		assert_eq!(put.status, StatusCode::CREATED);
		let put = call(&folder, true, "PUT", "/new.txt", &[], "newer").await;
		assert_eq!(put.status, StatusCode::NO_CONTENT);
		assert_eq!(std::fs::read_to_string(root.join("new.txt")).unwrap(), "newer");
		assert_eq!(
			call(&folder, true, "PUT", "/none/x.txt", &[], "x").await.status,
			StatusCode::CONFLICT
		);
		assert_eq!(
			call(&folder, true, "PUT", "/sub", &[], "x").await.status,
			StatusCode::METHOD_NOT_ALLOWED
		);
		assert!(!std::fs::read_dir(root).unwrap().any(|entry| {
			entry
				.unwrap()
				.file_name()
				.to_string_lossy()
				.ends_with(files::PART_SUFFIX)
		}));

		assert_eq!(
			call(&folder, true, "MKCOL", "/made", &[], "").await.status,
			StatusCode::CREATED
		);
		assert_eq!(
			call(&folder, true, "MKCOL", "/made", &[], "").await.status,
			StatusCode::METHOD_NOT_ALLOWED
		);
		assert_eq!(
			call(&folder, true, "MKCOL", "/x/y", &[], "").await.status,
			StatusCode::CONFLICT
		);
		assert!(root.join("made").is_dir());

		let destination = format!("https://pc:47984{base}/made/copy.txt");
		let copy = call(&folder, true, "COPY", "/a.txt", &[("Destination", &destination)], "").await;
		assert_eq!(copy.status, StatusCode::CREATED);
		assert_eq!(std::fs::read_to_string(root.join("made/copy.txt")).unwrap(), "hello");
		let refused = call(
			&folder,
			true,
			"COPY",
			"/new.txt",
			&[("Destination", &destination), ("Overwrite", "F")],
			"",
		)
		.await;
		assert_eq!(refused.status, StatusCode::PRECONDITION_FAILED);
		let copy = call(
			&folder,
			true,
			"COPY",
			"/sub",
			&[("Destination", &format!("{base}/sub2/"))],
			"",
		)
		.await;
		assert_eq!(copy.status, StatusCode::CREATED);
		assert_eq!(std::fs::read_to_string(root.join("sub2/b.txt")).unwrap(), "b");
		let into_itself = call(
			&folder,
			true,
			"COPY",
			"/sub",
			&[("Destination", &format!("{base}/sub/in"))],
			"",
		)
		.await;
		assert_eq!(into_itself.status, StatusCode::FORBIDDEN);
		let elsewhere = call(
			&folder,
			true,
			"COPY",
			"/a.txt",
			&[("Destination", "/api/native/v1/folders/0/dav/a")],
			"",
		)
		.await;
		assert_eq!(elsewhere.status, StatusCode::BAD_GATEWAY);

		let moved = call(
			&folder,
			true,
			"MOVE",
			"/new.txt",
			&[("Destination", &format!("{base}/made/copy.txt"))],
			"",
		)
		.await;
		assert_eq!(moved.status, StatusCode::NO_CONTENT);
		assert_eq!(std::fs::read_to_string(root.join("made/copy.txt")).unwrap(), "newer");
		assert!(!root.join("new.txt").exists());

		assert_eq!(
			call(&folder, true, "DELETE", "/sub2", &[], "").await.status,
			StatusCode::NO_CONTENT
		);
		assert!(!root.join("sub2").exists());
		assert_eq!(
			call(&folder, true, "DELETE", "/sub2", &[], "").await.status,
			StatusCode::NOT_FOUND
		);
		assert_eq!(
			call(&folder, true, "DELETE", "/", &[], "").await.status,
			StatusCode::FORBIDDEN
		);

		let patch = r#"<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:"><D:set><D:prop><Z:Win32LastModifiedTime>x</Z:Win32LastModifiedTime></D:prop></D:set></D:propertyupdate>"#;
		let patched = call(&folder, true, "PROPPATCH", "/a.txt", &[], patch).await;
		assert_eq!(patched.status, StatusCode::MULTI_STATUS);
		assert!(patched.body.contains(
			"Win32LastModifiedTime xmlns:X=\"urn:schemas-microsoft-com:\"/></D:prop><D:status>HTTP/1.1 403 Forbidden"
		));
	}

	#[tokio::test]
	async fn links_stay_out() {
		let (dir, folder) = shared();
		let outside = tempfile::tempdir().unwrap();
		std::fs::write(outside.path().join("secret"), "s").unwrap();
		std::os::unix::fs::symlink(outside.path(), dir.path().join("out")).unwrap();
		std::os::unix::fs::symlink(dir.path().join("a.txt"), dir.path().join("link.txt")).unwrap();
		let listing = call(&folder, true, "PROPFIND", "/", &[("Depth", "1")], "").await;
		assert!(!listing.body.contains("out/") && !listing.body.contains("link.txt"));
		assert_eq!(
			call(&folder, true, "GET", "/out/secret", &[], "").await.status,
			StatusCode::NOT_FOUND
		);
		assert_eq!(
			call(&folder, true, "PUT", "/out/new", &[], "x").await.status,
			StatusCode::CONFLICT
		);
		assert_eq!(
			call(&folder, true, "DELETE", "/link.txt", &[], "").await.status,
			StatusCode::FORBIDDEN
		);
		assert_eq!(
			call(&folder, true, "PUT", "/link.txt", &[], "x").await.status,
			StatusCode::FORBIDDEN
		);
		assert_eq!(std::fs::read_to_string(dir.path().join("a.txt")).unwrap(), "hello");
		assert!(outside.path().join("secret").exists());
	}
}
