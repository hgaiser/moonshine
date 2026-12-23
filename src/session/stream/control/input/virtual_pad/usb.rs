//! A wired DualSense: a USB device on the kernel's USB/IP driver (`vhci-hcd`), on this computer.
//!
//! The kernel makes a HID device and a sound card for it, both under one USB device, as for a real
//! pad. Wine finds the sound card that belongs to a pad that way. The reports are those of
//! [`DualSense`], without the parts that only Bluetooth has.

use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ds5_usbip::{Hid, Report, UsbipSession};

use super::dualsense::DualSense;
use super::uhid::children;
use super::{Feedback, PadState, Profile, Reaction, uhid, wait_for_nodes};
use crate::usb::Nodes;
use crate::usb::vhci::{Device, Vhci};

/// How long the pad waits for the kernel to make its sound card.
const CARD_TIMEOUT: Duration = Duration::from_secs(5);

struct Inner {
	profile: DualSense,
	state: PadState,
}

/// The pad behind the USB device's HID interface.
struct Shared<F> {
	inner: Arc<Mutex<Inner>>,
	on_feedback: F,
}

fn lock(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
	inner.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<F: Fn(Feedback) + Send + Sync> Hid for Shared<F> {
	fn input_report(&self) -> Report {
		let inner = &mut *lock(&self.inner);
		inner.profile.usb_input_report(&inner.state)
	}

	fn feature_report(&self, number: u8) -> Option<Vec<u8>> {
		lock(&self.inner).profile.feature(number)
	}

	fn output_report(&self, report: &[u8]) {
		let mut reaction = Reaction::default();
		{
			let inner = &mut *lock(&self.inner);
			inner.profile.output_report(report, &inner.state, &mut reaction);
		}
		for feedback in reaction.feedback {
			(self.on_feedback)(feedback);
		}
	}
}

/// A device on one of the driver's ports. Dropping it unplugs the device.
struct Plug {
	vhci: Vhci,
	port: u32,
	/// Dropped first, so that the driver gets no answer from a device that goes.
	session: Option<UsbipSession>,
	/// Lets the session's sandbox have what the kernel makes for the device.
	_nodes: Nodes,
}

impl Drop for Plug {
	fn drop(&mut self) {
		drop(self.session.take());
		// This fails when the driver already emptied the port, as the session closed the socket.
		let _ = self.vhci.detach(self.port);
	}
}

/// A virtual wired DualSense. Dropping it removes the device.
pub(crate) struct UsbPad {
	inner: Arc<Mutex<Inner>>,
	nodes: Vec<String>,
	sound_card: Option<String>,
	_plug: Plug,
}

impl UsbPad {
	/// Plugs a pad in, and waits for its nodes and its sound card: this blocks for up to a few
	/// seconds. `tag` is the tag of the session's devices, `mac` the pad's address (see
	/// [`super::VirtualPad::new`]). `on_feedback` runs on the pad's thread.
	pub fn new(
		vhci: Vhci,
		tag: &str,
		mac: [u8; 6],
		on_feedback: impl Fn(Feedback) + Send + Sync + 'static,
	) -> std::io::Result<Self> {
		let inner = Arc::new(Mutex::new(Inner {
			profile: DualSense::new(mac),
			state: PadState::default(),
		}));
		let (kernel, ours) = UnixStream::pair()?;
		let hid = Shared {
			inner: inner.clone(),
			on_feedback,
		};
		let session = UsbipSession::start(ours, Box::new(hid))?;

		// The sandbox looks at a node once, when it is ready: it must know the pad before that.
		let mut place = None;
		let device = Device {
			devid: ds5_usbip::DEVICE_ID,
			speed: ds5_usbip::SPEED,
		};
		let port = vhci.attach(kernel.as_fd(), device, |path| {
			place = Some((path.to_path_buf(), Nodes::new(tag, path)));
		})?;
		let Some((path, owner)) = place else {
			let _ = vhci.detach(port);
			return Err(std::io::Error::other("the driver's folder has no USB hub"));
		};
		let plug = Plug {
			vhci,
			port,
			session: Some(session),
			_nodes: owner,
		};

		let nodes = wait_for_nodes(|| nodes_under(&path), true);
		if nodes.is_empty() {
			return Err(std::io::Error::other("the kernel made no nodes for the pad"));
		}
		let sound_card = wait_for_card(&path);
		if sound_card.is_none() {
			tracing::warn!("The USB DualSense has no sound card, so games may not find its haptics.");
		}
		tracing::debug!(port, ?nodes, ?sound_card, "USB DualSense plugged in.");
		Ok(Self {
			inner,
			nodes,
			sound_card,
			_plug: plug,
		})
	}

	/// Change the state. The kernel gets it with the next report, within 4 ms.
	pub fn update(&self, change: impl FnOnce(&mut PadState)) {
		change(&mut lock(&self.inner).state);
	}

	/// The `hidraw` node, and the event and joystick nodes.
	pub fn nodes(&self) -> &[String] {
		&self.nodes
	}

	/// The sysfs path of the pad's sound card, without `/sys`.
	pub fn sound_card(&self) -> Option<&str> {
		self.sound_card.as_deref()
	}
}

/// The folders in `folder`, without the links (to the driver, the subsystem and so on).
fn folders(folder: &Path) -> impl Iterator<Item = PathBuf> {
	children(folder)
		.into_iter()
		.filter(|path| path.is_dir() && !path.is_symlink())
}

/// The nodes of the HID devices of the USB device at `device`.
fn nodes_under(device: &Path) -> Vec<String> {
	let mut nodes = Vec::new();
	// The USB interface, then its HID device.
	for hid in folders(device).flat_map(|interface| folders(&interface).collect::<Vec<_>>()) {
		nodes.extend(uhid::hid_nodes(&hid));
	}
	nodes.sort();
	nodes
}

/// The sound card of the USB device at `device`: `sound/cardN` in one of its interfaces.
fn card_under(device: &Path) -> Option<String> {
	let card = folders(device)
		.flat_map(|interface| children(&interface.join("sound")))
		.find(|path| {
			path.file_name()
				.is_some_and(|name| name.as_encoded_bytes().starts_with(b"card"))
		})?;
	let card = card.to_str()?;
	Some(card.strip_prefix("/sys").unwrap_or(card).to_string())
}

fn wait_for_card(device: &Path) -> Option<String> {
	let start = Instant::now();
	loop {
		let card = card_under(device);
		if card.is_some() || start.elapsed() >= CARD_TIMEOUT {
			return card;
		}
		std::thread::sleep(Duration::from_millis(50));
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A folder that looks like the driver's, with the pad's nodes already in place.
	fn driver() -> (tempfile::TempDir, Vhci, PathBuf) {
		let (dir, vhci) = crate::usb::vhci::tests::driver([6, 4, 4, 4]);
		let device = dir.path().join("vhci_hcd.0/usb5/5-2");
		for folder in [
			"5-2:1.0/sound/card3/pcmC3D0p",
			"5-2:1.3/0003:054C:0CE6.0001/hidraw/hidraw4",
			"5-2:1.3/0003:054C:0CE6.0001/input/input9/event7",
			"5-2:1.3/0003:054C:0CE6.0001/input/input9/js1",
		] {
			std::fs::create_dir_all(device.join(folder)).unwrap();
		}
		std::os::unix::fs::symlink("5-2:1.3", device.join("driver")).unwrap();
		(dir, vhci, device)
	}

	#[test]
	fn a_pad_is_plugged_in_and_unplugged() {
		let (dir, vhci, device) = driver();
		let tag = "moonshine/usb-pad-test/";
		let pad = UsbPad::new(vhci, tag, [0, 0x11, 0x22, 0x33, 2, 0], |_| {}).unwrap();
		assert_eq!(
			pad.nodes(),
			["/dev/hidraw4", "/dev/input/event7", "/dev/input/js1"].map(String::from)
		);
		let card = device.join("5-2:1.0/sound/card3");
		assert_eq!(pad.sound_card(), card.to_str());
		let node = format!("{}/5-2:1.3/hidraw", device.display());
		assert!(crate::usb::belongs_to(&node, tag));

		let detach = dir.path().join("vhci_hcd.0/detach");
		assert_eq!(std::fs::read_to_string(&detach).unwrap(), "");
		drop(pad);
		assert_eq!(std::fs::read_to_string(&detach).unwrap(), "1");
		assert!(!crate::usb::belongs_to(&node, tag));
	}

	#[test]
	fn reports_go_through_the_profile() {
		let (sender, feedback) = std::sync::mpsc::channel();
		let inner = Arc::new(Mutex::new(Inner {
			profile: DualSense::new([0, 0x11, 0x22, 0x33, 2, 0]),
			state: PadState::default(),
		}));
		let hid = Shared {
			inner: inner.clone(),
			on_feedback: move |f| sender.send(f).unwrap(),
		};
		lock(&inner).state.left_trigger = 0x40;
		let report = hid.input_report();
		assert_eq!((report[0], report[5]), (0x01, 0x40));
		// Each pad has its own address: the kernel's driver refuses a second pad with the same one.
		assert_eq!(hid.feature_report(0x09).unwrap()[1..7], [0, 2, 0x33, 0x22, 0x11, 0]);
		let mut output = [0; 48];
		(output[0], output[1], output[3], output[4]) = (0x02, 0x01, 0xFF, 0x80);
		hid.output_report(&output);
		assert_eq!(
			feedback.try_recv(),
			Ok(Feedback::Rumble {
				low_frequency: 0x8080,
				high_frequency: 0xFFFF
			})
		);
	}
}
