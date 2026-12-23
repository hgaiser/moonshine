// SPDX-License-Identifier: MIT
//! A Sony DualSense as a USB device, for the kernel's USB/IP driver (`vhci-hcd`): its descriptors,
//! its control requests, and the USB/IP session on the socket that the driver gets.
//!
//! The HID reports come from the program, through [`Hid`]. The pad's USB sound card takes the sound
//! and drops it, and its microphone is silent: they only make the kernel's sound card exist.

pub mod descriptors;
mod device;
mod protocol;
mod session;

pub use device::{Hid, Report};
pub use session::{DEVICE_ID, SPEED, UsbipSession};
