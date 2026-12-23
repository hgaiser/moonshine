//! Connects the web control panel (the `moonshine-ui` crate) to Moonshine.
//!
//! The control panel reads its data from a [`UiBackend`] and asks it to perform actions. Changes to
//! the configuration are written into `config.toml` with `toml_edit`, so the user's comments and
//! layout stay in place. Each setting takes effect now, at the next stream, or after a restart.

use crate::sandbox::profiles;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use async_shutdown::ShutdownManager;
use moonshine_ui::protocol::{
	Action, ApplicationForm, ApplicationInfo, DeviceInfo, FrameSample, HealthCheck, HealthInfo, LibraryApplication,
	OneTimePinInfo, PairingInfo, PairingLinkInfo, PairingRequestInfo, ProfileInfo, ScannedApplication, ScannerForm,
	ScannerInfo, ScannerKind, ServerInfo, SessionInfo, Setting, SettingOption, Snapshot, StatsEvent, StreamStart,
};
use moonshine_ui::stream::{
	ClientEvent, ServerEvent, StreamLink, StreamParams, StreamRequest, VideoCodec, VideoFrame, WebTransportCertificate,
};
use moonshine_ui::{Backend, LogBuffer, Network, Options, UiServer};
use serde_json::Value;
use tokio::sync::broadcast;
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table};

use crate::ShutdownReason;
use crate::app_scanner::{ApplicationManager, ApplicationScannerConfig};
use crate::clients::ClientManager;
use crate::config::Config;
use crate::gpu::GpuContext;
use crate::healthcheck::{self, CheckOutcome, HealthReport};
use crate::session::application::ApplicationConfig;
use crate::session::browser::{BrowserCommand, BrowserEvent, BrowserStream};
use crate::session::manager::{BrowserStreamRequest, SessionManager, SessionPhase, SessionSettings};
use crate::session::stream::audio::{AudioChannels, AudioConfig};
use crate::session::stream::video::{FrameStats, StreamEvent, StreamInfo, VideoDynamicRange, VideoFormat};
use crate::webserver::Webserver;

/// When a changed setting takes effect.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Effect {
	Now,
	NextStream,
	Restart,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
	Bool,
	Text,
	/// Text that removes the key when empty.
	OptionalText,
	Number,
	Range,
	/// A list of address ranges.
	Networks,
	/// One of a fixed set of strings: `(value, label)` pairs.
	Choice(&'static [(&'static str, &'static str)]),
}

struct SettingSpec {
	key: &'static str,
	path: &'static [&'static str],
	group: &'static str,
	label: &'static str,
	help: &'static str,
	kind: Kind,
	effect: Effect,
	unit: Option<&'static str>,
	min: i64,
	max: i64,
	placeholder: Option<&'static str>,
	advanced: bool,
	/// Shown, but only config.toml can change it.
	read_only: bool,
}

const fn setting(
	key: &'static str,
	path: &'static [&'static str],
	group: &'static str,
	label: &'static str,
	help: &'static str,
	kind: Kind,
	effect: Effect,
) -> SettingSpec {
	SettingSpec {
		key,
		path,
		group,
		label,
		help,
		kind,
		effect,
		unit: None,
		min: 0,
		max: i64::MAX,
		placeholder: None,
		advanced: false,
		read_only: false,
	}
}

const fn bounded(mut spec: SettingSpec, min: i64, max: i64, unit: Option<&'static str>) -> SettingSpec {
	spec.min = min;
	spec.max = max;
	spec.unit = unit;
	spec
}

const fn advanced(mut spec: SettingSpec) -> SettingSpec {
	spec.advanced = true;
	spec
}

const fn read_only(mut spec: SettingSpec) -> SettingSpec {
	spec.read_only = true;
	spec
}

const fn placeholder(mut spec: SettingSpec, text: &'static str) -> SettingSpec {
	spec.placeholder = Some(text);
	spec
}

const GENERAL: &str = "General";
const VIDEO: &str = "Video";
const INPUT: &str = "Keyboard and controllers";
const NETWORK: &str = "Network and access";
const DIAGNOSTICS: &str = "Diagnostics";

const SETTINGS: &[SettingSpec] = &[
	setting(
		"name",
		&["name"],
		GENERAL,
		"Computer name",
		"The name Moonlight shows.",
		Kind::Text,
		Effect::Restart,
	),
	setting(
		"enable_pairing",
		&["webserver", "enable_pairing"],
		GENERAL,
		"Allow new devices to pair",
		"Paired devices still work when this is off.",
		Kind::Bool,
		Effect::Now,
	),
	setting(
		"inhibit_sleep",
		&["inhibit_sleep"],
		GENERAL,
		"Keep the computer awake while streaming",
		"Blocks suspend during a stream.",
		Kind::Bool,
		Effect::NextStream,
	),
	setting(
		"allow_sleep",
		&["allow_sleep"],
		GENERAL,
		"Let devices put the computer to sleep",
		"Paired devices that may launch apps can suspend it while no stream runs.",
		Kind::Bool,
		Effect::Now,
	),
	setting(
		"allow_restart_shutdown",
		&["allow_restart_shutdown"],
		GENERAL,
		"Let devices restart and shut down the computer",
		"Paired devices that may launch apps can restart or shut it down while no stream runs.",
		Kind::Bool,
		Effect::Now,
	),
	setting(
		"hdr",
		&["compositor", "hdr"],
		VIDEO,
		"HDR",
		"Stream in HDR10 when the client and the game support it.",
		Kind::Bool,
		Effect::Restart,
	),
	placeholder(
		setting(
			"gpu",
			&["compositor", "gpu"],
			VIDEO,
			"GPU",
			"The render node that renders the stream. Empty selects one automatically.",
			Kind::OptionalText,
			Effect::NextStream,
		),
		"/dev/dri/renderD128",
	),
	bounded(
		setting(
			"fec_percentage",
			&["stream", "video", "fec_percentage"],
			VIDEO,
			"Error correction",
			"Extra packets that repair lost packets, for example on Wi-Fi. A higher value uses more bandwidth.",
			Kind::Range,
			Effect::NextStream,
		),
		0,
		100,
		Some("%"),
	),
	setting(
		"rate_control",
		&["stream", "video", "rate_control"],
		VIDEO,
		"Rate control",
		"How the encoder keeps to the bitrate. Variable bitrate sends frames that need fewer bits at their own size; constant bitrate can pad them with filler data on some drivers (RADV). Variable bitrate needs a driver that supports it.",
		Kind::Choice(&[("cbr", "Constant bitrate"), ("vbr", "Variable bitrate")]),
		Effect::NextStream,
	),
	setting(
		"dynamic_hdr",
		&["stream", "video", "dynamic_hdr"],
		VIDEO,
		"HDR data for each picture",
		"Measure how bright each HDR picture is, and tell the client's screen: as HDR10+, or as Dolby Vision for a Nightjar client that asks for it. A screen without them shows HDR10 as before. Costs a little GPU time for each picture.",
		Kind::Bool,
		Effect::NextStream,
	),
	setting(
		"adaptive_bitrate",
		&["stream", "video", "adaptive_bitrate"],
		VIDEO,
		"Lower the bitrate for the network",
		"For Nightjar clients: lower the bitrate when the network cannot carry it, and raise it again after.",
		Kind::Bool,
		Effect::NextStream,
	),
	setting(
		"encrypt",
		&["stream", "video", "encrypt"],
		VIDEO,
		"Encrypt video",
		"AES-128-GCM. Turn off only on a network you trust.",
		Kind::Bool,
		Effect::Restart,
	),
	setting(
		"microphone",
		&["stream", "audio", "microphone"],
		GENERAL,
		"Microphone",
		"Applications can record from the microphone of a browser stream. The browser asks for permission when an application starts to record.",
		Kind::Bool,
		Effect::NextStream,
	),
	setting(
		"keyboard_layout",
		&["compositor", "keyboard", "layout"],
		INPUT,
		"Keyboard layout",
		"XKB layout for the stream, for example us or de. Empty uses the host's layout.",
		Kind::Text,
		Effect::NextStream,
	),
	bounded(
		setting(
			"hold_ms",
			&["stream", "control", "gamepad", "home_button", "hold_ms"],
			INPUT,
			"Hold Back for Home",
			"Hold Back this long to press Home. 0 turns this off.",
			Kind::Number,
			Effect::NextStream,
		),
		0,
		10_000,
		Some("ms"),
	),
	setting(
		"suppress_home",
		&["stream", "control", "gamepad", "home_button", "suppress_home"],
		INPUT,
		"Ignore the controller's Home button",
		"Use this when the client device uses Home for itself.",
		Kind::Bool,
		Effect::NextStream,
	),
	setting(
		"motion_profile",
		&["stream", "control", "gamepad", "motion_profile"],
		INPUT,
		"Motion controls",
		"A controller of unknown type that has a gyroscope shows as this controller, so that applications get its motion. Off shows it as an Xbox controller without motion. Xbox, PlayStation and Switch controllers keep their own type, and a Steam Deck's own controller shows as a Steam Controller (with Moonlight 6.2 or later, outside the Deck's Game Mode).",
		Kind::Choice(&[
			("off", "Off"),
			("dualsense", "DualSense"),
			("dualshock4", "DualShock 4"),
			("switch_pro", "Switch Pro Controller"),
			("steam_controller", "Steam Controller (Steam and SDL only)"),
		]),
		Effect::NextStream,
	),
	// Deliberately read-only: whoever can open this page could otherwise turn browser streaming
	// on themselves. Only an edit of config.toml can turn it on or off.
	read_only(setting(
		"ui_streaming",
		&["ui", "streaming"],
		NETWORK,
		"Stream in the browser",
		"Play sessions in this page. Change it in config.toml ([ui] streaming); this page cannot change it, on purpose.",
		Kind::Bool,
		Effect::Restart,
	)),
	advanced(setting(
		"ui_allowed_networks",
		&["ui", "allowed_networks"],
		NETWORK,
		"Who can open this page",
		"Address ranges that can use this control panel.",
		Kind::Networks,
		Effect::Restart,
	)),
	advanced(setting(
		"address",
		&["address"],
		NETWORK,
		"Listen address",
		"Use 0.0.0.0 for IPv4 only, or :: for IPv4 and IPv6.",
		Kind::Text,
		Effect::Restart,
	)),
	advanced(bounded(
		setting(
			"http_port",
			&["webserver", "port"],
			NETWORK,
			"HTTP port",
			"Moonlight finds the computer on this port.",
			Kind::Number,
			Effect::Restart,
		),
		1,
		65535,
		None,
	)),
	advanced(bounded(
		setting(
			"ui_port",
			&["ui", "port"],
			NETWORK,
			"Control panel port",
			"The port of this page.",
			Kind::Number,
			Effect::Restart,
		),
		1,
		65535,
		None,
	)),
	advanced(bounded(
		setting(
			"max_packet_size",
			&["stream", "video", "max_packet_size"],
			NETWORK,
			"Maximum video packet size",
			"Lower it for VPNs such as Tailscale or WireGuard.",
			Kind::Number,
			Effect::Restart,
		),
		0,
		65_000,
		Some("bytes"),
	)),
	advanced(bounded(
		setting(
			"timeout",
			&["stream", "timeout"],
			NETWORK,
			"Disconnect timeout",
			"Close the stream when the client is silent this long.",
			Kind::Number,
			Effect::NextStream,
		),
		1,
		3600,
		Some("s"),
	)),
	advanced(bounded(
		setting(
			"pool_size",
			&["compositor", "pool_size"],
			DIAGNOSTICS,
			"Frame buffers",
			"Frames the encoder may hold at once.",
			Kind::Number,
			Effect::NextStream,
		),
		1,
		8,
		None,
	)),
	advanced(setting(
		"log_frame_spikes",
		&["stream", "video", "log_frame_spikes"],
		DIAGNOSTICS,
		"Log slow frames",
		"Write a warning when a frame takes longer than its frame time.",
		Kind::Bool,
		Effect::NextStream,
	)),
	advanced(placeholder(
		setting(
			"stats_socket",
			&["stats", "socket"],
			DIAGNOSTICS,
			"Stats socket",
			"Unix socket for external tools. Empty turns it off.",
			Kind::OptionalText,
			Effect::Restart,
		),
		"$XDG_RUNTIME_DIR/moonshine-stats.sock",
	)),
];

/// What the control panel needs to start.
pub struct UiContext {
	pub config: Config,
	pub config_path: PathBuf,
	pub session_manager: SessionManager,
	pub client_manager: ClientManager,
	pub application_manager: ApplicationManager,
	pub webserver: Webserver,
	/// The Vulkan objects the sessions use; the health checks probe them.
	pub gpu: GpuContext,
	pub health: Option<HealthReport>,
	pub supported_codecs: u32,
	pub hdr_supported: bool,
	/// Whether the GPU runs PyroWave, which the browser stream offers.
	pub pyrowave_supported: bool,
	pub logs: LogBuffer,
	/// Set when the user asks for a restart, before the shutdown starts.
	pub restart_requested: Arc<AtomicBool>,
	pub shutdown: ShutdownManager<ShutdownReason>,
}

/// Start the control panel, if the configuration enables it.
pub async fn spawn(context: UiContext) -> Result<Option<UiServer>, ()> {
	let ui = context.config.ui.clone();
	if !ui.enabled {
		return Ok(None);
	}

	let mut allowed = Vec::new();
	for range in &ui.allowed_networks {
		allowed.push(Network::parse(range).map_err(|e| tracing::error!("Invalid [ui] allowed_networks range: {e}"))?);
	}

	// Listen on loopback only, unless another address range may open the control panel.
	let listen: Vec<SocketAddr> = if allowed.iter().all(Network::is_loopback) {
		vec![
			SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), ui.port),
			SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), ui.port),
		]
	} else {
		(context.config.address.as_str(), ui.port)
			.to_socket_addrs()
			.map_err(|e| tracing::error!("Failed to resolve the control panel address: {e}"))?
			.collect()
	};

	let host = gethostname::gethostname().to_string_lossy().to_string();
	let mut host_names = vec![host.clone(), format!("{host}.local")];
	host_names.extend(
		context
			.config
			.ui
			.allowed_hosts
			.iter()
			.map(|name| name.trim().to_string()),
	);
	let stream_host = context
		.config
		.ui
		.stream_host
		.as_deref()
		.map(str::trim)
		.filter(|host| !host.is_empty())
		.map(|host| host.trim_start_matches('[').trim_end_matches(']').to_string());
	// The stream checks its own `Host` like the page does, so a configured name must be allowed.
	if let Some(name) = stream_host
		.as_ref()
		.filter(|host| host.parse::<std::net::IpAddr>().is_err())
		&& !host_names.iter().any(|known| known.eq_ignore_ascii_case(name))
	{
		host_names.push(name.clone());
	}

	// Streaming in the browser needs a secure page, so serve HTTPS when the certificate loads.
	let tls = match crate::tls::control_panel_tls_config(&context.config, &host_names) {
		Ok(tls) => Some(Arc::new(tls)),
		Err(()) => {
			tracing::warn!(
				"The control panel serves plain HTTP only, so it cannot stream to a browser on another computer."
			);
			None
		},
	};

	// WebTransport needs a certificate that the browser trusts, or a short-lived one that the page
	// pins by its hash.
	let stream_certificate = match (&context.config.ui.certificate, &context.config.ui.private_key) {
		(Some(certificate), Some(private_key)) => WebTransportCertificate::Files {
			certificate: certificate.clone(),
			private_key: private_key.clone(),
		},
		_ => WebTransportCertificate::SelfSigned {
			names: std::iter::once("localhost".to_string())
				.chain(host_names.iter().cloned())
				.collect(),
		},
	};

	let logs = context.logs.clone();
	let streaming = context.config.ui.streaming;
	let backend = Arc::new(UiBackend::new(context));
	let server = moonshine_ui::serve(
		backend,
		Options {
			listen,
			allowed_networks: allowed,
			host_names,
			tls,
			stream_certificate,
			stream_host,
			streaming,
		},
		logs,
	)
	.await
	.map_err(|e| tracing::error!("{e}"))?;

	Ok(Some(server))
}

pub struct UiBackend {
	/// The configuration Moonshine started with.
	startup: Config,
	/// The configuration as last saved.
	current: Mutex<Config>,
	config_path: PathBuf,
	/// Serializes changes to the configuration file.
	edit_lock: tokio::sync::Mutex<()>,
	session_manager: SessionManager,
	client_manager: ClientManager,
	application_manager: ApplicationManager,
	webserver: Webserver,
	gpu: GpuContext,
	health: Arc<Mutex<HealthInfo>>,
	gpu_name: String,
	supported_codecs: u32,
	hdr_supported: bool,
	pyrowave_supported: bool,
	logs: LogBuffer,
	stats_tx: broadcast::Sender<StatsEvent>,
	stream: Arc<Mutex<Option<StreamStart>>>,
	started: u64,
	restart_requested: Arc<AtomicBool>,
	shutdown: ShutdownManager<ShutdownReason>,
	/// Bytes on disk of each profile, measured in the background (a Steam profile can hold
	/// hundreds of GB, too much to walk for each snapshot).
	profile_sizes: Arc<Mutex<BTreeMap<String, u64>>>,
	/// Wakes the measuring task early.
	measure_profiles: Arc<tokio::sync::Notify>,
}

/// How often the profiles are measured.
const PROFILE_MEASURE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(600);

/// The one-time PIN that waits, with its pairing links and their QR codes.
fn one_time_pin_info(client_manager: &ClientManager, webserver: &Webserver) -> Option<OneTimePinInfo> {
	let shown = client_manager.one_time_pin()?;
	let links = webserver
		.pairing_links(&shown.pin, &shown.passphrase)
		.into_iter()
		.map(|(address, link)| PairingLinkInfo {
			address,
			qr_svg: qr_svg(&link),
			link,
		})
		.collect();
	let expires = std::time::SystemTime::now() + shown.left;
	Some(OneTimePinInfo {
		pin: shown.pin,
		passphrase: shown.passphrase,
		expires: unix(expires),
		links,
	})
}

/// A QR code of `text` as SVG, for the control panel.
fn qr_svg(text: &str) -> String {
	match qrcode::QrCode::new(text.as_bytes()) {
		Ok(code) => code
			.render::<qrcode::render::svg::Color>()
			.min_dimensions(200, 200)
			.quiet_zone(true)
			.build(),
		Err(e) => {
			tracing::warn!("Failed to make a QR code of the pairing link: {e}");
			String::new()
		},
	}
}

fn unix(time: SystemTime) -> u64 {
	time.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn health_info(report: &HealthReport) -> HealthInfo {
	HealthInfo {
		checked_at: unix(SystemTime::now()),
		running: false,
		checks: report
			.checks
			.iter()
			.map(|check| HealthCheck {
				name: check.name.to_string(),
				status: match check.outcome {
					CheckOutcome::Passed => "ok",
					CheckOutcome::Warning => "warn",
					CheckOutcome::Failed => "fail",
				}
				.to_string(),
				message: check.message.clone(),
			})
			.collect(),
	}
}

fn stream_start(info: &StreamInfo) -> StreamStart {
	StreamStart {
		width: info.width,
		height: info.height,
		fps: info.fps,
		bitrate_kbps: info.bitrate as u64 / 1000,
		codec: match info.video_format {
			VideoFormat::H264 => "H.264",
			VideoFormat::Hevc => "HEVC",
			VideoFormat::Av1 => "AV1",
			VideoFormat::PyroWave => "PyroWave",
		}
		.to_string(),
		hdr: info.dynamic_range == VideoDynamicRange::Hdr,
	}
}

fn micros(duration: std::time::Duration) -> u32 {
	duration.as_micros().min(u128::from(u32::MAX)) as u32
}

fn frame_sample(frame: &FrameStats) -> FrameSample {
	FrameSample {
		wait_us: micros(frame.channel_wait),
		import_us: micros(frame.import),
		convert_us: micros(frame.convert),
		encode_us: micros(frame.submit + frame.encode_wait),
		packetize_us: micros(frame.packetize),
		send_us: micros(frame.send),
		total_us: micros(frame.total),
		bytes: frame.encoded_bytes.min(u32::MAX as usize) as u32,
		key_frame: frame.is_key_frame,
	}
}

/// The codecs a Moonlight client can get (`codecs`, the health check's flags), and PyroWave for
/// the browser.
fn codec_names(codecs: u32, pyrowave: bool) -> Vec<String> {
	let mut names = Vec::new();
	if codecs & healthcheck::CODEC_H264 != 0 {
		names.push("H.264".to_string());
	}
	if codecs & (healthcheck::CODEC_HEVC | healthcheck::CODEC_HEVC_MAIN10) != 0 {
		names.push("HEVC".to_string());
	}
	if codecs & (healthcheck::CODEC_AV1_MAIN8 | healthcheck::CODEC_AV1_MAIN10) != 0 {
		names.push("AV1".to_string());
	}
	if pyrowave {
		names.push("PyroWave".to_string());
	}
	names
}

impl UiBackend {
	fn new(context: UiContext) -> Self {
		let health = context.health.as_ref().map(health_info).unwrap_or_default();
		let gpu_name = context
			.health
			.as_ref()
			.map(|report| report.gpu_name.clone())
			.unwrap_or_default();

		// Translate the video statistics into the control panel's terms.
		let (stats_tx, _) = broadcast::channel(1024);
		let stream = Arc::new(Mutex::new(None));
		let (current, mut events) = context.session_manager.join_stats();
		*stream.lock().unwrap_or_else(PoisonError::into_inner) = current.as_ref().map(stream_start);
		tokio::spawn({
			let stats_tx = stats_tx.clone();
			let stream = stream.clone();
			async move {
				loop {
					let event = match events.recv().await {
						Ok(StreamEvent::Started(info)) => {
							let start = stream_start(&info);
							*stream.lock().unwrap_or_else(PoisonError::into_inner) = Some(start.clone());
							StatsEvent::Started(start)
						},
						Ok(StreamEvent::Frame(frame)) => StatsEvent::Frame(frame_sample(&frame)),
						Ok(StreamEvent::Stopped) => {
							*stream.lock().unwrap_or_else(PoisonError::into_inner) = None;
							StatsEvent::Stopped
						},
						Err(broadcast::error::RecvError::Lagged(_)) => continue,
						Err(broadcast::error::RecvError::Closed) => break,
					};
					let _ = stats_tx.send(event);
				}
			}
		});

		let profile_sizes = Arc::new(Mutex::new(BTreeMap::new()));
		let measure_profiles = Arc::new(tokio::sync::Notify::new());
		tokio::spawn({
			let sizes = profile_sizes.clone();
			let wake = measure_profiles.clone();
			let session_manager = context.session_manager.clone();
			let shutdown = context.shutdown.clone();
			// The task must end at shutdown: its `SessionManager` clone holds the shutdown open.
			async move {
				let measure = async move {
					loop {
						// Walking a big profile competes with a game for disk access: wait until no
						// stream runs.
						while session_manager.status().await.is_some() {
							tokio::time::sleep(std::time::Duration::from_secs(30)).await;
						}
						let measured = tokio::task::spawn_blocking(|| {
							profiles::list()
								.into_iter()
								.map(|profile| (profile.name, profiles::disk_usage(&profile.path)))
								.collect::<BTreeMap<_, _>>()
						})
						.await
						.unwrap_or_default();
						*sizes.lock().unwrap_or_else(PoisonError::into_inner) = measured;
						let _ = tokio::time::timeout(PROFILE_MEASURE_INTERVAL, wake.notified()).await;
					}
				};
				let _ = shutdown.wrap_cancel(measure).await;
			}
		});

		Self {
			current: Mutex::new(context.config.clone()),
			startup: context.config,
			config_path: context.config_path,
			edit_lock: tokio::sync::Mutex::new(()),
			session_manager: context.session_manager,
			client_manager: context.client_manager,
			application_manager: context.application_manager,
			webserver: context.webserver,
			gpu: context.gpu,
			health: Arc::new(Mutex::new(health)),
			gpu_name,
			supported_codecs: context.supported_codecs,
			hdr_supported: context.hdr_supported,
			pyrowave_supported: context.pyrowave_supported,
			logs: context.logs,
			stats_tx,
			stream,
			started: unix(SystemTime::now()),
			restart_requested: context.restart_requested,
			shutdown: context.shutdown,
			profile_sizes,
			measure_profiles,
		}
	}

	/// The profiles on disk, and the ones that the configuration names.
	async fn profiles(&self, config: &Config) -> Vec<ProfileInfo> {
		let mut used_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
		for application in &config.applications {
			if let Some(name) = &application.profile {
				used_by.entry(name.clone()).or_default().push(application.title.clone());
			}
		}
		for scanner in &config.application_scanners {
			if let Some(name) = scanner.profile() {
				used_by
					.entry(name.to_string())
					.or_default()
					.push(format!("{} scanner", scanner_name(scanner)));
			}
		}
		for device in self.client_manager.paired_devices().unwrap_or_default() {
			if let Some(name) = device.steam_profile {
				let device = if device.name.is_empty() {
					default_device_name(&device.fingerprint)
				} else {
					device.name
				};
				used_by.entry(name).or_default().push(format!("Steam on {device}"));
			}
		}
		let on_disk: BTreeMap<String, PathBuf> = profiles::list().into_iter().map(|p| (p.name, p.path)).collect();
		let running = self
			.session_manager
			.get_session_context()
			.await
			.ok()
			.flatten()
			.and_then(|context| context.application.profile);
		let sizes = self
			.profile_sizes
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.clone();

		let mut names: Vec<String> = on_disk.keys().chain(used_by.keys()).cloned().collect();
		names.sort();
		names.dedup();
		names
			.into_iter()
			.filter(|name| profiles::validate_name(name).is_ok())
			.map(|name| ProfileInfo {
				path: on_disk
					.get(&name)
					.cloned()
					.or_else(|| profiles::profile_dir(&name).ok())
					.map(|path| path.display().to_string())
					.unwrap_or_default(),
				exists: on_disk.contains_key(&name),
				size: sizes.get(&name).copied(),
				used_by: used_by.remove(&name).unwrap_or_default(),
				in_use: running.as_deref() == Some(name.as_str()),
				name,
			})
			.collect()
	}

	async fn delete_profile(&self, name: &str) -> Result<String, String> {
		profiles::validate_name(name)?;
		let running = self
			.session_manager
			.get_session_context()
			.await
			.ok()
			.flatten()
			.and_then(|context| context.application.profile);
		if running.as_deref() == Some(name) {
			return Err(format!(
				"The running stream uses the profile \"{name}\". Stop the stream first."
			));
		}
		let owned = name.to_string();
		tokio::task::spawn_blocking(move || profiles::delete(&owned))
			.await
			.map_err(|e| format!("Failed to delete the profile: {e}"))??;
		self.profile_sizes
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.remove(name);
		self.measure_profiles.notify_one();
		tracing::info!("Deleted the profile {name}.");
		let config = self.current();
		let used = config.applications.iter().any(|a| a.profile.as_deref() == Some(name))
			|| config
				.application_scanners
				.iter()
				.any(|scanner| scanner.profile() == Some(name))
			|| self.client_manager.paired_devices().is_ok_and(|devices| {
				devices
					.iter()
					.any(|device| device.steam_profile.as_deref() == Some(name))
			});
		Ok(if used {
			format!("Deleted the profile \"{name}\". What uses it starts with a new, empty profile.")
		} else {
			format!("Deleted the profile \"{name}\".")
		})
	}

	fn current(&self) -> Config {
		self.current.lock().unwrap_or_else(PoisonError::into_inner).clone()
	}

	fn device_names(&self) -> BTreeMap<String, String> {
		self.client_manager
			.paired_devices()
			.unwrap_or_default()
			.into_iter()
			.map(|device| (device.fingerprint, device.name))
			.collect()
	}

	async fn session_info(&self) -> Option<(SessionInfo, Option<String>)> {
		let status = self.session_manager.status().await?;
		let device = status.client.as_ref().map(|fingerprint| {
			self.device_names()
				.get(fingerprint)
				.filter(|name| !name.is_empty())
				.cloned()
				.unwrap_or_else(|| default_device_name(fingerprint))
		});
		let info = SessionInfo {
			phase: match status.phase {
				SessionPhase::Initialized => "starting",
				SessionPhase::Launched => "waiting",
				SessionPhase::Active => "streaming",
			}
			.to_string(),
			application: status.context.application.title.clone(),
			device,
			width: status.context.resolution.0,
			height: status.context.resolution.1,
			fps: status.context.refresh_rate,
			hdr: status.context.hdr,
			audio_channels: status.context.audio_channels as u32,
			stream: status.stream.as_ref().map(stream_start),
			started: unix(status.started),
			browser_rejoin: status.browser_rejoin,
		};
		Some((info, status.client))
	}

	fn settings(&self, config: &Config) -> Vec<Setting> {
		let values = serde_json::to_value(config).unwrap_or(Value::Null);
		SETTINGS
			.iter()
			.map(|spec| {
				let mut value = spec.path.iter().fold(&values, |value, key| &value[*key]).clone();
				if value.is_null() && matches!(spec.kind, Kind::Text | Kind::OptionalText) {
					value = Value::String(String::new());
				}
				Setting {
					key: spec.key.to_string(),
					group: spec.group.to_string(),
					label: spec.label.to_string(),
					help: spec.help.to_string(),
					kind: match spec.kind {
						Kind::Bool => "bool",
						Kind::Text | Kind::OptionalText => "text",
						Kind::Number => "number",
						Kind::Range => "range",
						Kind::Networks => "list",
						Kind::Choice(_) => "choice",
					}
					.to_string(),
					value,
					options: match spec.kind {
						Kind::Choice(options) => options
							.iter()
							.map(|(value, label)| SettingOption {
								value: value.to_string(),
								label: label.to_string(),
							})
							.collect(),
						_ => Vec::new(),
					},
					effect: match spec.effect {
						Effect::Now => "now",
						Effect::NextStream => "next",
						Effect::Restart => "restart",
					}
					.to_string(),
					unit: spec.unit.map(str::to_string),
					min: matches!(spec.kind, Kind::Number | Kind::Range).then_some(spec.min),
					max: (matches!(spec.kind, Kind::Number | Kind::Range) && spec.max != i64::MAX).then_some(spec.max),
					placeholder: spec.placeholder.map(str::to_string),
					advanced: spec.advanced,
					read_only: spec.read_only,
				}
			})
			.collect()
	}

	/// Labels of the settings that differ from the running configuration and need a restart.
	fn restart_needed(&self, config: &Config) -> Vec<String> {
		let saved = serde_json::to_value(config).unwrap_or(Value::Null);
		let running = serde_json::to_value(&self.startup).unwrap_or(Value::Null);
		SETTINGS
			.iter()
			.filter(|spec| spec.effect == Effect::Restart)
			.filter(|spec| {
				let at = |value: &Value| spec.path.iter().fold(value, |value, key| &value[*key]).clone();
				at(&saved) != at(&running)
			})
			.map(|spec| spec.label.to_string())
			.collect()
	}

	/// Change the configuration file, then load it again and apply what can be applied now.
	async fn edit_config(
		&self,
		edit: impl FnOnce(&mut DocumentMut, &Config) -> Result<(), String>,
	) -> Result<Config, String> {
		let _guard = self.edit_lock.lock().await;
		let current = self.current();

		let text = std::fs::read_to_string(&self.config_path).unwrap_or_default();
		let mut document: DocumentMut = text
			.parse()
			.map_err(|e| format!("config.toml has a syntax error. Fix it in a text editor first: {e}"))?;
		edit(&mut document, &current)?;

		let text = document.to_string();
		toml::from_str::<Config>(&text).map_err(|e| format!("The change makes config.toml invalid: {e}"))?;
		write_atomically(&self.config_path, &text).map_err(|e| format!("Failed to save config.toml: {e}"))?;

		let config = Config::load_or_create(&self.config_path)
			.map_err(|()| "Saved config.toml, but failed to load it again. Check the logs.".to_string())?;
		*self.current.lock().unwrap_or_else(PoisonError::into_inner) = config.clone();

		self.webserver.set_pairing_enabled(config.webserver.enable_pairing);
		self.webserver.set_allow_sleep(config.allow_sleep);
		self.webserver.set_allow_restart_shutdown(config.allow_restart_shutdown);
		self.webserver.set_files(config.files.clone());
		if let Some(dvr) = self.session_manager.dvr().await {
			dvr.set_config(config.dvr.clone());
		}
		self.session_manager
			.update_settings(SessionSettings {
				compositor: config.compositor.clone(),
				video: config.stream.video.clone(),
				audio: config.stream.audio.clone(),
				control: config.stream.control.clone(),
				stream_timeout: config.stream.timeout,
				inhibit_sleep: config.inhibit_sleep,
				sandbox: config.sandbox.clone(),
			})
			.await;
		Ok(config)
	}

	async fn reload_applications(&self, config: &Config) {
		self.application_manager
			.reload(
				config.applications.clone(),
				config.application_scanners.clone(),
				config.hidden_applications.clone(),
			)
			.await;
	}

	async fn save_settings(&self, values: BTreeMap<String, Value>) -> Result<String, String> {
		let mut edits: Vec<(&SettingSpec, Value)> = Vec::new();
		for (key, value) in values {
			let spec = SETTINGS
				.iter()
				.find(|spec| spec.key == key)
				.ok_or_else(|| format!("Unknown setting '{key}'."))?;
			if spec.read_only {
				return Err(format!("'{}' can only be changed in config.toml.", spec.label));
			}
			edits.push((spec, validate_setting(spec, value)?));
		}

		let config = self
			.edit_config(|document, _| {
				for (spec, value) in edits {
					set_setting(document, spec, value);
				}
				Ok(())
			})
			.await?;

		let restart = self.restart_needed(&config);
		Ok(if restart.is_empty() {
			"Saved to config.toml.".to_string()
		} else {
			format!(
				"Saved to config.toml. Restart Moonshine to apply: {}.",
				restart.join(", ")
			)
		})
	}

	fn scanner_kinds(&self) -> Vec<ScannerKind> {
		SCANNER_KINDS
			.iter()
			.map(|kind| {
				let config = default_scanner(kind.kind);
				let default_path = config.as_ref().map(scanner_path).unwrap_or_default();
				let found = !default_path.is_empty() && default_path.lines().any(path_exists);
				ScannerKind {
					kind: kind.kind.to_string(),
					name: kind.name.to_string(),
					description: kind.description.to_string(),
					path_label: kind.path_label.to_string(),
					multiline: kind.kind == "desktop",
					default_path,
					found,
				}
			})
			.collect()
	}
}

fn default_device_name(fingerprint: &str) -> String {
	format!("Device {}", fingerprint.get(..4).unwrap_or(fingerprint).to_uppercase())
}

fn write_atomically(path: &Path, text: &str) -> std::io::Result<()> {
	let temporary = path.with_extension("toml.tmp");
	std::fs::write(&temporary, text)?;
	if let Ok(metadata) = std::fs::metadata(path) {
		let _ = std::fs::set_permissions(&temporary, metadata.permissions());
	}
	std::fs::rename(&temporary, path)
}

fn path_exists(path: &str) -> bool {
	shellexpand::full(path.trim()).is_ok_and(|path| Path::new(path.as_ref()).exists())
}

/// Whether `path` expands to an absolute path of a folder, as an application's working directory must.
fn path_is_dir(path: &str) -> bool {
	shellexpand::full(path.trim()).is_ok_and(|path| {
		let path = Path::new(path.as_ref());
		path.is_absolute() && path.is_dir()
	})
}

fn validate_setting(spec: &SettingSpec, value: Value) -> Result<Value, String> {
	let label = spec.label;
	match spec.kind {
		Kind::Bool => value
			.as_bool()
			.map(Value::Bool)
			.ok_or_else(|| format!("{label} must be on or off.")),
		Kind::Number | Kind::Range => {
			let number = value
				.as_i64()
				.or_else(|| value.as_f64().map(|n| n.round() as i64))
				.or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
				.ok_or_else(|| format!("{label} must be a whole number."))?;
			if number < spec.min || number > spec.max {
				return Err(format!("{label} must be between {} and {}.", spec.min, spec.max));
			}
			Ok(Value::from(number))
		},
		Kind::Text | Kind::OptionalText => {
			let text = value
				.as_str()
				.ok_or_else(|| format!("{label} must be text."))?
				.trim()
				.to_string();
			if spec.kind == Kind::Text && text.is_empty() {
				return Err(format!("{label} cannot be empty."));
			}
			if spec.key == "address" && text.parse::<IpAddr>().is_err() {
				return Err(format!("{label} must be an IP address, such as 0.0.0.0 or ::."));
			}
			Ok(Value::String(text))
		},
		Kind::Networks => {
			let ranges = value
				.as_array()
				.ok_or_else(|| format!("{label} must be a list."))?
				.iter()
				.map(|range| {
					let range = range.as_str().unwrap_or_default().trim();
					Network::parse(range).map(|_| Value::String(range.to_string()))
				})
				.collect::<Result<Vec<_>, _>>()?;
			if ranges.is_empty() {
				return Err(format!(
					"{label} needs at least one address range, such as 127.0.0.1/32."
				));
			}
			Ok(Value::Array(ranges))
		},
		Kind::Choice(options) => {
			let text = value.as_str().unwrap_or_default();
			options
				.iter()
				.find(|(value, _)| *value == text)
				.map(|(value, _)| Value::String(value.to_string()))
				.ok_or_else(|| {
					let labels: Vec<_> = options.iter().map(|(_, label)| *label).collect();
					format!("{label} must be one of: {}.", labels.join(", "))
				})
		},
	}
}

/// The table at `path`, created when it does not exist yet.
fn table_at<'a>(document: &'a mut DocumentMut, path: &[&str]) -> &'a mut Table {
	let new_table = || {
		// An implicit table writes no header of its own when it only holds other tables.
		let mut table = Table::new();
		table.set_implicit(true);
		Item::Table(table)
	};
	let mut table = document.as_table_mut();
	for key in path {
		let item = table.entry(key).or_insert_with(new_table);
		if !item.is_table() {
			*item = new_table();
		}
		table = item.as_table_mut().expect("item was just made a table");
	}
	table
}

/// Set `key` in `table`, keeping the comments and spacing around an existing value.
fn set_value(table: &mut Table, key: &str, value: impl Into<toml_edit::Value>) {
	let mut value = value.into();
	if let Some(existing) = table.get_mut(key).and_then(Item::as_value_mut) {
		*value.decor_mut() = existing.decor().clone();
		*existing = value;
	} else {
		table.insert(key, Item::Value(value));
	}
}

fn set_setting(document: &mut DocumentMut, spec: &SettingSpec, value: Value) {
	let (key, parents) = spec.path.split_last().expect("setting paths are not empty");
	let table = table_at(document, parents);
	match value {
		Value::Bool(value) => {
			set_value(table, key, value);
		},
		Value::Number(number) => {
			set_value(table, key, number.as_i64().unwrap_or_default());
		},
		Value::String(text) if text.is_empty() && spec.kind == Kind::OptionalText => {
			table.remove(key);
		},
		Value::String(text) => {
			set_value(table, key, text);
		},
		Value::Array(items) => {
			let array: toml_edit::Array = items.iter().filter_map(Value::as_str).collect();
			set_value(table, key, array);
		},
		_ => {},
	}
}

/// Serialize `value` into a TOML table for an array of tables. Nested tables become inline
/// tables, so the entry stays in one block wherever it lands in the file.
fn to_table(value: &impl serde::Serialize) -> Result<Table, String> {
	let text = toml::to_string(value).map_err(|e| format!("Failed to write the entry: {e}"))?;
	let document: DocumentMut = text.parse().map_err(|e| format!("Failed to write the entry: {e}"))?;
	let mut table = document.as_table().clone();
	table.set_position(None);
	let nested: Vec<String> = table
		.iter()
		.filter(|(_, item)| item.is_table())
		.map(|(key, _)| key.to_string())
		.collect();
	for key in nested {
		if let Some(Item::Table(inner)) = table.remove(&key) {
			let mut inline = inner.into_inline_table();
			inline.fmt();
			table.insert(&key, Item::Value(toml_edit::Value::InlineTable(inline)));
		}
	}
	Ok(table)
}

/// The array of tables under `key`. When the file does not have it, it is created from the
/// entries Moonshine uses now, which can be defaults.
fn array_of_tables<'a, T: serde::Serialize>(
	document: &'a mut DocumentMut,
	key: &str,
	current: &[T],
) -> Result<&'a mut ArrayOfTables, String> {
	if !document.as_table().get(key).is_some_and(Item::is_array_of_tables) {
		let mut array = ArrayOfTables::new();
		for entry in current {
			array.push(to_table(entry)?);
		}
		document.as_table_mut().insert(key, Item::ArrayOfTables(array));
	}
	Ok(document[key]
		.as_array_of_tables_mut()
		.expect("item was just made an array of tables"))
}

fn join_command(command: &[String]) -> String {
	shlex::try_join(command.iter().map(String::as_str)).unwrap_or_else(|_| command.join(" "))
}

fn split_command(line: &str, what: &str) -> Result<Vec<String>, String> {
	shlex::split(line).ok_or_else(|| format!("The {what} has an unclosed quote."))
}

fn command_lines(commands: &[Vec<String>]) -> String {
	commands
		.iter()
		.map(|command| join_command(command))
		.collect::<Vec<_>>()
		.join("\n")
}

fn parse_command_lines(text: &str, what: &str) -> Result<Vec<Vec<String>>, String> {
	text.lines()
		.map(str::trim)
		.filter(|line| !line.is_empty())
		.map(|line| split_command(line, what))
		.collect()
}

fn env_lines(env: &BTreeMap<String, String>) -> String {
	env.iter()
		.map(|(name, value)| format!("{name}={value}"))
		.collect::<Vec<_>>()
		.join("\n")
}

fn parse_env(text: &str) -> Result<BTreeMap<String, String>, String> {
	text.lines()
		.map(str::trim)
		.filter(|line| !line.is_empty())
		.map(|line| match line.split_once('=') {
			Some((name, value)) if !name.trim().is_empty() => Ok((name.trim().to_string(), value.to_string())),
			_ => Err(format!("'{line}' is not NAME=value.")),
		})
		.collect()
}

fn application_form(application: &ApplicationConfig) -> ApplicationForm {
	ApplicationForm {
		title: application.title.clone(),
		command: join_command(&application.command),
		boxart: application
			.boxart
			.as_ref()
			.map(|path| path.display().to_string())
			.unwrap_or_default(),
		working_directory: application
			.working_directory
			.as_ref()
			.map(|path| path.display().to_string())
			.unwrap_or_default(),
		steam_integration: application.steam_integration,
		pre_command: command_lines(&application.pre_command),
		post_command: command_lines(&application.post_command),
		env: env_lines(&application.env),
		profile: application.profile.clone().unwrap_or_default(),
		host_gamepads: application.host_gamepads,
	}
}

/// A profile name from a form: empty for none, otherwise checked.
fn parse_profile(text: &str) -> Result<Option<String>, String> {
	let name = text.trim();
	if name.is_empty() {
		return Ok(None);
	}
	profiles::validate_name(name)?;
	Ok(Some(name.to_string()))
}

fn apply_application_form(
	form: &ApplicationForm,
	mut application: ApplicationConfig,
) -> Result<ApplicationConfig, String> {
	application.title = form.title.trim().to_string();
	if application.title.is_empty() {
		return Err("Type a name for the application.".to_string());
	}
	application.command = split_command(&form.command, "command")?;
	if application.command.is_empty() {
		return Err("Type the command that starts the application.".to_string());
	}
	let boxart = form.boxart.trim();
	application.boxart = (!boxart.is_empty()).then(|| PathBuf::from(boxart));
	let working_directory = form.working_directory.trim();
	if !working_directory.is_empty() && !path_is_dir(working_directory) {
		return Err(format!(
			"Moonshine cannot find the folder {working_directory}. Type a full path, such as ~/Games/MyGame."
		));
	}
	application.working_directory = (!working_directory.is_empty()).then(|| PathBuf::from(working_directory));
	application.steam_integration = form.steam_integration;
	application.pre_command = parse_command_lines(&form.pre_command, "before-launch command")?;
	application.post_command = parse_command_lines(&form.post_command, "after-exit command")?;
	application.env = parse_env(&form.env)?;
	application.profile = parse_profile(&form.profile)?;
	application.host_gamepads = form.host_gamepads;
	Ok(application)
}

struct ScannerKindSpec {
	kind: &'static str,
	name: &'static str,
	description: &'static str,
	path_label: &'static str,
	/// The minimal configuration of a new scanner; serde fills in the rest.
	default: &'static str,
}

const SCANNER_KINDS: &[ScannerKindSpec] = &[
	ScannerKindSpec {
		kind: "steam",
		name: "Steam",
		description: "Installed games in your Steam libraries.",
		path_label: "Steam folder",
		default: r#"{"type":"steam","library":"$HOME/.local/share/Steam","command":["/usr/bin/steam","-steamos3","-bigpicture","steam://rungameid/{game_id}"]}"#,
	},
	ScannerKindSpec {
		kind: "desktop",
		name: "Desktop entries",
		description: "Apps from .desktop launchers, like your app menu.",
		path_label: "Folders",
		default: r#"{"type":"desktop","directories":["$HOME/.local/share/applications","/usr/share/applications"]}"#,
	},
	ScannerKindSpec {
		kind: "lutris",
		name: "Lutris",
		description: "Games in your Lutris library.",
		path_label: "Lutris database",
		default: r#"{"type":"lutris","command":["/usr/bin/lutris","lutris:rungame/{slug}"]}"#,
	},
	ScannerKindSpec {
		kind: "heroic",
		name: "Heroic",
		description: "Epic, GOG and Amazon games in Heroic.",
		path_label: "Heroic config folder",
		default: r#"{"type":"heroic","command":["heroic","--no-gui","heroic://launch?appName={app_name}&runner={runner}"]}"#,
	},
	ScannerKindSpec {
		kind: "epic",
		name: "Epic Games Launcher",
		description: "Games installed by the Epic Games Launcher.",
		path_label: "Epic data folder",
		default: r#"{"type":"epic","command":["epic-games-launcher","com.epicgames.launcher://apps/{app_id}?action=launch&silent=true"]}"#,
	},
	ScannerKindSpec {
		kind: "bottles",
		name: "Bottles",
		description: "Programs in your bottles.",
		path_label: "Bottles data folder",
		default: r#"{"type":"bottles","command":["bottles-cli","run","-b","{bottle}","--program-id","{program_id}"],"umu_command":["bottles-cli","umu","run","--game","{umu_game}"]}"#,
	},
	ScannerKindSpec {
		kind: "faugus",
		name: "Faugus Launcher",
		description: "Games in your Faugus Launcher library.",
		path_label: "Faugus data folder",
		default: r#"{"type":"faugus","command":["faugus-launcher","--game","{game_id}"]}"#,
	},
];

fn default_scanner(kind: &str) -> Option<ApplicationScannerConfig> {
	let spec = SCANNER_KINDS.iter().find(|spec| spec.kind == kind)?;
	serde_json::from_str(spec.default)
		.map_err(|e| tracing::warn!("Invalid default for the {kind} scanner: {e}"))
		.ok()
}

/// The name of a scanner's kind, as the control panel shows it.
fn scanner_name(config: &ApplicationScannerConfig) -> &'static str {
	let kind = scanner_kind(config);
	SCANNER_KINDS
		.iter()
		.find(|spec| spec.kind == kind)
		.map_or(kind, |spec| spec.name)
}

fn scanner_kind(config: &ApplicationScannerConfig) -> &'static str {
	match config {
		ApplicationScannerConfig::Steam(_) => "steam",
		ApplicationScannerConfig::Desktop(_) => "desktop",
		ApplicationScannerConfig::Lutris(_) => "lutris",
		ApplicationScannerConfig::Heroic(_) => "heroic",
		ApplicationScannerConfig::Epic(_) => "epic",
		ApplicationScannerConfig::Bottles(_) => "bottles",
		ApplicationScannerConfig::Faugus(_) => "faugus",
	}
}

/// The JSON key of the path a scanner reads.
fn scanner_path_key(kind: &str) -> &'static str {
	match kind {
		"steam" => "library",
		"desktop" => "directories",
		"lutris" => "pga_db",
		"heroic" => "config_dir",
		_ => "data_dir",
	}
}

fn scanner_path(config: &ApplicationScannerConfig) -> String {
	match config {
		ApplicationScannerConfig::Steam(config) => config.library.display().to_string(),
		ApplicationScannerConfig::Desktop(config) => config
			.directories
			.iter()
			.map(|directory| directory.display().to_string())
			.collect::<Vec<_>>()
			.join("\n"),
		ApplicationScannerConfig::Lutris(config) => config.pga_db.display().to_string(),
		ApplicationScannerConfig::Heroic(config) => config.config_dir.display().to_string(),
		ApplicationScannerConfig::Epic(config) => config.data_dir.display().to_string(),
		ApplicationScannerConfig::Bottles(config) => config.data_dir.display().to_string(),
		ApplicationScannerConfig::Faugus(config) => config.data_dir.display().to_string(),
	}
}

fn scanner_form(config: &ApplicationScannerConfig) -> ScannerForm {
	let (pre, post, env) = match config {
		ApplicationScannerConfig::Steam(c) => (&c.pre_command, &c.post_command, &c.env),
		ApplicationScannerConfig::Desktop(c) => (&c.pre_command, &c.post_command, &c.env),
		ApplicationScannerConfig::Lutris(c) => (&c.pre_command, &c.post_command, &c.env),
		ApplicationScannerConfig::Heroic(c) => (&c.pre_command, &c.post_command, &c.env),
		ApplicationScannerConfig::Epic(c) => (&c.pre_command, &c.post_command, &c.env),
		ApplicationScannerConfig::Bottles(c) => (&c.pre_command, &c.post_command, &c.env),
		ApplicationScannerConfig::Faugus(c) => (&c.pre_command, &c.post_command, &c.env),
	};
	ScannerForm {
		kind: scanner_kind(config).to_string(),
		path: scanner_path(config),
		include_terminal: matches!(config, ApplicationScannerConfig::Desktop(c) if c.include_terminal),
		include_hidden: matches!(config, ApplicationScannerConfig::Faugus(c) if c.include_hidden),
		pre_command: command_lines(pre),
		post_command: command_lines(post),
		env: env_lines(env),
		profile: config.profile().unwrap_or_default().to_string(),
	}
}

fn apply_scanner_form(form: &ScannerForm, base: ApplicationScannerConfig) -> Result<ApplicationScannerConfig, String> {
	let kind = scanner_kind(&base);
	let paths: Vec<String> = form
		.path
		.lines()
		.map(str::trim)
		.filter(|line| !line.is_empty())
		.map(str::to_string)
		.collect();
	if paths.is_empty() {
		return Err("Type the folder or file that the scanner reads.".to_string());
	}
	let profile = parse_profile(&form.profile)?;
	// With a profile, the scanner reads the path in the profile's home folder.
	let exists = |path: &str| {
		crate::app_scanner::resolve_path(Path::new(path.trim()), profile.as_deref()).is_ok_and(|path| path.exists())
	};
	if let Some(missing) = paths.iter().find(|path| !exists(path)) {
		return Err(match &profile {
			Some(name) => format!(
				"Moonshine cannot find {missing} in the profile \"{name}\". Start the launcher once with this profile, or type the place where it keeps its data."
			),
			None => format!(
				"Moonshine cannot find {missing}. Install the launcher, or type the place where it keeps its data."
			),
		});
	}

	let mut value = serde_json::to_value(&base).map_err(|e| format!("Failed to edit the scanner: {e}"))?;
	value[scanner_path_key(kind)] = if kind == "desktop" {
		Value::from(paths)
	} else {
		Value::from(paths[0].clone())
	};
	if kind == "desktop" {
		value["include_terminal"] = Value::Bool(form.include_terminal);
	}
	if kind == "faugus" {
		value["include_hidden"] = Value::Bool(form.include_hidden);
	}
	value["pre_command"] = serde_json::to_value(parse_command_lines(&form.pre_command, "before-launch command")?)
		.map_err(|e| e.to_string())?;
	value["post_command"] = serde_json::to_value(parse_command_lines(&form.post_command, "after-exit command")?)
		.map_err(|e| e.to_string())?;
	value["env"] = serde_json::to_value(parse_env(&form.env)?).map_err(|e| e.to_string())?;
	value["profile"] = match profile {
		Some(name) => Value::from(name),
		None => Value::Null,
	};
	serde_json::from_value(value).map_err(|e| format!("The scanner settings are not valid: {e}"))
}

impl Backend for UiBackend {
	async fn snapshot(&self) -> Snapshot {
		let config = self.current();
		let session = self.session_info().await;
		let streaming_client = session.as_ref().and_then(|(_, client)| client.clone());

		let devices = self
			.client_manager
			.paired_devices()
			.unwrap_or_default()
			.into_iter()
			.map(|device| DeviceInfo {
				streaming: streaming_client.as_deref() == Some(device.fingerprint.as_str()),
				name: if device.name.is_empty() {
					default_device_name(&device.fingerprint)
				} else {
					device.name
				},
				paired_at: device.paired_at.map(unix),
				last_seen: device.last_seen.map(unix),
				permissions: device.permissions.0,
				steam_profile: device.steam_profile.unwrap_or_default(),
				fingerprint: device.fingerprint,
			})
			.collect();

		let catalog = self.application_manager.catalog();
		let scanners = config
			.application_scanners
			.iter()
			.enumerate()
			.map(|(index, scanner)| ScannerInfo {
				index,
				form: scanner_form(scanner),
				applications: catalog
					.iter()
					.filter(|entry| entry.scanner == Some(index))
					.map(|entry| ScannedApplication {
						title: entry.application.title.clone(),
						hidden: entry.hidden,
					})
					.collect(),
			})
			.collect();

		// Before the literal: a lock guard in it must not live across this await.
		let profiles = self.profiles(&config).await;
		Snapshot {
			server: ServerInfo {
				name: self.startup.name.clone(),
				version: env!("CARGO_PKG_VERSION").to_string(),
				gpu: self.gpu_name.clone(),
				codecs: codec_names(self.supported_codecs, self.pyrowave_supported),
				hdr: self.hdr_supported,
				browser_streaming: self.startup.ui.streaming,
				address: self.startup.address.clone(),
				config_path: self.config_path.display().to_string(),
				started: self.started,
			},
			session: session.map(|(info, _)| info),
			health: self.health.lock().unwrap_or_else(PoisonError::into_inner).clone(),
			pairing: PairingInfo {
				enabled: self.webserver.pairing_enabled(),
				requests: self
					.client_manager
					.pairing_requests()
					.into_iter()
					.map(|request| PairingRequestInfo {
						id: request.id,
						since: unix(request.since),
						name: request.name,
						address: request.address.map(|address| address.to_string()).unwrap_or_default(),
					})
					.collect(),
				one_time: one_time_pin_info(&self.client_manager, &self.webserver),
			},
			devices,
			applications: config
				.applications
				.iter()
				.enumerate()
				.map(|(index, application)| ApplicationInfo {
					index,
					form: application_form(application),
				})
				.collect(),
			library: self
				.application_manager
				.applications()
				.iter()
				.map(|application| LibraryApplication {
					id: application.id(),
					title: application.title.clone(),
					boxart: application.boxart.is_some(),
				})
				.collect(),
			scanners,
			scanner_kinds: self.scanner_kinds(),
			scanned_at: self.application_manager.scanned_at().map(unix),
			settings: self.settings(&config),
			restart_needed: self.restart_needed(&config),
			profiles,
			show_guide: self.client_manager.persistent_state().show_guide().unwrap_or(true),
		}
	}

	async fn perform(&self, action: Action) -> Result<String, String> {
		match action {
			Action::StopSession => {
				self.session_manager
					.stop_session()
					.await
					.map_err(|()| "Failed to stop the stream. Check the logs.".to_string())?;
				Ok("Stream stopped.".to_string())
			},
			Action::SubmitPin { id, pin } => {
				if !crate::clients::is_valid_pin(&pin) {
					return Err("Type the 4 digits that Moonlight shows.".to_string());
				}
				self.client_manager.submit_pin(&id, &pin).map_err(|()| {
					"This pairing request is no longer waiting. Start pairing again in Moonlight.".to_string()
				})?;
				Ok("PIN sent. Moonlight finishes pairing. If the PIN was wrong, Moonlight shows an error.".to_string())
			},
			Action::DenyPairing { id } => {
				if !self.client_manager.deny_pairing(&id) {
					return Err("This pairing request is no longer waiting.".to_string());
				}
				Ok("Pairing request denied. The device is not paired.".to_string())
			},
			Action::CreateOneTimePin => {
				if !self.webserver.pairing_enabled() {
					return Err("Pairing is off. Allow new devices first.".to_string());
				}
				self.client_manager
					.create_one_time_pin()
					.map_err(|()| "Failed to make a one-time PIN. Check the logs.".to_string())?;
				Ok(
					"Type the PIN and the passphrase in Nightjar, or scan the code. They work once, for 3 minutes."
						.to_string(),
				)
			},
			Action::CancelOneTimePin => {
				self.client_manager.cancel_one_time_pin();
				Ok("The one-time PIN no longer works.".to_string())
			},
			Action::SetPairing { enabled } => {
				self.edit_config(|document, _| {
					set_value(table_at(document, &["webserver"]), "enable_pairing", enabled);
					Ok(())
				})
				.await?;
				Ok(if enabled {
					"New devices can pair.".to_string()
				} else {
					"Pairing is off.".to_string()
				})
			},
			Action::RenameDevice { fingerprint, name } => {
				match self.client_manager.rename_device(&fingerprint, &name) {
					Ok(true) => Ok("Saved.".to_string()),
					Ok(false) => Err("This device is no longer paired.".to_string()),
					Err(()) => Err("Failed to save the name. Check the logs.".to_string()),
				}
			},
			Action::SetPermissions {
				fingerprint,
				permissions,
			} => match self
				.client_manager
				.set_permissions(&fingerprint, crate::clients::Permissions(permissions))
			{
				Ok(true) => Ok(
					"Saved. A stream that runs keeps its permissions until the device starts or resumes it."
						.to_string(),
				),
				Ok(false) => Err("This device is no longer paired.".to_string()),
				Err(()) => Err("Failed to save the permissions. Check the logs.".to_string()),
			},
			Action::SetSteamProfile { fingerprint, profile } => {
				let profile = Some(profile.trim().to_string()).filter(|name| !name.is_empty());
				if let Some(name) = &profile {
					profiles::validate_name(name)?;
				}
				match self.client_manager.set_steam_profile(&fingerprint, profile) {
					Ok(true) => Ok("Saved. The next start of Steam from this device uses it.".to_string()),
					Ok(false) => Err("This device is no longer paired.".to_string()),
					Err(()) => Err("Failed to save the profile. Check the logs.".to_string()),
				}
			},
			Action::UnpairDevice { fingerprint } => {
				let streaming = self
					.session_manager
					.status()
					.await
					.is_some_and(|status| status.client.as_deref() == Some(fingerprint.as_str()));
				match self.client_manager.unpair_device(&fingerprint) {
					Ok(true) => {
						if streaming {
							let _ = self.session_manager.stop_session().await;
						}
						Ok("The device is unpaired.".to_string())
					},
					Ok(false) => Err("This device is no longer paired.".to_string()),
					Err(()) => Err("Failed to unpair the device. Check the logs.".to_string()),
				}
			},
			Action::SaveApplication { index, form } => {
				let config = self
					.edit_config(|document, current| {
						let base = index
							.and_then(|index| current.applications.get(index).cloned())
							.unwrap_or_default();
						let application = apply_application_form(&form, base)?;
						if current
							.applications
							.iter()
							.enumerate()
							.any(|(i, other)| Some(i) != index && other.title.eq_ignore_ascii_case(&application.title))
						{
							return Err(format!("An application named {} already exists.", application.title));
						}
						let table = to_table(&application)?;
						let array = array_of_tables(document, "application", &current.applications)?;
						match index {
							Some(index) => {
								let entry = array
									.get_mut(index)
									.ok_or_else(|| "This application no longer exists.".to_string())?;
								*entry = table;
							},
							None => array.push(table),
						}
						Ok(())
					})
					.await?;
				self.reload_applications(&config).await;
				Ok(format!(
					"Saved {}. Clients see it at their next refresh.",
					form.title.trim()
				))
			},
			Action::RemoveApplication { index } => {
				let config = self
					.edit_config(|document, current| {
						let array = array_of_tables(document, "application", &current.applications)?;
						if index >= array.len() {
							return Err("This application no longer exists.".to_string());
						}
						array.remove(index);
						Ok(())
					})
					.await?;
				self.reload_applications(&config).await;
				Ok("Removed from config.toml.".to_string())
			},
			Action::SaveScanner { index, form } => {
				let config = self
					.edit_config(|document, current| {
						let base = match index {
							Some(index) => current
								.application_scanners
								.get(index)
								.cloned()
								.ok_or_else(|| "This scanner no longer exists.".to_string())?,
							None => default_scanner(&form.kind)
								.ok_or_else(|| format!("Unknown scanner '{}'.", form.kind))?,
						};
						let scanner = apply_scanner_form(&form, base)?;
						let table = to_table(&scanner)?;
						let array = array_of_tables(document, "application_scanner", &current.application_scanners)?;
						match index {
							Some(index) => {
								*array
									.get_mut(index)
									.ok_or_else(|| "This scanner no longer exists.".to_string())? = table;
							},
							None => array.push(table),
						}
						Ok(())
					})
					.await?;
				self.reload_applications(&config).await;
				Ok("Saved. The scanner looked for applications again.".to_string())
			},
			Action::RemoveScanner { index } => {
				let config = self
					.edit_config(|document, current| {
						let array = array_of_tables(document, "application_scanner", &current.application_scanners)?;
						if index >= array.len() {
							return Err("This scanner no longer exists.".to_string());
						}
						array.remove(index);
						Ok(())
					})
					.await?;
				self.reload_applications(&config).await;
				Ok("The scanner is removed. Its applications are no longer listed.".to_string())
			},
			Action::SetHidden { title, hidden } => {
				let config = self
					.edit_config(|document, current| {
						let mut titles = current.hidden_applications.clone();
						titles.retain(|other| *other != title);
						if hidden {
							titles.push(title.clone());
						}
						titles.sort();
						if titles.is_empty() {
							document.as_table_mut().remove("hidden_applications");
						} else {
							let array: toml_edit::Array = titles.iter().map(String::as_str).collect();
							set_value(document.as_table_mut(), "hidden_applications", array);
						}
						Ok(())
					})
					.await?;
				self.application_manager.set_hidden(config.hidden_applications.clone());
				Ok(if hidden {
					format!("{title} is hidden. Clients stop showing it at their next refresh.")
				} else {
					format!("{title} is visible again.")
				})
			},
			Action::SaveSettings { values } => self.save_settings(values).await,
			Action::DeleteProfile { name } => self.delete_profile(&name).await,
			Action::SetGuide { enabled } => {
				self.client_manager
					.persistent_state()
					.set_show_guide(enabled)
					.map_err(|()| "Failed to save the guide setting. Check the logs.".to_string())?;
				// No message: the page shows the change itself.
				Ok(String::new())
			},
			Action::RunHealthCheck => {
				{
					let mut health = self.health.lock().unwrap_or_else(PoisonError::into_inner);
					if health.running {
						return Ok("The checks are already running.".to_string());
					}
					health.running = true;
				}
				let health = self.health.clone();
				let config = self.current();
				let gpu = self.gpu.clone();
				tokio::spawn(async move {
					let report = tokio::task::spawn_blocking(move || {
						healthcheck::run_healthcheck(Some(&config), &gpu, healthcheck::PortCheck::Skip)
					})
					.await;
					let mut health = health.lock().unwrap_or_else(PoisonError::into_inner);
					match report {
						Ok(report) => *health = health_info(&report),
						Err(e) => {
							tracing::warn!("Failed to run the health checks: {e}");
							health.running = false;
						},
					}
				});
				Ok("The checks run. This takes a few seconds.".to_string())
			},
			Action::Restart => {
				tracing::info!("Restart requested from the control panel.");
				self.restart_requested.store(true, Ordering::SeqCst);
				// Answer the request before the control panel stops.
				let shutdown = self.shutdown.clone();
				tokio::spawn(async move {
					tokio::time::sleep(std::time::Duration::from_millis(200)).await;
					let _ = shutdown.trigger_shutdown(ShutdownReason::AppQuit);
				});
				Ok("Moonshine restarts.".to_string())
			},
		}
	}

	fn stats(&self) -> (Option<StreamStart>, broadcast::Receiver<StatsEvent>) {
		let rx = self.stats_tx.subscribe();
		let current = self.stream.lock().unwrap_or_else(PoisonError::into_inner).clone();
		(current, rx)
	}

	async fn report(&self) -> String {
		use std::fmt::Write;

		let snapshot = self.snapshot().await;
		let mut report = String::new();
		let _ = writeln!(report, "Moonshine {}", snapshot.server.version);
		let _ = writeln!(report, "GPU: {}", snapshot.server.gpu);
		let _ = writeln!(report, "Codecs: {}", snapshot.server.codecs.join(", "));
		let _ = writeln!(report, "HDR: {}", snapshot.server.hdr);
		if let Ok(os) = std::fs::read_to_string("/etc/os-release")
			&& let Some(name) = os.lines().find_map(|line| line.strip_prefix("PRETTY_NAME="))
		{
			let _ = writeln!(report, "OS: {}", name.trim_matches('"'));
		}
		if let Ok(kernel) = std::fs::read_to_string("/proc/sys/kernel/osrelease") {
			let _ = writeln!(report, "Kernel: {}", kernel.trim());
		}

		let _ = writeln!(report, "\n## Health checks");
		for check in &snapshot.health.checks {
			let _ = writeln!(report, "[{}] {}: {}", check.status, check.name, check.message);
		}

		let _ = writeln!(report, "\n## Session");
		match &snapshot.session {
			Some(session) => {
				let _ = writeln!(
					report,
					"{} {} at {}x{}@{} (hdr: {})",
					session.phase, session.application, session.width, session.height, session.fps, session.hdr
				);
			},
			None => {
				let _ = writeln!(report, "None");
			},
		}

		let _ = writeln!(report, "\n## config.toml");
		let _ = writeln!(
			report,
			"{}",
			std::fs::read_to_string(&self.config_path).unwrap_or_else(|e| format!("Failed to read: {e}"))
		);

		let _ = writeln!(report, "\n## Log");
		for line in self.logs.tail(2000) {
			let _ = writeln!(
				report,
				"{} {:5} {}: {}",
				line.time, line.level, line.target, line.message
			);
		}
		report
	}

	async fn boxart(&self, id: i32) -> Option<(Vec<u8>, &'static str)> {
		let path = self.application_manager.find(id)?.boxart?;
		tokio::task::spawn_blocking(move || read_boxart(&path)).await.ok()?
	}

	async fn refresh(&self) {
		self.application_manager.refresh().await;
	}

	async fn start_stream(&self, request: StreamRequest) -> Result<StreamLink, String> {
		if request.width < 320 || request.height < 200 || request.width > 7680 || request.height > 4320 {
			return Err(format!(
				"A resolution of {}x{} is not supported.",
				request.width, request.height
			));
		}
		if !(10..=240).contains(&request.fps) {
			return Err(format!("A frame rate of {} is not supported.", request.fps));
		}
		let bitrate_kbps = request.bitrate_kbps.clamp(500, 500_000);
		let audio_channels = match request.audio_channels {
			2 => AudioChannels::Stereo,
			6 => AudioChannels::Surround51,
			8 => AudioChannels::Surround71,
			n => return Err(format!("{n} audio channels are not supported (only 2, 6 and 8).")),
		};

		// The codecs that both the browser and the GPU support in 10 bits, best first. H.264 has no
		// HDR here. PyroWave comes last: the browser offers it only when the user chose it.
		let codecs_10bit: Vec<VideoFormat> = [VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::Pyrowave]
			.into_iter()
			.filter(|codec| request.codecs_10bit.contains(codec))
			.filter(|codec| match codec {
				VideoCodec::Hevc => self.supported_codecs & healthcheck::CODEC_HEVC_MAIN10 != 0,
				VideoCodec::Pyrowave => self.pyrowave_supported,
				_ => self.supported_codecs & healthcheck::CODEC_AV1_MAIN10 != 0,
			})
			.map(video_format)
			.collect();
		if request.hdr && !self.hdr_supported {
			return Err("HDR is off on this computer (see [compositor] hdr and the health check).".to_string());
		}
		if request.hdr && codecs_10bit.is_empty() {
			return Err(
				"This browser and this computer have no 10-bit codec in common, so HDR is not possible.".to_string(),
			);
		}

		// The codecs that both the browser and the GPU support, best first.
		let codecs: Vec<VideoFormat> = [
			VideoCodec::Hevc,
			VideoCodec::H264,
			VideoCodec::Av1,
			VideoCodec::Pyrowave,
		]
		.into_iter()
		.filter(|codec| request.codecs.contains(codec))
		.filter(|codec| {
			let flags = match codec {
				VideoCodec::H264 => healthcheck::CODEC_H264,
				VideoCodec::Hevc => healthcheck::CODEC_HEVC,
				VideoCodec::Av1 => healthcheck::CODEC_AV1_MAIN8,
				VideoCodec::Pyrowave => return self.pyrowave_supported,
			};
			self.supported_codecs & flags != 0
		})
		.map(video_format)
		.collect();
		if codecs.is_empty() {
			return Err(format!(
				"This browser can decode none of the codecs this computer encodes ({}).",
				codec_names(self.supported_codecs, self.pyrowave_supported).join(", ")
			));
		}

		// A running session has its application; a new one needs a known application.
		let application = match self.application_manager.find(request.application_id) {
			Some(application) => application,
			None => match self.session_manager.status().await {
				Some(status) => status.context.application,
				None => return Err("The application does not exist (anymore).".to_string()),
			},
		};

		// Even sizes: the encoder works on 2x2 chroma blocks.
		let stream = self
			.session_manager
			.stream_to_browser(BrowserStreamRequest {
				application,
				application_id: request.application_id,
				width: request.width & !1,
				height: request.height & !1,
				fps: request.fps,
				// The bitrate is the whole stream's, like Moonlight's: FEC and audio fit within it.
				bitrate: crate::session::stream::video::video_bitrate_within(
					bitrate_kbps as usize * 1000,
					self.startup.stream.video.fec_percentage,
					AudioConfig::from_channels(audio_channels, 0, audio_channels == AudioChannels::Stereo)
						.stream_config
						.bitrate as usize,
				),
				codecs,
				codecs_10bit,
				hdr: request.hdr,
				yuv444: request.yuv444,
				audio_channels,
			})
			.await?;

		Ok(stream_link(stream, self.startup.stream.video.fec_percentage))
	}
}

fn video_format(codec: VideoCodec) -> VideoFormat {
	match codec {
		VideoCodec::H264 => VideoFormat::H264,
		VideoCodec::Hevc => VideoFormat::Hevc,
		VideoCodec::Av1 => VideoFormat::Av1,
		VideoCodec::Pyrowave => VideoFormat::PyroWave,
	}
}

/// Hand a session's browser stream to the control panel, in its terms.
fn stream_link(stream: BrowserStream, fec_percent: u8) -> StreamLink {
	let BrowserStream {
		video_format,
		hdr,
		width,
		height,
		fps,
		bitrate,
		audio_layout,
		audio_sample_rate,
		video,
		audio,
		events,
		commands,
	} = stream;

	let video = futures_util::stream::unfold(video, |mut video| async move {
		let frame = video.recv().await?;
		Some((
			VideoFrame {
				data: frame.data,
				key_frame: frame.key_frame,
				recovery: frame.recovery,
				number: frame.frame_number,
				captured_at: frame.captured_at,
			},
			video,
		))
	});
	let audio = futures_util::stream::unfold(audio, |mut audio| async move {
		let packet = audio.recv().await?;
		Some((packet, audio))
	});
	let events = futures_util::stream::unfold(events, |mut events| async move {
		let event = match events.recv().await? {
			BrowserEvent::Feedback(packet) => ServerEvent::Feedback(packet),
			BrowserEvent::Ended(reason) => ServerEvent::Ended(reason),
			BrowserEvent::Microphone(application) => ServerEvent::Microphone(application),
		};
		Some((event, events))
	});

	// The control panel's commands, in the session's terms. When the control panel drops its
	// sender, this task ends and drops the session's, which detaches the browser.
	let (commands_tx, mut commands_rx) = tokio::sync::mpsc::channel(256);
	tokio::spawn(async move {
		while let Some(event) = commands_rx.recv().await {
			let command = match event {
				ClientEvent::Start => BrowserCommand::Start,
				ClientEvent::Input(packet) => BrowserCommand::Input(packet),
				ClientEvent::RequestKeyFrame => BrowserCommand::RequestKeyFrame,
				ClientEvent::InvalidateReferenceFrames { first, last } => {
					BrowserCommand::InvalidateReferenceFrames { first, last }
				},
				ClientEvent::Microphone { sequence, data } => BrowserCommand::Microphone { sequence, data },
				ClientEvent::Stop => BrowserCommand::Stop,
				ClientEvent::Control { kind, body } => BrowserCommand::Control { kind, body },
			};
			if commands.send(command).await.is_err() {
				break;
			}
		}
	});

	StreamLink {
		params: StreamParams {
			codec: match video_format {
				VideoFormat::H264 => VideoCodec::H264,
				VideoFormat::Hevc => VideoCodec::Hevc,
				VideoFormat::Av1 => VideoCodec::Av1,
				VideoFormat::PyroWave => VideoCodec::Pyrowave,
			},
			hdr,
			width,
			height,
			fps,
			bitrate_kbps: (bitrate / 1000) as u32,
			fec_percent,
			audio_channels: audio_layout.channels as u8,
			audio_streams: audio_layout.streams,
			audio_coupled_streams: audio_layout.coupled_streams,
			audio_mapping: audio_layout.mapping[..audio_layout.channels as usize].to_vec(),
			audio_sample_rate,
		},
		video: Box::pin(video),
		audio: Box::pin(audio),
		events: Box::pin(events),
		commands: commands_tx,
	}
}

/// Read a box art image for the browser, as it is on disk: the page fits it in its tile. Only
/// raster images that browsers show (an SVG could carry scripts).
fn read_boxart(path: &Path) -> Option<(Vec<u8>, &'static str)> {
	let path = shellexpand::full(&path.to_string_lossy()).ok()?.into_owned();
	let bytes = std::fs::read(&path)
		.inspect_err(|e| tracing::debug!("Failed to read box art at '{path}': {e}"))
		.ok()?;
	let content_type = match image::guess_format(&bytes).ok()? {
		image::ImageFormat::Png => "image/png",
		image::ImageFormat::Jpeg => "image/jpeg",
		image::ImageFormat::WebP => "image/webp",
		image::ImageFormat::Gif => "image/gif",
		image::ImageFormat::Avif => "image/avif",
		image::ImageFormat::Bmp => "image/bmp",
		_ => return None,
	};
	Some((bytes, content_type))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn default_scanners_are_valid() {
		for spec in SCANNER_KINDS {
			let scanner = default_scanner(spec.kind).expect("default scanner parses");
			assert_eq!(scanner_kind(&scanner), spec.kind);
			assert!(!scanner_path(&scanner).is_empty());
		}
	}

	#[test]
	fn settings_edit_the_document_in_place() {
		let mut document: DocumentMut = "# My server\nname = \"old\" # keep\n\n[stream.video]\nport = 47998\n"
			.parse()
			.unwrap();
		let name = SETTINGS.iter().find(|spec| spec.key == "name").unwrap();
		let fec = SETTINGS.iter().find(|spec| spec.key == "fec_percentage").unwrap();
		let gpu = SETTINGS.iter().find(|spec| spec.key == "gpu").unwrap();
		set_setting(&mut document, name, Value::from("gaming-pc"));
		set_setting(&mut document, fec, Value::from(30));
		set_setting(&mut document, gpu, Value::from(""));

		let text = document.to_string();
		assert!(text.starts_with("# My server\n"));
		assert!(text.contains("name = \"gaming-pc\""));
		assert!(text.contains("fec_percentage = 30"));
		assert!(text.contains("port = 47998"));
		assert!(!text.contains("gpu"));
	}

	#[test]
	fn applications_with_nested_tables_stay_valid() {
		let mut document: DocumentMut =
			"[[application]]\ntitle = \"Desktop\"\ncommand = [\"true\"]\n\n[stream]\nport = 1\n"
				.parse()
				.unwrap();
		let application = ApplicationConfig {
			title: "Kodi".to_string(),
			command: vec!["kodi".to_string()],
			env: BTreeMap::from([("MANGOHUD".to_string(), "1".to_string())]),
			..Default::default()
		};
		let table = to_table(&application).unwrap();
		array_of_tables(&mut document, "application", &Vec::<ApplicationConfig>::new())
			.unwrap()
			.push(table);
		let hold = SETTINGS.iter().find(|spec| spec.key == "hold_ms").unwrap();
		set_setting(&mut document, hold, Value::from(500));

		let text = document.to_string();
		let config: Config = toml::from_str(&text).unwrap();
		assert_eq!(config.applications.len(), 2);
		assert_eq!(config.applications[1].env["MANGOHUD"], "1");
		assert_eq!(config.stream.control.gamepad.home_button.hold_ms, 500);
		assert!(!text.contains("[stream.control.gamepad]\n"), "{text}");
	}

	#[test]
	fn settings_are_validated() {
		let fec = SETTINGS.iter().find(|spec| spec.key == "fec_percentage").unwrap();
		assert!(validate_setting(fec, Value::from(101)).is_err());
		assert_eq!(validate_setting(fec, Value::from(25)).unwrap(), Value::from(25));

		let allowed = SETTINGS.iter().find(|spec| spec.key == "ui_allowed_networks").unwrap();
		assert!(validate_setting(allowed, serde_json::json!(["192.168.1.0/24"])).is_ok());
		assert!(validate_setting(allowed, serde_json::json!(["nope"])).is_err());
		assert!(validate_setting(allowed, serde_json::json!([])).is_err());

		let rate_control = SETTINGS.iter().find(|spec| spec.key == "rate_control").unwrap();
		assert_eq!(
			validate_setting(rate_control, Value::from("vbr")).unwrap(),
			Value::from("vbr")
		);
		assert!(validate_setting(rate_control, Value::from("abr")).is_err());
		assert!(validate_setting(rate_control, Value::from(1)).is_err());
	}

	#[test]
	fn every_choice_is_a_value_the_config_accepts() {
		for spec in SETTINGS {
			let Kind::Choice(options) = spec.kind else { continue };
			for (value, _) in options {
				let mut config = serde_json::to_value(Config::default()).unwrap();
				let (key, parents) = spec.path.split_last().unwrap();
				let table = parents.iter().fold(&mut config, |value, key| &mut value[*key]);
				table[*key] = Value::from(*value);
				assert!(
					serde_json::from_value::<Config>(config).is_ok(),
					"{} does not accept {value}",
					spec.key
				);
			}
		}
	}

	#[test]
	fn every_setting_exists_in_the_config() {
		let values = serde_json::to_value(Config::default()).unwrap();
		for spec in SETTINGS {
			if spec.kind == Kind::OptionalText {
				continue;
			}
			let value = spec.path.iter().fold(&values, |value, key| &value[*key]);
			assert!(!value.is_null(), "{} has no value at {:?}", spec.key, spec.path);
		}
	}

	#[test]
	fn application_forms_round_trip() {
		let folder = tempfile::tempdir().unwrap();
		let application = ApplicationConfig {
			title: "Steam".to_string(),
			command: vec!["/usr/bin/steam".to_string(), "steam://open/big picture".to_string()],
			working_directory: Some(folder.path().to_path_buf()),
			steam_integration: true,
			host_gamepads: true,
			pre_command: vec![vec!["echo".to_string(), "hi there".to_string()]],
			env: BTreeMap::from([("MANGOHUD".to_string(), "1".to_string())]),
			..Default::default()
		};
		let form = application_form(&application);
		let parsed = apply_application_form(&form, ApplicationConfig::default()).unwrap();
		assert_eq!(parsed.command, application.command);
		assert_eq!(parsed.working_directory, application.working_directory);
		assert!(parsed.steam_integration);
		assert!(parsed.host_gamepads);
		assert_eq!(parsed.pre_command, application.pre_command);
		assert_eq!(parsed.env, application.env);

		// An empty folder means the home folder; a missing one is refused.
		let form = ApplicationForm {
			working_directory: String::new(),
			..form
		};
		assert_eq!(
			apply_application_form(&form, ApplicationConfig::default())
				.unwrap()
				.working_directory,
			None
		);
		for folder in [folder.path().join("missing"), PathBuf::from("relative")] {
			let form = ApplicationForm {
				working_directory: folder.display().to_string(),
				..form.clone()
			};
			assert!(apply_application_form(&form, ApplicationConfig::default()).is_err());
		}
	}

	#[test]
	fn profiles_in_forms() {
		let application = ApplicationConfig {
			title: "Steam (Alice)".to_string(),
			command: vec!["steam".to_string()],
			profile: Some("alice".to_string()),
			..Default::default()
		};
		let form = application_form(&application);
		assert_eq!(form.profile, "alice");
		let parsed = apply_application_form(&form, ApplicationConfig::default()).unwrap();
		assert_eq!(parsed.profile.as_deref(), Some("alice"));

		// Empty is no profile; a name that is not a folder name is refused.
		for (text, expected) in [("", None), ("  bob ", Some("bob"))] {
			let form = ApplicationForm {
				profile: text.to_string(),
				..form.clone()
			};
			let parsed = apply_application_form(&form, ApplicationConfig::default()).unwrap();
			assert_eq!(parsed.profile.as_deref(), expected);
		}
		for text in ["../etc", "a/b", ".hidden"] {
			let form = ApplicationForm {
				profile: text.to_string(),
				..form.clone()
			};
			assert!(
				apply_application_form(&form, ApplicationConfig::default()).is_err(),
				"{text}"
			);
		}

		// Every scanner keeps its profile.
		let library = tempfile::tempdir().unwrap();
		let base = default_scanner("steam").unwrap();
		let form = ScannerForm {
			kind: "steam".to_string(),
			path: library.path().display().to_string(),
			profile: "alice".to_string(),
			..scanner_form(&base)
		};
		let parsed = apply_scanner_form(&form, base).unwrap();
		assert_eq!(scanner_form(&parsed).profile, "alice");
		let ApplicationScannerConfig::Steam(steam) = &parsed else {
			panic!("expected a Steam scanner, got {parsed:?}");
		};
		assert_eq!(steam.profile.as_deref(), Some("alice"));

		let config_dir = tempfile::tempdir().unwrap();
		let base = default_scanner("heroic").unwrap();
		let form = ScannerForm {
			kind: "heroic".to_string(),
			path: config_dir.path().display().to_string(),
			profile: "alice".to_string(),
			..scanner_form(&base)
		};
		let parsed = apply_scanner_form(&form, base.clone()).unwrap();
		assert_eq!(parsed.profile(), Some("alice"));
		assert_eq!(scanner_form(&parsed).profile, "alice");

		// A path in the home folder must exist in the profile's home folder.
		let form = ScannerForm {
			path: "~/.config/heroic-not-in-the-profile".to_string(),
			..form
		};
		let error = apply_scanner_form(&form, base).unwrap_err();
		assert!(error.contains("in the profile \"alice\""), "{error}");
	}

	#[test]
	fn faugus_scanner_forms_round_trip() {
		let data_dir = tempfile::tempdir().unwrap();
		let base = default_scanner("faugus").unwrap();
		let form = ScannerForm {
			kind: "faugus".to_string(),
			path: data_dir.path().display().to_string(),
			include_hidden: true,
			..scanner_form(&base)
		};
		let parsed = apply_scanner_form(&form, base).unwrap();
		let ApplicationScannerConfig::Faugus(config) = &parsed else {
			panic!("expected a Faugus scanner, got {parsed:?}");
		};
		assert_eq!(config.data_dir, data_dir.path());
		assert!(config.include_hidden);
		assert_eq!(config.command, ["faugus-launcher", "--game", "{game_id}"]);
		assert!(scanner_form(&parsed).include_hidden);
	}

	#[test]
	fn epic_scanner_forms_round_trip() {
		let data_dir = tempfile::tempdir().unwrap();
		let base = default_scanner("epic").unwrap();
		let form = ScannerForm {
			kind: "epic".to_string(),
			path: data_dir.path().display().to_string(),
			..scanner_form(&base)
		};
		let parsed = apply_scanner_form(&form, base).unwrap();
		let ApplicationScannerConfig::Epic(config) = &parsed else {
			panic!("expected an Epic scanner, got {parsed:?}");
		};
		assert_eq!(config.data_dir, data_dir.path());
		assert_eq!(
			config.command,
			[
				"epic-games-launcher",
				"com.epicgames.launcher://apps/{app_id}?action=launch&silent=true"
			]
		);
		assert_eq!(scanner_form(&parsed).path, data_dir.path().display().to_string());
	}
}
