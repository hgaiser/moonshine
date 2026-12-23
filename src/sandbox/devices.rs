//! The device task: finds the session's pads and tells the device helper to add or remove them.
//! It also adds and removes the host's nodes directly in `/dev` that come and go while the
//! application runs (see [`super::hostdev`]), and with `host_gamepads`, the computer's own
//! controllers.
//!
//! It reads udevd's events from netlink (multicast group 2, the format of the `libudev` monitor),
//! so it needs no `libudev`. udevd sends an event after it has run its rules, so the node's group
//! and mode are final when the device helper mounts it.
//!
//! A pad belongs to the session when its `phys` starts with the session's tag (see
//! [`super::device_tag`]). The session's pads are uhid devices: their HID device carries the
//! `phys`. `Gamepad::new` also announces their nodes with [`announce`], in case the task cannot
//! read it. The task adds an announced node when udevd has processed it, so its group and mode are
//! final.
//!
//! On `remove`, sysfs is already gone, so the task keeps the nodes it added and matches `remove`
//! events on the node name.
//!
//! udevd's events only reach the network namespace it runs in, so in a container with its own
//! network the task gets none. Then:
//!
//! - the session's pads still come in: `Gamepad::new` announces their nodes, and so does the
//!   uinput proxy for the devices that the application creates;
//! - removed nodes still go: the task also watches `/dev` and `/dev/input` with inotify, and
//!   removes a node from the sandbox when it is deleted. Otherwise the sandbox would keep the old
//!   node, which opens whatever device gets its device number next. Where that watch is not
//!   allowed (a mandatory access control policy can refuse it), a node that comes back under the
//!   same name still replaces the old one: the task knows it by its new inode;
//! - without udevd's database (`/run/udev`) either, a node is ready once Moonshine may open it,
//!   which udevd's rules allow (see [`node_ready`]);
//! - the computer's own controllers (`host_gamepads`) and the host's new nodes directly in `/dev`
//!   do not come in while the application runs.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{device_helper, hostdev};

/// udevd's multicast group for processed events.
const UDEV_GROUP: u32 = 2;

/// The magic number in a `libudev` monitor message header (big-endian).
const UDEV_MAGIC: u32 = 0xfeed_cafe;

/// How long an announced node waits for udevd before it is added anyway.
const ANNOUNCE_TIMEOUT: Duration = Duration::from_secs(2);

/// udevd's database: an entry for each device that it has processed.
const UDEV_DATA: &str = "/run/udev/data";

/// The folders whose deleted nodes the task removes from the sandbox.
const WATCHED_FOLDERS: [&str; 2] = ["/dev", "/dev/input"];

/// Nodes announced for a tag, and a pipe that wakes the tag's task.
struct Announcements {
	nodes: Mutex<Vec<String>>,
	wake: OwnedFd,
}

/// The running device tasks, by tag.
static REGISTRY: Mutex<Vec<(String, Arc<Announcements>)>> = Mutex::new(Vec::new());

/// Announce the nodes of a device of the session, for when the task cannot read its `phys` or
/// gets no udev events. Does nothing if no sandbox runs for `tag`.
pub(crate) fn announce(tag: &str, nodes: &[String]) {
	let registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
	for (registered, announcements) in registry.iter() {
		if registered == tag {
			announcements
				.nodes
				.lock()
				.unwrap_or_else(|e| e.into_inner())
				.extend(nodes.iter().cloned());
			let _ = rustix::io::write(&announcements.wake, &[1]);
		}
	}
}

/// Runs on its own thread until it is dropped.
pub(super) struct DeviceTask {
	/// Closing this wakes the thread, which then stops.
	stop: Option<OwnedFd>,
	thread: Option<std::thread::JoinHandle<()>>,
	announcements: Arc<Announcements>,
}

impl DeviceTask {
	/// Start the task. `helper` is the device helper's socket, after its `ready`. `bound` are the
	/// nodes directly in `/dev` that bwrap bound when the sandbox started.
	pub fn start(tag: String, helper: OwnedFd, host_gamepads: bool, bound: Vec<String>) -> Result<Self, ()> {
		let monitor = open_monitor().map_err(|e| tracing::error!("Failed to listen to udev events: {e}"))?;
		let deletions = Deletions::watch(&WATCHED_FOLDERS)
			.map_err(|e| tracing::error!("Failed to watch the device folders: {e}"))?;
		let pipe = || {
			rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK)
				.map_err(|e| tracing::error!("Failed to create a pipe: {e}"))
		};
		let (stop_rx, stop_tx) = pipe()?;
		let (wake_rx, wake_tx) = pipe()?;
		let announcements = Arc::new(Announcements {
			nodes: Mutex::new(Vec::new()),
			wake: wake_tx,
		});
		REGISTRY
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.push((tag.clone(), announcements.clone()));

		let thread_announcements = announcements.clone();
		let thread = std::thread::Builder::new()
			.name("sandbox-devices".to_string())
			.spawn(move || {
				Task {
					tag,
					helper,
					host_gamepads,
					inodes: bound
						.iter()
						.filter_map(|node| Some((node.clone(), inode(node)?)))
						.collect(),
					bound: bound.into_iter().collect(),
					added: BTreeSet::new(),
					expected: HashMap::new(),
					announcements: thread_announcements,
				}
				.run(&monitor, &deletions, &stop_rx, &wake_rx);
			})
			.map_err(|e| tracing::error!("Failed to start the device thread: {e}"))?;
		Ok(Self {
			stop: Some(stop_tx),
			thread: Some(thread),
			announcements,
		})
	}
}

impl Drop for DeviceTask {
	fn drop(&mut self) {
		REGISTRY
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.retain(|(_, a)| !Arc::ptr_eq(a, &self.announcements));
		// Closing the write end makes the read end readable (end of file).
		self.stop.take();
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

struct Task {
	tag: String,
	helper: OwnedFd,
	/// Whether the sandbox also gets the computer's own controllers.
	host_gamepads: bool,
	/// The nodes that bwrap bound when the sandbox started.
	bound: BTreeSet<String>,
	/// The nodes that the device helper added.
	added: BTreeSet<String>,
	/// The host inode of each node in `bound` and `added`, when it was bound. A node of the same
	/// name with another inode is a new device: the sandbox still has the deleted node.
	inodes: HashMap<String, u64>,
	/// Announced nodes that wait for udevd, with the time they were announced.
	expected: HashMap<String, Instant>,
	announcements: Arc<Announcements>,
}

impl Task {
	fn run(mut self, monitor: &OwnedFd, deletions: &Deletions, stop: &OwnedFd, wake: &OwnedFd) {
		// Pads that exist already.
		for node in existing_nodes(&self.tag) {
			self.add(&node);
		}
		if self.host_gamepads {
			for node in hostdev::host_gamepad_nodes() {
				self.add(&node);
			}
		}

		let mut buffer = vec![0u8; 16 * 1024];
		loop {
			let mut fds = [monitor, stop, wake, &deletions.fd].map(|fd| libc::pollfd {
				fd: fd.as_raw_fd(),
				events: libc::POLLIN,
				revents: 0,
			});
			let timeout = if self.expected.is_empty() { -1 } else { 200 };
			// SAFETY: valid array.
			let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
			if result < 0 {
				if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
					continue;
				}
				tracing::warn!("Device task: poll failed: {}", io::Error::last_os_error());
				return;
			}
			if fds[1].revents != 0 {
				return;
			}
			// Before the announcements: a new node can have the name of one that was deleted.
			if fds[3].revents != 0 {
				match deletions.read() {
					Some(nodes) => nodes.iter().for_each(|node| self.remove(node)),
					None => self.remove_missing(),
				}
			}
			if fds[2].revents != 0 {
				self.take_announcements(wake);
			}
			self.add_expired();
			if fds[0].revents & libc::POLLIN != 0 {
				self.handle_event(monitor, &mut buffer);
			}
		}
	}

	fn take_announcements(&mut self, wake: &OwnedFd) {
		let mut drain = [0u8; 64];
		while matches!(rustix::io::read(wake, &mut drain), Ok(n) if n > 0) {}
		let nodes = std::mem::take(&mut *self.announcements.nodes.lock().unwrap_or_else(|e| e.into_inner()));
		for node in nodes {
			if !device_helper::is_allowed_node(&node) {
				continue;
			}
			if node_ready(&node) {
				self.add(&node);
			} else {
				self.expected.insert(node, Instant::now());
			}
		}
	}

	/// Announced nodes that udevd did not report in time: add them anyway.
	fn add_expired(&mut self) {
		let expired: Vec<String> = self
			.expected
			.iter()
			.filter(|(_, at)| at.elapsed() >= ANNOUNCE_TIMEOUT)
			.map(|(node, _)| node.clone())
			.collect();
		for node in expired {
			self.expected.remove(&node);
			self.add(&node);
		}
	}

	fn handle_event(&mut self, monitor: &OwnedFd, buffer: &mut [u8]) {
		// SAFETY: valid buffer.
		let n = unsafe {
			libc::recv(
				monitor.as_raw_fd(),
				buffer.as_mut_ptr().cast(),
				buffer.len(),
				libc::MSG_DONTWAIT,
			)
		};
		if n <= 0 {
			return;
		}
		let Some(event) = parse_message(&buffer[..n as usize]) else {
			return;
		};
		let Some(node) = node_of(&event) else {
			return;
		};
		match event.action.as_str() {
			"add" => {
				if self.expected.remove(&node).is_some() || self.wants(&event, &node) {
					self.add(&node);
				}
			},
			"remove" => self.remove(&node),
			_ => {},
		}
	}

	/// Whether the sandbox gets a node that appeared: the session's pads, the host's nodes directly
	/// in `/dev` that are not hidden, and with `host_gamepads` the computer's own controllers.
	fn wants(&self, event: &Event, node: &str) -> bool {
		if belongs_to(event, &self.tag) || crate::usb::belongs_to(&event.devpath, &self.tag) {
			return true;
		}
		let sysfs = Path::new("/sys").join(event.devpath.trim_start_matches('/'));
		match node.strip_prefix("/dev/input/") {
			Some(_) => self.host_gamepads && hostdev::is_host_gamepad(&sysfs),
			None => node
				.strip_prefix("/dev/")
				.is_some_and(|name| !hostdev::is_hidden(name, self.host_gamepads)),
		}
	}

	fn remove(&mut self, node: &str) {
		self.expected.remove(node);
		self.inodes.remove(node);
		// `|`, not `||`: remove it from both sets.
		if self.added.remove(node) | self.bound.remove(node) {
			request(&self.helper, &format!("remove {node}"));
			tracing::debug!(node, "Removed a device node from the sandbox.");
		}
	}

	/// Remove the nodes that no longer exist, for when deletions were lost.
	fn remove_missing(&mut self) {
		let nodes: Vec<String> = (self.added.iter().chain(&self.bound).chain(self.expected.keys()))
			.filter(|node| !Path::new(node).exists())
			.cloned()
			.collect();
		for node in nodes {
			self.remove(&node);
		}
	}

	fn add(&mut self, node: &str) {
		let current = inode(node);
		if self.added.contains(node) || self.bound.contains(node) {
			// The node was deleted and made again (a pad that went away and came back under the
			// same name), and the deletion was missed: the sandbox still has the deleted node, and
			// the application must see the new one appear.
			if !is_replaced(self.inodes.get(node).copied(), current) {
				return;
			}
			tracing::debug!(node, "A device node of the sandbox was replaced on the host.");
			self.remove(node);
		}
		if request(&self.helper, &format!("add {node}")) {
			tracing::debug!(node, "Added a device node to the sandbox.");
			self.added.insert(node.to_string());
			if let Some(current) = current {
				self.inodes.insert(node.to_string(), current);
			}
		}
	}
}

/// The host inode of a node. devtmpfs does not reuse inode numbers, so a node made again has
/// another one.
fn inode(node: &str) -> Option<u64> {
	rustix::fs::stat(node).ok().map(|stat| stat.st_ino)
}

/// Whether a node bound with inode `bound` now has inode `current`, so is another node. Unknown
/// inodes are not a replacement.
fn is_replaced(bound: Option<u64>, current: Option<u64>) -> bool {
	matches!((bound, current), (Some(bound), Some(current)) if bound != current)
}

/// Whether a node is ready to bind, with the group and mode that udevd's rules give it: udevd has
/// processed it (its database entry, `/run/udev/data/c<major>:<minor>`, exists). Without udevd's
/// database (in a container that does not get it), when Moonshine may read and write it: before
/// udevd's rules, only root may.
pub(super) fn node_ready(node: &str) -> bool {
	let Ok(stat) = rustix::fs::stat(node) else {
		return false;
	};
	if !Path::new(UDEV_DATA).is_dir() {
		return rustix::fs::access(node, rustix::fs::Access::READ_OK | rustix::fs::Access::WRITE_OK).is_ok();
	}
	let (major, minor) = (rustix::fs::major(stat.st_rdev), rustix::fs::minor(stat.st_rdev));
	Path::new(&format!("{UDEV_DATA}/c{major}:{minor}")).exists()
}

/// An inotify watch for the nodes deleted from some folders.
struct Deletions {
	fd: OwnedFd,
	/// The folder of each watch descriptor.
	folders: HashMap<i32, String>,
}

impl Deletions {
	/// Watch `folders`. A folder that does not exist is skipped.
	fn watch(folders: &[&str]) -> io::Result<Self> {
		use rustix::fs::inotify;

		let fd = inotify::init(inotify::CreateFlags::CLOEXEC | inotify::CreateFlags::NONBLOCK)?;
		let mut watched = HashMap::new();
		for folder in folders {
			match inotify::add_watch(&fd, *folder, inotify::WatchFlags::DELETE | inotify::WatchFlags::ONLYDIR) {
				Ok(wd) => {
					watched.insert(wd, (*folder).to_string());
				},
				Err(e) => tracing::warn!(
					"Cannot watch {folder} for deleted device nodes, so the sandbox notices them only \
					 when a node of the same name comes back: {e}"
				),
			}
		}
		Ok(Self { fd, folders: watched })
	}

	/// The nodes deleted since the last read, or `None` if the kernel dropped some.
	fn read(&self) -> Option<Vec<String>> {
		use rustix::fs::inotify;

		let mut buffer = [std::mem::MaybeUninit::<u8>::uninit(); 4096];
		let mut reader = inotify::Reader::new(&self.fd, &mut buffer);
		let mut nodes = Vec::new();
		let mut complete = true;
		loop {
			match reader.next() {
				Ok(event) => {
					if event.events().contains(inotify::ReadFlags::QUEUE_OVERFLOW) {
						complete = false;
					}
					if let (Some(folder), Some(name)) = (self.folders.get(&event.wd()), event.file_name()) {
						nodes.push(format!("{folder}/{}", name.to_string_lossy()));
					}
				},
				Err(rustix::io::Errno::INTR) => {},
				Err(_) => break,
			}
		}
		complete.then_some(nodes)
	}
}

/// Send one request to the device helper and wait for its reply. Returns whether it succeeded.
fn request(helper: &OwnedFd, request: &str) -> bool {
	// SAFETY: valid buffer.
	let sent = unsafe {
		libc::send(
			helper.as_raw_fd(),
			request.as_ptr().cast(),
			request.len(),
			libc::MSG_NOSIGNAL,
		)
	};
	if sent < 0 {
		tracing::warn!("The sandbox-devices helper is gone: {}", io::Error::last_os_error());
		return false;
	}
	let mut reply = [0u8; 512];
	// SAFETY: valid buffer.
	let n = unsafe { libc::recv(helper.as_raw_fd(), reply.as_mut_ptr().cast(), reply.len(), 0) };
	if n <= 0 {
		tracing::warn!("The sandbox-devices helper did not answer \"{request}\".");
		return false;
	}
	let reply = String::from_utf8_lossy(&reply[..n as usize]);
	if reply == "ok" {
		true
	} else {
		tracing::warn!(
			"The sandbox-devices helper could not do \"{request}\": {}",
			reply.trim_start_matches("error ")
		);
		false
	}
}

/// One udev event.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Event {
	pub action: String,
	pub subsystem: String,
	pub devpath: String,
	pub devname: Option<String>,
	pub hid_phys: Option<String>,
}

/// Parse a message in the `libudev` monitor format: a header, then `KEY=value` properties
/// separated by NUL bytes.
pub(super) fn parse_message(message: &[u8]) -> Option<Event> {
	if message.len() < 40 || &message[..8] != b"libudev\0" {
		return None;
	}
	let word = |offset: usize| u32::from_ne_bytes(message[offset..offset + 4].try_into().unwrap());
	if u32::from_be_bytes(message[8..12].try_into().unwrap()) != UDEV_MAGIC {
		return None;
	}
	let properties_offset = word(16) as usize;
	let properties_length = word(20) as usize;
	let properties = message.get(properties_offset..properties_offset.checked_add(properties_length)?)?;

	let mut event = Event::default();
	for property in properties.split(|&b| b == 0) {
		let Some(eq) = property.iter().position(|&b| b == b'=') else {
			continue;
		};
		let (key, value) = (
			&property[..eq],
			String::from_utf8_lossy(&property[eq + 1..]).into_owned(),
		);
		match key {
			b"ACTION" => event.action = value,
			b"SUBSYSTEM" => event.subsystem = value,
			b"DEVPATH" => event.devpath = value,
			b"DEVNAME" => event.devname = Some(value),
			b"HID_PHYS" => event.hid_phys = Some(value),
			_ => {},
		}
	}
	Some(event)
}

/// The device node of an event, as an absolute path: an `input` node (`event*`, `js*`), or any
/// node directly in `/dev`. Nodes in other folders (`/dev/dri`, `/dev/bus/usb`, ...) need nothing:
/// the sandbox has those folders.
pub(super) fn node_of(event: &Event) -> Option<String> {
	let devname = event.devname.as_deref()?;
	let node = if devname.starts_with('/') {
		devname.to_string()
	} else {
		format!("/dev/{devname}")
	};
	let wanted = match node.strip_prefix("/dev/input/") {
		Some(name) => event.subsystem == "input" && (name.starts_with("event") || name.starts_with("js")),
		None => true,
	};
	(wanted && device_helper::is_allowed_node(&node)).then_some(node)
}

/// Whether the device's `phys` starts with the session's tag.
fn belongs_to(event: &Event, tag: &str) -> bool {
	let phys = match event.subsystem.as_str() {
		"hidraw" => event
			.hid_phys
			.clone()
			.or_else(|| hid_phys(&Path::new("/sys").join(event.devpath.trim_start_matches('/')))),
		_ => input_phys(&Path::new("/sys").join(event.devpath.trim_start_matches('/'))),
	};
	phys.is_some_and(|phys| phys.starts_with(tag))
}

/// `phys` of an input node's device (`<sysfs node>/device/phys`). The input devices of a HID pad
/// (the DualSense's `hid-playstation` driver) have an empty `phys`: then the HID device's
/// `HID_PHYS`.
fn input_phys(node: &Path) -> Option<String> {
	let phys = std::fs::read_to_string(node.join("device/phys"))
		.ok()
		.map(|phys| phys.trim().to_string())
		.filter(|phys| !phys.is_empty());
	phys.or_else(|| hid_phys(&node.join("device")))
}

/// `HID_PHYS` of a `hidraw` node's HID device (`<sysfs node>/device/uevent`).
fn hid_phys(node: &Path) -> Option<String> {
	let uevent = std::fs::read_to_string(node.join("device/uevent")).ok()?;
	uevent
		.lines()
		.find_map(|line| line.strip_prefix("HID_PHYS="))
		.map(str::to_string)
}

/// The session's nodes that already exist.
fn existing_nodes(tag: &str) -> Vec<String> {
	let mut nodes = Vec::new();
	let list = |dir: &str| {
		std::fs::read_dir(dir)
			.map(|entries| entries.filter_map(Result::ok).collect::<Vec<_>>())
			.unwrap_or_default()
	};
	for entry in list("/sys/class/input") {
		let name = entry.file_name();
		let name = name.to_string_lossy();
		if (name.starts_with("event") || name.starts_with("js"))
			&& input_phys(&entry.path()).is_some_and(|phys| phys.starts_with(tag))
		{
			nodes.push(format!("/dev/input/{name}"));
		}
	}
	for entry in list("/sys/class/hidraw") {
		if hid_phys(&entry.path()).is_some_and(|phys| phys.starts_with(tag)) {
			nodes.push(format!("/dev/{}", entry.file_name().to_string_lossy()));
		}
	}
	nodes
}

fn open_monitor() -> io::Result<OwnedFd> {
	// SAFETY: plain syscalls; the address is fully initialized.
	unsafe {
		let fd = libc::socket(
			libc::AF_NETLINK,
			libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
			libc::NETLINK_KOBJECT_UEVENT,
		);
		if fd < 0 {
			return Err(io::Error::last_os_error());
		}
		let fd = OwnedFd::from_raw_fd(fd);
		let size: libc::c_int = 1024 * 1024;
		libc::setsockopt(
			fd.as_raw_fd(),
			libc::SOL_SOCKET,
			libc::SO_RCVBUF,
			(&size as *const libc::c_int).cast(),
			std::mem::size_of::<libc::c_int>() as libc::socklen_t,
		);
		let mut address: libc::sockaddr_nl = std::mem::zeroed();
		address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
		address.nl_groups = UDEV_GROUP;
		if libc::bind(
			fd.as_raw_fd(),
			(&address as *const libc::sockaddr_nl).cast(),
			std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
		) < 0
		{
			return Err(io::Error::last_os_error());
		}
		Ok(fd)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_node_with_another_inode_is_replaced() {
		assert!(is_replaced(Some(7), Some(8)));
		assert!(!is_replaced(Some(7), Some(7)));
		assert!(!is_replaced(None, Some(8)));
		assert!(!is_replaced(Some(7), None));
	}

	#[test]
	fn a_file_made_again_has_another_inode() {
		let temporary = tempfile::tempdir().unwrap();
		let file = temporary.path().join("event7");
		let file_name = file.to_string_lossy().into_owned();
		std::fs::write(&file, b"").unwrap();
		let before = inode(&file_name);
		// Keep the old inode alive, as the sandbox's mount does, so it cannot be reused.
		let _held = std::fs::File::open(&file).unwrap();
		std::fs::remove_file(&file).unwrap();
		std::fs::write(&file, b"").unwrap();
		assert!(is_replaced(before, inode(&file_name)));
	}

	#[test]
	fn deleted_files_are_reported_with_their_folder() {
		let temporary = tempfile::tempdir().unwrap();
		let folder = temporary.path();
		let file = folder.join("event7");
		std::fs::write(&file, b"").unwrap();
		let folder_name = folder.to_string_lossy().into_owned();

		let deletions = Deletions::watch(&[&folder_name, "/nonexistent-moonshine-folder"]).unwrap();
		assert_eq!(deletions.read(), Some(Vec::new()));
		std::fs::remove_file(&file).unwrap();
		std::fs::write(folder.join("kept"), b"").unwrap();

		assert_eq!(deletions.read(), Some(vec![format!("{folder_name}/event7")]));
	}

	fn message(properties: &[&str]) -> Vec<u8> {
		let mut body = Vec::new();
		for p in properties {
			body.extend_from_slice(p.as_bytes());
			body.push(0);
		}
		let mut m = Vec::new();
		m.extend_from_slice(b"libudev\0");
		m.extend_from_slice(&UDEV_MAGIC.to_be_bytes());
		m.extend_from_slice(&40u32.to_ne_bytes()); // header size
		m.extend_from_slice(&40u32.to_ne_bytes()); // properties offset
		m.extend_from_slice(&(body.len() as u32).to_ne_bytes());
		m.extend_from_slice(&[0u8; 16]); // filter hashes and tag bloom
		m.extend_from_slice(&body);
		m
	}

	#[test]
	fn parses_a_udev_message() {
		let event = parse_message(&message(&[
			"ACTION=add",
			"DEVPATH=/devices/virtual/misc/uhid/0003:054C:0CE6.0001/hidraw/hidraw1",
			"SUBSYSTEM=hidraw",
			"DEVNAME=/dev/hidraw1",
			"HID_PHYS=moonshine/moonshine/0",
		]))
		.unwrap();
		assert_eq!(event.action, "add");
		assert_eq!(event.subsystem, "hidraw");
		assert_eq!(node_of(&event).as_deref(), Some("/dev/hidraw1"));
		assert!(belongs_to(&event, "moonshine/moonshine/"));
		assert!(!belongs_to(&event, "moonshine/bench/"));
	}

	#[test]
	fn ignores_kernel_messages_and_garbage() {
		assert_eq!(parse_message(b"add@/devices/virtual/input/input5\0ACTION=add\0"), None);
		assert_eq!(parse_message(b"short"), None);
		let mut bad = message(&["ACTION=add"]);
		bad[8] = 0;
		assert_eq!(parse_message(&bad), None);
	}

	#[test]
	fn only_input_nodes_and_nodes_directly_in_dev() {
		let event = |subsystem: &str, devname: &str| Event {
			subsystem: subsystem.into(),
			devname: Some(devname.into()),
			..Default::default()
		};
		assert_eq!(
			node_of(&event("input", "/dev/input/event16")).as_deref(),
			Some("/dev/input/event16")
		);
		assert_eq!(node_of(&event("input", "input/js0")).as_deref(), Some("/dev/input/js0"));
		assert_eq!(node_of(&event("input", "/dev/input/mouse0")), None);
		assert_eq!(
			node_of(&event("hidraw", "/dev/hidraw3")).as_deref(),
			Some("/dev/hidraw3")
		);
		assert_eq!(node_of(&event("tty", "ttyACM0")).as_deref(), Some("/dev/ttyACM0"));
		assert_eq!(node_of(&event("usb", "/dev/bus/usb/001/002")), None);
		assert_eq!(node_of(&event("misc", "/dev/uinput")), None);
		assert_eq!(
			node_of(&Event {
				subsystem: "input".into(),
				..Default::default()
			}),
			None
		);
	}
}
