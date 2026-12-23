//! In-place encode: the encoder reads the compositor's buffer itself.
//!
//! Where the encoder converts RGB itself (`VK_VALVE_video_encode_rgb_conversion`, as RADV does), the
//! copy path ([`Frame::image`] of [`super::dmabuf`]'s import) copies every frame into the encoder's
//! input image: at 4K, 33 MB read and 33 MB written. Here each compositor buffer is imported into
//! the encoder once and submitted with [`Frame::external`], so the encode reads it where it is when
//! the device takes its modifier for that. A buffer that the encoder would only copy, or cannot
//! import, takes the copy path. So do streams that convert in a shader (a guest's, which scales):
//! the shader reads the buffer where it is either way.
//!
//! Linear buffers take the copy path too. A client that renders on another GPU hands those over, in
//! system memory, and the encoder reads them there far slower than a copy does: a 4K frame took an
//! RX 9070 50 ms in place, and 3 ms with the copy.
//!
//! Read in place, a buffer is busy until the encode is done, not just a copy. A thread returns it to
//! the compositor then, so the encode loop never waits for the encode.
//!
//! The encoder cannot repeat a frame that it read in place: its input image never held it. So the
//! last such frame stays here, out of the compositor's hands, until the next one replaces it. A
//! repeat encodes it through the copy path, after which the encoder holds it like any other.

use std::collections::HashMap;
use std::os::fd::AsFd;
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ash::vk;
use pixelforge::{
	Conversion, DmaBuf, DmaBufImage, DmaBufPlane, Frame, Source, StreamColor, TimelinePoint, VideoContext,
};
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::backend::allocator::{Buffer, Modifier};

use super::dmabuf::CachedImport;
use super::encoder::StreamEncoder;

/// An import not used for this long is dropped (as [`super::dmabuf`]'s cache does).
const ENTRY_TTL: Duration = Duration::from_secs(2);

/// Sweep for stale imports every this many frames.
const SWEEP_INTERVAL_FRAMES: u32 = 120;

/// How long the releaser waits for an encode before it gives the buffer back anyway.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(2);

/// The encoder's import of one compositor buffer.
struct Entry {
	/// Keeps the entry's key (the `Arc`'s address) from being used again while the entry lives.
	_import: Arc<CachedImport>,
	/// `None` when the encoder would copy the buffer anyway, or could not import it.
	image: Option<DmaBufImage>,
	last_used: Instant,
}

/// The last frame that was read in place.
pub(super) struct LastFrame {
	import: Arc<CachedImport>,
	/// Keeps the compositor from drawing into the buffer.
	_frame: Arc<ferriscope::Frame>,
	/// The points after which the encoder is done with the buffer.
	released: Vec<TimelinePoint>,
}

impl LastFrame {
	/// The frame again, through the copy path.
	pub fn copied(&self) -> Frame<'_> {
		Frame::image(self.import.source()).wait(&self.released)
	}

	/// Wait until the encoder copied the frame.
	pub fn wait_copied(&self) -> Result<(), pixelforge::PixelForgeError> {
		self.import.source().wait_released()
	}
}

/// A frame that the encoder reads, and the points after which it is done with it.
type Held = (Arc<ferriscope::Frame>, Vec<TimelinePoint>);

pub(super) struct InPlace {
	context: VideoContext,
	entries: HashMap<usize, Entry>,
	/// What the encoder converts from and to; a change makes its imports invalid.
	conversion: Option<(Source, StreamColor)>,
	frames_since_sweep: u32,
	last: Option<LastFrame>,
	/// `None` only while this is dropped.
	releases: Option<mpsc::Sender<Held>>,
	releaser: Option<JoinHandle<()>>,
	/// Whether the stream's first decision (in place or copied) was logged.
	logged: bool,
}

impl InPlace {
	pub fn new(context: &VideoContext) -> Result<Self, String> {
		let (releases, held) = mpsc::channel::<Held>();
		// The points are valid as long as a context is, so the thread keeps one.
		let thread_context = context.clone();
		let releaser = std::thread::Builder::new()
			.name("video release".to_string())
			.spawn(move || {
				for (frame, released) in held {
					wait_for(&thread_context, &released);
					drop(frame);
				}
			})
			.map_err(|e| format!("Failed to start the release thread: {e}"))?;
		Ok(Self {
			context: context.clone(),
			entries: HashMap::new(),
			conversion: None,
			frames_since_sweep: 0,
			last: None,
			releases: Some(releases),
			releaser: Some(releaser),
			logged: false,
		})
	}

	/// Forget the encoder's imports when it was configured for something else. Every frame's
	/// configuration must come here, also of those that are copied: an encoder that goes to another
	/// one and back does not take its old imports.
	pub fn follow(&mut self, encoder: &StreamEncoder) {
		let StreamEncoder::Video(encoder) = encoder else {
			return;
		};
		let conversion = (encoder.config().source, encoder.config().color);
		if self.conversion != Some(conversion) {
			self.clear();
			self.conversion = Some(conversion);
		}
	}

	/// The encoder's image of `dmabuf`, the buffer behind `import`, to read in place. `None` for the
	/// copy path. The encoder must be configured for the frame already.
	pub fn image(
		&mut self,
		encoder: &StreamEncoder,
		import: &Arc<CachedImport>,
		dmabuf: &Dmabuf,
	) -> Option<&DmaBufImage> {
		let StreamEncoder::Video(encoder) = encoder else {
			return None;
		};
		if encoder.conversion() != Conversion::Encoder {
			return None;
		}
		if dmabuf.format().modifier == Modifier::Linear {
			log_decision(
				&mut self.logged,
				format_args!("The encoder copies the compositor's buffers: they are linear."),
			);
			return None;
		}
		self.sweep();

		let now = Instant::now();
		let logged = &mut self.logged;
		let entry = self.entries.entry(Arc::as_ptr(import) as usize).or_insert_with(|| {
			let modifier = u64::from(dmabuf.format().modifier);
			let image = match to_pixelforge(dmabuf).and_then(|buffer| {
				encoder
					.import(&buffer)
					.map_err(|e| format!("the encoder cannot import it ({e})"))
			}) {
				Ok(image) if image.is_zero_copy() => {
					log_decision(
						logged,
						format_args!("The encoder reads the compositor's buffers in place (modifier {modifier:#x})."),
					);
					Some(image)
				},
				Ok(_) => {
					log_decision(
						logged,
						format_args!(
							"The encoder copies the compositor's buffers: it cannot read modifier {modifier:#x}."
						),
					);
					None
				},
				Err(e) => {
					log_decision(
						logged,
						format_args!("The encoder copies the compositor's buffers (modifier {modifier:#x}): {e}."),
					);
					None
				},
			};
			Entry {
				_import: import.clone(),
				image,
				last_used: now,
			}
		});
		entry.last_used = now;
		entry.image.as_ref()
	}

	/// `frame` was submitted to be read in place, until `released`.
	pub fn submitted(
		&mut self,
		frame: Arc<ferriscope::Frame>,
		import: Arc<CachedImport>,
		released: Vec<TimelinePoint>,
	) {
		if let Some(releases) = &self.releases
			&& let Err(mpsc::SendError((frame, released))) = releases.send((frame.clone(), released.clone()))
		{
			tracing::warn!("The release thread is gone; waiting for the encode.");
			wait_for(&self.context, &released);
			drop(frame);
		}
		self.last = Some(LastFrame {
			import,
			_frame: frame,
			released,
		});
	}

	/// Take the last frame, when the encoder read it in place and so cannot repeat it.
	pub fn take_last(&mut self) -> Option<LastFrame> {
		self.last.take()
	}

	/// The encoder holds a newer frame: the last one that it read in place can go.
	pub fn let_go(&mut self) {
		self.last = None;
	}

	/// Forget the encoder's imports, which it no longer takes.
	pub fn clear(&mut self) {
		self.last = None;
		// This waits for the encodes that read them.
		self.entries.clear();
		self.conversion = None;
	}

	fn sweep(&mut self) {
		self.frames_since_sweep += 1;
		if self.frames_since_sweep < SWEEP_INTERVAL_FRAMES {
			return;
		}
		self.frames_since_sweep = 0;
		let now = Instant::now();
		self.entries
			.retain(|_, entry| now.saturating_duration_since(entry.last_used) < ENTRY_TTL);
	}
}

impl Drop for InPlace {
	fn drop(&mut self) {
		// Every held frame goes back before the imports go.
		self.last = None;
		self.releases = None;
		if let Some(releaser) = self.releaser.take() {
			let _ = releaser.join();
		}
	}
}

/// Log the stream's first decision at INFO, and later ones (another buffer or modifier) at DEBUG.
fn log_decision(logged: &mut bool, message: std::fmt::Arguments<'_>) {
	if std::mem::replace(logged, true) {
		tracing::debug!("{message}");
	} else {
		tracing::info!("{message}");
	}
}

/// Wait on the CPU until every point is reached, for at most [`RELEASE_TIMEOUT`].
fn wait_for(context: &VideoContext, points: &[TimelinePoint]) {
	if points.is_empty() {
		return;
	}
	let semaphores: Vec<vk::Semaphore> = points.iter().map(|point| point.semaphore).collect();
	let values: Vec<u64> = points.iter().map(|point| point.value).collect();
	let info = vk::SemaphoreWaitInfo::default().semaphores(&semaphores).values(&values);
	// SAFETY: pixelforge's points stay valid for as long as the context does, also after their
	// encoder is gone.
	if let Err(e) = unsafe {
		context
			.device()
			.wait_semaphores(&info, RELEASE_TIMEOUT.as_nanos() as u64)
	} {
		tracing::warn!("Failed to wait for the encoder to read a frame: {e}");
	}
}

/// The compositor's buffer as pixelforge takes it: one buffer with every plane in it.
fn to_pixelforge(dmabuf: &Dmabuf) -> Result<DmaBuf, String> {
	let mut handles = dmabuf.handles();
	let first = handles.next().ok_or("it has no planes")?;
	let id = |fd| {
		rustix::fs::fstat(fd)
			.map(|stat| (stat.st_dev, stat.st_ino))
			.map_err(|e| format!("fstat failed ({e})"))
	};
	let buffer = id(first)?;
	for other in handles {
		if id(other)? != buffer {
			return Err("its planes are in separate buffers".to_string());
		}
	}
	Ok(DmaBuf {
		fd: first
			.as_fd()
			.try_clone_to_owned()
			.map_err(|e| format!("its file descriptor cannot be cloned ({e})"))?,
		width: dmabuf.width(),
		height: dmabuf.height(),
		format: dmabuf.format().code as u32,
		modifier: u64::from(dmabuf.format().modifier),
		planes: dmabuf
			.offsets()
			.zip(dmabuf.strides())
			.map(|(offset, stride)| DmaBufPlane {
				offset: u64::from(offset),
				stride: u64::from(stride),
			})
			.collect(),
	})
}
