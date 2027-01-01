//! The sound card of a virtual DualSense in the session's PipeWire.
//!
//! A real one is a USB sound card with four channels: the first two are its speaker or headset,
//! the other two the actuators. Games and Proton look for it by the name that PipeWire gives it,
//! so the virtual one has the same. It never becomes the session's default sink or source.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use pipewire as pw;
use pw::properties::properties;
use pw::spa;

use super::client::{format_pod, init};
use crate::session::stream::control::input::pad_sound::{BLOCK, Frame, HAPTICS_BLOCK, PadSound, Stream};

/// The name of a DualSense's card in PipeWire's node names, without its number.
const CARD: &str = "usb-Sony_Interactive_Entertainment_DualSense_Wireless_Controller-0";

const DESCRIPTION: &str = "DualSense Wireless Controller";

struct Quit;

/// A pad's sound card. It goes when this drops.
pub(crate) struct PadCard {
	quit: pw::channel::Sender<Quit>,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl PadCard {
	/// Makes the card of the session's pad `number` in the PipeWire at `socket`. `sysfs_path` is the
	/// sound card of a USB pad in sysfs: Wine finds the pad that the card belongs to with it.
	pub fn new(socket: &Path, number: u8, sysfs_path: Option<&str>, sound: Arc<PadSound>) -> std::io::Result<Self> {
		let (quit, quit_rx) = pw::channel::channel();
		let socket = socket.display().to_string();
		let sysfs_path = sysfs_path.map(str::to_string);
		let thread = std::thread::Builder::new()
			.name("pad-card".to_string())
			.spawn(move || {
				if let Err(e) = run(&socket, number, sysfs_path.as_deref(), &sound, quit_rx) {
					tracing::warn!("The sound card of pad {number} failed: {e}");
				}
			})?;
		Ok(Self {
			quit,
			thread: Some(thread),
		})
	}
}

impl Drop for PadCard {
	fn drop(&mut self) {
		let _ = self.quit.send(Quit);
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

fn run(
	socket: &str,
	number: u8,
	sysfs_path: Option<&str>,
	sound: &Arc<PadSound>,
	quit: pw::channel::Receiver<Quit>,
) -> Result<(), pw::Error> {
	init();
	let main_loop = pw::main_loop::MainLoopRc::new(None)?;
	let context = pw::context::ContextRc::new(&main_loop, None)?;
	let core = context.connect_rc(Some(properties! {
		*pw::keys::REMOTE_NAME => socket,
		*pw::keys::APP_NAME => "Moonshine",
	}))?;
	let _quit = quit.attach(main_loop.loop_(), {
		let main_loop = main_loop.downgrade();
		move |Quit| {
			if let Some(main_loop) = main_loop.upgrade() {
				main_loop.quit();
			}
		}
	});
	let _core_listener = core
		.add_listener_local()
		.error({
			let main_loop = main_loop.downgrade();
			move |id, _seq, _res, message| {
				tracing::debug!("PipeWire error of a pad's sound card: {message}");
				// The session's PipeWire stopped.
				if id == pw::core::PW_ID_CORE
					&& let Some(main_loop) = main_loop.upgrade()
				{
					main_loop.quit();
				}
			}
		})
		.register();
	let sink = sink(&core, number, sysfs_path, sound)?;
	// The card's own clock, as a real card has: one graph cycle, thus one block, each 1 ms.
	let clock = main_loop.loop_().add_timer({
		let (stream, sound) = (sink.0.clone(), sound.clone());
		move |_| {
			sound.tick();
			// It fails while no application plays: the stream does not run.
			let _ = stream.trigger_process();
		}
	});
	let period = Duration::from_micros(HAPTICS_BLOCK as u64 * 1_000_000 / 48_000);
	clock.update_timer(Some(period), Some(period)).into_result()?;
	let _source = match sound.has_microphone() {
		true => Some(source(&core, number, sysfs_path, sound)?),
		false => None,
	};
	tracing::debug!("Pad {number} has a sound card.");
	main_loop.run();
	Ok(())
}

type StreamWith<T> = (pw::stream::StreamRc, pw::stream::StreamListener<T>);

/// What a game played, taken apart.
#[derive(Default)]
struct Played {
	speaker: Vec<Frame>,
	haptics: Vec<Frame>,
}

/// What both nodes say about the device.
fn device(
	class: &str,
	name: String,
	channels: usize,
	positions: &str,
	sysfs_path: Option<&str>,
) -> pw::properties::PropertiesBox {
	let mut properties = properties! {
		*pw::keys::MEDIA_TYPE => "Audio",
		*pw::keys::MEDIA_CLASS => class,
		*pw::keys::NODE_NAME => name,
		*pw::keys::NODE_DESCRIPTION => DESCRIPTION,
		*pw::keys::NODE_LATENCY => format!("{BLOCK}/48000"),
		*pw::keys::AUDIO_CHANNELS => channels.to_string(),
		"audio.position" => positions,
		// Below the session's own sink and microphone.
		"priority.session" => "1",
		"device.class" => "sound",
		"device.bus" => "usb",
		"device.vendor.id" => "0x054c",
		"device.product.id" => "0x0ce6",
		"device.product.name" => DESCRIPTION,
		"alsa.card_name" => DESCRIPTION,
	};
	if let Some(path) = sysfs_path {
		properties.insert("sysfs.path", path);
	}
	properties
}

fn sink(
	core: &pw::core::CoreRc,
	number: u8,
	sysfs_path: Option<&str>,
	sound: &Arc<PadSound>,
) -> Result<StreamWith<Played>, pw::Error> {
	const CHANNELS: usize = 4;
	let name = format!("alsa_output.{CARD}{number}.analog-surround-40");
	let mut properties = device("Audio/Sink", name, CHANNELS, "FL,FR,RL,RR", sysfs_path);
	// The actuators' sound must not wait, so the card drives its own graph in cycles of 1 ms (see
	// `run`), which are below PipeWire's minimum and thus forced. Without that, it would get its
	// cycles from the session's sink, each 5 or 10 ms.
	properties.insert(*pw::keys::NODE_LATENCY, format!("{HAPTICS_BLOCK}/48000"));
	properties.insert("node.force-quantum", HAPTICS_BLOCK.to_string());
	properties.insert("node.force-rate", "48000");
	// Below the session's sink and PipeWire's timer: it drives only what plays to it.
	properties.insert("priority.driver", "1000");
	let stream = pw::stream::StreamRc::new(core.clone(), DESCRIPTION, properties)?;
	let sound = sound.clone();
	let listener = stream
		.add_local_listener_with_user_data(Played::default())
		.process(move |stream, Played { speaker, haptics }| {
			let Some(mut buffer) = stream.dequeue_buffer() else {
				return;
			};
			let Some(data) = buffer.datas_mut().first_mut() else {
				return;
			};
			let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
			let Some(bytes) = data.data().and_then(|bytes| bytes.get(offset..offset + size)) else {
				return;
			};
			speaker.clear();
			haptics.clear();
			for frame in bytes.as_chunks::<4>().0.as_chunks::<CHANNELS>().0 {
				let [left, right, left_actuator, right_actuator] =
					frame.map(|sample| (f32::from_le_bytes(sample) * 32768.0).round() as i16);
				speaker.push([left, right]);
				haptics.push([left_actuator, right_actuator]);
			}
			sound.play(Stream::Speaker, speaker);
			sound.play(Stream::Haptics, haptics);
		})
		.register()?;
	let format = format_pod(&[
		spa::sys::SPA_AUDIO_CHANNEL_FL,
		spa::sys::SPA_AUDIO_CHANNEL_FR,
		spa::sys::SPA_AUDIO_CHANNEL_RL,
		spa::sys::SPA_AUDIO_CHANNEL_RR,
	]);
	let flags = pw::stream::StreamFlags::DRIVER;
	connect(&stream, spa::utils::Direction::Input, flags, &format)?;
	Ok((stream, listener))
}

fn source(
	core: &pw::core::CoreRc,
	number: u8,
	sysfs_path: Option<&str>,
	sound: &Arc<PadSound>,
) -> Result<StreamWith<Vec<f32>>, pw::Error> {
	const CHANNELS: usize = 2;
	let name = format!("alsa_input.{CARD}{number}.analog-stereo");
	let stream = pw::stream::StreamRc::new(
		core.clone(),
		DESCRIPTION,
		device("Audio/Source", name, CHANNELS, "FL,FR", sysfs_path),
	)?;
	let sound = sound.clone();
	let listener = stream
		.add_local_listener_with_user_data(Vec::<f32>::new())
		.process(move |stream, samples| {
			let Some(mut buffer) = stream.dequeue_buffer() else {
				return;
			};
			let requested = buffer.requested() as usize;
			let Some(data) = buffer.datas_mut().first_mut() else {
				return;
			};
			let Some(bytes) = data.data() else { return };
			let capacity = bytes.len() / (CHANNELS * 4);
			let frames = match requested {
				0 => capacity.min(BLOCK),
				requested => requested.min(capacity),
			};
			samples.resize(frames * CHANNELS, 0.0);
			sound.read_microphone(samples);
			for (out, sample) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(samples.iter()) {
				*out = sample.to_le_bytes();
			}
			let chunk = data.chunk_mut();
			*chunk.offset_mut() = 0;
			*chunk.stride_mut() = (CHANNELS * 4) as i32;
			*chunk.size_mut() = (frames * CHANNELS * 4) as u32;
		})
		.register()?;
	let format = format_pod(&[spa::sys::SPA_AUDIO_CHANNEL_FL, spa::sys::SPA_AUDIO_CHANNEL_FR]);
	let flags = pw::stream::StreamFlags::empty();
	connect(&stream, spa::utils::Direction::Output, flags, &format)?;
	Ok((stream, listener))
}

fn connect(
	stream: &pw::stream::StreamRc,
	direction: spa::utils::Direction,
	flags: pw::stream::StreamFlags,
	format: &[u8],
) -> Result<(), pw::Error> {
	let mut params = [spa::pod::Pod::from_bytes(format).expect("the format is a pod")];
	stream.connect(
		direction,
		None,
		flags | pw::stream::StreamFlags::MAP_BUFFERS,
		&mut params,
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_usb_pads_card_has_its_sysfs_path() {
		init();
		let path = "/devices/platform/vhci_hcd.0/usb3/3-1/3-1:1.0/sound/card2";
		let usb = device("Audio/Sink", "card".into(), 4, "FL,FR,RL,RR", Some(path));
		assert_eq!(usb.get("sysfs.path"), Some(path));
		assert_eq!(usb.get("device.bus"), Some("usb"));
		let bluetooth = device("Audio/Sink", "card".into(), 4, "FL,FR,RL,RR", None);
		assert_eq!(bluetooth.get("sysfs.path"), None);
	}
}
