//! Embedded headless compositor for Moonshine, backed by `ferriscope`.
//!
//! ferriscope runs the Wayland/Xwayland server, the render loop and the DMA-BUF
//! pool. This module turns Moonshine's configuration and the client's session
//! into ferriscope's, launches it, and hands its frame receiver to the video
//! pipeline and its input sender to the control stream.
//!
//! The streams are created before the compositor is launched, so they get
//! `CompositorHandles` whose endpoints are filled in by `Compositor::launch`.

pub(crate) mod frame;
pub(crate) mod input;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_shutdown::ShutdownManager;
use ferriscope::{Compositor as FerriscopeCompositor, FrameReceiver};
use serde::{Deserialize, Serialize};

use crate::gpu::GpuContext;
use crate::session::SessionContext;
use crate::session::manager::SessionShutdownReason;

use self::input::CompositorInput;

/// How long [`Compositor::launch`] waits for ferriscope's readiness handshake.
const READY_TIMEOUT: Duration = Duration::from_secs(5);

/// How long [`KeyboardConfig::resolve`] waits for systemd-localed.
const LOCALED_TIMEOUT: Duration = Duration::from_secs(2);

/// The layout when none is configured and the host's cannot be read.
const FALLBACK_LAYOUT: &str = "us";

/// Keyboard configuration for the compositor's XKB state.
///
/// Passed to ferriscope as the seat keymap; Steam's `GAMESCOPE_KEYBOARD_LAYOUT`
/// overrides the layout and variant at runtime, as in gamescope.
///
/// An empty `layout` (the default) uses the host's X11 keymap, as `localectl`
/// shows it, read again for each stream.
#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq)]
#[serde(default)]
pub struct KeyboardConfig {
	/// XKB layout, for example `us` or `de`; empty for the host's.
	pub layout: String,
	/// XKB variant; empty for the host's when `layout` is empty.
	pub variant: String,
	/// XKB model; empty for the host's when `layout` is empty.
	pub model: String,
	/// XKB options; unset for the host's when `layout` is empty.
	pub options: Option<String>,
}

/// The host's X11 keymap, from `org.freedesktop.locale1`.
#[derive(Debug, Default, Clone, PartialEq)]
struct HostKeymap {
	layout: String,
	variant: String,
	model: String,
	options: String,
}

impl KeyboardConfig {
	/// The keymap for a stream.
	///
	/// A configured `layout` is used as it is. Without one, the host's X11
	/// keymap is read from systemd-localed (the service behind `localectl`),
	/// because a systemd service has no desktop environment to ask. Its
	/// variant, model and options fill in the fields the configuration leaves
	/// empty. When it cannot be read, or has no layout, the layout is `us`.
	pub(crate) async fn resolve(&self) -> Self {
		if !self.layout.is_empty() {
			return self.clone();
		}
		let host = match tokio::time::timeout(LOCALED_TIMEOUT, host_keymap()).await {
			Ok(Ok(host)) => Some(host),
			Ok(Err(e)) => {
				tracing::warn!("Failed to read the host's keyboard layout from systemd-localed: {e}");
				None
			},
			Err(_) => {
				tracing::warn!("Timed out reading the host's keyboard layout from systemd-localed.");
				None
			},
		};
		let resolved = self.with_host_keymap(host.as_ref());
		tracing::info!(
			layout = resolved.layout,
			variant = resolved.variant,
			model = resolved.model,
			options = resolved.options.as_deref().unwrap_or_default(),
			"Using the host's keyboard layout (no layout configured)."
		);
		resolved
	}

	/// This configuration with its empty fields filled in from `host`, or as
	/// it is when it configures a layout.
	fn with_host_keymap(&self, host: Option<&HostKeymap>) -> Self {
		if !self.layout.is_empty() {
			return self.clone();
		}
		let host = host.filter(|host| !host.layout.is_empty());
		let Some(host) = host else {
			return Self {
				layout: FALLBACK_LAYOUT.to_string(),
				..self.clone()
			};
		};
		let or_host = |configured: &str, host: &str| if configured.is_empty() { host } else { configured }.to_string();
		Self {
			layout: host.layout.clone(),
			variant: or_host(&self.variant, &host.variant),
			model: or_host(&self.model, &host.model),
			options: self
				.options
				.clone()
				.or_else(|| (!host.options.is_empty()).then(|| host.options.clone())),
		}
	}
}

/// Read the host's X11 keymap from systemd-localed.
async fn host_keymap() -> zbus::Result<HostKeymap> {
	let connection = zbus::Connection::system().await?;
	let proxy = zbus::Proxy::new(
		&connection,
		"org.freedesktop.locale1",
		"/org/freedesktop/locale1",
		"org.freedesktop.locale1",
	)
	.await?;
	Ok(HostKeymap {
		layout: proxy.get_property("X11Layout").await?,
		variant: proxy.get_property("X11Variant").await?,
		model: proxy.get_property("X11Model").await?,
		options: proxy.get_property("X11Options").await?,
	})
}

impl From<&KeyboardConfig> for ferriscope::KeyboardConfig {
	fn from(config: &KeyboardConfig) -> Self {
		Self {
			rules: String::new(),
			model: config.model.clone(),
			layout: config.layout.clone(),
			variant: config.variant.clone(),
			options: config.options.clone().unwrap_or_default(),
		}
	}
}

/// Configuration for the embedded headless compositor.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct CompositorConfig {
	/// Optional GPU device identifier for compositor rendering.
	pub gpu: Option<String>,

	/// Whether to enable HDR mode in the compositor if the client supports it.
	pub hdr: bool,

	/// Keyboard configuration for the compositor's XKB state.
	pub keyboard: KeyboardConfig,

	/// DMA-BUF frames the consumer (the encoder) may hold at once; ferriscope
	/// renders only into a free slot, so this bounds how far the hosted
	/// application may run ahead of the encoder.
	///
	/// One frame ties the application's throughput to a single
	/// encoder/network round-trip, so with a real Moonlight client the app is
	/// held to `1 / latency`. The legacy `moonshine-main` compositor decoupled
	/// the app from the encoder with three buffers, so three is the parity
	/// value. Each extra frame allows up to one extra frame of end-to-end
	/// latency.
	pub pool_size: usize,
}

impl Default for CompositorConfig {
	fn default() -> Self {
		Self {
			gpu: None,
			hdr: true,
			keyboard: KeyboardConfig::default(),
			pool_size: 3,
		}
	}
}

/// Runtime context derived from the client's session request.
pub(crate) struct CompositorContext {
	pub width: u32,
	pub height: u32,
	/// The refresh rate in thousandths of a hertz.
	pub refresh_rate_millihz: u32,
	pub hdr: bool,
	/// The luminance of the client's display, when the client measured it: HDR apps are told to
	/// target it.
	pub display_luminance: Option<ferriscope::DisplayLuminance>,
	/// The application's Steam integration (gamescope's `-e`).
	pub steam_integration: bool,
	/// How large Wayland windows draw their content: the display scale the client asks for, or 1.0.
	pub scale: f64,
	/// The session's folder in the runtime directory, which the application's sandbox shares with the host.
	/// Steam's performance overlay keeps its config file there: Steam rewrites it, `mangoapp` reads it.
	pub shared_dir: Option<std::path::PathBuf>,
}

/// Information sent from the compositor thread once XWayland is ready.
pub(crate) struct CompositorReady {
	/// X11 display number (e.g. `:1` → `1`).
	pub xdisplay: u32,
	/// Wayland socket name for the session compositor.
	pub wayland_display: String,
	/// Whether HDR mode is active for this session.
	pub hdr: bool,
	/// Environment the hosted application needs (ferriscope's `Ready::env`):
	/// the gamescope identity Steam keys on, the ferriscope-wsi layer switch,
	/// and the HDR and capability variables for this session.
	pub env: Vec<(String, String)>,
}

/// The composited frames, available once the compositor has launched.
///
/// Dropping a received frame returns its buffer to the compositor.
pub(crate) type CompositorFrames = Arc<OnceLock<FrameReceiver>>;

/// Handles returned by `Compositor::new()` for wiring into streams.
pub(crate) struct CompositorHandles {
	pub frames: CompositorFrames,
	pub input: CompositorInput,
}

/// Unlaunched compositor — holds the handles' endpoints, can only be launched.
pub(crate) struct Compositor {
	config: CompositorConfig,
	context: CompositorContext,
	gpu: GpuContext,
	stop: ShutdownManager<SessionShutdownReason>,
	handles: CompositorHandles,
}

/// Launched compositor — can be queried, cannot be launched again.
///
/// This is a short-lived "ready" handle: Moonshine drops it once the display
/// names have been read, so it deliberately does not own the compositor. The
/// ferriscope compositor is owned by a supervisor thread that stops it when the
/// session shuts down.
pub(crate) struct LaunchedCompositor {
	ready: CompositorReady,
}

impl From<&SessionContext> for CompositorContext {
	fn from(ctx: &SessionContext) -> Self {
		Self {
			width: ctx.resolution.0,
			height: ctx.resolution.1,
			refresh_rate_millihz: ctx.refresh_rate_millihz,
			hdr: ctx.hdr,
			display_luminance: ctx
				.extensions
				.hdr_calibration
				.map(|calibration| calibration.display_luminance()),
			steam_integration: ctx.application.steam_integration,
			scale: ctx.extensions.scale(),
			shared_dir: None,
		}
	}
}

/// Build the `ferriscope` config for one session.
///
/// Moonshine spawns the hosted application itself (`Application::spawn`) once
/// the display is ready, so ferriscope must not spawn one (`command: None`).
/// `steam` follows the application's `steam_integration`, which also selects the Steam-controlled focus strategy, as
/// gamescope's `-e` does (`main.cpp:787`); without it Steam sizes Big Picture to
/// a default 1280x800 and never marks its overlay, so ferriscope would
/// composite it as a plain window at the origin.
fn build_ferriscope_config(
	config: &CompositorConfig,
	context: &CompositorContext,
	render_node: std::path::PathBuf,
	vulkan_instance: Option<ferriscope::VulkanInstance>,
) -> ferriscope::CompositorConfig {
	let steam = context.steam_integration;
	ferriscope::CompositorConfig {
		width: context.width,
		height: context.height,
		rate: f64::from(context.refresh_rate_millihz) / 1000.0,
		scale: context.scale,
		render_node,
		// The process-wide instance, so the Vulkan driver stays loaded between
		// sessions (see `crate::gpu`).
		vulkan_instance,
		xwayland: true,
		command: None,
		steam,
		// The performance overlay of Steam's Quick Access Menu, which Steam only offers with its gamescope integration.
		mangoapp: steam,
		mangoapp_dir: context.shared_dir.clone(),
		// HDR output needs both the host configuration and a client that can
		// display it.
		hdr: config.hdr && context.hdr,
		// Without it apps are told of a generic 1000 nit display.
		display_luminance: context.display_luminance.filter(|_| config.hdr && context.hdr),
		seat: ferriscope::SeatConfig {
			keyboard: (&config.keyboard).into(),
			..ferriscope::SeatConfig::default()
		},
		output: ferriscope::FrameOutput::Channel(ferriscope::ChannelOutput {
			pool_size: config.pool_size.max(1),
		}),
		..ferriscope::CompositorConfig::default()
	}
}

impl Compositor {
	pub fn new(
		config: CompositorConfig,
		context: CompositorContext,
		gpu: GpuContext,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> (Self, CompositorHandles) {
		let handles = CompositorHandles {
			frames: CompositorFrames::default(),
			input: CompositorInput::new(context.width, context.height).with_rate(context.refresh_rate_millihz),
		};
		let ours = CompositorHandles {
			frames: Arc::clone(&handles.frames),
			input: handles.input.clone(),
		};
		(
			Self {
				config,
				context,
				gpu,
				stop,
				handles: ours,
			},
			handles,
		)
	}

	pub fn launch(self) -> Result<LaunchedCompositor, ()> {
		let Self {
			config,
			context,
			gpu,
			stop,
			handles,
		} = self;

		// Resolve the render node before starting ferriscope so a missing GPU is
		// reported as a clean launch failure.
		let render_node = crate::healthcheck::find_render_node(&config.gpu).map_err(|e| {
			tracing::error!("Failed to find render node: {e}");
		})?;

		let vulkan_instance = gpu.compositor_instance().map_err(|e| {
			tracing::error!("Failed to create the compositor's Vulkan instance: {e}");
		})?;
		let ferriscope_config = build_ferriscope_config(&config, &context, render_node, Some(vulkan_instance));
		tracing::info!(
			steam = ferriscope_config.steam,
			width = ferriscope_config.width,
			height = ferriscope_config.height,
			rate = ferriscope_config.rate,
			"launching ferriscope compositor for session"
		);

		let (compositor, ferriscope_handles) = FerriscopeCompositor::launch(ferriscope_config).map_err(|e| {
			tracing::error!("Failed to launch ferriscope compositor: {e}");
		})?;

		let ferriscope_ready = match ferriscope_handles.ready.recv_timeout(READY_TIMEOUT) {
			Ok(ready) => ready,
			Err(e) => {
				tracing::warn!("Timed out waiting for the compositor to be ready: {e}");
				let _ = compositor.stop();
				return Err(());
			},
		};

		// A dropped frame returns its buffer through its own release guard, so
		// the explicit release channel is not needed.
		if handles.frames.set(ferriscope_handles.frames).is_err() {
			tracing::error!("Compositor was launched twice");
			let _ = compositor.stop();
			return Err(());
		}
		handles.input.connect(
			ferriscope_handles.input,
			(ferriscope_handles.mode, ferriscope_handles.pacing),
			(ferriscope_handles.clipboard, ferriscope_handles.copies),
			(ferriscope_handles.cursor, ferriscope_handles.cursor_updates),
			(ferriscope_handles.focus, ferriscope_handles.text_fields),
			ferriscope_handles.second_screen,
		);

		// `LaunchedCompositor` is a short-lived "ready" handle in Moonshine: it
		// is dropped once the display names have been read, so it must not own
		// the compositor. Hand ferriscope to a supervisor thread that blocks
		// until it exits, and ends the session if ferriscope stops on its own.
		// A task on the session's runtime stops ferriscope when the session
		// shuts down.
		//
		// The supervisor holds a delay token until ferriscope has fully stopped,
		// so the session's shutdown (and `stop_session`) waits for it. Without
		// it Moonshine could exit while ferriscope's thread was still tearing
		// down its renderer (with GL, NVIDIA's EGL exit handler crashed it).
		let delay = stop.delay_shutdown_token().map_err(|e| {
			tracing::error!("Failed to hold the session open for the compositor: {e:?}");
		})?;
		let stop_handle = compositor.stop_handle();
		let session_stop = stop.clone();
		std::thread::Builder::new()
			.name("compositor-supervisor".to_string())
			.spawn(move || {
				match compositor.wait() {
					Ok(()) => tracing::debug!("Compositor exited"),
					Err(e) => tracing::warn!("Compositor exited with an error: {e}"),
				}
				// If the session is not already shutting down, ferriscope stopped
				// on its own.
				if stop.trigger_shutdown(SessionShutdownReason::CompositorStopped).is_ok() {
					tracing::info!("Compositor stopped");
				}
				drop(delay);
			})
			.map_err(|e| {
				tracing::error!("Failed to spawn compositor supervisor: {e}");
			})?;
		tokio::spawn(async move {
			session_stop.wait_shutdown_triggered().await;
			stop_handle.stop();
		});

		let ready = CompositorReady {
			xdisplay: ferriscope_ready.xdisplay.unwrap_or(0),
			wayland_display: ferriscope_ready.wayland_display,
			hdr: ferriscope_ready.hdr,
			env: ferriscope_ready.env,
		};

		Ok(LaunchedCompositor { ready })
	}
}

impl LaunchedCompositor {
	pub fn ready(&self) -> &CompositorReady {
		&self.ready
	}
	pub fn hdr(&self) -> bool {
		self.ready.hdr
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn context() -> CompositorContext {
		CompositorContext {
			width: 2424,
			height: 1080,
			refresh_rate_millihz: 60_000,
			hdr: false,
			display_luminance: None,
			steam_integration: false,
			scale: 1.0,
			shared_dir: None,
		}
	}

	fn host() -> HostKeymap {
		HostKeymap {
			layout: "de".to_string(),
			variant: "nodeadkeys".to_string(),
			model: "pc105".to_string(),
			options: "caps:escape".to_string(),
		}
	}

	#[test]
	fn an_empty_layout_takes_the_host_keymap() {
		let resolved = KeyboardConfig::default().with_host_keymap(Some(&host()));
		assert_eq!(
			resolved,
			KeyboardConfig {
				layout: "de".to_string(),
				variant: "nodeadkeys".to_string(),
				model: "pc105".to_string(),
				options: Some("caps:escape".to_string()),
			}
		);
	}

	#[test]
	fn configured_fields_win_over_the_host() {
		let config = KeyboardConfig {
			variant: "neo".to_string(),
			options: Some(String::new()),
			..KeyboardConfig::default()
		};
		let resolved = config.with_host_keymap(Some(&host()));
		assert_eq!(resolved.layout, "de");
		assert_eq!(resolved.variant, "neo");
		assert_eq!(resolved.model, "pc105");
		assert_eq!(
			resolved.options.as_deref(),
			Some(""),
			"set options are kept, also empty ones"
		);
	}

	#[test]
	fn hdr_apps_target_the_client_display_when_it_was_measured() {
		let display = ferriscope::DisplayLuminance {
			min: 500,
			max: 600,
			max_frame_average: 240,
		};
		let forward = |config: &CompositorConfig, hdr: bool, display_luminance| {
			let context = CompositorContext {
				hdr,
				display_luminance,
				..context()
			};
			build_ferriscope_config(config, &context, "/dev/dri/renderD128".into(), None).display_luminance
		};
		let config = CompositorConfig::default();
		assert_eq!(forward(&config, true, Some(display)), Some(display));
		// Not measured: ferriscope's generic display.
		assert_eq!(forward(&config, true, None), None);
		// Only for an HDR session.
		assert_eq!(forward(&config, false, Some(display)), None);
		let sdr_host = CompositorConfig {
			hdr: false,
			..CompositorConfig::default()
		};
		assert_eq!(forward(&sdr_host, true, Some(display)), None);
	}

	#[test]
	fn the_ferriscope_config_matches_the_session() {
		let config = CompositorConfig::default();
		let forwarded = build_ferriscope_config(
			&config,
			&context(),
			std::path::PathBuf::from("/dev/dri/renderD128"),
			None,
		);
		assert_eq!(forwarded.width, 2424);
		assert_eq!(forwarded.height, 1080);
		assert_eq!(forwarded.rate, 60.0);
		assert!(forwarded.xwayland);
		assert!(matches!(
			&forwarded.output,
			ferriscope::FrameOutput::Channel(c) if c.pool_size == 3
		));
		assert!(forwarded.command.is_none(), "Moonshine spawns the app, not ferriscope");
	}

	/// Regression: the adapter must not leave ferriscope at a one-frame pool,
	/// which caps the hosted app at `1 / consumer_latency`. Three matches the
	/// legacy compositor's three-buffer decoupling.
	#[test]
	fn the_pool_defaults_to_three_frames_and_holds_at_least_one() {
		let pool = |config: &CompositorConfig| match build_ferriscope_config(
			config,
			&context(),
			"/dev/dri/renderD128".into(),
			None,
		)
		.output
		{
			ferriscope::FrameOutput::Channel(channel) => channel.pool_size,
			output => panic!("unexpected output {output:?}"),
		};
		assert_eq!(pool(&CompositorConfig::default()), 3);
		let empty = CompositorConfig {
			pool_size: 0,
			..CompositorConfig::default()
		};
		assert_eq!(pool(&empty), 1);
	}

	#[test]
	fn the_client_decides_the_scale() {
		let scaled = CompositorContext {
			scale: 1.5,
			..context()
		};
		let render_node = std::path::PathBuf::from("/dev/dri/renderD128");
		let forwarded = build_ferriscope_config(&CompositorConfig::default(), &scaled, render_node, None);
		assert_eq!(forwarded.scale, 1.5);
	}

	/// Regression: the Steam overlay rendered in the left letterbox under
	/// Moonshine+ferriscope because the adapter left ferriscope's Steam
	/// integration off. Steam then never tagged its Big Picture window
	/// `STEAM_OVERLAY` and kept a 1280x800 default, so ferriscope composited it
	/// as an unscaled window at the origin. Steam integration must follow the
	/// application's `steam_integration`, and select Steam-controlled focus.
	///
	/// A nested desktop, in turn, gets no keyboard with Steam integration on:
	/// only Steam and Steam game windows may take focus.
	#[test]
	fn the_application_decides_steam_integration() {
		let config = CompositorConfig::default();
		let render_node = std::path::PathBuf::from("/dev/dri/renderD128");

		let forwarded = build_ferriscope_config(&config, &context(), render_node.clone(), None);
		assert!(!forwarded.steam, "Steam integration is off by default");
		assert!(!forwarded.mangoapp, "no performance overlay without Steam integration");

		let on = CompositorContext {
			steam_integration: true,
			..context()
		};
		let forwarded = build_ferriscope_config(&config, &on, render_node, None);
		assert!(forwarded.steam);
		assert!(forwarded.mangoapp, "Steam's Quick Access Menu needs the overlay");
	}
}
