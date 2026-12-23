use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_shutdown::ShutdownManager;
use serde::{Deserialize, Serialize};
use zbus::{Connection, Proxy};

pub fn default_launch_timeout() -> u64 {
	2
}

/// Configuration for a single application that can be launched in a session.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApplicationConfig {
	/// Title of the application.
	pub title: String,

	/// Path to a boxart image.
	pub boxart: Option<PathBuf>,

	/// The command to run.
	pub command: Vec<String>,

	/// The directory to start the application in. `~` and environment
	/// variables are expanded; the result has to be an absolute path to an
	/// existing directory. If not set, the application starts in the home
	/// directory.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub working_directory: Option<PathBuf>,

	/// Commands to run before launching the application.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub pre_command: Vec<Vec<String>>,

	/// Commands to run after the streaming session ends.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub post_command: Vec<Vec<String>>,

	/// Where the application's output goes, with systemd's `StandardOutput` names: `null` (the
	/// default), `journal`, `inherit` (Moonshine's own output), `file:<path>`, `append:<path>`
	/// or `truncate:<path>`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stdout: Option<String>,

	/// Where the application's error output goes, with the same values as `stdout`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stderr: Option<String>,

	/// Seconds after the launch in which an exit counts as a failed launch.
	#[serde(default = "default_launch_timeout")]
	pub launch_timeout_secs: u64,

	/// Steam integration, equivalent to gamescope's `-e`: Steam chooses which
	/// window is shown. Turn it on for Steam itself (Big Picture), so its
	/// overlay and focus contract work; leave it off (the default) for anything
	/// not launched through Steam, as with it on only Steam and Steam game
	/// windows can take focus. With it off, the application does not get
	/// `XDG_CURRENT_DESKTOP=gamescope` or `GAMESCOPE_WAYLAND_DISPLAY`, so Steam
	/// acts as on a desktop. Games from the Steam scanner have it on.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub steam_integration: bool,

	/// Extra environment variables for the application. They override the
	/// variables Moonshine sets, such as `DISPLAY`.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub env: BTreeMap<String, String>,

	/// A profile: the application runs with a home folder of its own
	/// (`~/.local/share/moonshine/profiles/<name>`), so for example Steam in
	/// the stream can use another account than Steam on the desktop.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub profile: Option<String>,

	/// Whether the application also gets the computer's own controllers, besides
	/// the stream's gamepads. Off by default.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub host_gamepads: bool,
	/// Limits on the application's stream, whatever the client asks for (`[application.stream_limits]`).
	#[serde(default, skip_serializing_if = "StreamLimits::is_empty")]
	pub stream_limits: StreamLimits,
	/// The game in its store, for one that a scanner found.
	#[serde(skip)]
	pub store: Option<crate::app_scanner::store::StoreGame>,
}

/// Limits the PC sets on an application's stream, whatever the client asks for. Nightjar shows
/// them as the PC's overrides for the game.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamLimits {
	/// The highest frame rate.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub max_fps: Option<u32>,
	/// The highest video bitrate, in kbit/s.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub max_bitrate_kbps: Option<u32>,
	/// With `false`, the stream stays SDR, also for a client that asks for HDR.
	#[serde(default = "allowed", skip_serializing_if = "Clone::clone")]
	pub hdr: bool,
}

fn allowed() -> bool {
	true
}

impl Default for StreamLimits {
	fn default() -> Self {
		Self {
			max_fps: None,
			max_bitrate_kbps: None,
			hdr: true,
		}
	}
}

impl StreamLimits {
	pub fn is_empty(&self) -> bool {
		*self == Self::default()
	}

	/// The settings a client cannot change, with Nightjar's names.
	pub fn locked_keys(&self) -> Vec<&'static str> {
		let mut keys = Vec::new();
		if self.max_fps.is_some() {
			keys.push("fps");
		}
		if self.max_bitrate_kbps.is_some() {
			keys.push("max_bitrate");
		}
		if !self.hdr {
			keys.push("hdr");
		}
		keys
	}

	/// A frame rate in mHz, within the limit.
	pub fn refresh_rate_millihz(&self, millihz: u32) -> u32 {
		self.max_fps
			.map_or(millihz, |max| millihz.min(max.max(1).saturating_mul(1000)))
	}

	/// A frame rate, within the limit.
	pub fn fps(&self, fps: u32) -> u32 {
		self.max_fps.map_or(fps, |max| fps.min(max.max(1)))
	}

	/// A bitrate in kbit/s, within the limit.
	pub fn bitrate_kbps(&self, kbps: usize) -> usize {
		self.max_bitrate_kbps.map_or(kbps, |max| kbps.min(max.max(1) as usize))
	}
}

impl Default for ApplicationConfig {
	fn default() -> Self {
		Self {
			title: String::new(),
			boxart: None,
			command: Vec::new(),
			working_directory: None,
			pre_command: Vec::new(),
			post_command: Vec::new(),
			stdout: None,
			stderr: None,
			launch_timeout_secs: default_launch_timeout(),
			steam_integration: false,
			env: BTreeMap::new(),
			profile: None,
			host_gamepads: false,
			stream_limits: StreamLimits::default(),
			store: None,
		}
	}
}

impl ApplicationConfig {
	pub fn id(&self) -> i32 {
		let mut hasher = DefaultHasher::new();
		self.title.hash(&mut hasher);
		// Clients only accept non-negative application IDs.
		(hasher.finish() as i32) & i32::MAX
	}

	/// Whether the application is Steam, or a game that Steam starts.
	pub fn runs_steam(&self) -> bool {
		let steam = |part: &String| part.starts_with("steam://");
		let program = self.command.first().and_then(|program| Path::new(program).file_name());
		program.is_some_and(|name| name == "steam") || self.command.iter().any(steam)
	}

	/// A UUID that stays with the title, as Apollo and Rubylight give their apps: the first 16
	/// bytes of the SHA-256 of the title, as a version 8 (custom) UUID.
	pub fn uuid(&self) -> String {
		use sha2::Digest;
		let digest = sha2::Sha256::digest(format!("moonshine-app:{}", self.title).as_bytes());
		let mut bytes: [u8; 16] = digest[..16].try_into().expect("16 bytes");
		bytes[6] = (bytes[6] & 0x0F) | 0x80;
		bytes[8] = (bytes[8] & 0x3F) | 0x80;
		let hex = hex::encode_upper(bytes);
		format!(
			"{}-{}-{}-{}-{}",
			&hex[..8],
			&hex[8..12],
			&hex[12..16],
			&hex[16..20],
			&hex[20..]
		)
	}
}

use crate::sandbox::{SandboxConfig, SandboxedApplication};
use crate::session::manager::SessionShutdownReason;

const SYSTEMD_BUS: &str = "org.freedesktop.systemd1";
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const SYSTEMD_MANAGER: &str = "org.freedesktop.systemd1.Manager";

/// Runtime context required to launch an application.
pub(crate) struct ApplicationContext {
	/// The socket of the session's PipeWire PulseAudio server.
	pub pulse_socket_path: PathBuf,
	/// The socket of the session's PipeWire.
	pub pipewire_socket_path: PathBuf,
	/// X11 display number reported by XWayland (e.g. `0` → `":0"`).
	pub xdisplay: u32,
	/// Wayland socket name reported by the compositor.
	pub wayland_display: String,
	/// The compositor's environment for the application (see
	/// `CompositorReady::env`).
	pub compositor_env: Vec<(String, String)>,
	/// Environment variables to pass on.
	pub extra_env: HashMap<String, String>,
	/// The sandbox settings for this session.
	pub sandbox: SandboxConfig,
	/// Names the session; tags its pads for the sandbox.
	pub session_name: String,
}

/// An application in its sandbox. Dropping it stops the application.
pub(crate) struct Application {
	config: ApplicationConfig,
	_sandbox: Box<SandboxedApplication>,
}

impl Application {
	pub async fn spawn(
		config: ApplicationConfig,
		context: ApplicationContext,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, ()> {
		if config.command.is_empty() {
			tracing::error!("Application command is empty.");
			return Err(());
		}
		let envs = make_envs(&context, &config.env, config.steam_integration)?;
		let working_directory = config
			.working_directory
			.as_deref()
			.map(resolve_working_directory)
			.transpose()?;

		let profile_home = match &config.profile {
			Some(name) => Some(crate::sandbox::profiles::profile_dir(name).map_err(|e| tracing::error!("{e}"))?),
			None => None,
		};
		if profile_home.is_none() {
			warn_about_host_steam(&config.command).await;
		}

		let mut all_envs = base_environment().await;
		all_envs.extend(envs);
		let sandbox = SandboxedApplication::spawn(
			crate::sandbox::LaunchSpec {
				sandbox: &context.sandbox,
				name: &config.title,
				session_name: &context.session_name,
				command: &config.command,
				envs: all_envs,
				working_directory,
				pre_commands: &config.pre_command,
				post_commands: &config.post_command,
				stdout: &config.stdout,
				stderr: &config.stderr,
				host_gamepads: config.host_gamepads,
				steam_integration: config.steam_integration,
				launch_timeout: Duration::from_secs(config.launch_timeout_secs),
				profile_home,
			},
			stop,
		)
		.await?;
		Ok(Self {
			config,
			_sandbox: Box::new(sandbox),
		})
	}
}

impl Application {
	/// What pauses the application's processes (Quick Suspend).
	pub fn suspender(&self) -> crate::sandbox::Suspender {
		self._sandbox.suspender()
	}
}

impl Drop for Application {
	fn drop(&mut self) {
		tracing::info!("Application '{}' is exiting.", self.config.title);
	}
}

/// The environment of the systemd user manager, the base for applications: it has `PATH`, `LANG`
/// and the variables the desktop imported. Without a user manager, Moonshine's own environment.
async fn base_environment() -> Vec<String> {
	let from_manager = async {
		let conn = Connection::session().await.ok()?;
		let proxy = Proxy::new(&conn, SYSTEMD_BUS, SYSTEMD_PATH, SYSTEMD_MANAGER)
			.await
			.ok()?;
		proxy.get_property::<Vec<String>>("Environment").await.ok()
	};
	match tokio::time::timeout(Duration::from_secs(2), from_manager).await {
		Ok(Some(environment)) if !environment.is_empty() => environment,
		_ => {
			tracing::debug!("No systemd user manager; the sandbox gets Moonshine's own environment.");
			std::env::vars().map(|(key, value)| format!("{key}={value}")).collect()
		},
	}
}

/// Log a warning when a Steam application starts while a Steam client runs outside Moonshine: the
/// launch then goes to that client, and the game starts on the desktop, not in the stream.
async fn warn_about_host_steam(command: &[String]) {
	if !command.iter().any(|part| part.contains("steam")) {
		return;
	}
	let running = tokio::task::spawn_blocking(crate::sandbox::host_steam_client_running)
		.await
		.unwrap_or(false);
	if running {
		tracing::warn!(
			"A Steam client is already running outside Moonshine. Steam sends the launch to that client, so the game starts on the desktop instead of in the stream. Close Steam on the desktop, or give the application a profile."
		);
	}
}

/// Build environment variables for the application based on the context (e.g. display, PulseAudio socket).
/// The variables that tell Steam it runs in a gamescope session. Without Steam
/// integration Moonshine leaves them out, so Steam acts as on a desktop (its
/// power menu has "Exit Big Picture Mode", not "Switch to Desktop").
const GAMESCOPE_SESSION_ENV: &[&str] = &["XDG_CURRENT_DESKTOP", "GAMESCOPE_WAYLAND_DISPLAY"];

/// The variables that make an app draw its text and controls at `percent` of their size, for the
/// toolkits that take one: Qt, GTK 3, Enlightenment and the Steam client's windows. A game
/// draws its own interface and does not look at them.
pub(crate) fn scale_envs(percent: u32) -> [(String, String); 5] {
	let factor = format!("{}", f64::from(percent) / 100.0);
	[
		("QT_SCALE_FACTOR", factor.clone()),
		// `GDK_SCALE` takes whole numbers only, and works under X11 only.
		("GDK_DPI_SCALE", factor.clone()),
		("ELM_SCALE", factor.clone()),
		("STEAM_FORCE_DESKTOPUI_SCALING", factor),
		("XCURSOR_SIZE", (24 * percent / 100).to_string()),
	]
	.map(|(key, value)| (key.to_string(), value))
}

fn make_envs(
	context: &ApplicationContext,
	config_env: &BTreeMap<String, String>,
	steam_integration: bool,
) -> Result<Vec<String>, ()> {
	// Build environment variables as "KEY=value" strings.
	let mut envs: Vec<String> = vec![
		format!("PULSE_SERVER=unix:{}", context.pulse_socket_path.display()),
		format!(
			"PULSE_RUNTIME_PATH={}",
			context
				.pulse_socket_path
				.parent()
				.ok_or_else(|| tracing::error!("Failed to get parent directory of PulseAudio socket."))?
				.to_string_lossy()
		),
		// Native PipeWire clients (and ALSA, through the PipeWire ALSA plugin) connect to the
		// session's PipeWire, also outside a sandbox.
		format!("PIPEWIRE_REMOTE={}", context.pipewire_socket_path.display()),
		format!("DISPLAY=:{}", context.xdisplay),
		format!("WAYLAND_DISPLAY={}", context.wayland_display),
		// Proton and SDL go through the session's PipeWire PulseAudio server, the path that is
		// tested most. Proton's winepipewire.drv and SDL's PipeWire backend also reach the session's
		// PipeWire through PIPEWIRE_REMOTE. SDL2 reads SDL_AUDIODRIVER, SDL3 reads SDL_AUDIO_DRIVER.
		"PROTON_USE_PIPEWIRE=0".to_string(),
		"SDL_AUDIODRIVER=pulseaudio".to_string(),
		"SDL_AUDIO_DRIVER=pulseaudio".to_string(),
	];

	// ferriscope's environment: the gamescope identity Steam uses for its
	// external-overlay mode, the ferriscope-wsi layer, and the HDR and
	// capability variables it actually backs.
	for (key, value) in &context.compositor_env {
		if !steam_integration && GAMESCOPE_SESSION_ENV.contains(&key.as_str()) {
			continue;
		}
		envs.push(format!("{key}={value}"));
	}

	for (key, value) in &context.extra_env {
		envs.push(format!("{key}={value}"));
	}

	// The application's own variables come last, so they win.
	for (key, value) in config_env {
		envs.push(format!("{key}={value}"));
	}

	Ok(envs)
}

/// Expand a configured working directory and check it before launch.
///
/// The path must be absolute and exist; checking here gives a clear error.
fn resolve_working_directory(directory: &Path) -> Result<String, ()> {
	let configured = directory.to_string_lossy();
	let expanded = shellexpand::full(&configured)
		.map_err(|e| tracing::error!("Failed to expand working directory {configured:?}: {e}"))?;
	let path = Path::new(expanded.as_ref());
	if !path.is_absolute() {
		tracing::error!("Working directory {path:?} is not an absolute path.");
		return Err(());
	}
	if !path.is_dir() {
		tracing::error!("Working directory {path:?} does not exist or is not a directory.");
		return Err(());
	}
	path.to_str()
		.map(str::to_string)
		.ok_or_else(|| tracing::error!("Working directory {path:?} is not valid UTF-8."))
}

#[cfg(test)]
mod tests {
	#[test]
	fn knows_steam_and_its_games() {
		let runs_steam = |command: &[&str]| {
			let command = command.iter().map(|part| part.to_string()).collect();
			ApplicationConfig {
				command,
				..Default::default()
			}
			.runs_steam()
		};
		assert!(runs_steam(&["/usr/bin/steam", "-bigpicture"]));
		assert!(runs_steam(&[
			"flatpak",
			"run",
			"com.valvesoftware.Steam",
			"steam://rungameid/70"
		]));
		assert!(!runs_steam(&["/usr/bin/steamlink"]));
		assert!(!runs_steam(&[]));
	}

	#[test]
	fn stream_limits() {
		let parsed: super::ApplicationConfig = toml::from_str(
			"title = \"Desktop\"\ncommand = [\"x\"]\n[stream_limits]\nmax_fps = 60\nmax_bitrate_kbps = 20000\nhdr = false\n",
		)
		.unwrap();
		let limits = parsed.stream_limits;
		assert_eq!(limits.locked_keys(), ["fps", "max_bitrate", "hdr"]);
		assert_eq!(limits.fps(120), 60);
		assert_eq!(limits.fps(30), 30);
		assert_eq!(limits.refresh_rate_millihz(119_880), 60_000);
		assert_eq!(limits.refresh_rate_millihz(59_940), 59_940);
		assert_eq!(limits.bitrate_kbps(80_000), 20_000);
		assert_eq!(limits.bitrate_kbps(10_000), 10_000);

		// Without limits, nothing changes, and nothing is written.
		let plain: super::ApplicationConfig = toml::from_str("title = \"Steam\"\ncommand = [\"x\"]\n").unwrap();
		assert!(plain.stream_limits.is_empty());
		assert!(plain.stream_limits.locked_keys().is_empty());
		assert_eq!(plain.stream_limits.fps(240), 240);
		assert!(!toml::to_string(&plain).unwrap().contains("stream_limits"));
		let written = toml::to_string(&parsed).unwrap();
		assert!(
			written.contains("max_fps = 60") && written.contains("hdr = false"),
			"{written}"
		);
	}

	#[test]
	fn an_app_uuid_stays_with_its_title() {
		let app = |title: &str| super::ApplicationConfig {
			title: title.to_string(),
			..Default::default()
		};
		let uuid = app("Steam").uuid();
		assert_eq!(uuid, app("Steam").uuid());
		assert_ne!(uuid, app("Desktop").uuid());
		let parts: Vec<&str> = uuid.split('-').collect();
		assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), [8, 4, 4, 4, 12]);
		assert!(parts[2].starts_with('8'));
		assert!(matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'A' | b'B'));
	}

	use super::{ApplicationConfig, ApplicationContext, make_envs, resolve_working_directory};
	use std::collections::{BTreeMap, HashMap};
	use std::path::{Path, PathBuf};

	#[test]
	fn test_working_directory_is_optional() {
		let unset: ApplicationConfig = toml::from_str("title = \"Game\"\ncommand = [\"g\"]").unwrap();
		assert_eq!(unset.working_directory, None);
		let set: ApplicationConfig =
			toml::from_str("title = \"Game\"\ncommand = [\"g\"]\nworking_directory = \"~/Games/Game\"").unwrap();
		assert_eq!(set.working_directory, Some(PathBuf::from("~/Games/Game")));
	}

	#[test]
	fn test_working_directory_is_expanded_and_checked() {
		let tempdir = tempfile::tempdir().unwrap();
		let directory = tempdir.path().to_str().unwrap();
		assert_eq!(resolve_working_directory(tempdir.path()), Ok(directory.to_string()));

		let home = dirs::home_dir().unwrap();
		assert_eq!(
			resolve_working_directory(Path::new("~")),
			Ok(home.to_str().unwrap().to_string())
		);

		assert!(resolve_working_directory(Path::new("relative/directory")).is_err());
		assert!(resolve_working_directory(&tempdir.path().join("missing")).is_err());
		let file = tempdir.path().join("file");
		std::fs::write(&file, b"").unwrap();
		assert!(resolve_working_directory(&file).is_err());
	}

	#[test]
	fn test_steam_integration_defaults_to_off() {
		let unset: ApplicationConfig = toml::from_str("title = \"Game\"\ncommand = [\"g\"]").unwrap();
		assert!(!unset.steam_integration);
		let off: ApplicationConfig =
			toml::from_str("title = \"Desktop\"\ncommand = [\"d\"]\nsteam_integration = false").unwrap();
		assert!(!off.steam_integration);
	}

	fn test_context() -> ApplicationContext {
		ApplicationContext {
			pulse_socket_path: PathBuf::from("/run/user/1000/moonshine/pulse/native"),
			pipewire_socket_path: PathBuf::from("/run/user/1000/moonshine/pipewire-0"),
			xdisplay: 0,
			wayland_display: "wayland-1".to_string(),
			compositor_env: Vec::new(),
			extra_env: HashMap::new(),
			sandbox: Default::default(),
			session_name: "moonshine".to_string(),
		}
	}

	#[test]
	fn application_env_comes_after_the_moonshine_variables() {
		let env = BTreeMap::from([("COSMIC_BACKEND".to_string(), "winit".to_string())]);

		let envs = make_envs(&test_context(), &env, false).unwrap();

		assert_eq!(envs.last().map(String::as_str), Some("COSMIC_BACKEND=winit"));
		assert!(envs.contains(&"DISPLAY=:0".to_string()));
	}

	#[test]
	fn gamescope_session_env_follows_steam_integration() {
		let context = ApplicationContext {
			compositor_env: vec![
				("XDG_CURRENT_DESKTOP".to_string(), "gamescope".to_string()),
				("GAMESCOPE_WAYLAND_DISPLAY".to_string(), "wayland-1".to_string()),
				("ENABLE_FERRISCOPE_WSI".to_string(), "1".to_string()),
			],
			..test_context()
		};

		let off = make_envs(&context, &BTreeMap::new(), false).unwrap();
		assert!(!off.iter().any(|e| e.starts_with("XDG_CURRENT_DESKTOP=")));
		assert!(!off.iter().any(|e| e.starts_with("GAMESCOPE_WAYLAND_DISPLAY=")));
		assert!(off.contains(&"ENABLE_FERRISCOPE_WSI=1".to_string()));

		let on = make_envs(&context, &BTreeMap::new(), true).unwrap();
		assert!(on.contains(&"XDG_CURRENT_DESKTOP=gamescope".to_string()));
		assert!(on.contains(&"GAMESCOPE_WAYLAND_DISPLAY=wayland-1".to_string()));
	}

	#[test]
	fn application_env_is_read_from_toml() {
		let config: ApplicationConfig = toml::from_str(
			r#"
			title = "COSMIC"
			command = ["/usr/bin/start-cosmic"]
			env = { COSMIC_BACKEND = "winit" }
			"#,
		)
		.unwrap();

		assert_eq!(config.env.get("COSMIC_BACKEND").map(String::as_str), Some("winit"));
	}
}
