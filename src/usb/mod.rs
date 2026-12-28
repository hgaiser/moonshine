//! USB forwarding: a device plugged into the client appears on this computer.
//!
//! The client asks for it on the control stream (`message`). The answer holds a token, with which
//! the client opens a tunnel on the web server (`TUNNEL_ROUTE`). From then on, the bytes are the
//! USB/IP protocol, with the client as its server. The host asks for the device, gives the kernel's
//! driver (`vhci`) one end of a socket pair, and copies between the other end and the tunnel.
//!
//! The device belongs to the whole computer. The sandbox gets its nodes too (`belongs_to`).

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use self::message::{MESSAGE, Reason, Request, State, TOKEN_BYTES};
use self::vhci::{Device, Vhci};
use crate::session::stream::control::FeedbackCommand;

pub(crate) mod message;
pub(crate) mod vhci;

/// The tunnel's path under the native API's prefix.
pub(crate) const TUNNEL_ROUTE: &str = "usb/tunnel";
/// The protocol that the tunnel's connection changes to.
pub(crate) const UPGRADE: &str = "rubylight-usbip/1";
/// The header with the token, in hexadecimal.
pub(crate) const TOKEN_HEADER: &str = "x-rubylight-usb-token";

/// How long the client has to open the tunnel, and to answer the first request on it.
const TUNNEL_TIMEOUT: Duration = Duration::from_secs(30);
const IMPORT_TIMEOUT: Duration = Duration::from_secs(10);

/// USB forwarding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UsbConfig {
	/// Let the client that plays attach its USB devices to this computer.
	///
	/// This needs the kernel module `vhci-hcd`, and write access to its files. The udev rules of
	/// Moonshine give the `moonshine` group that access. To load the module at each start of the
	/// computer, write `vhci-hcd` to `/etc/modules-load.d/vhci-hcd.conf`.
	///
	/// An attached device can be a keyboard or a disk, and all programs of this computer see it. Turn
	/// this on only if you trust your paired devices. A device needs all input permissions to use it.
	pub enabled: bool,

	/// The most devices at one time.
	pub max_devices: usize,
}

impl Default for UsbConfig {
	fn default() -> Self {
		Self {
			enabled: false,
			max_devices: 4,
		}
	}
}

/// The devices attached to the computer, or about to be.
pub struct UsbHost {
	config: UsbConfig,
	vhci: Vhci,
	devices: Mutex<Vec<Forwarded>>,
}

/// The messages to one connection of the client.
struct Line {
	answers: mpsc::Sender<FeedbackCommand>,
	/// Another connection took over. Its client counts its devices from 1 again, so it must not
	/// hear of the ones before.
	over: AtomicBool,
}

impl Line {
	fn new(answers: mpsc::Sender<FeedbackCommand>) -> Arc<Self> {
		Arc::new(Self {
			answers,
			over: AtomicBool::new(false),
		})
	}

	fn answer(&self, body: Vec<u8>) {
		if self.over.load(Ordering::Acquire) {
			return;
		}
		let answer = FeedbackCommand::Extension { kind: MESSAGE, body };
		if self.answers.try_send(answer).is_err() {
			tracing::debug!("Failed to tell the client about a USB device.");
		}
	}
}

struct Forwarded {
	/// The connection the device belongs to, and the client's number for it.
	line: Arc<Line>,
	id: u32,
	tag: String,
	vendor: u16,
	product: u16,
	busid: String,
	name: String,
	/// Until the client opens the tunnel.
	token: Option<[u8; TOKEN_BYTES]>,
	/// Ends the device, with the reason. The tunnel's task holds the other end.
	stop: Option<oneshot::Sender<Reason>>,
	stopped: Option<oneshot::Receiver<Reason>>,
}

impl UsbHost {
	pub fn new(config: UsbConfig) -> Arc<Self> {
		let host = Self::with_driver(config, Vhci::new(vhci::CONTROLLER));
		if host.config.enabled && !host.vhci.available() {
			tracing::warn!(
				"USB forwarding is on, but Moonshine cannot use the kernel's USB/IP driver. Load the module with `sudo modprobe vhci-hcd`, and check that the udev rules of Moonshine are installed and that its user is in the `moonshine` group."
			);
		}
		host
	}

	fn with_driver(config: UsbConfig, vhci: Vhci) -> Arc<Self> {
		Arc::new(Self {
			config,
			vhci,
			devices: Mutex::default(),
		})
	}

	/// Whether clients can attach devices now.
	pub fn offered(&self) -> bool {
		self.config.enabled && self.vhci.available()
	}

	/// The USB devices of a new stream. `tag` is the tag of the session's devices, `answers` takes
	/// the messages to the client.
	pub(crate) fn stream(self: &Arc<Self>, tag: &str, answers: mpsc::Sender<FeedbackCommand>) -> UsbStream {
		UsbStream {
			host: self.clone(),
			line: Line::new(answers),
			tag: tag.to_string(),
		}
	}

	fn devices(&self) -> MutexGuard<'_, Vec<Forwarded>> {
		self.devices.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The device whose tunnel `token` opens. A token works once.
	pub(crate) fn open(self: &Arc<Self>, token: &str) -> Option<Tunnel> {
		let token: [u8; TOKEN_BYTES] = hex::decode(token).ok()?.try_into().ok()?;
		let mut devices = self.devices();
		let device = devices.iter_mut().find(|device| device.token == Some(token))?;
		device.token = None;
		Some(Tunnel {
			host: self.clone(),
			line: device.line.clone(),
			id: device.id,
			tag: device.tag.clone(),
			vendor: device.vendor,
			product: device.product,
			busid: device.busid.clone(),
			name: device.name.clone(),
			stopped: device.stopped.take()?,
		})
	}

	fn remove(&self, line: &Arc<Line>, id: u32) -> Option<Forwarded> {
		let mut devices = self.devices();
		let index = devices
			.iter()
			.position(|device| Arc::ptr_eq(&device.line, line) && device.id == id)?;
		Some(devices.swap_remove(index))
	}
}

/// The USB devices of one stream. They go when this drops.
pub(crate) struct UsbStream {
	host: Arc<UsbHost>,
	line: Arc<Line>,
	tag: String,
}

impl UsbStream {
	/// The client connected again: its devices from before go, and it does not hear of them.
	pub fn reconnected(&mut self) {
		self.line.over.store(true, Ordering::Release);
		self.end();
		self.line = Line::new(self.line.answers.clone());
	}

	/// Handles the client's message. `allowed`: the client may attach devices.
	pub fn message(&self, body: &[u8], allowed: bool) {
		match Request::parse(body) {
			Some(Request::Attach {
				id,
				vendor,
				product,
				busid,
				name,
			}) => {
				let refused = if !self.host.config.enabled {
					Some(Reason::Disabled)
				} else if !allowed {
					Some(Reason::Permission)
				} else if !self.host.vhci.available() {
					Some(Reason::Driver)
				} else {
					self.expect(id, (vendor, product), busid, &name)
				};
				if let Some(reason) = refused {
					tracing::info!("Refused the client's USB device {name:?}: {reason:?}.");
					self.line.answer(message::status(id, State::Refused, reason));
				}
			},
			Some(Request::Detach { id }) => {
				if let Some(device) = self.host.remove(&self.line, id) {
					device.end(Reason::None);
				}
			},
			None => tracing::debug!("Dropping a malformed message about a USB device."),
		}
	}

	/// Waits for the tunnel of a device, unless there is a reason against it.
	fn expect(&self, id: u32, (vendor, product): (u16, u16), busid: String, name: &str) -> Option<Reason> {
		let mut token = [0; TOKEN_BYTES];
		SystemRandom::new()
			.fill(&mut token)
			.expect("the system random source works");
		let (stop, stopped) = oneshot::channel();
		{
			let mut devices = self.host.devices();
			let known = |device: &Forwarded| Arc::ptr_eq(&device.line, &self.line) && device.id == id;
			if devices.len() >= self.host.config.max_devices || devices.iter().any(known) {
				return Some(Reason::Limit);
			}
			devices.push(Forwarded {
				line: self.line.clone(),
				id,
				tag: self.tag.clone(),
				vendor,
				product,
				busid,
				name: name.to_string(),
				token: Some(token),
				stop: Some(stop),
				stopped: Some(stopped),
			});
		}
		self.line.answer(message::tunnel_ready(id, &token));
		let (host, line) = (self.host.clone(), self.line.clone());
		tokio::spawn(async move {
			tokio::time::sleep(TUNNEL_TIMEOUT).await;
			let mut devices = host.devices();
			let late = |device: &Forwarded| device.token == Some(token) && Arc::ptr_eq(&device.line, &line);
			if let Some(index) = devices.iter().position(late) {
				let device = devices.swap_remove(index);
				device
					.line
					.answer(message::status(id, State::Failed, Reason::TunnelTimeout));
			}
		});
		None
	}
}

impl Drop for UsbStream {
	fn drop(&mut self) {
		self.end();
	}
}

impl UsbStream {
	fn end(&self) {
		let mut devices = self.host.devices();
		let ended: Vec<_> = devices
			.extract_if(.., |device| Arc::ptr_eq(&device.line, &self.line))
			.collect();
		drop(devices);
		for device in ended {
			device.end(Reason::SessionEnd);
		}
	}
}

impl Forwarded {
	/// Ends the device: its tunnel's task, or the wait for the tunnel.
	fn end(mut self, reason: Reason) {
		let running = self.stopped.is_none();
		match self.stop.take() {
			Some(stop) if running => {
				let _ = stop.send(reason);
			},
			_ => self.line.answer(message::status(self.id, State::Detached, reason)),
		}
	}
}

/// A device whose tunnel the client opens.
pub(crate) struct Tunnel {
	host: Arc<UsbHost>,
	line: Arc<Line>,
	id: u32,
	tag: String,
	vendor: u16,
	product: u16,
	busid: String,
	name: String,
	stopped: oneshot::Receiver<Reason>,
}

impl Tunnel {
	/// The tunnel did not open.
	pub fn failed(self) {
		self.finish(State::Failed, Reason::DeviceError);
	}

	/// Attaches the device, and carries its bytes until the client or the stream ends it.
	pub async fn run(mut self, mut tunnel: impl AsyncRead + AsyncWrite + Unpin) {
		let import = import(&mut tunnel, &self.busid, (self.vendor, self.product));
		let device = match tokio::time::timeout(IMPORT_TIMEOUT, import).await {
			Ok(Ok(device)) => device,
			Ok(Err(e)) => {
				tracing::warn!("The client's USB device {:?} did not come: {e}", self.name);
				return self.failed();
			},
			Err(_) => {
				tracing::warn!("The client's USB device {:?} did not answer.", self.name);
				return self.failed();
			},
		};
		// Holds the device's nodes for the sandbox.
		let mut nodes = None;
		let attached = std::os::unix::net::UnixStream::pair().and_then(|(ours, kernels)| {
			ours.set_nonblocking(true)?;
			let ours = tokio::net::UnixStream::from_std(ours)?;
			let port = self
				.host
				.vhci
				.attach(std::os::fd::AsFd::as_fd(&kernels), device, |path| {
					nodes = Some(Nodes::new(&self.tag, path))
				})?;
			Ok((ours, port))
		});
		let (mut socket, port) = match attached {
			Ok(attached) => attached,
			Err(e) => {
				tracing::warn!("Failed to attach the client's USB device {:?}: {e}", self.name);
				return self.finish(State::Failed, Reason::Driver);
			},
		};
		tracing::info!("The client's USB device {:?} is attached (port {port}).", self.name);
		self.line
			.answer(message::status(self.id, State::Attached, Reason::None));

		let reason = tokio::select! {
			reason = &mut self.stopped => reason.unwrap_or(Reason::SessionEnd),
			result = tokio::io::copy_bidirectional(&mut tunnel, &mut socket) => {
				tracing::debug!("The tunnel of a USB device ended: {result:?}");
				Reason::DeviceError
			},
		};
		// The driver also lets go when its socket closes; then this has nothing to do.
		if let Err(e) = self.host.vhci.detach(port) {
			tracing::debug!("Failed to detach USB port {port}: {e}");
		}
		drop((socket, nodes));
		tracing::info!("The client's USB device {:?} is detached ({reason:?}).", self.name);
		self.finish(State::Detached, reason);
	}

	fn finish(self, state: State, reason: Reason) {
		self.host.remove(&self.line, self.id);
		self.line.answer(message::status(self.id, state, reason));
	}
}

/// USB/IP's version 1.1.1, and its request and reply for a device.
const USBIP_VERSION: u16 = 0x0111;
const IMPORT_REQUEST: u16 = 0x8003;
const IMPORT_REPLY: u16 = 0x0003;
/// The server's description of the device: its path and name, then its numbers.
const DEVICE_BYTES: usize = 312;
const DEVICE_NUMBERS: usize = 256 + 32;

/// Asks the USB/IP server at the other end of `tunnel` for the device `busid`.
async fn import(
	tunnel: &mut (impl AsyncRead + AsyncWrite + Unpin),
	busid: &str,
	expected: (u16, u16),
) -> std::io::Result<Device> {
	let mut request = Vec::with_capacity(40);
	request.extend(USBIP_VERSION.to_be_bytes());
	request.extend(IMPORT_REQUEST.to_be_bytes());
	request.extend([0; 4]);
	request.extend(busid.as_bytes());
	request.resize(40, 0);
	tunnel.write_all(&request).await?;
	tunnel.flush().await?;

	let _version = tunnel.read_u16().await?;
	let code = tunnel.read_u16().await?;
	let status = tunnel.read_u32().await?;
	if code != IMPORT_REPLY || status != 0 {
		return Err(std::io::Error::other(format!("reply {code:#06x} with status {status}")));
	}
	let mut description = [0; DEVICE_BYTES];
	tunnel.read_exact(&mut description).await?;
	let mut numbers = &description[DEVICE_NUMBERS..];
	let (bus, number, speed) = (
		numbers.read_u32().await?,
		numbers.read_u32().await?,
		numbers.read_u32().await?,
	);
	let ids = (numbers.read_u16().await?, numbers.read_u16().await?);
	if ids != expected || !(1..=6).contains(&speed) || bus > 0xFFFF || number > 0xFFFF {
		return Err(std::io::Error::other("the device is not the one that the client named"));
	}
	Ok(Device {
		devid: bus << 16 | number,
		speed,
	})
}

/// The answer to a guest's request: only the owner attaches devices.
pub(crate) fn guest_answer(body: &[u8]) -> Option<Vec<u8>> {
	match Request::parse(body)? {
		Request::Attach { id, .. } => Some(message::status(id, State::Refused, Reason::Permission)),
		Request::Detach { .. } => None,
	}
}

/// Where the attached devices are in sysfs, by the tag of their session.
static NODES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Whether the device at `devpath` (as udev has it, without `/sys`) came with a USB device of the
/// session with `tag`.
pub(crate) fn belongs_to(devpath: &str, tag: &str) -> bool {
	let nodes = NODES.lock().unwrap_or_else(PoisonError::into_inner);
	nodes.iter().any(|(owner, path)| {
		owner == tag
			&& devpath
				.strip_prefix(path.as_str())
				.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
	})
}

/// The place of an attached device in sysfs, while it is attached.
pub(crate) struct Nodes(String, String);

impl Nodes {
	pub(crate) fn new(tag: &str, path: &Path) -> Self {
		let path = path.display().to_string();
		let path = path.strip_prefix("/sys").unwrap_or(&path).to_string();
		let entry = (tag.to_string(), path);
		NODES.lock().unwrap_or_else(PoisonError::into_inner).push(entry.clone());
		Self(entry.0, entry.1)
	}
}

impl Drop for Nodes {
	fn drop(&mut self) {
		let mut nodes = NODES.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(index) = nodes.iter().position(|(tag, path)| *tag == self.0 && *path == self.1) {
			nodes.swap_remove(index);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn nodes_belong_to_the_session_while_registered() {
		let device = "/devices/platform/vhci_hcd.0/usb903/903-1";
		let node = format!("{device}/903-1:1.3/0003:054C:0CE6.0001/hidraw/hidraw0");
		let nodes = Nodes::new("moonshine/nodes-test/", Path::new(&format!("/sys{device}")));
		assert!(belongs_to(&node, "moonshine/nodes-test/"));
		assert!(!belongs_to(&node, "moonshine/other/"));
		assert!(!belongs_to(
			&format!("{device}0/hidraw/hidraw1"),
			"moonshine/nodes-test/"
		));
		drop(nodes);
		assert!(!belongs_to(&node, "moonshine/nodes-test/"));
	}

	fn attach(id: u32) -> Vec<u8> {
		let mut body = vec![1, 0, 0, 0];
		body.extend(id.to_le_bytes());
		body.extend([0x09, 0x12, 0x01, 0x00, 0, 3, 3, 4]);
		body.extend(b"1-1Test");
		body
	}

	async fn next(answers: &mut mpsc::Receiver<FeedbackCommand>) -> Vec<u8> {
		match tokio::time::timeout(Duration::from_secs(5), answers.recv()).await {
			Ok(Some(FeedbackCommand::Extension { kind: MESSAGE, body })) => body,
			other => panic!("{other:?}"),
		}
	}

	fn host(enabled: bool) -> (tempfile::TempDir, Arc<UsbHost>) {
		let (dir, vhci) = vhci::tests::driver([4; 4]);
		let config = UsbConfig {
			enabled,
			max_devices: 1,
		};
		(dir, UsbHost::with_driver(config, vhci))
	}

	fn describe(product: u16) -> Vec<u8> {
		let mut reply = vec![1, 0x11, 0, 3, 0, 0, 0, 0];
		reply.resize(8 + DEVICE_NUMBERS, 0);
		for number in [2u32, 5, 3] {
			reply.extend(number.to_be_bytes());
		}
		reply.extend([0x12, 0x09]);
		reply.extend(product.to_be_bytes());
		reply.resize(8 + DEVICE_BYTES, 0);
		reply
	}

	#[tokio::test]
	async fn a_device_attaches_and_detaches() {
		let (dir, host) = host(true);
		let (sender, mut answers) = mpsc::channel(8);
		let stream = host.stream("moonshine/test/", sender);
		stream.message(&attach(3), true);
		let ready = next(&mut answers).await;
		assert_eq!(ready[..8], [1, 1, 0, 0, 3, 0, 0, 0]);
		// One device is the most here.
		stream.message(&attach(4), true);
		assert_eq!(next(&mut answers).await[8..10], [2, 3]);

		let token = hex::encode(&ready[8..]);
		let tunnel = host.open(&token).unwrap();
		assert!(host.open(&token).is_none());
		let (ours, mut client) = tokio::io::duplex(4096);
		let task = tokio::spawn(tunnel.run(ours));
		let mut request = [0; 40];
		client.read_exact(&mut request).await.unwrap();
		assert_eq!(request[..12], [1, 0x11, 0x80, 3, 0, 0, 0, 0, b'1', b'-', b'1', 0]);
		client.write_all(&describe(1)).await.unwrap();
		assert_eq!(next(&mut answers).await[8..10], [0, 0]);
		let line = std::fs::read_to_string(dir.path().join("vhci_hcd.0/attach")).unwrap();
		assert!(line.starts_with("0 ") && line.ends_with(" 131077 3"), "{line}");
		let path = dir.path().join("vhci_hcd.0/usb5/5-1/5-1:1.0").display().to_string();
		assert!(belongs_to(&path, "moonshine/test/"));
		assert!(!belongs_to(&path, "moonshine/other/"));
		assert!(!belongs_to(&path.replace("5-1", "5-10"), "moonshine/test/"));

		stream.message(&[1, 2, 0, 0, 3, 0, 0, 0], true);
		assert_eq!(next(&mut answers).await[8..10], [1, 0]);
		task.await.unwrap();
		assert!(!belongs_to(&path, "moonshine/test/"));
		assert!(host.devices().is_empty());
	}

	#[tokio::test]
	async fn the_end_of_the_stream_ends_its_devices() {
		let (_dir, host) = host(true);
		let (sender, mut answers) = mpsc::channel(8);
		let stream = host.stream("tag", sender);
		stream.message(&attach(3), true);
		next(&mut answers).await;
		drop(stream);
		assert_eq!(next(&mut answers).await[8..10], [1, 7]);
		assert!(host.devices().is_empty());
	}

	#[tokio::test]
	async fn a_new_connection_starts_over() {
		let (_dir, host) = host(true);
		let (sender, mut answers) = mpsc::channel(8);
		let mut stream = host.stream("tag", sender);
		stream.message(&attach(1), true);
		let ready = next(&mut answers).await;
		let tunnel = host.open(&hex::encode(&ready[8..])).unwrap();
		let (ours, mut client) = tokio::io::duplex(4096);
		client.write_all(&describe(1)).await.unwrap();
		let task = tokio::spawn(tunnel.run(ours));
		assert_eq!(next(&mut answers).await[8..10], [0, 0]);

		// The old tunnel hangs; the new client's first device has the same number.
		stream.reconnected();
		stream.message(&attach(1), true);
		assert_eq!(next(&mut answers).await[1], 1);
		task.await.unwrap();
		assert_eq!(host.devices().len(), 1);
		assert!(answers.try_recv().is_err());
	}

	#[tokio::test]
	async fn a_wrong_device_is_refused() {
		let (_dir, host) = host(true);
		let (sender, mut answers) = mpsc::channel(8);
		let stream = host.stream("tag", sender);
		stream.message(&attach(3), true);
		let ready = next(&mut answers).await;
		let tunnel = host.open(&hex::encode(&ready[8..])).unwrap();
		let (ours, mut client) = tokio::io::duplex(4096);
		client.write_all(&describe(2)).await.unwrap();
		tunnel.run(ours).await;
		assert_eq!(next(&mut answers).await[8..10], [3, 6]);
	}

	#[tokio::test]
	async fn refusals() {
		let (sender, mut answers) = mpsc::channel(8);
		let (_dir, off) = host(false);
		assert!(!off.offered());
		off.stream("tag", sender.clone()).message(&attach(1), true);
		assert_eq!(next(&mut answers).await[8..10], [2, 2]);
		let (_dir, on) = host(true);
		assert!(on.offered());
		on.stream("tag", sender).message(&attach(1), false);
		assert_eq!(next(&mut answers).await[8..10], [2, 1]);
		assert_eq!(guest_answer(&attach(5)).unwrap()[4..10], [5, 0, 0, 0, 2, 1]);
	}
}
