//! A uinput proxy for the sandbox: a CUSE character device that behaves like `/dev/uinput`.
//!
//! An application in the sandbox (Steam Input above all) creates virtual input devices through
//! uinput. With the real `/dev/uinput`, Moonshine cannot tell which session created a device, so
//! the device would not come into the sandbox, and the desktop's user would get it too. So the
//! sandbox gets this proxy at `/dev/uinput`:
//!
//! - Moonshine creates one CUSE device for each session (`/dev/moonshine-uinput-<session>`), and
//!   bwrap binds it at `/dev/uinput` in the sandbox.
//! - Each open of the proxy opens the real `/dev/uinput`. Reads, writes, `poll` and ioctls go to
//!   that file.
//! - Before `UI_DEV_CREATE`, the proxy sets the device's `phys` to the session's tag (see
//!   [`super::device_tag`]). The device task then adds the new device to the sandbox, and the
//!   udev rule keeps it from the desktop's user. The application's own `UI_SET_PHYS` is ignored.
//!
//! This speaks the kernel's CUSE protocol (the FUSE protocol on `/dev/cuse`) itself, so it needs
//! no `libfuse`. One thread serves the device: an event loop over `/dev/cuse`, a stop pipe and an
//! epoll set for the reads and polls that wait for the real file.
//!
//! Limits: 32-bit callers can use the ioctls whose structures have the same layout (all of
//! uinput's setup ioctls), but not the force feedback uploads, and their writes have a different
//! `input_event` size. Steam creates its virtual devices from a 64-bit process.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::hostdev::PROXY_PREFIX;

/// How long to wait for the kernel and udevd to make the device node.
const NODE_TIMEOUT: Duration = Duration::from_secs(3);

// The FUSE protocol (include/uapi/linux/fuse.h). CUSE needs major 7, minor 11 or later.
const FUSE_MAJOR: u32 = 7;
const FUSE_MINOR: u32 = 31;
const CUSE_INIT: u32 = 4096;
const CUSE_UNRESTRICTED_IOCTL: u32 = 1 << 0;
const FUSE_OPEN: u32 = 14;
const FUSE_READ: u32 = 15;
const FUSE_WRITE: u32 = 16;
const FUSE_RELEASE: u32 = 18;
const FUSE_FLUSH: u32 = 25;
const FUSE_INTERRUPT: u32 = 36;
const FUSE_IOCTL: u32 = 39;
const FUSE_POLL: u32 = 40;
const FOPEN_DIRECT_IO: u32 = 1 << 0;
const FOPEN_NONSEEKABLE: u32 = 1 << 2;
const FUSE_IOCTL_RETRY: u32 = 1 << 2;
const FUSE_POLL_SCHEDULE_NOTIFY: u32 = 1 << 0;
const FUSE_NOTIFY_POLL: i32 = 1;
const IN_HEADER: usize = 40;
const OUT_HEADER: usize = 16;
const MAX_WRITE: u32 = 64 * 1024;

// uinput's ioctls (include/uapi/linux/uinput.h).
const UINPUT_IOCTL_BASE: u32 = b'U' as u32;
const UI_DEV_CREATE_NR: u32 = 1;
const UI_DEV_DESTROY_NR: u32 = 2;
/// `UI_SET_EVBIT` to `UI_SET_PROPBIT`: `_IOW('U', nr, int)`, but the value is the argument itself.
const UI_SET_BIT_NRS: std::ops::RangeInclusive<u32> = 100..=110;
const UI_SET_PHYS_NR: u32 = 108;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, nr: u32, size: u32) -> u32 {
	(dir << 30) | (size << 16) | (UINPUT_IOCTL_BASE << 8) | nr
}

/// `UI_SET_PHYS` on this (64-bit) process.
const UI_SET_PHYS: u32 = ioc(IOC_WRITE, UI_SET_PHYS_NR, std::mem::size_of::<usize>() as u32);
/// `UI_GET_SYSNAME(64)`.
const UI_GET_SYSNAME_64: u32 = ioc(IOC_READ, 44, 64);

/// The proxy of one session. Dropping it removes the device.
pub(super) struct UinputProxy {
	node: PathBuf,
	/// Closing this stops the thread.
	stop: Option<OwnedFd>,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl UinputProxy {
	/// Create the device for the session `session_name`; its devices get `phys` `<tag>uinput<N>`.
	/// Blocking: it waits until udevd has made the node.
	pub fn start(session_name: &str, tag: &str) -> Result<Self, String> {
		let name = format!("{PROXY_PREFIX}{session_name}");
		if !name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) {
			return Err(format!(
				"the session name {session_name:?} is not valid in a device name"
			));
		}
		let (cuse, node, broker) = if let Some(socket) = std::env::var_os("MOONSHINE_CUSE_SOCKET") {
			brokered_channel(Path::new(&socket)).map_err(|e| format!("CUSE channel: {e}"))?
		} else {
			let cuse = open("/dev/cuse", libc::O_RDWR | libc::O_CLOEXEC | libc::O_NONBLOCK)
				.map_err(|e| format!("open /dev/cuse: {e}"))?;
			init(&cuse, &name)?;
			let node = PathBuf::from(format!("/dev/{name}"));
			wait_for_node(&node)?;
			(cuse, node, None)
		};

		let (stop_rx, stop_tx) =
			rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).map_err(|e| format!("create a pipe: {e}"))?;
		// SAFETY: plain syscall.
		let epoll = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
		if epoll < 0 {
			return Err(format!("epoll: {}", io::Error::last_os_error()));
		}
		// SAFETY: a new fd.
		let epoll = unsafe { OwnedFd::from_raw_fd(epoll) };
		let server = Server {
			cuse,
			epoll,
			phys_prefix: format!("{tag}uinput"),
			created: 0,
			files: HashMap::new(),
			waiters: HashMap::new(),
			next_token: 0,
			polled: HashSet::new(),
			broker,
		};
		let thread = std::thread::Builder::new()
			.name("uinput-proxy".to_string())
			.spawn(move || server.run(&stop_rx))
			.map_err(|e| format!("start the thread: {e}"))?;
		Ok(Self {
			node,
			stop: Some(stop_tx),
			thread: Some(thread),
		})
	}

	/// The device node, for bwrap to bind at `/dev/uinput`.
	pub fn node(&self) -> &Path {
		&self.node
	}
}

impl Drop for UinputProxy {
	fn drop(&mut self) {
		self.stop.take();
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// Send a duplicate of the creating handle so the host can identify the device
/// with UI_GET_SYSNAME. Never block the proxy thread on a stalled broker.
fn announce_device(socket: &std::os::unix::net::UnixStream, device: &OwnedFd) -> io::Result<()> {
	use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
	use std::os::fd::AsFd;
	let rights = [device.as_fd()];
	let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
	let mut control = SendAncillaryBuffer::new(&mut space);
	if !control.push(SendAncillaryMessage::ScmRights(&rights)) {
		return Err(io::ErrorKind::InvalidInput.into());
	}
	if sendmsg(
		socket,
		&[std::io::IoSlice::new(&[1])],
		&mut control,
		SendFlags::NOSIGNAL | SendFlags::DONTWAIT,
	)? != 1
	{
		return Err(io::ErrorKind::WriteZero.into());
	}
	Ok(())
}

/// Containers can receive an already initialized channel without access to /dev/cuse.
/// The host sends a single fd and a 32-digit hex suffix after the node is ready.
fn brokered_channel(path: &Path) -> io::Result<(OwnedFd, PathBuf, Option<std::os::unix::net::UnixStream>)> {
	use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
	use std::io::{IoSliceMut, Read};
	use std::mem::MaybeUninit;
	use std::os::unix::fs::FileTypeExt;
	use std::os::unix::net::UnixListener;

	// A host service can connect to the private container socket even when
	// policy forbids the reverse. Never unlink an existing listener on bind failure.
	let listener = UnixListener::bind(path)?;
	let connection = (|| {
		listener.set_nonblocking(true)?;
		if !wait_readable(listener.as_raw_fd(), NODE_TIMEOUT) {
			return Err(io::ErrorKind::TimedOut.into());
		}
		listener.accept()
	})();
	std::fs::remove_file(path)?;
	let (mut socket, _) = connection?;
	socket.set_read_timeout(Some(NODE_TIMEOUT))?;
	let mut id = [0; 32];
	let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
	let mut control = RecvAncillaryBuffer::new(&mut space);
	let msg = recvmsg(
		&socket,
		&mut [IoSliceMut::new(&mut id)],
		&mut control,
		RecvFlags::CMSG_CLOEXEC,
	)?;
	if msg
		.flags
		.intersects(rustix::net::ReturnFlags::CTRUNC | rustix::net::ReturnFlags::TRUNC)
	{
		return Err(io::ErrorKind::InvalidData.into());
	}
	let Some(RecvAncillaryMessage::ScmRights(mut rights)) = control.drain().next() else {
		return Err(io::ErrorKind::InvalidData.into());
	};
	let fd = rights.next().ok_or(io::ErrorKind::InvalidData)?;
	let stat = rustix::fs::fstat(&fd)?;
	if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::CharacterDevice
		|| !rustix::fs::fcntl_getfl(&fd)?.contains(rustix::fs::OFlags::NONBLOCK)
	{
		return Err(io::ErrorKind::InvalidData.into());
	}
	socket.read_exact(&mut id[msg.bytes..])?;
	if !id.iter().all(u8::is_ascii_hexdigit) || rights.next().is_some() {
		return Err(io::ErrorKind::InvalidData.into());
	}
	let node = PathBuf::from(format!("/dev/input/{PROXY_PREFIX}{}", String::from_utf8_lossy(&id)));
	if !node.symlink_metadata()?.file_type().is_char_device() {
		return Err(io::ErrorKind::InvalidData.into());
	}
	Ok((fd, node, Some(socket)))
}

fn open(path: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
	let path = CString::new(path).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
	// SAFETY: valid path.
	let fd = unsafe { libc::open(path.as_ptr(), flags) };
	if fd < 0 {
		return Err(io::Error::last_os_error());
	}
	// SAFETY: a new fd.
	Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Wait until `fd` is readable, for at most `timeout`.
fn wait_readable(fd: RawFd, timeout: Duration) -> bool {
	let mut pollfd = libc::pollfd {
		fd,
		events: libc::POLLIN,
		revents: 0,
	};
	// SAFETY: one valid pollfd.
	unsafe { libc::poll(&mut pollfd, 1, timeout.as_millis() as libc::c_int) > 0 }
}

/// Answer the kernel's `CUSE_INIT`: the protocol version, the device's name, a dynamic device
/// number and unrestricted ioctls (uinput's ioctls pass values and pointers that the kernel cannot
/// copy by itself).
fn init(cuse: &OwnedFd, name: &str) -> Result<(), String> {
	if !wait_readable(cuse.as_raw_fd(), NODE_TIMEOUT) {
		return Err("no CUSE_INIT from the kernel".into());
	}
	let mut buffer = vec![0u8; 8192];
	let n = rustix::io::read(cuse, &mut buffer).map_err(|e| format!("read CUSE_INIT: {e}"))?;
	let request = &buffer[..n];
	if request.len() < IN_HEADER + 16 || u32_at(request, 4) != CUSE_INIT {
		return Err("the kernel did not start with CUSE_INIT".into());
	}
	let unique = u64_at(request, 8);
	let kernel_major = u32_at(request, IN_HEADER);
	let kernel_minor = u32_at(request, IN_HEADER + 4);
	if kernel_major != FUSE_MAJOR || kernel_minor < 11 {
		return Err(format!(
			"the kernel's FUSE version {kernel_major}.{kernel_minor} is not supported"
		));
	}
	let mut body = Vec::new();
	for value in [
		FUSE_MAJOR,
		kernel_minor.min(FUSE_MINOR),
		0,
		CUSE_UNRESTRICTED_IOCTL,
		MAX_WRITE,
		MAX_WRITE,
		0, // device major: 0 lets the kernel choose
		0,
	] {
		body.extend_from_slice(&value.to_ne_bytes());
	}
	body.extend_from_slice(&[0u8; 40]); // spare
	body.extend_from_slice(format!("DEVNAME={name}\0").as_bytes());
	reply(cuse, unique, 0, &body).map_err(|e| format!("answer CUSE_INIT: {e}"))
}

/// Wait until the device node exists and udevd has applied its rules (the group and mode).
fn wait_for_node(node: &Path) -> Result<(), String> {
	let start = Instant::now();
	while start.elapsed() < NODE_TIMEOUT {
		if node.exists() && super::devices::processed_by_udev(&node.to_string_lossy()) {
			return Ok(());
		}
		std::thread::sleep(Duration::from_millis(20));
	}
	if node.exists() {
		tracing::warn!(
			"udevd did not process {}: its group and mode may be wrong (is 60-moonshine.rules installed?).",
			node.display()
		);
		return Ok(());
	}
	Err(format!("{} did not appear", node.display()))
}

fn u32_at(buffer: &[u8], offset: usize) -> u32 {
	u32::from_ne_bytes(buffer[offset..offset + 4].try_into().unwrap())
}

fn u64_at(buffer: &[u8], offset: usize) -> u64 {
	u64::from_ne_bytes(buffer[offset..offset + 8].try_into().unwrap())
}

/// Send a reply: a `fuse_out_header` (with `error` as a negative errno, or a notification code
/// when `unique` is 0) and the body.
fn reply(cuse: &OwnedFd, unique: u64, error: i32, body: &[u8]) -> io::Result<()> {
	let mut message = Vec::with_capacity(OUT_HEADER + body.len());
	message.extend_from_slice(&((OUT_HEADER + body.len()) as u32).to_ne_bytes());
	message.extend_from_slice(&error.to_ne_bytes());
	message.extend_from_slice(&unique.to_ne_bytes());
	message.extend_from_slice(body);
	match rustix::io::write(cuse, &message) {
		Ok(_) => Ok(()),
		// The request was interrupted, and the kernel no longer waits for it.
		Err(rustix::io::Errno::NOENT) => Ok(()),
		Err(e) => Err(e.into()),
	}
}

/// Something that waits for a real file to become readable.
enum Waiter {
	/// A blocking read: answer it when there is data.
	Read {
		unique: u64,
		fh: u64,
		size: usize,
		dup: OwnedFd,
	},
	/// A `poll` with a notification handle: notify the kernel.
	Poll { kh: u64, fh: u64, dup: OwnedFd },
}

impl Waiter {
	fn fh(&self) -> u64 {
		match self {
			Waiter::Read { fh, .. } | Waiter::Poll { fh, .. } => *fh,
		}
	}

	fn dup(&self) -> &OwnedFd {
		match self {
			Waiter::Read { dup, .. } | Waiter::Poll { dup, .. } => dup,
		}
	}
}

struct Server {
	cuse: OwnedFd,
	epoll: OwnedFd,
	/// The devices' `phys` without the number.
	phys_prefix: String,
	/// The number of devices created, for the next `phys`.
	created: u32,
	/// The real `/dev/uinput` files, by their handle.
	files: HashMap<u64, OwnedFd>,
	/// The waiters in the epoll set, by token.
	waiters: HashMap<u64, Waiter>,
	next_token: u64,
	/// The notification handles of the polls that wait.
	polled: HashSet<u64>,
	broker: Option<std::os::unix::net::UnixStream>,
}

// An unread SCM_RIGHTS message or a slow broker can keep the uinput
// file open. End the device explicitly even if the peer still holds it.
fn destroy_device(fd: RawFd) {
	// SAFETY: UI_DEV_DESTROY has no pointer argument. Also safe after an
	// application's own destroy or when the file never created a device.
	unsafe { libc::ioctl(fd, ioc(0, UI_DEV_DESTROY_NR, 0) as _, 0) };
}

impl Drop for Server {
	fn drop(&mut self) {
		if self.broker.is_some() {
			for file in self.files.values() {
				destroy_device(file.as_raw_fd());
			}
		}
	}
}

impl Server {
	fn run(mut self, stop: &OwnedFd) {
		let mut buffer = vec![0u8; MAX_WRITE as usize + 4096];
		loop {
			let mut fds = [&self.cuse, stop, &self.epoll].map(|fd| libc::pollfd {
				fd: fd.as_raw_fd(),
				events: libc::POLLIN,
				revents: 0,
			});
			// SAFETY: valid array.
			if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
				if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
					continue;
				}
				tracing::warn!("uinput proxy: poll failed: {}", io::Error::last_os_error());
				return;
			}
			if fds[1].revents != 0 {
				return;
			}
			if fds[2].revents != 0 {
				self.wake_waiters();
			}
			if fds[0].revents & (libc::POLLERR | libc::POLLHUP) != 0 {
				tracing::warn!("uinput proxy: the CUSE device is gone.");
				return;
			}
			if fds[0].revents & libc::POLLIN != 0 {
				match rustix::io::read(&self.cuse, &mut buffer) {
					Ok(n) => self.handle(&buffer[..n]),
					Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR | rustix::io::Errno::NOENT) => {},
					Err(e) => {
						tracing::warn!("uinput proxy: read failed: {e}");
						return;
					},
				}
			}
		}
	}

	fn handle(&mut self, request: &[u8]) {
		if request.len() < IN_HEADER {
			return;
		}
		let opcode = u32_at(request, 4);
		let unique = u64_at(request, 8);
		let pid = u32_at(request, 32);
		let body = &request[IN_HEADER..];
		let result = match opcode {
			FUSE_OPEN => self.open(unique, pid),
			FUSE_READ if body.len() >= 40 => {
				self.read(unique, u64_at(body, 0), u32_at(body, 16) as usize, u32_at(body, 32))
			},
			FUSE_WRITE if body.len() >= 40 => self.write(unique, u64_at(body, 0), &body[40..]),
			FUSE_RELEASE if body.len() >= 8 => self.release(unique, u64_at(body, 0)),
			FUSE_FLUSH => reply(&self.cuse, unique, 0, &[]),
			FUSE_INTERRUPT if body.len() >= 8 => {
				self.interrupt(u64_at(body, 0));
				Ok(())
			},
			FUSE_IOCTL if body.len() >= 32 => self.ioctl(unique, body),
			FUSE_POLL if body.len() >= 24 => self.poll(unique, u64_at(body, 0), u64_at(body, 8), u32_at(body, 16)),
			_ => reply(&self.cuse, unique, -libc::ENOSYS, &[]),
		};
		if let Err(e) = result {
			tracing::debug!("uinput proxy: reply to opcode {opcode} failed: {e}");
		}
	}

	fn file(&self, fh: u64) -> Option<&OwnedFd> {
		self.files.get(&fh)
	}

	fn open(&mut self, unique: u64, pid: u32) -> io::Result<()> {
		let file = match open("/dev/uinput", libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC) {
			Ok(file) => file,
			Err(e) => {
				tracing::warn!("uinput proxy: open /dev/uinput for process {pid}: {e}");
				return reply(&self.cuse, unique, -e.raw_os_error().unwrap_or(libc::EIO), &[]);
			},
		};
		let fh = file.as_raw_fd() as u64;
		self.files.insert(fh, file);
		tracing::debug!(pid, fh, "uinput proxy: open.");
		let mut body = Vec::new();
		body.extend_from_slice(&fh.to_ne_bytes());
		body.extend_from_slice(&(FOPEN_DIRECT_IO | FOPEN_NONSEEKABLE).to_ne_bytes());
		body.extend_from_slice(&0u32.to_ne_bytes());
		reply(&self.cuse, unique, 0, &body)
	}

	fn read(&mut self, unique: u64, fh: u64, size: usize, file_flags: u32) -> io::Result<()> {
		let Some(file) = self.file(fh) else {
			return reply(&self.cuse, unique, -libc::EBADF, &[]);
		};
		let mut data = vec![0u8; size];
		match rustix::io::read(file, &mut data) {
			Ok(n) => reply(&self.cuse, unique, 0, &data[..n]),
			Err(rustix::io::Errno::AGAIN) if file_flags & libc::O_NONBLOCK as u32 == 0 => {
				// The caller blocks: answer when the real file has data.
				let dup = file.try_clone()?;
				self.wait(Waiter::Read { unique, fh, size, dup })
			},
			Err(e) => reply(&self.cuse, unique, -e.raw_os_error(), &[]),
		}
	}

	fn write(&mut self, unique: u64, fh: u64, data: &[u8]) -> io::Result<()> {
		let Some(file) = self.file(fh) else {
			return reply(&self.cuse, unique, -libc::EBADF, &[]);
		};
		match rustix::io::write(file, data) {
			Ok(n) => {
				let mut body = (n as u32).to_ne_bytes().to_vec();
				body.extend_from_slice(&0u32.to_ne_bytes());
				reply(&self.cuse, unique, 0, &body)
			},
			Err(e) => reply(&self.cuse, unique, -e.raw_os_error(), &[]),
		}
	}

	fn release(&mut self, unique: u64, fh: u64) -> io::Result<()> {
		let tokens: Vec<u64> = self
			.waiters
			.iter()
			.filter(|(_, w)| w.fh() == fh)
			.map(|(token, _)| *token)
			.collect();
		for token in tokens {
			if let Some(waiter) = self.unwait(token)
				&& let Waiter::Read { unique, .. } = waiter
			{
				let _ = reply(&self.cuse, unique, -libc::EBADF, &[]);
			}
		}
		if let Some(file) = self.files.remove(&fh)
			&& self.broker.is_some()
		{
			destroy_device(file.as_raw_fd());
		}
		tracing::debug!(fh, "uinput proxy: release.");
		reply(&self.cuse, unique, 0, &[])
	}

	fn interrupt(&mut self, interrupted: u64) {
		let token = self
			.waiters
			.iter()
			.find(|(_, w)| matches!(w, Waiter::Read { unique, .. } if *unique == interrupted))
			.map(|(token, _)| *token);
		if let Some(token) = token {
			self.unwait(token);
			let _ = reply(&self.cuse, interrupted, -libc::EINTR, &[]);
		}
	}

	fn poll(&mut self, unique: u64, fh: u64, kh: u64, flags: u32) -> io::Result<()> {
		let Some(file) = self.file(fh) else {
			return reply(&self.cuse, unique, -libc::EBADF, &[]);
		};
		let mut pollfd = libc::pollfd {
			fd: file.as_raw_fd(),
			events: libc::POLLIN | libc::POLLOUT,
			revents: 0,
		};
		// SAFETY: one valid pollfd.
		unsafe { libc::poll(&mut pollfd, 1, 0) };
		if flags & FUSE_POLL_SCHEDULE_NOTIFY != 0 && pollfd.revents & libc::POLLIN == 0 && !self.polled.contains(&kh) {
			let dup = file.try_clone()?;
			self.polled.insert(kh);
			self.wait(Waiter::Poll { kh, fh, dup })?;
		}
		let mut body = (pollfd.revents as u32).to_ne_bytes().to_vec();
		body.extend_from_slice(&0u32.to_ne_bytes());
		reply(&self.cuse, unique, 0, &body)
	}

	fn ioctl(&mut self, unique: u64, body: &[u8]) -> io::Result<()> {
		let fh = u64_at(body, 0);
		let cmd = u32_at(body, 12);
		let arg = u64_at(body, 16);
		let in_size = u32_at(body, 24) as usize;
		let out_size = u32_at(body, 28) as usize;
		let in_data = &body[32..];
		let Some(file) = self.file(fh) else {
			return reply(&self.cuse, unique, -libc::EBADF, &[]);
		};
		let fd = file.as_raw_fd();
		let (dir, nr, size) = (cmd >> 30, cmd & 0xff, ((cmd >> 16) & 0x3fff) as usize);
		if (cmd >> 8) & 0xff != UINPUT_IOCTL_BASE {
			return reply(&self.cuse, unique, -libc::ENOTTY, &[]);
		}

		// The application's phys: keep the session's.
		if nr == UI_SET_PHYS_NR && dir == IOC_WRITE {
			return ioctl_reply(&self.cuse, unique, 0, &[]);
		}

		// Ioctls that pass a value, not a pointer.
		let is_value = (dir == 0 && (nr == UI_DEV_CREATE_NR || nr == UI_DEV_DESTROY_NR))
			|| (dir == IOC_WRITE && size == 4 && UI_SET_BIT_NRS.contains(&nr));
		if is_value {
			if nr == UI_DEV_CREATE_NR && dir == 0 {
				let phys = CString::new(format!("{}{}", self.phys_prefix, self.created)).unwrap_or_default();
				self.created += 1;
				// SAFETY: a valid string for the ioctl.
				if unsafe { libc::ioctl(fd, UI_SET_PHYS as _, phys.as_ptr()) } < 0 {
					tracing::warn!("uinput proxy: UI_SET_PHYS failed: {}", io::Error::last_os_error());
				}
			}
			// SAFETY: these ioctls take an integer argument.
			let result = unsafe { libc::ioctl(fd, cmd as _, arg as libc::c_ulong) };
			if result < 0 {
				return reply(&self.cuse, unique, -errno(), &[]);
			}
			if nr == UI_DEV_CREATE_NR {
				if let Some(socket) = &self.broker
					&& announce_device(socket, &self.files[&fh]).is_err()
				{
					destroy_device(fd);
					return reply(&self.cuse, unique, -libc::EIO, &[]);
				}
				let mut name = [0u8; 64];
				// SAFETY: a buffer of the size in the ioctl number.
				unsafe { libc::ioctl(fd, UI_GET_SYSNAME_64 as _, name.as_mut_ptr()) };
				let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
				tracing::debug!(
					device = %String::from_utf8_lossy(&name[..end]),
					"uinput proxy: an application in the sandbox created an input device."
				);
			}
			return ioctl_reply(&self.cuse, unique, result, &[]);
		}

		// Ioctls with a pointer to a structure of the size in the ioctl number. The first request
		// has no data: ask the kernel to send it again with the caller's memory.
		let wants_in = dir & IOC_WRITE != 0 && size > 0;
		let wants_out = dir & IOC_READ != 0 && size > 0;
		if (wants_in && in_size < size) || (wants_out && out_size < size) {
			let iovec = [arg.to_ne_bytes(), (size as u64).to_ne_bytes()].concat();
			let mut message = Vec::new();
			message.extend_from_slice(&0i32.to_ne_bytes());
			message.extend_from_slice(&FUSE_IOCTL_RETRY.to_ne_bytes());
			message.extend_from_slice(&u32::from(wants_in).to_ne_bytes());
			message.extend_from_slice(&u32::from(wants_out).to_ne_bytes());
			if wants_in {
				message.extend_from_slice(&iovec);
			}
			if wants_out {
				message.extend_from_slice(&iovec);
			}
			return reply(&self.cuse, unique, 0, &message);
		}
		let mut data = vec![0u8; size.max(1)];
		if wants_in {
			if in_data.len() < size {
				return reply(&self.cuse, unique, -libc::EINVAL, &[]);
			}
			data[..size].copy_from_slice(&in_data[..size]);
		}
		// SAFETY: a buffer of the size in the ioctl number.
		let result = unsafe { libc::ioctl(fd, cmd as _, data.as_mut_ptr()) };
		if result < 0 {
			return reply(&self.cuse, unique, -errno(), &[]);
		}
		ioctl_reply(&self.cuse, unique, result, if wants_out { &data[..size] } else { &[] })
	}

	/// Add a waiter to the epoll set. Each waiter has a duplicate of the real file, so that one
	/// file can have more than one waiter.
	fn wait(&mut self, waiter: Waiter) -> io::Result<()> {
		let token = self.next_token;
		self.next_token += 1;
		let mut event = libc::epoll_event {
			events: (libc::EPOLLIN | libc::EPOLLONESHOT) as u32,
			u64: token,
		};
		// SAFETY: valid fds and event.
		if unsafe {
			libc::epoll_ctl(
				self.epoll.as_raw_fd(),
				libc::EPOLL_CTL_ADD,
				waiter.dup().as_raw_fd(),
				&mut event,
			)
		} < 0
		{
			return Err(io::Error::last_os_error());
		}
		self.waiters.insert(token, waiter);
		Ok(())
	}

	fn unwait(&mut self, token: u64) -> Option<Waiter> {
		let waiter = self.waiters.remove(&token)?;
		// SAFETY: valid fds.
		unsafe {
			libc::epoll_ctl(
				self.epoll.as_raw_fd(),
				libc::EPOLL_CTL_DEL,
				waiter.dup().as_raw_fd(),
				std::ptr::null_mut(),
			)
		};
		if let Waiter::Poll { kh, .. } = &waiter {
			self.polled.remove(kh);
		}
		Some(waiter)
	}

	fn wake_waiters(&mut self) {
		let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
		// SAFETY: valid buffer.
		let n = unsafe { libc::epoll_wait(self.epoll.as_raw_fd(), events.as_mut_ptr(), events.len() as i32, 0) };
		for event in &events[..n.max(0) as usize] {
			let token = event.u64;
			match self.unwait(token) {
				Some(Waiter::Poll { kh, .. }) => {
					let _ = reply(&self.cuse, 0, FUSE_NOTIFY_POLL, &kh.to_ne_bytes());
				},
				Some(Waiter::Read { unique, fh, size, .. }) => {
					// Read now; if another reader was faster, wait again.
					let _ = self.read(unique, fh, size, 0);
				},
				None => {},
			}
		}
	}
}

fn errno() -> i32 {
	io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)
}

/// A `fuse_ioctl_out` with the result and the output data.
fn ioctl_reply(cuse: &OwnedFd, unique: u64, result: i32, out: &[u8]) -> io::Result<()> {
	let mut body = Vec::with_capacity(16 + out.len());
	body.extend_from_slice(&result.to_ne_bytes());
	body.extend_from_slice(&[0u8; 12]); // flags, in_iovs, out_iovs
	body.extend_from_slice(out);
	reply(cuse, unique, 0, &body)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn disconnected_broker_rejects_device_announcement() {
		let (local, peer) = std::os::unix::net::UnixStream::pair().unwrap();
		drop(peer);
		let fd = std::fs::File::open("/dev/null").unwrap().into();
		assert!(announce_device(&local, &fd).is_err());
	}

	#[test]
	fn channel_requires_a_descriptor() {
		use std::io::Write;
		let dir = std::env::temp_dir();
		let path = dir.join(uuid::Uuid::new_v4().simple().to_string());
		let peer = path.clone();
		let sender = std::thread::spawn(move || {
			let mut client = (0..100)
				.find_map(|_| {
					std::thread::sleep(Duration::from_millis(5));
					std::os::unix::net::UnixStream::connect(&peer).ok()
				})
				.unwrap();
			client.write_all(&[b'a'; 32]).unwrap();
		});
		let err = brokered_channel(&path).unwrap_err();
		sender.join().unwrap();
		assert!(!path.exists());
		assert_eq!(err.kind(), io::ErrorKind::InvalidData);
	}

	#[test]
	fn channel_preserves_an_existing_socket() {
		let path = std::env::temp_dir().join(uuid::Uuid::new_v4().simple().to_string());
		let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
		let err = brokered_channel(&path).unwrap_err();
		assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
		std::fs::remove_file(path).unwrap();
	}

	#[test]
	fn ioctl_numbers() {
		// From linux/uinput.h on x86_64.
		assert_eq!(UI_SET_PHYS, 0x4008_556c);
		assert_eq!(UI_GET_SYSNAME_64, 0x8040_552c);
		assert_eq!(ioc(IOC_WRITE, 100, 4), 0x4004_5564); // UI_SET_EVBIT
	}
}
