//! The sandbox-devices helper: mounts device nodes into a running sandbox, and removes them.
//!
//! The sandbox's `/dev/input` is a tmpfs that starts empty. A process without root cannot create
//! device nodes, so a node must be a bind mount of the host's node. To mount in the sandbox, a
//! process must enter its namespaces, and after that it no longer sees the host's `/dev`. So:
//!
//! 1. bwrap mounts the host's `/dev` at [`HOSTDEV`] in the sandbox, and the init waits for its go.
//! 2. The device helper joins the user namespace that owns the sandbox's mount namespace (bwrap nests two
//!    user namespaces; the outer one owns the mounts), then the mount namespace itself.
//! 3. It makes K: a private copy of the sandbox's mount namespace that keeps [`HOSTDEV`]. Then it
//!    unmounts [`HOSTDEV`] in the sandbox, and Moonshine lets the application start.
//! 4. `add <node>`: clone the node in K (`open_tree`), go back to the sandbox, create an empty
//!    placeholder file, and attach the clone on it (`move_mount`). Repeat in each nested mount
//!    namespace, such as pressure-vessel's: those copied the sandbox's mounts when they started, and
//!    do not get new ones.
//! 5. `remove <node>`: unmount it in the sandbox, and delete the placeholder. Deleting a mount point
//!    also detaches it in the other namespaces (Linux 3.18 and later).
//!
//! The commands come on a `SOCK_SEQPACKET` socket at fd 3, one per packet. Each gets the reply `ok`
//! or `error <message>`. The device helper exits when the socket closes.
//!
//! This uses `open_tree` and `move_mount` (Linux 5.2). It must run single-threaded: `setns` into a
//! user namespace refuses a process with more than one thread.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;

/// Where bwrap mounts the host's `/dev` in the sandbox. The device helper removes it before the
/// application starts.
pub(super) const HOSTDEV: &str = "/run/.moonshine-hostdev";

/// The fd of the command socket in the device helper.
pub(super) const SOCKET_FD: RawFd = 3;

/// The reply that says the device helper is ready.
pub(super) const READY: &str = "ready";

const NS_GET_USERNS: libc::c_ulong = 0xb701;
const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 0x4;

pub(super) fn run(args: &[String]) -> i32 {
	// SAFETY: fd 3 is the socket Moonshine passed; nothing else owns it.
	let socket = unsafe { OwnedFd::from_raw_fd(SOCKET_FD) };
	let Some(pid) = args.first().and_then(|a| a.parse::<i32>().ok()) else {
		let _ = send(&socket, "error expected the PID of the sandbox's init");
		return 1;
	};
	let fusermounts = super::fuse::installed();
	let helper = match DeviceHelper::enter(pid) {
		Ok(helper) => helper,
		Err(e) => {
			let _ = send(&socket, &format!("error {e}"));
			return 1;
		},
	};
	if let Err(e) = super::fuse::start(&fusermounts, &helper.host_proc) {
		eprintln!("moonshine sandbox-devices: FUSE does not work in the sandbox: {e}");
	}
	if send(&socket, READY).is_err() {
		return 1;
	}

	let mut buffer = [0u8; 512];
	loop {
		// SAFETY: valid buffer.
		let n = unsafe { libc::recv(socket.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len(), 0) };
		if n <= 0 {
			// End of file: Moonshine closed the socket (the session ended), or an error.
			return 0;
		}
		let request = String::from_utf8_lossy(&buffer[..n as usize]).into_owned();
		let reply = match parse_request(&request) {
			Ok(Request::Add(node)) => helper.add(&node),
			Ok(Request::Remove(node)) => helper.remove(&node),
			Err(e) => Err(e),
		};
		let reply = match reply {
			Ok(()) => "ok".to_string(),
			Err(e) => format!("error {e}"),
		};
		if send(&socket, &reply).is_err() {
			return 1;
		}
	}
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Request {
	Add(String),
	Remove(String),
}

/// Parse `add <node>` or `remove <node>`. Only nodes in `/dev/input/` and `/dev/hidraw*` are
/// accepted.
pub(super) fn parse_request(request: &str) -> Result<Request, String> {
	let (command, node) = request
		.split_once(' ')
		.ok_or_else(|| format!("bad request {request:?}"))?;
	if !is_allowed_node(node) {
		return Err(format!("{node:?} is not an input device"));
	}
	match command {
		"add" => Ok(Request::Add(node.to_string())),
		"remove" => Ok(Request::Remove(node.to_string())),
		_ => Err(format!("bad request {request:?}")),
	}
}

/// The nodes that the device helper may add: input nodes in `/dev/input`, and nodes directly in
/// `/dev`, except the ones that create input devices (`uinput`, `uhid`, Moonshine's proxies).
pub(super) fn is_allowed_node(node: &str) -> bool {
	if let Some(name) = node.strip_prefix("/dev/input/") {
		return !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric());
	}
	let Some(name) = node.strip_prefix("/dev/") else {
		return false;
	};
	!name.is_empty()
		&& !name.starts_with('.')
		&& name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c))
		&& name != "input"
		&& !super::hostdev::creates_devices(name)
}

fn send(socket: &OwnedFd, message: &str) -> io::Result<()> {
	// SAFETY: valid buffer.
	let n = unsafe {
		libc::send(
			socket.as_raw_fd(),
			message.as_ptr().cast(),
			message.len(),
			libc::MSG_NOSIGNAL,
		)
	};
	if n < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

struct DeviceHelper {
	/// The init's host PID: the root of the sandbox's process tree.
	init_pid: i32,
	/// The host's `/proc`, opened before entering the sandbox (where `/proc` is the sandbox's).
	host_proc: OwnedFd,
	/// The sandbox's mount namespace.
	sandbox_ns: OwnedFd,
	/// K: a private copy of the sandbox's mount namespace that still has [`HOSTDEV`].
	shadow_ns: OwnedFd,
}

impl DeviceHelper {
	fn enter(init_pid: i32) -> Result<Self, String> {
		let host_proc = open("/proc", libc::O_DIRECTORY | libc::O_RDONLY).map_err(|e| format!("open /proc: {e}"))?;
		let sandbox_ns = openat(&host_proc, &format!("{init_pid}/ns/mnt"), libc::O_RDONLY)
			.map_err(|e| format!("open the sandbox's mount namespace: {e}"))?;
		join(&sandbox_ns).map_err(|e| format!("enter the sandbox: {e}"))?;

		// K: a private copy, so that unmounting HOSTDEV in the sandbox does not remove it here.
		// SAFETY: plain syscalls.
		check(unsafe { libc::unshare(libc::CLONE_NEWNS) }).map_err(|e| format!("unshare: {e}"))?;
		check(unsafe {
			libc::mount(
				std::ptr::null(),
				c"/".as_ptr(),
				std::ptr::null(),
				libc::MS_REC | libc::MS_PRIVATE,
				std::ptr::null(),
			)
		})
		.map_err(|e| format!("make the copy private: {e}"))?;
		let shadow_ns = openat(&host_proc, "self/ns/mnt", libc::O_RDONLY).map_err(|e| format!("open the copy: {e}"))?;

		// Hide the host's /dev from the application. Keep the empty folder: deleting a mount point
		// would also unmount it in K.
		setns(&sandbox_ns).map_err(|e| format!("return to the sandbox: {e}"))?;
		let hostdev = cstring(HOSTDEV)?;
		// SAFETY: valid path.
		check(unsafe { libc::umount2(hostdev.as_ptr(), libc::MNT_DETACH) })
			.map_err(|e| format!("unmount {HOSTDEV}: {e}"))?;

		Ok(Self {
			init_pid,
			host_proc,
			sandbox_ns,
			shadow_ns,
		})
	}

	fn add(&self, node: &str) -> Result<(), String> {
		mount_then_publish(node, |target| {
			let tree = self.clone_node(node)?;
			attach(&tree, target)?;

			// Nested mount namespaces (pressure-vessel, Steam's runtime). Best effort: the node is in
			// the sandbox now, so a failure here must not stop the other namespaces, or the remove.
			for pid in self.nested_namespaces() {
				if let Err(e) = self
					.clone_node(node)
					.and_then(|tree| self.attach_in(pid, &tree, target, node))
				{
					eprintln!("moonshine sandbox-devices: add {node} in the namespace of {pid}: {e}");
				}
			}
			Ok(())
		})
	}

	fn remove(&self, node: &str) -> Result<(), String> {
		// A node that bwrap mounted at the start has no link.
		if !Path::new(node).is_symlink() {
			return Self::detach(&cstring(node)?);
		}
		// The link first: a link that stays would keep a later node of this name out.
		let unlinked = std::fs::remove_file(node).map_err(|e| format!("unlink {node}: {e}"));
		let detached = Self::detach(&cstring(&hidden_path(node)?)?);
		unlinked.and(detached)
	}

	fn detach(target: &CString) -> Result<(), String> {
		// SAFETY: valid path.
		let unmounted = check(unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH) });
		// SAFETY: valid path.
		let unlinked = check(unsafe { libc::unlink(target.as_ptr()) });
		match (unmounted, unlinked) {
			(_, Ok(())) => Ok(()),
			(Err(e), Err(_)) => Err(format!("remove {target:?}: {e}")),
			(Ok(()), Err(e)) => Err(format!("delete {target:?}: {e}")),
		}
	}

	/// A detached copy of the host's node. The clone is made in K, where the host's `/dev` is still
	/// mounted. A detached mount can only be cloned in the namespace that owns its source, so this
	/// also must happen here, and not in a nested namespace.
	fn clone_node(&self, node: &str) -> Result<OwnedFd, String> {
		let relative = node
			.strip_prefix("/dev/")
			.ok_or_else(|| format!("{node:?} is not in /dev"))?;
		let source = cstring(&format!("{HOSTDEV}/{relative}"))?;
		setns(&self.shadow_ns).map_err(|e| format!("enter the copy: {e}"))?;
		// SAFETY: valid path; the flags are valid for open_tree.
		let tree = unsafe {
			libc::syscall(
				libc::SYS_open_tree,
				libc::AT_FDCWD,
				source.as_ptr(),
				(libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC) as libc::c_uint,
			)
		};
		let tree = if tree < 0 {
			Err(format!("clone {node}: {}", io::Error::last_os_error()))
		} else {
			// SAFETY: a new fd from open_tree.
			Ok(unsafe { OwnedFd::from_raw_fd(tree as RawFd) })
		};
		setns(&self.sandbox_ns).map_err(|e| format!("return to the sandbox: {e}"))?;
		tree
	}

	/// Attach a cloned node in another mount namespace. A process cannot return to a parent user
	/// namespace, so a forked child enters the nested one. A namespace without `/dev/input` has a
	/// `/dev` of its own (for example `bwrap --dev`), without the sandbox's pads: it is skipped.
	fn attach_in(&self, pid: i32, tree: &OwnedFd, target: &CString, node: &str) -> Result<(), String> {
		let ns = openat(&self.host_proc, &format!("{pid}/ns/mnt"), libc::O_RDONLY)
			.map_err(|e| format!("open the namespace of {pid}: {e}"))?;
		// SAFETY: the device helper is single-threaded, so the child can run normal code after fork.
		let child = unsafe { libc::fork() };
		if child < 0 {
			return Err(format!("fork: {}", io::Error::last_os_error()));
		}
		if child == 0 {
			let code = match join(&ns) {
				Err(_) => 1,
				Ok(()) if !Path::new("/dev/input").is_dir() => 0,
				// With a shared directory the placeholder already exists,
				// even if the runtime has a read-only bind. A private directory
				// never sees the sandbox's symlink, so retain direct attachment there.
				Ok(()) if rustix::fs::lstat(target.as_c_str()).is_ok() => i32::from(mount_node(tree, target).is_err()),
				Ok(()) => i32::from(cstring(node).and_then(|path| attach(tree, &path)).is_err()),
			};
			// SAFETY: exit the child without running the parent's destructors.
			unsafe { libc::_exit(code) };
		}
		let mut status = 0;
		// SAFETY: valid pointer.
		unsafe { libc::waitpid(child, &mut status, 0) };
		if libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0 {
			Ok(())
		} else {
			Err(format!("attach in the namespace of {pid} failed"))
		}
	}

	/// One process for each mount namespace in the sandbox, other than the sandbox's own.
	fn nested_namespaces(&self) -> Vec<i32> {
		let own = namespace_id(&self.host_proc, &self.init_pid.to_string());
		let mut children = self.children();
		let mut seen = HashSet::new();
		let mut pids = Vec::new();
		let mut stack = vec![self.init_pid];
		while let Some(pid) = stack.pop() {
			if let Some(id) = namespace_id(&self.host_proc, &pid.to_string())
				&& Some(id) != own
				&& seen.insert(id)
			{
				pids.push(pid);
			}
			stack.extend(children.remove(&pid).unwrap_or_default());
		}
		pids
	}

	/// The children of each process, by the parent in its `<pid>/stat`. Not `<pid>/task/<tid>/children`:
	/// kernels without `CONFIG_PROC_CHILDREN` (Unraid's, for one) do not have it.
	fn children(&self) -> HashMap<i32, Vec<i32>> {
		let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
		for entry in read_dir_at(&self.host_proc, ".").unwrap_or_default() {
			if let Ok(pid) = entry.parse::<i32>()
				&& let Ok(stat) = read_at(&self.host_proc, &format!("{pid}/stat"))
				&& let Some(parent) = parent_of(&stat)
			{
				children.entry(parent).or_default().push(pid);
			}
		}
		children
	}
}

/// Where a node is mounted: a hidden name in the same directory, which the node's own name links to.
fn hidden_path(node: &str) -> Result<String, String> {
	let (directory, name) = node.rsplit_once('/').ok_or_else(|| format!("{node:?} is no path"))?;
	Ok(format!("{directory}/.moonshine-{name}"))
}

/// Wine opens a node as soon as its name appears. So publish the name, a relative link, only after
/// the device is mounted in the sandbox and the nested namespaces.
fn mount_then_publish(node: &str, mount: impl FnOnce(&CString) -> Result<(), String>) -> Result<(), String> {
	let hidden = hidden_path(node)?;
	let target = cstring(&hidden)?;
	mount(&target)?;
	let name = Path::new(&hidden).file_name().ok_or("missing device name")?;
	if let Err(e) = std::os::unix::fs::symlink(name, node) {
		let _ = DeviceHelper::detach(&target);
		return Err(format!("publish {node}: {e}"));
	}
	Ok(())
}

/// Create the placeholder file and attach the cloned node on it, in the current namespace.
fn attach(tree: &OwnedFd, target: &CString) -> Result<(), String> {
	// SAFETY: valid path. O_EXCL is not used: in a nested namespace the placeholder already exists
	// (it is on the same tmpfs).
	let file = unsafe {
		libc::open(
			target.as_ptr(),
			libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
			0o600,
		)
	};
	if file < 0 {
		return Err(format!("create {target:?}: {}", io::Error::last_os_error()));
	}
	// SAFETY: a valid fd.
	unsafe { libc::close(file) };
	mount_node(tree, target)
}

fn mount_node(tree: &OwnedFd, target: &CString) -> Result<(), String> {
	// SAFETY: valid fds and paths.
	let result = unsafe {
		libc::syscall(
			libc::SYS_move_mount,
			tree.as_raw_fd(),
			c"".as_ptr(),
			libc::AT_FDCWD,
			target.as_ptr(),
			MOVE_MOUNT_F_EMPTY_PATH,
		)
	};
	if result < 0 {
		return Err(format!("mount {target:?}: {}", io::Error::last_os_error()));
	}
	Ok(())
}

/// The identity of a process's mount namespace. `process` is a PID or `self`.
pub(super) fn namespace_id(host_proc: &OwnedFd, process: &str) -> Option<u64> {
	let path = cstring(&format!("{process}/ns/mnt")).ok()?;
	// SAFETY: valid pointers.
	let mut stat: libc::stat = unsafe { std::mem::zeroed() };
	let result = unsafe { libc::fstatat(host_proc.as_raw_fd(), path.as_ptr(), &mut stat, 0) };
	(result == 0).then_some(stat.st_ino)
}

/// Join the user namespace that owns a mount namespace, then the mount namespace.
pub(super) fn join(mount_ns: &OwnedFd) -> io::Result<()> {
	// SAFETY: a valid fd; the ioctl returns a new fd.
	let owner = unsafe { libc::ioctl(mount_ns.as_raw_fd(), NS_GET_USERNS) };
	check(owner)?;
	// SAFETY: a new fd from the ioctl.
	let owner = unsafe { OwnedFd::from_raw_fd(owner) };
	// SAFETY: valid fds.
	check(unsafe { libc::setns(owner.as_raw_fd(), libc::CLONE_NEWUSER) })?;
	setns(mount_ns)
}

fn setns(mount_ns: &OwnedFd) -> io::Result<()> {
	// SAFETY: a valid fd.
	check(unsafe { libc::setns(mount_ns.as_raw_fd(), libc::CLONE_NEWNS) })
}

pub(super) fn check(result: libc::c_int) -> io::Result<()> {
	if result < 0 {
		Err(io::Error::last_os_error())
	} else {
		Ok(())
	}
}

pub(super) fn cstring(text: &str) -> Result<CString, String> {
	CString::new(text).map_err(|_| format!("{text:?} contains a NUL byte"))
}

fn open(path: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
	let path = CString::new(path).map_err(io::Error::other)?;
	// SAFETY: valid path.
	let fd = unsafe { libc::open(path.as_ptr(), flags | libc::O_CLOEXEC) };
	check(fd)?;
	// SAFETY: a new fd.
	Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub(super) fn openat(dir: &OwnedFd, path: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
	let path = CString::new(path).map_err(io::Error::other)?;
	// SAFETY: valid fd and path.
	let fd = unsafe { libc::openat(dir.as_raw_fd(), path.as_ptr(), flags | libc::O_CLOEXEC) };
	check(fd)?;
	// SAFETY: a new fd.
	Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The parent pid in the text of `/proc/<pid>/stat`. The command name (field 2) is in parentheses
/// and can hold spaces and `)`, so the fields are counted from its last `)`: state, then ppid.
fn parent_of(stat: &str) -> Option<i32> {
	let rest = &stat[stat.rfind(')')? + 1..];
	rest.split_whitespace().nth(1)?.parse().ok()
}

/// Read a file relative to an fd. Not UTF-8 is fine: the kernel can cut a process's name in the
/// middle of a character.
pub(super) fn read_at(dir: &OwnedFd, path: &str) -> io::Result<String> {
	let mut file = std::fs::File::from(openat(dir, path, libc::O_RDONLY)?);
	let mut bytes = Vec::new();
	io::Read::read_to_end(&mut file, &mut bytes)?;
	Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// List a directory relative to an fd. Paths such as `/proc/self/fd/N` do not work here: after
/// `setns`, `/proc` is the sandbox's, which does not know this process.
fn read_dir_at(dir: &OwnedFd, path: &str) -> io::Result<Vec<String>> {
	let fd = openat(dir, path, libc::O_RDONLY | libc::O_DIRECTORY)?;
	// SAFETY: fdopendir takes over the fd; closedir closes it.
	let stream = unsafe { libc::fdopendir(std::os::fd::IntoRawFd::into_raw_fd(fd)) };
	if stream.is_null() {
		return Err(io::Error::last_os_error());
	}
	let mut names = Vec::new();
	loop {
		// SAFETY: a valid stream.
		let entry = unsafe { libc::readdir(stream) };
		if entry.is_null() {
			break;
		}
		// SAFETY: readdir returns a valid entry with a NUL-terminated name.
		let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
		if let Ok(name) = name.to_str()
			&& name != "."
			&& name != ".."
		{
			names.push(name.to_string());
		}
	}
	// SAFETY: a valid stream, closed once.
	unsafe { libc::closedir(stream) };
	Ok(names)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_name_appears_after_the_mounts_and_can_be_reused() {
		let hidden = hidden_path("/dev/input/event16").unwrap();
		assert_eq!(hidden, "/dev/input/.moonshine-event16");
		assert!(!is_allowed_node(&hidden));
		assert!(!is_allowed_node(&hidden_path("/dev/hidraw3").unwrap()));

		let tmp = tempfile::tempdir().unwrap();
		let node = tmp.path().join("event16");
		let path = node.to_str().unwrap();
		let mounted = hidden_path(path).unwrap();
		assert!(mount_then_publish(path, |_| Err("mount failed".into())).is_err());
		assert!(!node.is_symlink());
		for data in ["a", "b"] {
			mount_then_publish(path, |target| {
				assert_eq!(target.to_bytes(), mounted.as_bytes());
				std::fs::write(&mounted, data).unwrap();
				assert!(!node.is_symlink());
				Ok(())
			})
			.unwrap();
			assert_eq!(std::fs::read_link(&node).unwrap(), Path::new(".moonshine-event16"));
			assert_eq!(std::fs::read_to_string(&node).unwrap(), data);
			std::fs::remove_file(&node).unwrap();
			std::fs::remove_file(&mounted).unwrap();
		}
	}

	#[test]
	fn parent_of_stat() {
		assert_eq!(parent_of("353 (steam) S 313 353 1 0 -1"), Some(313));
		// A command name with spaces and parentheses.
		assert_eq!(parent_of("42 (a b) (c)) R 7 42 1 0"), Some(7));
		assert_eq!(parent_of("garbage"), None);
	}

	#[test]
	fn requests_are_parsed() {
		assert_eq!(
			parse_request("add /dev/input/event16"),
			Ok(Request::Add("/dev/input/event16".into()))
		);
		assert_eq!(
			parse_request("remove /dev/hidraw3"),
			Ok(Request::Remove("/dev/hidraw3".into()))
		);
		assert_eq!(
			parse_request("add /dev/ttyACM0"),
			Ok(Request::Add("/dev/ttyACM0".into()))
		);
		assert!(parse_request("add /dev/input/../sda").is_err());
		assert!(parse_request("add /dev/../etc/passwd").is_err());
		assert!(parse_request("add /dev/bus/usb/001/002").is_err());
		assert!(parse_request("add /dev/uinput").is_err());
		assert!(parse_request("add /dev/cuse").is_err());
		assert!(parse_request("add /dev/moonshine-uinput-moonshine").is_err());
		assert!(parse_request("mount /dev/input/event1").is_err());
		assert!(parse_request("add").is_err());
	}
}
