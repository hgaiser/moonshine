//! The kernel's USB/IP driver for virtual host controllers (`vhci_hcd`): it makes the USB device
//! at the other end of a socket look as if it was plugged into this computer.
//!
//! The driver has files in sysfs: `status` lists its ports, a line written to `attach` gives a port
//! a socket, and a port written to `detach` empties it.

use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::{Path, PathBuf};

/// The first of the driver's controllers, which has the files.
pub const CONTROLLER: &str = "/sys/devices/platform/vhci_hcd.0";

/// The state of a port that has no device, in `status`.
const FREE: u32 = 4;

/// USB/IP's number for USB 3 speed. From there on, a device needs a port of a USB 3 hub.
const SUPER_SPEED: u32 = 5;

/// A device, as its server describes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Device {
	/// Bus and device number at the server, which names it in every command.
	pub devid: u32,
	/// USB/IP's number for the speed.
	pub speed: u32,
}

/// One of the driver's ports.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Port {
	/// Whether it takes USB 3 devices.
	fast: bool,
	number: u32,
	state: u32,
}

#[derive(Clone, Debug)]
pub struct Vhci {
	controller: PathBuf,
}

impl Vhci {
	pub fn new(controller: impl Into<PathBuf>) -> Self {
		Self {
			controller: controller.into(),
		}
	}

	/// Whether the driver is there, and this process may use it.
	pub fn available(&self) -> bool {
		["attach", "detach"].iter().all(|file| {
			std::fs::OpenOptions::new()
				.write(true)
				.open(self.controller.join(file))
				.is_ok()
		})
	}

	/// Gives a free port the device at the other end of `socket`, a stream socket, which the kernel
	/// then has. `before` gets the sysfs path that the device will have, before it appears.
	pub fn attach(&self, socket: BorrowedFd, device: Device, mut before: impl FnMut(&Path)) -> Result<u32> {
		let ports = self.ports()?;
		// Each controller has as many ports of one kind as of the other, the slow ones first.
		let per_hub = ports.iter().take_while(|port| !port.fast).count().max(1) as u32;
		let mut last = Error::new(ErrorKind::StorageFull, "all ports have a device");
		for port in ports
			.iter()
			.filter(|port| port.state == FREE && port.fast == (device.speed >= SUPER_SPEED))
		{
			if let Some(path) = self.device_path(port, per_hub) {
				before(&path);
			}
			let line = format!(
				"{} {} {} {}",
				port.number,
				socket.as_raw_fd(),
				device.devid,
				device.speed
			);
			match std::fs::write(self.controller.join("attach"), line) {
				Ok(()) => return Ok(port.number),
				// Another program took the port.
				Err(e) if e.kind() == ErrorKind::ResourceBusy => last = e,
				Err(e) => return Err(e),
			}
		}
		Err(last)
	}

	pub fn detach(&self, port: u32) -> Result<()> {
		std::fs::write(self.controller.join("detach"), port.to_string())
	}

	/// The ports of all controllers: `status`, then `status.1` and so on.
	fn ports(&self) -> Result<Vec<Port>> {
		let mut ports = parse_status(&std::fs::read_to_string(self.controller.join("status"))?);
		for controller in 1.. {
			match std::fs::read_to_string(self.controller.join(format!("status.{controller}"))) {
				Ok(status) => ports.extend(parse_status(&status)),
				Err(_) => break,
			}
		}
		Ok(ports)
	}

	/// Where a device on `port` appears in sysfs: port 1 of root hub 5 is `usb5/5-1`.
	fn device_path(&self, port: &Port, per_hub: u32) -> Option<PathBuf> {
		let controller = port.number / (2 * per_hub);
		let folder = self.controller.with_file_name(format!("vhci_hcd.{controller}"));
		let hub = std::fs::read_dir(&folder).ok()?.flatten().find(|entry| {
			// The folder also has other files, such as `usbip_debug`.
			let speed = std::fs::read_to_string(entry.path().join("speed")).ok();
			let speed = speed.and_then(|speed| speed.trim().parse::<u32>().ok());
			speed.is_some_and(|speed| (speed >= 5000) == port.fast)
		})?;
		let bus = hub.file_name().to_string_lossy().strip_prefix("usb")?.to_string();
		Some(hub.path().join(format!("{bus}-{}", port.number % per_hub + 1)))
	}
}

/// The lines of `status`: the hub (`hs`, `ss`), the port, its state, then the device on it.
fn parse_status(status: &str) -> Vec<Port> {
	status
		.lines()
		.filter_map(|line| {
			let mut fields = line.split_whitespace();
			let fast = match fields.next()? {
				"hs" => false,
				"ss" => true,
				_ => return None,
			};
			Some(Port {
				fast,
				number: fields.next()?.parse().ok()?,
				state: fields.next()?.parse().ok()?,
			})
		})
		.collect()
}

#[cfg(test)]
pub(super) mod tests {
	use std::os::fd::AsFd;

	use super::*;

	/// A folder that looks like the driver's, with two ports of each kind.
	pub fn driver(states: [u32; 4]) -> (tempfile::TempDir, Vhci) {
		let dir = tempfile::tempdir().unwrap();
		let controller = dir.path().join("vhci_hcd.0");
		for (hub, speed) in [("usb5", "480"), ("usb6", "5000")] {
			std::fs::create_dir_all(controller.join(hub)).unwrap();
			std::fs::write(controller.join(hub).join("speed"), format!("{speed}\n")).unwrap();
		}
		let mut status = "hub port sta spd dev      sockfd local_busid\n".to_string();
		for (port, state) in states.iter().enumerate() {
			let hub = if port < 2 { "hs" } else { "ss" };
			status += &format!("{hub}  {port:04} {state:03} 000 00000000 000000 0-0\n");
		}
		std::fs::write(controller.join("status"), status).unwrap();
		std::fs::write(controller.join("attach"), "").unwrap();
		std::fs::write(controller.join("detach"), "").unwrap();
		std::fs::write(controller.join("usbip_debug"), "").unwrap();
		(dir, Vhci::new(controller))
	}

	#[test]
	fn a_device_gets_a_free_port_of_its_kind() {
		let (dir, vhci) = driver([6, 4, 4, 4]);
		assert!(vhci.available());
		let (socket, _other) = std::os::unix::net::UnixStream::pair().unwrap();
		for (speed, port, path) in [(3, 1, "usb5/5-2"), (5, 2, "usb6/6-1")] {
			let mut appears = PathBuf::new();
			let device = Device { devid: 0x10002, speed };
			let got = vhci.attach(socket.as_fd(), device, |path| appears = path.to_path_buf());
			assert_eq!(got.unwrap(), port);
			assert_eq!(appears, dir.path().join("vhci_hcd.0").join(path));
			let line = std::fs::read_to_string(dir.path().join("vhci_hcd.0/attach")).unwrap();
			assert_eq!(line, format!("{port} {} 65538 {speed}", socket.as_raw_fd()));
		}
	}

	#[test]
	fn no_free_port_and_no_driver() {
		let (_dir, vhci) = driver([6, 6, 4, 4]);
		let (socket, _other) = std::os::unix::net::UnixStream::pair().unwrap();
		assert!(
			vhci.attach(socket.as_fd(), Device { devid: 1, speed: 2 }, |_| {})
				.is_err()
		);
		assert!(!Vhci::new("/nonexistent/vhci_hcd.0").available());
	}
}
