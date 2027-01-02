//! The device task: finds the session's pads and tells the device helper to add or remove them.
//! It also adds and removes the host's nodes directly in `/dev` that come and go while the
//! application runs (see [`super::hostdev`]), and with `host_gamepads`, the computer's own
//! controllers.
//!
//! It watches `/dev` and `/dev/input` with inotify. udevd's events would say the same, but they
//! only reach the network namespace that udevd runs in, so not a container with its own network.
//!
//! A new node belongs to root until udevd has run its rules. The task adds a node once Moonshine
//! may open it: a change of its group, mode or access list is an inotify event too.
//!
//! A pad belongs to the session when its `phys` starts with the session's tag (see
//! [`super::device_tag`]). The session's Xbox pads are uhid devices: their HID device carries
//! the `phys`. The others are USB devices, which [`crate::usb`] knows by their place in sysfs. The
//! devices that the application creates get theirs from the uinput proxy.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rustix::fs::inotify;

use super::{device_helper, hostdev};

/// How long the application's start waits for the client's pads. A client can report a pad that it
/// does not have: Moonlight without multiple controllers always reports one.
const PADS_TIMEOUT: Duration = Duration::from_secs(2);

/// A pad's nodes are complete when no other node came for this long.
const PADS_SETTLE: Duration = Duration::from_millis(50);

/// How long after a mount the nodes are scanned again, and how often. A container manager mounts a
/// node first, and then allows the container to open it (Incus: about 1 ms later, in the device
/// cgroup). Nothing reports the second step.
const MOUNT_SETTLE: Duration = Duration::from_millis(1000);
const MOUNT_RESCAN: Duration = Duration::from_millis(25);

/// The start of the application, held until the client's pads are in the sandbox: some games only
/// look for pads when they start. Dropping it means that the application does not start.
pub(super) struct HeldStart {
	/// The init's go (see [`super::init`]).
	go: OwnedFd,
	/// The number of pads to wait for.
	pads: usize,
	deadline: Instant,
	/// When the application started.
	started: Arc<OnceLock<Instant>>,
}

impl HeldStart {
	pub fn new(go: OwnedFd, pads: usize, started: Arc<OnceLock<Instant>>) -> Self {
		Self {
			go,
			pads,
			deadline: Instant::now() + PADS_TIMEOUT,
			started,
		}
	}

	fn release(self) {
		let _ = self.started.set(Instant::now());
		if let Err(e) = rustix::io::write(&self.go, b"1") {
			tracing::error!("Failed to start the application in the sandbox: {e}");
		}
	}
}

/// Runs on its own thread until it is dropped.
pub(super) struct DeviceTask {
	/// Closing this wakes the thread, which then stops.
	stop: Option<OwnedFd>,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl DeviceTask {
	/// Start the task. `helper` is the device helper's socket, after its `ready`. `bound` are the
	/// nodes directly in `/dev` that bwrap bound when the sandbox started. `others_virtual` is for a
	/// sandbox with the real `/dev/uinput`: the virtual controllers that were there before it.
	/// `held` is the application's start: without the task, it does not wait for pads.
	pub fn start(
		tag: String,
		helper: OwnedFd,
		host_gamepads: bool,
		others_virtual: Option<BTreeSet<String>>,
		bound: Vec<String>,
		held: HeldStart,
	) -> Option<Self> {
		let watch = Watch::new("/dev").inspect_err(|e| {
			tracing::error!(
				"Failed to watch /dev, so the application gets no gamepads: {e}. A security policy \
				 (SELinux, AppArmor) can forbid it, or fs.inotify.max_user_instances is too low."
			);
		});
		let pipe = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
			.inspect_err(|e| tracing::error!("Failed to create a pipe: {e}"));
		let (Ok(watch), Ok((stop_rx, stop_tx))) = (watch, pipe) else {
			held.release();
			return None;
		};
		let held = if held.pads == 0 {
			held.release();
			None
		} else {
			Some(held)
		};
		let thread = std::thread::Builder::new()
			.name("sandbox-devices".to_string())
			.spawn(move || {
				Task {
					tag,
					helper,
					host_gamepads,
					others_virtual,
					present: bound.into_iter().collect(),
				}
				.run(watch, &stop_rx, held);
			})
			.map_err(|e| tracing::error!("Failed to start the device thread: {e}"))
			.ok()?;
		Some(Self {
			stop: Some(stop_tx),
			thread: Some(thread),
		})
	}
}

impl Drop for DeviceTask {
	fn drop(&mut self) {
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
	/// With the real `/dev/uinput` in the sandbox, it also gets new virtual controllers. These
	/// nodes were there before, so they are not the application's.
	others_virtual: Option<BTreeSet<String>>,
	/// The nodes in the sandbox: bwrap bound them when it started, or the device helper added them.
	present: BTreeSet<String>,
}

impl Task {
	fn run(mut self, mut watch: Watch, stop: &OwnedFd, mut held: Option<HeldStart>) {
		// In a container (LXC, Incus), a new node is a mount on an empty file. inotify reports only
		// the file, before the mount makes it a device. The kernel reports each change of the mounts
		// as an exceptional condition on this file. Open it before the first scan, to miss none.
		let mounts = std::fs::File::open("/proc/self/mountinfo")
			.inspect_err(|e| tracing::warn!("Failed to watch the mounts: {e}"))
			.ok();
		self.apply(watch.scan());
		let mut rescan_until: Option<Instant> = None;
		loop {
			use rustix::event::{PollFd, PollFlags, poll};

			// With all pads there, the application starts when no other node comes for a moment.
			let ready = held.as_ref().is_some_and(|held| self.complete_pads() >= held.pads);
			let wait = held.as_ref().map(|held| {
				let left = held.deadline.saturating_duration_since(Instant::now());
				if ready { left.min(PADS_SETTLE) } else { left }
			});
			// Without a rescan, a timeout means that the application starts.
			let rescan = rescan_until.is_some() && !ready && wait.is_none_or(|wait| wait > MOUNT_RESCAN);
			let wait = if rescan { Some(MOUNT_RESCAN) } else { wait };
			let wait = wait.and_then(|wait| rustix::time::Timespec::try_from(wait).ok());

			let mut fds = vec![PollFd::new(&watch.fd, PollFlags::IN), PollFd::new(stop, PollFlags::IN)];
			if let Some(mounts) = &mounts {
				fds.push(PollFd::new(mounts, PollFlags::PRI));
			}
			match poll(&mut fds, wait.as_ref()) {
				Ok(0) if rescan => {
					self.apply(watch.scan());
					rescan_until = rescan_until.filter(|until| Instant::now() < *until);
					continue;
				},
				Ok(0) => {
					if !ready {
						tracing::info!(
							"The client's gamepads did not all come; starting the application without them."
						);
					}
					if let Some(held) = held.take() {
						held.release();
					}
					continue;
				},
				Ok(_) => {},
				Err(rustix::io::Errno::INTR) => continue,
				Err(e) => {
					tracing::warn!("Device task: poll failed: {e}");
					return;
				},
			}
			if !fds[1].revents().is_empty() {
				return;
			}
			let mounted = fds.get(2).is_some_and(|fd| !fd.revents().is_empty());
			self.apply(watch.read());
			if mounted {
				self.apply(watch.scan());
				rescan_until = Some(Instant::now() + MOUNT_SETTLE);
			}
		}
	}

	/// Whether the session made the device at `sysfs`: a virtual one has the session's tag in its
	/// `phys`, a USB one has the driver's.
	fn owns(&self, phys: Option<String>, sysfs: &Path) -> bool {
		phys.is_some_and(|phys| phys.starts_with(&self.tag))
			|| crate::usb::belongs_to(sysfs.to_string_lossy().trim_start_matches("/sys"), &self.tag)
	}

	/// The number of the session's pads whose nodes are all in the sandbox.
	fn complete_pads(&self) -> usize {
		let hid_devices: BTreeSet<PathBuf> = (self.present.iter())
			.filter_map(|node| {
				let device = sysfs_of(node)?.join("device");
				// An input device is below its HID device.
				let hid = if node.starts_with("/dev/input/") {
					device.join("device")
				} else {
					device
				};
				let hid = std::fs::canonicalize(hid).ok()?;
				self.owns(hid_phys_of(&hid), &hid).then_some(hid)
			})
			.collect();
		(hid_devices.iter())
			.filter(|hid| {
				let nodes = hid_nodes(hid);
				// A pad's driver can need some time between the hidraw node and the input nodes.
				(nodes.iter().any(|node| node.starts_with("/dev/input/event")) || is_only_hidraw(hid))
					&& nodes.iter().all(|node| self.present.contains(node))
			})
			.count()
	}

	fn apply(&mut self, changes: Vec<Change>) {
		for change in changes {
			match change {
				Change::Exists(node) => self.consider(&node),
				Change::Deleted(node) => self.remove(&node),
				Change::Scanned => {
					let gone: Vec<String> = (self.present.iter())
						.chain(self.others_virtual.iter().flatten())
						.filter(|node| !Path::new(node).exists())
						.cloned()
						.collect();
					gone.iter().for_each(|node| self.remove(node));
				},
			}
		}
	}

	/// Add a node that is new or changed, if the sandbox gets it and it is ready.
	fn consider(&mut self, node: &str) {
		if self.present.contains(node) || !device_helper::is_allowed_node(node) || !is_ready(node) || !self.wants(node)
		{
			return;
		}
		if request(&self.helper, &format!("add {node}")) {
			tracing::debug!(node, "Added a device node to the sandbox.");
			self.present.insert(node.to_string());
		}
	}

	fn remove(&mut self, node: &str) {
		// A later device can get the same name.
		if let Some(others) = &mut self.others_virtual {
			others.remove(node);
		}
		if self.present.remove(node) {
			request(&self.helper, &format!("remove {node}"));
			tracing::debug!(node, "Removed a device node from the sandbox.");
		}
	}

	/// Whether the sandbox gets a node: the session's pads, the host's nodes directly in `/dev`
	/// that are not hidden, with `host_gamepads` the computer's own controllers, and with the real
	/// `/dev/uinput` the controllers that programs make there.
	fn wants(&self, node: &str) -> bool {
		let Some(sysfs) = sysfs_of(node) else {
			return false;
		};
		let input = node.strip_prefix("/dev/input/");
		if input.is_some_and(|name| !name.starts_with("event") && !name.starts_with("js")) {
			return false;
		}
		let phys = match input {
			Some(_) => input_phys(&sysfs),
			None => hid_phys(&sysfs),
		};
		if self.owns(phys, &sysfs) {
			return true;
		}
		match input {
			Some(_) => {
				let new = |others: &BTreeSet<String>| !others.contains(node);
				(self.host_gamepads && hostdev::is_host_gamepad(&sysfs))
					|| (self.others_virtual.as_ref().is_some_and(new) && hostdev::is_virtual_gamepad(&sysfs))
			},
			None => !hostdev::is_hidden(node.trim_start_matches("/dev/"), self.host_gamepads),
		}
	}
}

/// Whether a node is a device that Moonshine may open, so udevd has given it its group and mode.
pub(super) fn is_ready(node: &str) -> bool {
	use rustix::fs::{Access, access};

	std::fs::symlink_metadata(node)
		.is_ok_and(|metadata| metadata.file_type().is_char_device() || metadata.file_type().is_block_device())
		&& access(node, Access::READ_OK | Access::WRITE_OK).is_ok()
}

/// The sysfs folder of a node's device.
fn sysfs_of(node: &str) -> Option<PathBuf> {
	let stat = rustix::fs::stat(node).ok()?;
	let kind = match rustix::fs::FileType::from_raw_mode(stat.st_mode) {
		rustix::fs::FileType::BlockDevice => "block",
		_ => "char",
	};
	let (major, minor) = (rustix::fs::major(stat.st_rdev), rustix::fs::minor(stat.st_rdev));
	std::fs::canonicalize(format!("/sys/dev/{kind}/{major}:{minor}")).ok()
}

/// What happened in the watched folders.
#[derive(Debug, PartialEq, Eq)]
enum Change {
	/// A file is new, has another group or mode, or was there when the folder was scanned.
	Exists(String),
	Deleted(String),
	/// The folders were scanned: deletions before this can have been missed.
	Scanned,
}

/// An inotify watch on a folder of device nodes and its folder `input`.
struct Watch {
	fd: OwnedFd,
	root: String,
	/// The folder of each watch descriptor.
	folders: HashMap<i32, String>,
}

impl Watch {
	fn new(root: &str) -> io::Result<Self> {
		let mut watch = Self {
			fd: inotify::init(inotify::CreateFlags::CLOEXEC | inotify::CreateFlags::NONBLOCK)?,
			root: root.to_string(),
			folders: HashMap::new(),
		};
		watch.add(root.to_string())?;
		watch.add_input()?;
		Ok(watch)
	}

	fn add(&mut self, folder: String) -> rustix::io::Result<()> {
		use inotify::WatchFlags;

		let flags = WatchFlags::CREATE | WatchFlags::ATTRIB | WatchFlags::DELETE | WatchFlags::ONLYDIR;
		self.folders
			.insert(inotify::add_watch(&self.fd, folder.as_str(), flags)?, folder);
		Ok(())
	}

	/// Watch the folder `input`. The kernel makes it with the first input device.
	fn add_input(&mut self) -> rustix::io::Result<()> {
		match self.add(format!("{}/input", self.root)) {
			Err(rustix::io::Errno::NOENT) => Ok(()),
			result => result,
		}
	}

	/// Everything in the folders now.
	fn scan(&self) -> Vec<Change> {
		let mut changes = vec![Change::Scanned];
		for folder in [self.root.clone(), format!("{}/input", self.root)] {
			let entries = std::fs::read_dir(&folder).into_iter().flatten().flatten();
			changes.extend(entries.map(|entry| Change::Exists(entry.path().to_string_lossy().into_owned())));
		}
		changes
	}

	/// The changes since the last read.
	fn read(&mut self) -> Vec<Change> {
		let mut changes = Vec::new();
		let mut scan = false;
		let mut buffer = [MaybeUninit::<u8>::uninit(); 4096];
		let mut reader = inotify::Reader::new(&self.fd, &mut buffer);
		loop {
			let event = match reader.next() {
				Ok(event) => event,
				Err(rustix::io::Errno::INTR) => continue,
				Err(_) => break,
			};
			// The kernel dropped events.
			scan |= event.events().contains(inotify::ReadFlags::QUEUE_OVERFLOW);
			let (Some(folder), Some(name)) = (self.folders.get(&event.wd()), event.file_name()) else {
				continue;
			};
			let path = format!("{folder}/{}", name.to_string_lossy());
			if event.events().contains(inotify::ReadFlags::DELETE) {
				changes.push(Change::Deleted(path));
			} else {
				scan |= event.events().contains(inotify::ReadFlags::CREATE) && path == format!("{}/input", self.root);
				changes.push(Change::Exists(path));
			}
		}
		if scan {
			if let Err(e) = self.add_input() {
				tracing::error!("Failed to watch {}/input: {e}", self.root);
			}
			changes.extend(self.scan());
		}
		changes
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
	hid_phys_of(&node.join("device"))
}

/// The nodes that the sandbox gets of a HID device.
fn hid_nodes(hid: &Path) -> Vec<String> {
	let entries = |folder: PathBuf| std::fs::read_dir(folder).into_iter().flatten().flatten();
	let name = |entry: std::fs::DirEntry| entry.file_name().to_string_lossy().into_owned();
	let hidraw = entries(hid.join("hidraw")).map(|entry| format!("/dev/{}", name(entry)));
	let inputs = entries(hid.join("input"))
		.flat_map(|input| entries(input.path()))
		.map(name)
		.filter(|name| name.starts_with("event") || name.starts_with("js"))
		.map(|name| format!("/dev/input/{name}"));
	hidraw.chain(inputs).collect()
}

/// Whether a pad gets no input nodes: the kernel has no driver for the Steam Controller (2026).
/// Steam and SDL use its hidraw node.
fn is_only_hidraw(hid: &Path) -> bool {
	hid_property(hid, "HID_ID=").is_some_and(|id| id.split(':').nth(1) == Some(hostdev::VALVE_VENDOR))
}

/// `HID_PHYS` of a HID device's sysfs folder.
fn hid_phys_of(hid: &Path) -> Option<String> {
	hid_property(hid, "HID_PHYS=")
}

/// A line of a HID device's `uevent`, without its `name`.
fn hid_property(hid: &Path, name: &str) -> Option<String> {
	let uevent = std::fs::read_to_string(hid.join("uevent")).ok()?;
	uevent
		.lines()
		.find_map(|line| line.strip_prefix(name))
		.map(str::to_string)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reports_new_changed_and_deleted_files_in_order() {
		let root = tempfile::tempdir().unwrap();
		let path = |name: &str| root.path().join(name).to_string_lossy().into_owned();
		std::fs::create_dir(path("input")).unwrap();
		std::fs::write(path("input/event0"), b"").unwrap();
		let mut watch = Watch::new(&root.path().to_string_lossy()).unwrap();
		assert_eq!(watch.read(), []);
		assert!(watch.scan().contains(&Change::Exists(path("input/event0"))));

		std::fs::remove_file(path("input/event0")).unwrap();
		std::fs::write(path("input/event0"), b"").unwrap();
		std::fs::write(path("hidraw0"), b"").unwrap();
		std::fs::set_permissions(path("hidraw0"), std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
		assert_eq!(
			watch.read(),
			[
				Change::Deleted(path("input/event0")),
				Change::Exists(path("input/event0")),
				Change::Exists(path("hidraw0")),
				Change::Exists(path("hidraw0")),
			]
		);
	}

	#[test]
	fn follows_the_input_folder_when_it_comes_and_goes() {
		let root = tempfile::tempdir().unwrap();
		let path = |name: &str| root.path().join(name).to_string_lossy().into_owned();
		let mut watch = Watch::new(&root.path().to_string_lossy()).unwrap();
		for _ in 0..2 {
			std::fs::create_dir(path("input")).unwrap();
			std::fs::write(path("input/event0"), b"").unwrap();
			assert!(watch.read().contains(&Change::Exists(path("input/event0"))));
			std::fs::write(path("input/event1"), b"").unwrap();
			assert_eq!(watch.read(), [Change::Exists(path("input/event1"))]);
			std::fs::remove_dir_all(path("input")).unwrap();
			assert!(watch.read().contains(&Change::Deleted(path("input/event1"))));
		}
	}

	#[test]
	fn only_devices_are_ready() {
		let root = tempfile::tempdir().unwrap();
		let link = root.path().join("null").to_string_lossy().into_owned();
		std::os::unix::fs::symlink("/dev/null", &link).unwrap();
		assert!(is_ready("/dev/null"));
		assert!(!is_ready(&link));
		assert!(!is_ready("/dev/input"));
		assert!(!is_ready("/dev/nonexistent"));
	}

	#[test]
	fn finds_the_sysfs_folder_of_a_node() {
		assert_eq!(
			sysfs_of("/dev/null"),
			Some(PathBuf::from("/sys/devices/virtual/mem/null"))
		);
	}
}
