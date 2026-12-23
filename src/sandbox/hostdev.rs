//! Which of the host's device nodes the sandbox gets.
//!
//! The sandbox gets the host's `/dev`, except what keeps the session's gamepads apart:
//!
//! - `/dev/input` starts empty. The device task adds the session's pads (and with
//!   `host_gamepads`, the computer's own controllers).
//! - `/dev/uinput` and `/dev/uhid` (an application could create pads that other sessions see).
//! - The `hidraw` nodes of gamepads: Moonshine's pads of other sessions, and the computer's own
//!   controllers unless the application has `host_gamepads`.
//!
//! It also leaves out the entries that Moonshine itself cannot look up: bwrap could not bind them,
//! and one such entry would stop the whole sandbox from starting. A mandatory access control policy
//! that confines Moonshine, for example in a container, can hide most of `/dev` from it.
//!
//! Folders (`/dev/dri`, `/dev/snd`, `/dev/bus/usb`, ...) are bound as folders, so their hotplug
//! works. A new node directly in `/dev` (for example a `hidraw` or `ttyACM` node of a device that is
//! plugged in later) comes through the device task, with the same rules.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The entries that bwrap's `--dev` makes itself, and the ones the sandbox makes in another way.
const OWN_ENTRIES: &[&str] = &[
	"null", "zero", "full", "random", "urandom", "tty", "console", "pts", "ptmx", "shm", "fd", "stdin", "stdout",
	"stderr", "core", "input",
];

/// Nodes that an application could use to create input devices, or other devices on the host:
/// uinput, uhid, serio (`userio`), and CUSE.
const DEVICE_CREATORS: &[&str] = &["uinput", "uhid", "userio", "cuse"];

/// The prefix of the name of Moonshine's uinput proxy devices (one per session).
pub(super) const PROXY_PREFIX: &str = "moonshine-uinput-";

/// The prefix of `phys` (and `HID_PHYS`) of Moonshine's pads.
const MOONSHINE_PHYS: &str = "moonshine/";

/// An entry of the host's `/dev` for the sandbox.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Entry {
	/// A node or folder, bound at the same path.
	Bind(PathBuf),
	/// A symbolic link, made again with the same target.
	Symlink(PathBuf, PathBuf),
}

/// The entries of the host's `/dev` that the sandbox gets when it starts.
pub(super) fn initial_entries(host_gamepads: bool) -> Vec<Entry> {
	let Ok(entries) = std::fs::read_dir("/dev") else {
		return Vec::new();
	};
	let mut result: Vec<Entry> = entries
		.filter_map(Result::ok)
		.filter_map(|entry| {
			let name = entry.file_name().to_str()?.to_string();
			let path = entry.path();
			let file_type = entry.file_type().ok()?;
			if file_type.is_symlink() {
				if OWN_ENTRIES.contains(&name.as_str()) {
					return None;
				}
				return Some(Entry::Symlink(path.clone(), std::fs::read_link(&path).ok()?));
			}
			let wanted = if file_type.is_dir() {
				!OWN_ENTRIES.contains(&name.as_str())
			} else {
				!is_hidden(&name, host_gamepads)
			};
			(wanted && can_look_up(&path)).then_some(Entry::Bind(path))
		})
		.collect();
	result.sort_by(|a, b| entry_path(a).cmp(entry_path(b)));
	result
}

/// Whether Moonshine can look up `path`, as bwrap does before it binds it.
fn can_look_up(path: &Path) -> bool {
	match path.symlink_metadata() {
		Ok(_) => true,
		Err(e) => {
			tracing::debug!("The sandbox does not get {}: {e}.", path.display());
			false
		},
	}
}

fn entry_path(entry: &Entry) -> &Path {
	match entry {
		Entry::Bind(path) | Entry::Symlink(path, _) => path,
	}
}

/// Whether `/dev/<name>` can create devices: the sandbox does not get those. Moonshine's uinput
/// proxies count too: a session's own proxy is bound at `/dev/uinput`, not at its own name.
pub(super) fn creates_devices(name: &str) -> bool {
	DEVICE_CREATORS.contains(&name) || name.starts_with(PROXY_PREFIX)
}

/// Whether the sandbox must not get the node `/dev/<name>` (a node directly in `/dev`). The
/// session's own `hidraw` nodes are hidden here too: the device task adds them.
pub(super) fn is_hidden(name: &str, host_gamepads: bool) -> bool {
	if OWN_ENTRIES.contains(&name) || creates_devices(name) {
		return true;
	}
	if name.starts_with("hidraw") {
		let device = Path::new("/sys/class/hidraw").join(name).join("device");
		if hid_phys(&device).is_some_and(|phys| phys.starts_with(MOONSHINE_PHYS)) {
			return true;
		}
		return !host_gamepads && hid_is_gamepad(&device);
	}
	false
}

/// Whether a host input node (`/dev/input/event*` or `js*`, by its sysfs folder) is one of the
/// computer's own controllers: a joystick or gamepad that is not one of Moonshine's pads.
pub(super) fn is_host_gamepad(sysfs_node: &Path) -> bool {
	let device = sysfs_node.join("device");
	let name = std::fs::read_to_string(device.join("name")).unwrap_or_default();
	if name.starts_with("Moonshine ") {
		return false;
	}
	let phys = std::fs::read_to_string(device.join("phys")).unwrap_or_default();
	if phys.starts_with(MOONSHINE_PHYS)
		|| hid_phys(&device.join("device")).is_some_and(|p| p.starts_with(MOONSHINE_PHYS))
	{
		return false;
	}
	has_gamepad_buttons(&device)
}

/// Whether a host input node (by its sysfs folder) is a virtual device that a program made through
/// `/dev/uinput`, and not one of Moonshine's pads. When the sandbox has the real `/dev/uinput`,
/// this is how the devices that Steam Input makes there come into it.
pub(super) fn is_foreign_virtual_input(sysfs_node: &Path) -> bool {
	if !sysfs_node.starts_with("/sys/devices/virtual/input") {
		return false;
	}
	let device = sysfs_node.join("device");
	let read = |file: &str| std::fs::read_to_string(device.join(file)).unwrap_or_default();
	let name = read("name");
	!name.starts_with("Moonshine ")
		&& !name.trim_end().ends_with(super::NAME_SUFFIX)
		&& !read("phys").starts_with(MOONSHINE_PHYS)
}

/// The nodes of the virtual input devices that exist now (see [`is_foreign_virtual_input`]). They
/// are other programs', such as the desktop's Steam.
pub(super) fn foreign_virtual_nodes() -> BTreeSet<String> {
	let entries = std::fs::read_dir("/sys/class/input").into_iter().flatten().flatten();
	entries
		.filter(|entry| std::fs::canonicalize(entry.path()).is_ok_and(|path| is_foreign_virtual_input(&path)))
		.map(|entry| format!("/dev/input/{}", entry.file_name().to_string_lossy()))
		.collect()
}

/// `HID_PHYS` of a HID device (its `uevent`).
fn hid_phys(hid_device: &Path) -> Option<String> {
	let uevent = std::fs::read_to_string(hid_device.join("uevent")).ok()?;
	uevent
		.lines()
		.find_map(|line| line.strip_prefix("HID_PHYS="))
		.map(str::to_string)
}

/// Valve's USB vendor ID: the Steam Controller and the Steam Deck have a vendor-defined report
/// descriptor, and Steam reads their `hidraw` nodes.
const VALVE_VENDOR: &str = "000028DE";

/// Whether a HID device is a gamepad or joystick. The report descriptor decides: it exists before
/// the `hidraw` node, while drivers such as hid-playstation add their input devices after it. The
/// input devices count too, for devices with an unusual descriptor.
fn hid_is_gamepad(hid_device: &Path) -> bool {
	let valve = std::fs::read_to_string(hid_device.join("uevent")).is_ok_and(|uevent| {
		uevent
			.lines()
			.find_map(|line| line.strip_prefix("HID_ID="))
			.and_then(|id| id.split(':').nth(1))
			.is_some_and(|vendor| vendor.eq_ignore_ascii_case(VALVE_VENDOR))
	});
	if valve {
		return true;
	}
	if std::fs::read(hid_device.join("report_descriptor")).is_ok_and(|descriptor| descriptor_is_gamepad(&descriptor)) {
		return true;
	}
	let Ok(inputs) = std::fs::read_dir(hid_device.join("input")) else {
		return false;
	};
	inputs
		.filter_map(Result::ok)
		.any(|input| has_gamepad_buttons(&input.path()))
}

/// Whether a HID report descriptor has an application collection for a joystick (0x04), a game pad
/// (0x05) or a multi-axis controller (0x08) of the Generic Desktop page (0x01).
fn descriptor_is_gamepad(descriptor: &[u8]) -> bool {
	const GENERIC_DESKTOP: u32 = 0x01;
	const GAMEPAD_USAGES: [u32; 3] = [0x04, 0x05, 0x08];
	let mut usage_page = 0u32;
	let mut usages: Vec<u32> = Vec::new();
	let mut i = 0;
	while i < descriptor.len() {
		let prefix = descriptor[i];
		if prefix == 0xfe {
			// A long item: its size is in the next byte.
			let size = descriptor.get(i + 1).copied().unwrap_or(0) as usize;
			i += 3 + size;
			continue;
		}
		let size = match prefix & 0x03 {
			3 => 4,
			n => n as usize,
		};
		let Some(data) = descriptor.get(i + 1..i + 1 + size) else {
			break;
		};
		let value = data
			.iter()
			.rev()
			.fold(0u32, |value, byte| (value << 8) | u32::from(*byte));
		match (prefix >> 2) & 0x03 {
			// Main items: a collection uses the usages before it; every main item clears them.
			0 => {
				if prefix >> 4 == 0x0a && value == 0x01 {
					let gamepad = usages.iter().any(|&usage| {
						// A 4-byte usage has its own page in the high 16 bits.
						let (page, id) = if usage > 0xffff {
							(usage >> 16, usage & 0xffff)
						} else {
							(usage_page, usage)
						};
						page == GENERIC_DESKTOP && GAMEPAD_USAGES.contains(&id)
					});
					if gamepad {
						return true;
					}
				}
				usages.clear();
			},
			// Global items: Usage Page.
			1 if prefix >> 4 == 0 => usage_page = value,
			// Local items: Usage (4-byte usages keep their page).
			2 if prefix >> 4 == 0 => usages.push(if size == 4 { value } else { value & 0xffff }),
			_ => {},
		}
		i += 1 + size;
	}
	false
}

/// Whether an input device (its sysfs folder) has the buttons of a joystick (`BTN_JOYSTICK`,
/// 0x120-0x12f) or a gamepad (`BTN_GAMEPAD`, 0x130-0x13f), as udev's `ID_INPUT_JOYSTICK` checks.
fn has_gamepad_buttons(input_device: &Path) -> bool {
	std::fs::read_to_string(input_device.join("capabilities/key"))
		.is_ok_and(|keys| (0x120..0x140).any(|bit| bitmap_has(&keys, bit)))
}

/// Whether a sysfs bitmap (hexadecimal words, the most significant first, each one
/// `unsigned long`) has a bit.
fn bitmap_has(bitmap: &str, bit: usize) -> bool {
	let bits = usize::BITS as usize;
	let words: Vec<&str> = bitmap.split_whitespace().collect();
	let index = bit / bits;
	if index >= words.len() {
		return false;
	}
	let word = words[words.len() - 1 - index];
	usize::from_str_radix(word, 16).is_ok_and(|value| value & (1 << (bit % bits)) != 0)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reads_sysfs_bitmaps() {
		// A DualSense's buttons: BTN_SOUTH (0x130) and up, in the fifth 64-bit word.
		let keys = "7fdb000000000000 0 0 0 0";
		assert!(bitmap_has(keys, 0x130));
		assert!(!bitmap_has(keys, 0x120));
		assert!(!bitmap_has("0", 0x130));
		assert!(bitmap_has("1", 0));
		assert!(!bitmap_has("", 0));
	}

	#[test]
	fn reads_report_descriptors() {
		// A game pad with 16 buttons (the DualSense's starts the same: Usage Page 1, Usage 5).
		let gamepad = [
			0x05, 0x01, 0x09, 0x05, 0xa1, 0x01, 0x05, 0x09, 0x19, 0x01, 0x29, 0x10, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01,
			0x95, 0x10, 0x81, 0x02, 0xc0,
		];
		assert!(descriptor_is_gamepad(&gamepad));
		// A joystick with a 4-byte usage (page 1, usage 4).
		assert!(descriptor_is_gamepad(&[0x0b, 0x04, 0x00, 0x01, 0x00, 0xa1, 0x01, 0xc0]));
		// A vendor-defined device, and a keyboard (usage 6).
		let vendor = [
			0x06, 0x00, 0xff, 0x09, 0x01, 0xa1, 0x01, 0x09, 0x01, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x08,
			0x81, 0x02, 0xc0,
		];
		assert!(!descriptor_is_gamepad(&vendor));
		assert!(!descriptor_is_gamepad(&[0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0xc0]));
		// A game pad usage in a physical collection (0x00) is not an application.
		assert!(!descriptor_is_gamepad(&[0x05, 0x01, 0x09, 0x05, 0xa1, 0x00, 0xc0]));
		assert!(!descriptor_is_gamepad(&[0x05]));
	}

	#[test]
	fn hardware_is_not_a_foreign_virtual_input() {
		for node in [
			"/sys/devices/pci0000:00/0000:00:14.0/usb1/1-1/input/input3/event3",
			"/sys/devices/virtual/misc/uhid/0003:054C:0CE6.0001/input/input4/event4",
			"/nonexistent/devices/virtual/input/input9/event9",
		] {
			assert!(!is_foreign_virtual_input(Path::new(node)), "{node}");
		}
	}

	#[test]
	fn hides_input_creators_and_proxies() {
		assert!(is_hidden("uinput", true));
		assert!(is_hidden("uhid", true));
		assert!(is_hidden("cuse", true));
		assert!(is_hidden("moonshine-uinput-moonshine", true));
		assert!(is_hidden("null", false));
		assert!(!is_hidden("ttyACM0", false));
		assert!(!is_hidden("nvidia0", false));
	}

	#[test]
	fn entries_that_cannot_be_looked_up_are_left_out() {
		use std::os::unix::fs::PermissionsExt;
		let folder = tempfile::tempdir().unwrap();
		let locked = folder.path().join("locked");
		std::fs::create_dir(&locked).unwrap();
		std::fs::write(locked.join("node"), b"").unwrap();
		assert!(can_look_up(&locked.join("node")));
		std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
		// root looks up anything.
		let root = rustix::process::geteuid().is_root();
		assert_eq!(can_look_up(&locked.join("node")), root);
		assert!(!can_look_up(&folder.path().join("missing")));
		std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
	}

	#[test]
	fn the_sandbox_gets_the_hosts_dev() {
		let entries = initial_entries(false);
		let has = |path: &str| entries.iter().any(|e| entry_path(e) == Path::new(path));
		assert!(!has("/dev/input"));
		assert!(!has("/dev/uinput"));
		assert!(!has("/dev/null"));
		if Path::new("/dev/dri").exists() {
			assert!(has("/dev/dri"));
		}
	}
}
