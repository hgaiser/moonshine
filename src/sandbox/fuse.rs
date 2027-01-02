//! FUSE in the sandbox: a `fusermount` that works there.
//!
//! A FUSE program mounts with `fusermount3` (or `fusermount`), which is setuid root. In the sandbox
//! that has no effect: bwrap sets `NO_NEW_PRIVS`. So the device helper, which can mount in the
//! sandbox, does it instead:
//!
//! 1. [`start`] binds Moonshine's own binary over the sandbox's `fusermount` programs, and forks a
//!    server that listens on [`SOCKET`] in the sandbox.
//! 2. A FUSE program starts `fusermount`, which is now [`run`]. It sends the request to the server.
//! 3. The server forks a child for it. That child joins the caller's mount namespace, opens
//!    `/dev/fuse`, mounts, and sends the fd back. `run` gives it to the FUSE program.
//!
//! The mounts exist only in the sandbox. The application gets no capabilities, so Steam and its
//! containers work as before.

use std::ffi::CString;
use std::io::{IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::parent_id;
use std::path::{Path, PathBuf};

use rustix::net::{
	AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer, SendAncillaryMessage,
	SendFlags, SocketAddrUnix, SocketFlags, SocketType,
};
use serde::{Deserialize, Serialize};

use super::device_helper::{check, cstring, join, namespace_id, openat, read_at};
use super::launcher::INIT_PATH;

/// The programs that FUSE libraries start to mount: libfuse 3 and libfuse 2.
const PROGRAMS: [&str; 2] = ["fusermount3", "fusermount"];

/// The server's socket in the sandbox.
const SOCKET: &str = "/run/.moonshine-fuse";

/// The environment variable with the fd on which the FUSE program waits for the `/dev/fuse` fd.
const COMM_FD: &str = "_FUSE_COMMFD";

/// The longest request: a path and the options.
const MAX_REQUEST: usize = 16 * 1024;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Request {
	Mount { path: PathBuf, options: String },
	Unmount { path: PathBuf, lazy: bool },
}

/// Whether the name that a process was started with is one of [`PROGRAMS`].
pub(super) fn is_fusermount(argv0: &std::ffi::OsStr) -> bool {
	Path::new(argv0)
		.file_name()
		.is_some_and(|name| PROGRAMS.iter().any(|program| name == *program))
}

// The sandbox's `fusermount`.

/// The command line of `fusermount`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Arguments {
	unmount: bool,
	lazy: bool,
	version: bool,
	options: Vec<String>,
	path: Option<String>,
}

impl Arguments {
	fn parse(args: &[String]) -> Result<Self, String> {
		let mut parsed = Self::default();
		let mut args = args.iter();
		let mut only_paths = false;
		while let Some(arg) = args.next() {
			match arg.as_str() {
				"--" if !only_paths => only_paths = true,
				flags if !only_paths && flags.len() > 1 && flags.starts_with('-') => {
					for (i, flag) in flags.char_indices().skip(1) {
						match flag {
							'u' => parsed.unmount = true,
							'z' => parsed.lazy = true,
							'V' => parsed.version = true,
							'q' => {},
							'o' => {
								let rest = &flags[i + 1..];
								let value = match rest.is_empty() {
									true => args.next().ok_or("-o needs a value")?,
									false => rest,
								};
								parsed.options.push(value.to_string());
								break;
							},
							_ => return Err(format!("unknown option {flags}")),
						}
					}
				},
				path if parsed.path.is_none() => parsed.path = Some(path.to_string()),
				extra => return Err(format!("unexpected argument {extra:?}")),
			}
		}
		Ok(parsed)
	}
}

pub(super) fn run(args: &[String]) -> i32 {
	match fusermount(args) {
		Ok(()) => 0,
		Err(e) => {
			eprintln!("fusermount (moonshine): {e}");
			1
		},
	}
}

fn fusermount(args: &[String]) -> Result<(), String> {
	let args = Arguments::parse(args)?;
	if args.version {
		println!("fusermount3 version: 3.0.0 (moonshine {})", env!("CARGO_PKG_VERSION"));
		return Ok(());
	}
	let path = std::path::absolute(args.path.ok_or("no mount point")?).map_err(|e| e.to_string())?;
	if args.unmount {
		return request(&Request::Unmount { path, lazy: args.lazy }).map(drop);
	}

	let program: RawFd = std::env::var(COMM_FD)
		.ok()
		.and_then(|fd| fd.parse().ok())
		.ok_or_else(|| format!("{COMM_FD} is not set: a FUSE program must start this"))?;
	// SAFETY: the FUSE program passed this fd, and it stays open until this process exits.
	let program = unsafe { BorrowedFd::borrow_raw(program) };
	let options = args.options.join(",");
	let auto_unmount = split_options(&options).iter().any(|option| option == "auto_unmount");
	let fuse = request(&Request::Mount {
		path: path.clone(),
		options,
	})?
	.ok_or("the server sent no fd")?;
	if let Err(e) = send(program, b"\0", Some(fuse.as_fd())) {
		let _ = request(&Request::Unmount { path, lazy: true });
		return Err(format!("send the fd: {e}"));
	}
	drop(fuse);

	if auto_unmount {
		// The FUSE program does not wait for this process, and keeps its end of the socket open. Its
		// end of file means that the program is gone. Ctrl+C must not stop this process before that.
		let _ = rustix::process::setsid();
		while matches!(
			rustix::io::read(program, &mut [0u8; 16]),
			Ok(1..) | Err(rustix::io::Errno::INTR)
		) {}
		// The program can also have unmounted it itself.
		let _ = request(&Request::Unmount { path, lazy: true });
	}
	Ok(())
}

/// Send a request to the server. Returns the fd in its reply.
fn request(request: &Request) -> Result<Option<OwnedFd>, String> {
	let socket = socket().map_err(|e| e.to_string())?;
	let address = SocketAddrUnix::new(SOCKET).map_err(|e| e.to_string())?;
	rustix::net::connect(&socket, &address).map_err(|e| format!("connect to Moonshine: {e}"))?;
	let message = serde_json::to_vec(request).map_err(|e| e.to_string())?;
	if message.len() > MAX_REQUEST {
		return Err("the options are too long".into());
	}
	send(socket.as_fd(), &message, None).map_err(|e| e.to_string())?;

	let mut buffer = [0u8; 1024];
	let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
	let mut ancillary = RecvAncillaryBuffer::new(&mut space);
	let received = rustix::net::recvmsg(
		&socket,
		&mut [IoSliceMut::new(&mut buffer)],
		&mut ancillary,
		RecvFlags::CMSG_CLOEXEC,
	)
	.map_err(|e| e.to_string())?;
	match &buffer[..received.bytes] {
		b"ok" => Ok(ancillary.drain().find_map(|message| match message {
			RecvAncillaryMessage::ScmRights(mut fds) => fds.next(),
			_ => None,
		})),
		b"" => Err("Moonshine's helper closed the connection".into()),
		error => Err(String::from_utf8_lossy(error).into_owned()),
	}
}

fn socket() -> rustix::io::Result<OwnedFd> {
	rustix::net::socket_with(AddressFamily::UNIX, SocketType::SEQPACKET, SocketFlags::CLOEXEC, None)
}

fn send(socket: BorrowedFd<'_>, message: &[u8], fd: Option<BorrowedFd<'_>>) -> rustix::io::Result<()> {
	let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
	let mut ancillary = SendAncillaryBuffer::new(&mut space);
	if let Some(fd) = &fd {
		ancillary.push(SendAncillaryMessage::ScmRights(std::slice::from_ref(fd)));
	}
	rustix::net::sendmsg(socket, &[IoSlice::new(message)], &mut ancillary, SendFlags::NOSIGNAL).map(drop)
}

// The server.

/// Put Moonshine's `fusermount` in the sandbox, and start the server. The device helper calls this
/// after it entered the sandbox. `programs` are the host's (see [`installed`]).
pub(super) fn start(programs: &[PathBuf], host_proc: &OwnedFd) -> Result<(), String> {
	if programs.is_empty() {
		return Ok(());
	}
	let listener = socket().map_err(|e| e.to_string())?;
	let address = SocketAddrUnix::new(SOCKET).map_err(|e| e.to_string())?;
	rustix::net::bind(&listener, &address).map_err(|e| format!("bind {SOCKET}: {e}"))?;
	rustix::net::listen(&listener, 16).map_err(|e| e.to_string())?;

	let parent = std::process::id() as i32;
	// SAFETY: the device helper is single-threaded, so the child can run normal code after fork.
	match unsafe { libc::fork() } {
		-1 => return Err(format!("fork: {}", std::io::Error::last_os_error())),
		0 => {
			// SAFETY: plain syscalls. The server ends with the device helper, also when that one is
			// gone already. The kernel reaps the server's own children.
			unsafe {
				libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
				libc::signal(libc::SIGCHLD, libc::SIG_IGN);
				libc::close(super::device_helper::SOCKET_FD);
			}
			if parent_id() as i32 == parent {
				serve(&listener, host_proc);
			}
			// SAFETY: exit the child without running the parent's destructors.
			unsafe { libc::_exit(0) };
		},
		_ => {},
	}

	let source = cstring(INIT_PATH)?;
	for program in programs {
		let target = cstring(&program.to_string_lossy())?;
		// SAFETY: valid paths.
		check(unsafe {
			libc::mount(
				source.as_ptr(),
				target.as_ptr(),
				std::ptr::null(),
				libc::MS_BIND,
				std::ptr::null(),
			)
		})
		.map_err(|e| format!("replace {}: {e}", program.display()))?;
	}
	Ok(())
}

/// The host's `fusermount` programs.
pub(super) fn installed() -> Vec<PathBuf> {
	PROGRAMS
		.iter()
		.filter_map(|program| which::which(program).ok())
		.collect()
}

fn serve(listener: &OwnedFd, host_proc: &OwnedFd) {
	loop {
		let connection = match rustix::net::accept_with(listener, SocketFlags::CLOEXEC) {
			Ok(connection) => connection,
			Err(rustix::io::Errno::INTR | rustix::io::Errno::CONNABORTED) => continue,
			Err(e) => {
				eprintln!("moonshine sandbox-fuse: accept: {e}");
				return;
			},
		};
		// A child for each request: it can enter another namespace, and an unmount can block.
		// SAFETY: single-threaded, see `start`.
		if unsafe { libc::fork() } == 0 {
			let (message, fd) = match answer(&connection, host_proc) {
				Ok(fd) => ("ok".to_string(), fd),
				Err(e) => (e, None),
			};
			let _ = send(connection.as_fd(), message.as_bytes(), fd.as_ref().map(AsFd::as_fd));
			// SAFETY: exit the child without running the parent's destructors.
			unsafe { libc::_exit(0) };
		}
	}
}

fn answer(connection: &OwnedFd, host_proc: &OwnedFd) -> Result<Option<OwnedFd>, String> {
	let mut buffer = vec![0u8; MAX_REQUEST];
	let (n, _) = rustix::net::recv(connection, buffer.as_mut_slice(), RecvFlags::empty()).map_err(|e| e.to_string())?;
	let request: Request = serde_json::from_slice(&buffer[..n]).map_err(|e| format!("bad request: {e}"))?;

	// The mount must appear where the caller is, which can be a sandbox in this one.
	let caller = rustix::net::sockopt::socket_peercred(connection)
		.map_err(|e| e.to_string())?
		.pid
		.as_raw_nonzero()
		.get();
	if namespace_id(host_proc, &caller.to_string()) != namespace_id(host_proc, "self") {
		openat(host_proc, &format!("{caller}/ns/mnt"), libc::O_RDONLY)
			.and_then(|namespace| join(&namespace))
			.map_err(|e| format!("enter the caller's namespace: {e}"))?;
	}
	match request {
		Request::Mount { path, options } => mount(&path, &options).map(Some),
		Request::Unmount { path, lazy } => unmount(host_proc, &path, lazy).map(|()| None),
	}
}

fn mount(path: &Path, options: &str) -> Result<OwnedFd, String> {
	let at = |e: std::io::Error| format!("mount on {}: {e}", path.display());
	let root_mode = std::fs::metadata(path).map_err(at)?.mode() & libc::S_IFMT;
	let options = MountOptions::parse(options)?;
	// Opened here, and not by the caller: the kernel wants the fd and the mount from one user namespace.
	// SAFETY: a valid path, and a new fd.
	let fuse = unsafe { libc::open(c"/dev/fuse".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
	check(fuse).map_err(|e| format!("open /dev/fuse: {e}"))?;
	// SAFETY: a new fd.
	let fuse = unsafe { OwnedFd::from_raw_fd(fuse) };
	let mut data = format!(
		"fd={},rootmode={root_mode:o},user_id={},group_id={}",
		fuse.as_raw_fd(),
		rustix::process::getuid().as_raw(),
		rustix::process::getgid().as_raw(),
	);
	for option in &options.kernel {
		data.push(',');
		data.push_str(option);
	}
	let (source, kind) = (cstring(&options.source)?, cstring(&options.kind)?);
	let (target, data) = (cstring_path(path)?, cstring(&data)?);
	// SAFETY: valid NUL-terminated strings.
	check(unsafe {
		libc::mount(
			source.as_ptr(),
			target.as_ptr(),
			kind.as_ptr(),
			options.flags,
			data.as_ptr().cast(),
		)
	})
	.map_err(at)?;
	Ok(fuse)
}

/// Unmount a FUSE mount. Nothing else: the application must not uncover what the sandbox hides.
fn unmount(host_proc: &OwnedFd, path: &Path, lazy: bool) -> Result<(), String> {
	let at = |e: std::io::Error| format!("unmount {}: {e}", path.display());
	let mounts = read_at(host_proc, "self/mountinfo").map_err(at)?;
	if !is_fuse_mount(&mounts, path) {
		return Err(format!("{} is not a FUSE mount", path.display()));
	}
	let target = cstring_path(path)?;
	let flags = libc::UMOUNT_NOFOLLOW | if lazy { libc::MNT_DETACH } else { 0 };
	// SAFETY: valid path.
	check(unsafe { libc::umount2(target.as_ptr(), flags) }).map_err(at)
}

/// Whether the topmost mount on `path` is a FUSE file system, by the text of `/proc/<pid>/mountinfo`.
fn is_fuse_mount(mountinfo: &str, path: &Path) -> bool {
	// The kernel writes these characters as octal numbers.
	let path = path
		.to_string_lossy()
		.replace('\\', "\\134")
		.replace(' ', "\\040")
		.replace('\t', "\\011")
		.replace('\n', "\\012");
	mountinfo
		.lines()
		.rfind(|line| line.split(' ').nth(4) == Some(&path))
		.and_then(|line| line.split_once(" - "))
		.and_then(|(_, rest)| rest.split(' ').next())
		.is_some_and(|kind| kind == "fuse" || kind.starts_with("fuse."))
}

fn cstring_path(path: &Path) -> Result<CString, String> {
	use std::os::unix::ffi::OsStrExt;
	CString::new(path.as_os_str().as_bytes()).map_err(|_| format!("{path:?} contains a NUL byte"))
}

/// The `-o` options of `fusermount`, for `mount(2)`.
#[derive(Debug, PartialEq, Eq)]
struct MountOptions {
	source: String,
	kind: String,
	flags: libc::c_ulong,
	/// The options that the kernel's FUSE parses.
	kernel: Vec<String>,
}

impl MountOptions {
	fn parse(options: &str) -> Result<Self, String> {
		let (mut name, mut subtype) = (None, None);
		let mut flags = libc::MS_NOSUID | libc::MS_NODEV;
		let mut kernel = Vec::new();
		for option in split_options(options) {
			let (key, value) = option.split_once('=').unwrap_or((&option, ""));
			match key {
				"fsname" => name = Some(value.to_string()),
				"subtype" => subtype = Some(value.to_string()),
				"ro" => flags |= libc::MS_RDONLY,
				"noexec" => flags |= libc::MS_NOEXEC,
				"sync" => flags |= libc::MS_SYNCHRONOUS,
				"dirsync" => flags |= libc::MS_DIRSYNC,
				"noatime" => flags |= libc::MS_NOATIME,
				"nodiratime" => flags |= libc::MS_NODIRATIME,
				"allow_other" | "default_permissions" | "max_read" if !option.contains(',') => kernel.push(option),
				// The defaults, options that only root can change, and `auto_unmount` (see `fusermount`).
				"" | "rw" | "exec" | "async" | "atime" | "diratime" | "suid" | "nosuid" | "dev" | "nodev"
				| "nonempty" | "auto_unmount" => {},
				_ => return Err(format!("unknown mount option {option:?}")),
			}
		}
		Ok(Self {
			source: name.or_else(|| subtype.clone()).unwrap_or_else(|| "/dev/fuse".into()),
			kind: subtype.map_or_else(|| "fuse".into(), |subtype| format!("fuse.{subtype}")),
			flags,
			kernel,
		})
	}
}

/// Split options at their commas. A backslash keeps the next character, such as a comma in a name.
fn split_options(options: &str) -> Vec<String> {
	let mut split = vec![String::new()];
	let mut characters = options.chars();
	while let Some(character) = characters.next() {
		match character {
			',' => split.push(String::new()),
			'\\' => split.last_mut().unwrap().extend(characters.next()),
			_ => split.last_mut().unwrap().push(character),
		}
	}
	split
}

#[cfg(test)]
mod tests {
	use super::*;

	fn arguments(line: &str) -> Result<Arguments, String> {
		Arguments::parse(&line.split(' ').map(str::to_string).collect::<Vec<_>>())
	}

	#[test]
	fn command_lines_of_fuse_libraries_are_parsed() {
		// libfuse, and go-fuse with the options last.
		for line in ["-o ro,fsname=a -- /mnt", "/mnt -oro,fsname=a"] {
			let parsed = arguments(line).unwrap();
			assert_eq!(parsed.options, ["ro,fsname=a"]);
			assert_eq!(parsed.path.as_deref(), Some("/mnt"));
			assert!(!parsed.unmount);
		}
		let parsed = arguments("-u -q -z -- /mnt").unwrap();
		assert!(parsed.unmount && parsed.lazy);
		assert_eq!(arguments("-uz /mnt"), arguments("-u -z /mnt"));
		assert!(arguments("-o").is_err());
		assert!(arguments("-x /mnt").is_err());
		assert!(arguments("/a /b").is_err());
	}

	#[test]
	fn mount_options_are_split_for_the_kernel() {
		let parsed = MountOptions::parse("ro,nosuid,subtype=sshfs,fsname=a\\,b,max_read=65536,auto_unmount").unwrap();
		assert_eq!(parsed.source, "a,b");
		assert_eq!(parsed.kind, "fuse.sshfs");
		assert_eq!(parsed.flags, libc::MS_NOSUID | libc::MS_NODEV | libc::MS_RDONLY);
		assert_eq!(parsed.kernel, ["max_read=65536"]);
		assert_eq!(MountOptions::parse("").unwrap().kind, "fuse");
		// The mount's own options cannot be replaced.
		assert!(MountOptions::parse("user_id=0").is_err());
		assert!(MountOptions::parse("fd=3").is_err());
		assert!(MountOptions::parse("max_read=1\\,user_id=0").is_err());
	}

	#[test]
	fn only_fuse_mounts_are_recognized() {
		let mounts = "\
1 0 0:1 / / rw - ext4 /dev/sda rw
2 1 0:2 / /mnt/a\\040b rw - fuse.sshfs host: rw
3 1 0:3 / /secret rw - fuse x rw
4 3 0:4 / /secret rw - tmpfs tmpfs rw
";
		assert!(is_fuse_mount(mounts, Path::new("/mnt/a b")));
		// A tmpfs of the `hide` setting covers it.
		assert!(!is_fuse_mount(mounts, Path::new("/secret")));
		assert!(!is_fuse_mount(mounts, Path::new("/")));
		assert!(!is_fuse_mount(mounts, Path::new("/mnt")));
	}
}
