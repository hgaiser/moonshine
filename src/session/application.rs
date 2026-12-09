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
}

use crate::sandbox::{SandboxConfig, SandboxedApplication};
use crate::session::manager::SessionShutdownReason;

const SYSTEMD_BUS: &str = "org.freedesktop.systemd1";
const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
const SYSTEMD_MANAGER: &str = "org.freedesktop.systemd1.Manager";

/// Runtime context required to launch an application.
pub(crate) struct ApplicationContext {
	/// Path to the PulseAudio socket created by the audio stream.
	pub pulse_socket_path: PathBuf,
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
		let alsa_config_path = prepare_alsa_config(&context.pulse_socket_path, &config.env);
		let envs = make_envs(
			&context,
			&config.env,
			config.steam_integration,
			alsa_config_path.as_deref(),
		)?;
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

const ALSA_PULSE_PLUGIN: &str = "libasound_module_pcm_pulse.so";

const ALSA_PLUGIN_DIRS: &[&str] = &[
	"/usr/lib/x86_64-linux-gnu/alsa-lib",
	"/usr/lib64/alsa-lib",
	"/usr/lib/alsa-lib",
	"/usr/lib/aarch64-linux-gnu/alsa-lib",
	"/usr/lib/i386-linux-gnu/alsa-lib",
];

/// Standalone ALSA configuration that routes the default PCM and CTL devices to
/// Moonshine's PulseAudio server.
///
/// Intentionally omits `</usr/share/alsa/alsa.conf>` and `@hooks`: on PipeWire
/// systems, including the system ALSA config re-runs `/etc/alsa/conf.d/*` hooks
/// (such as `99-pipewire-default.conf`), which overwrite `pcm.!default` back to
/// the host PipeWire daemon that is hidden from the sandbox.
const ALSA_PULSE_CONF: &str = "\
pcm.pulse {
\ttype pulse
\thint {
\t\tshow on
\t\tdescription \"Moonshine PulseAudio\"
\t}
}
ctl.pulse {
\ttype pulse
}
pcm.!default {
\ttype pulse
\thint {
\t\tshow on
\t\tdescription \"Moonshine PulseAudio\"
\t}
}
ctl.!default {
\ttype pulse
}
";

fn make_envs(
	context: &ApplicationContext,
	config_env: &BTreeMap<String, String>,
	steam_integration: bool,
	alsa_config_path: Option<&Path>,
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
		format!("DISPLAY=:{}", context.xdisplay),
		format!("WAYLAND_DISPLAY={}", context.wayland_display),
		// Force Proton to use winepulse.drv instead of winepipewire.drv,
		// so it respects PULSE_SERVER and routes audio through Moonshine.
		"PROTON_USE_PIPEWIRE=0".to_string(),
		// The same for SDL, which prefers PipeWire: its PulseAudio backend follows PULSE_SERVER.
		// SDL2 reads SDL_AUDIODRIVER, SDL3 reads SDL_AUDIO_DRIVER.
		"SDL_AUDIODRIVER=pulseaudio".to_string(),
		"SDL_AUDIO_DRIVER=pulseaudio".to_string(),
	];

	// Route ALSA-only applications (e.g. Rust/cpal) into Moonshine's PulseAudio server
	// instead of the host PipeWire ALSA default that is unreachable from the sandbox.
	if let Some(path) = alsa_config_path {
		envs.push(format!("ALSA_CONFIG_PATH={}", path.display()));
	}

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

/// Locate the ALSA PulseAudio PCM plugin (`libasound_module_pcm_pulse.so`) on the host.
pub(crate) fn find_alsa_pulse_plugin() -> Option<PathBuf> {
	let mut dirs = Vec::new();
	if let Ok(env_dir) = std::env::var("ALSA_PLUGIN_DIR") {
		for entry in env_dir.split(':').filter(|s| !s.is_empty()) {
			dirs.push(PathBuf::from(entry));
		}
	}
	dirs.extend(ALSA_PLUGIN_DIRS.iter().map(PathBuf::from));
	find_alsa_pulse_plugin_in(&dirs)
}

fn find_alsa_pulse_plugin_in(search_dirs: &[PathBuf]) -> Option<PathBuf> {
	search_dirs
		.iter()
		.map(|dir| dir.join(ALSA_PULSE_PLUGIN))
		.find(|candidate| candidate.is_file())
}

/// Write a standalone ALSA PulseAudio config inside the session's PulseAudio runtime directory.
/// That directory is already bind-mounted into the sandbox.
fn write_alsa_pulse_config(pulse_dir: &Path) -> std::io::Result<PathBuf> {
	let path = pulse_dir.join("alsa.conf");
	std::fs::write(&path, ALSA_PULSE_CONF)?;
	Ok(path)
}

/// Prepare a session-scoped ALSA config when the PulseAudio ALSA plugin is installed and
/// the application has not configured its own `ALSA_CONFIG_PATH`.
fn prepare_alsa_config(pulse_socket_path: &Path, config_env: &BTreeMap<String, String>) -> Option<PathBuf> {
	if config_env.contains_key("ALSA_CONFIG_PATH") {
		return None;
	}
	if find_alsa_pulse_plugin().is_none() {
		tracing::debug!("ALSA PulseAudio plugin ({ALSA_PULSE_PLUGIN}) not found; leaving ALSA_CONFIG_PATH unset.");
		return None;
	}
	let pulse_dir = pulse_socket_path.parent()?;
	match write_alsa_pulse_config(pulse_dir) {
		Ok(path) => Some(path),
		Err(e) => {
			tracing::warn!("Failed to write ALSA PulseAudio config in {}: {e}", pulse_dir.display());
			None
		},
	}
}

#[cfg(test)]
mod tests {
	use super::{
		ApplicationConfig, ApplicationContext, find_alsa_pulse_plugin_in, make_envs, resolve_working_directory,
		write_alsa_pulse_config,
	};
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

		let envs = make_envs(&test_context(), &env, false, None).unwrap();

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

		let off = make_envs(&context, &BTreeMap::new(), false, None).unwrap();
		assert!(!off.iter().any(|e| e.starts_with("XDG_CURRENT_DESKTOP=")));
		assert!(!off.iter().any(|e| e.starts_with("GAMESCOPE_WAYLAND_DISPLAY=")));
		assert!(off.contains(&"ENABLE_FERRISCOPE_WSI=1".to_string()));

		let on = make_envs(&context, &BTreeMap::new(), true, None).unwrap();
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

	#[test]
	fn alsa_config_path_is_passed_and_overridable() {
		let alsa_conf = PathBuf::from("/run/user/1000/moonshine/pulse/alsa.conf");
		let envs = make_envs(&test_context(), &BTreeMap::new(), false, Some(&alsa_conf)).unwrap();
		assert!(envs.contains(&format!("ALSA_CONFIG_PATH={}", alsa_conf.display())));

		let custom = BTreeMap::from([("ALSA_CONFIG_PATH".to_string(), "/custom/asound.conf".to_string())]);
		let overridden = make_envs(&test_context(), &custom, false, Some(&alsa_conf)).unwrap();
		assert_eq!(
			overridden.last().map(String::as_str),
			Some("ALSA_CONFIG_PATH=/custom/asound.conf")
		);
	}

	#[test]
	fn write_alsa_pulse_config_creates_standalone_pulse_conf() {
		let tempdir = tempfile::tempdir().unwrap();
		let path = write_alsa_pulse_config(tempdir.path()).unwrap();
		assert_eq!(path, tempdir.path().join("alsa.conf"));

		let contents = std::fs::read_to_string(&path).unwrap();
		assert!(contents.contains("pcm.!default"));
		assert!(contents.contains("ctl.!default"));
		assert!(contents.contains("type pulse"));
		assert!(!contents.contains("@hooks"));
		assert!(!contents.contains("/usr/share/alsa/alsa.conf"));
	}

	#[test]
	fn find_alsa_pulse_plugin_locates_module_in_search_dirs() {
		let empty = tempfile::tempdir().unwrap();
		let populated = tempfile::tempdir().unwrap();
		let plugin = populated.path().join("libasound_module_pcm_pulse.so");
		std::fs::write(&plugin, b"").unwrap();

		assert_eq!(find_alsa_pulse_plugin_in(&[empty.path().to_path_buf()]), None);
		assert_eq!(
			find_alsa_pulse_plugin_in(&[empty.path().to_path_buf(), populated.path().to_path_buf()]),
			Some(plugin)
		);
	}
}
