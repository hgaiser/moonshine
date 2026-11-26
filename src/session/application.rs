use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_shutdown::ShutdownManager;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use zbus::proxy::SignalStream;
use zbus::{Connection, MatchRule, MessageStream, Proxy};
use zvariant::OwnedObjectPath;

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

	/// systemd StandardOutput value. If not set, defaults to "null".
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stdout: Option<String>,

	/// systemd StandardError value. If not set, defaults to "null".
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stderr: Option<String>,

	/// Seconds to wait for the application to reach an active state after launch.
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
	/// the stream can use another account than Steam on the desktop. Needs the
	/// sandbox (`[sandbox] enabled = true`).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub profile: Option<String>,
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

const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
const PROPERTIES_CHANGED: &str = "PropertiesChanged";
const UNIT_INTERFACE: &str = "org.freedesktop.systemd1.Unit";
const ACTIVE_STATE_PROPERTY: &str = "ActiveState";

const STOP_JOB_TIMEOUT: Duration = Duration::from_secs(2);
const UNIT_REMOVED_TIMEOUT: Duration = Duration::from_secs(2);

/// Start-job wait (includes `ExecStartPre`), decoupled from `launch_timeout_secs` so a `pre_command` isn't cut off.
const START_JOB_TIMEOUT: Duration = Duration::from_secs(90);

/// systemd only emits JobRemoved/UnitRemoved/PropertiesChanged bus signals to
/// connections that have called org.freedesktop.systemd1.Manager.Subscribe().
/// Without it, waiting for those signals only works when some *other* client
/// on the user bus happens to hold a subscription. Call this once for every
/// new session bus connection, before waiting on any systemd signals.
async fn subscribe_to_systemd_signals(conn: &Connection) -> Result<(), ()> {
	conn.call_method(Some(SYSTEMD_BUS), SYSTEMD_PATH, Some(SYSTEMD_MANAGER), "Subscribe", &())
		.await
		.map_err(|e| tracing::error!("Failed to subscribe to systemd signals: {e}"))?;
	Ok(())
}

#[derive(Clone)]
pub(crate) struct LaunchOptions<'a> {
	pub unit_name: &'a str,
	pub program: &'a str,
	pub args: &'a [String],
	pub envs: &'a [String],
	/// The expanded, absolute working directory, if one is configured.
	pub working_directory: Option<&'a str>,
	pub timeout: Duration,
	pub pre_commands: &'a Vec<Vec<String>>,
	pub post_commands: &'a Vec<Vec<String>>,
	pub stdout_value: &'a Option<String>,
	pub stderr_value: &'a Option<String>,
}

/// Runtime context required to launch an application.
pub(crate) struct ApplicationContext {
	/// systemd transient unit name (e.g. `"moonshine-session.service"`).
	pub unit_name: String,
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

pub(crate) struct Application {
	config: ApplicationConfig,
	launcher: Launcher,
}

enum Launcher {
	/// A transient unit of the systemd user manager.
	Systemd {
		unit_name: String,
		exit_monitor: Option<JoinHandle<()>>,
	},
	/// A bubblewrap sandbox. Dropping it stops the application.
	Sandbox(#[allow(dead_code)] SandboxedApplication),
}

impl Application {
	pub async fn spawn(
		config: ApplicationConfig,
		mut context: ApplicationContext,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, ()> {
		let Some(program) = config.command.first() else {
			tracing::error!("Application command is empty.");
			return Err(());
		};
		let args = &config.command[1..];
		let working_directory = config
			.working_directory
			.as_deref()
			.map(resolve_working_directory)
			.transpose()?;

		let profile_home = match &config.profile {
			Some(_) if !context.sandbox.enabled => {
				tracing::error!(
					"The application '{}' has a profile, but the sandbox is off. Turn it on with `[sandbox] enabled = true`.",
					config.title
				);
				return Err(());
			},
			Some(name) => Some(crate::sandbox::profiles::profile_dir(name).map_err(|e| tracing::error!("{e}"))?),
			None => None,
		};
		if profile_home.is_none() {
			warn_about_host_steam(&config.command).await;
		}

		if context.sandbox.enabled {
			let envs = make_envs(&context, &config.env, config.steam_integration)?;
			let mut all_envs = base_environment().await;
			all_envs.extend(envs);
			let application = SandboxedApplication::spawn(
				crate::sandbox::LaunchSpec {
					sandbox: &context.sandbox,
					session_name: &context.session_name,
					command: &config.command,
					envs: all_envs,
					working_directory,
					pre_commands: &config.pre_command,
					post_commands: &config.post_command,
					stdout: &config.stdout,
					stderr: &config.stderr,
					launch_timeout: Duration::from_secs(config.launch_timeout_secs),
					profile_home,
				},
				stop,
			)
			.await?;
			return Ok(Self {
				config,
				launcher: Launcher::Sandbox(application),
			});
		}

		tracing::info!(program, ?args, "Launching application.");

		// Connect to the user session bus.
		let conn = Connection::session()
			.await
			.map_err(|e| tracing::error!("Failed to connect to session bus: {e}"))?;
		subscribe_to_systemd_signals(&conn).await?;

		// add steam_helper_dir with steamos-session-select to PATH when steam integration is enabled
		if config.steam_integration {
			match (steam_helper_dir(), manager_path(&conn).await) {
				(Some(dir), Some(path)) => {
					context
						.extra_env
						.insert("PATH".to_string(), format!("{}:{path}", dir.display()));
				},
				_ => tracing::warn!("PATH not modified, see reason above. \"Switch to Desktop\" will not work."),
			}
		}
		let envs = make_envs(&context, &config.env, config.steam_integration)?;

		// Stop any leftover unit from a previous session.
		let _ = stop_unit(&conn, &context.unit_name).await;

		// Launch the application as a transient systemd service unit.
		let options = LaunchOptions {
			unit_name: &context.unit_name,
			program,
			args,
			envs: &envs,
			working_directory: working_directory.as_deref(),
			timeout: Duration::from_secs(config.launch_timeout_secs),
			pre_commands: &config.pre_command,
			post_commands: &config.post_command,
			stdout_value: &config.stdout,
			stderr_value: &config.stderr,
		};

		let unit_path = match start_transient_service(&conn, &options).await {
			Ok(unit_path) => unit_path,
			Err(_) => {
				// Best effort cleanup on launch failure.
				stop_unit(&conn, &context.unit_name).await.ok();
				return Err(());
			},
		};
		let exit_monitor = spawn_unit_exit_monitor(conn.clone(), context.unit_name.clone(), unit_path, stop);

		Ok(Self {
			config,
			launcher: Launcher::Systemd {
				unit_name: context.unit_name,
				exit_monitor: Some(exit_monitor),
			},
		})
	}
}

impl Drop for Application {
	fn drop(&mut self) {
		tracing::info!("Application '{}' is exiting.", self.config.title);
		// The sandbox stops itself when it is dropped.
		let Launcher::Systemd {
			unit_name,
			exit_monitor,
		} = &mut self.launcher
		else {
			return;
		};
		if let Some(handle) = exit_monitor.take() {
			handle.abort();
		}

		// Unfortunately we have no `drop_async` yet, so we must spawn an async runtime to call stop_unit.
		let unit_name = unit_name.clone();
		std::thread::spawn(move || {
			let rt = tokio::runtime::Runtime::new().unwrap();
			rt.block_on(stop_unit_owned(unit_name)).ok();
		})
		.join()
		.unwrap();
	}
}

/// The environment of the systemd user manager, the base for applications in the sandbox: the
/// systemd launcher gives applications this environment too (with `PATH`, `LANG` and the
/// variables the desktop imported). Without a user manager, Moonshine's own environment.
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

/// The directory with Moonshine's `steamos-session-select`
fn steam_helper_dir() -> Option<PathBuf> {
	let exe = std::env::current_exe()
		.map_err(|e| tracing::warn!("Failed to find the moonshine binary: {e}"))
		.ok()?;
	let Some(base) = exe.parent().and_then(Path::parent) else {
		tracing::warn!(
			"Can't determine the base directory of lib/moonshine from {}.",
			exe.display()
		);
		return None;
	};
	Some(base.join("lib/moonshine"))
}

/// read the PATH from user manager's environment, used as base for later modificaitons
async fn manager_path(conn: &Connection) -> Option<String> {
	let reply = conn
		.call_method(
			Some(SYSTEMD_BUS),
			SYSTEMD_PATH,
			Some(PROPERTIES_INTERFACE),
			"Get",
			&(SYSTEMD_MANAGER, "Environment"),
		)
		.await
		.map_err(|e| tracing::warn!("Failed to get the user manager's environment: {e}"))
		.ok()?;
	let body = reply.body();
	let (variant,): (zvariant::OwnedValue,) = body
		.deserialize()
		.map_err(|e| tracing::warn!("Failed to deserialize the user manager's environment: {e}"))
		.ok()?;
	let environment: Vec<String> = variant
		.try_into()
		.map_err(|e| tracing::warn!("Unexpected user manager environment: {e}"))
		.ok()?;
	let path = environment
		.into_iter()
		.find_map(|entry| entry.strip_prefix("PATH=").map(str::to_string));
	if path.is_none() {
		tracing::warn!("The user manager's environment has no PATH.");
	}
	path
}

fn make_envs(
	context: &ApplicationContext,
	config_env: &BTreeMap<String, String>,
	steam_integration: bool,
) -> Result<Vec<String>, ()> {
	// Build environment variables as "KEY=value" strings for systemd.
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

	// The application's own variables come last, so systemd lets them win.
	for (key, value) in config_env {
		envs.push(format!("{key}={value}"));
	}

	Ok(envs)
}

/// Wait for a `JobRemoved` signal matching the given job path, accepting only `"done"` as success.
async fn wait_for_job_signal(
	job_stream: &mut SignalStream<'_>,
	job_path: &OwnedObjectPath,
	timeout: Duration,
	label: &str,
) -> Result<(), ()> {
	let result = tokio::time::timeout(timeout, async {
		while let Some(message) = job_stream.next().await {
			let body: (u32, OwnedObjectPath, String, String) = message
				.body()
				.deserialize()
				.map_err(|e| tracing::error!("Failed to deserialize JobRemoved signal: {e}"))?;
			let (_, ref path, ref unit, ref result) = body;

			if path != job_path {
				continue;
			}

			return match result.as_str() {
				"done" => Ok(()),
				other => {
					tracing::warn!(result = other, unit = unit, "{label} job finished unsuccessfully.");
					Err(())
				},
			};
		}
		Err(())
	})
	.await;

	match result {
		Ok(Ok(())) => Ok(()),
		Ok(Err(())) => {
			tracing::warn!(label, "Received failure result for {label} job.");
			Err(())
		},
		Err(_) => {
			tracing::warn!(timeout_secs = timeout.as_secs(), "Timed out waiting for {label} job.");
			Err(())
		},
	}
}

/// Stop a unit via the user session bus.
///
/// Waits for the stop job to complete and the unit to be removed, with a timeout.
async fn stop_unit(conn: &Connection, unit_name: &str) -> Result<(), ()> {
	// Subscribe to both JobRemoved and UnitRemoved before calling StopUnit to avoid races.
	let proxy = Proxy::new(conn, SYSTEMD_BUS, SYSTEMD_PATH, SYSTEMD_MANAGER)
		.await
		.map_err(|e| tracing::error!("Failed to create systemd proxy: {e}"))?;
	let mut job_removed_stream = proxy
		.receive_signal("JobRemoved")
		.await
		.map_err(|e| tracing::error!("Failed to subscribe to JobRemoved signals: {e}"))?;
	let mut unit_removed_stream = proxy
		.receive_signal("UnitRemoved")
		.await
		.map_err(|e| tracing::error!("Failed to subscribe to UnitRemoved signals: {e}"))?;

	// Call StopUnit, which queues a stop job but does not wait for it to complete.
	let reply = conn
		.call_method(
			Some(SYSTEMD_BUS),
			SYSTEMD_PATH,
			Some(SYSTEMD_MANAGER),
			"StopUnit",
			&(unit_name, "replace"),
		)
		.await
		.map_err(|e| match e {
			zbus::Error::MethodError(ref err_name, ..)
				if err_name.as_str() == "org.freedesktop.systemd1.NoSuchUnit" =>
			{
				tracing::debug!("Unit was already stopped.");
			},
			e => {
				tracing::error!("Failed to get unit: {e}");
			},
		})?;

	let job_path = reply
		.body()
		.deserialize()
		.map_err(|e| tracing::warn!("Failed to deserialize StopUnit reply for {unit_name}: {e}"))?;

	// Wait for JobRemoved with result "done" — the stop job completed.
	wait_for_job_signal(&mut job_removed_stream, &job_path, STOP_JOB_TIMEOUT, "Stop").await?;

	// Stop job succeeded — wait for the unit to be collected and removed.
	let unit_result = tokio::time::timeout(UNIT_REMOVED_TIMEOUT, async {
		while let Some(message) = unit_removed_stream.next().await {
			let (id, _path): (String, OwnedObjectPath) = message
				.body()
				.deserialize()
				.map_err(|e| tracing::error!("Failed to deserialize UnitRemoved signal: {e}"))?;

			if id == unit_name {
				return Ok(());
			}
		}
		Err(())
	})
	.await;

	match unit_result {
		Ok(Ok(())) => {
			tracing::debug!("Leftover unit {unit_name} stopped and unloaded.");
			Ok(())
		},
		Ok(Err(())) => Err(()),
		Err(_) => {
			tracing::warn!(
				timeout_secs = UNIT_REMOVED_TIMEOUT.as_secs(),
				unit = unit_name,
				"Timed out waiting for leftover unit to be removed."
			);
			Err(())
		},
	}
}

/// Stop a unit with a new session bus connection.
async fn stop_unit_owned(unit_name: String) -> Result<(), ()> {
	let conn = Connection::session().await.map_err(|e| {
		tracing::error!("Failed to connect to session bus: {e}");
	})?;
	subscribe_to_systemd_signals(&conn).await?;
	stop_unit(&conn, &unit_name).await
}

fn spawn_unit_exit_monitor(
	conn: Connection,
	unit_name: String,
	unit_path: OwnedObjectPath,
	stop: ShutdownManager<SessionShutdownReason>,
) -> JoinHandle<()> {
	tokio::spawn(async move {
		tokio::select! {
			state = wait_for_unit_terminal_state(&conn, &unit_name, &unit_path) => {
				match state {
					Ok(state) => {
						tracing::info!(unit = unit_name, state, "Application unit exited; stopping session.");
						let _ = stop.trigger_shutdown(SessionShutdownReason::ApplicationStopped);
					},
					Err(()) => {
						tracing::warn!(unit = unit_name, "Application unit monitor stopped unexpectedly.");
					},
				}
			},
			_ = stop.wait_shutdown_triggered() => {},
		}
	})
}

async fn wait_for_unit_terminal_state(
	conn: &Connection,
	unit_name: &str,
	unit_path: &OwnedObjectPath,
) -> Result<String, ()> {
	let proxy = Proxy::new(conn, SYSTEMD_BUS, SYSTEMD_PATH, SYSTEMD_MANAGER)
		.await
		.map_err(|e| tracing::error!("Failed to create systemd proxy: {e}"))?;
	let mut unit_removed_stream = proxy
		.receive_signal("UnitRemoved")
		.await
		.map_err(|e| tracing::error!("Failed to subscribe to UnitRemoved signals: {e}"))?;

	let rule = MatchRule::builder()
		.msg_type(zbus::message::Type::Signal)
		.sender(SYSTEMD_BUS)
		.map_err(|e| tracing::error!("Failed to create match rule: {e}"))?
		.path(unit_path)
		.map_err(|e| tracing::error!("Failed to create match rule: {e}"))?
		.interface(PROPERTIES_INTERFACE)
		.map_err(|e| tracing::error!("Failed to create match rule: {e}"))?
		.member(PROPERTIES_CHANGED)
		.map_err(|e| tracing::error!("Failed to create match rule: {e}"))?
		.build();
	let mut state_stream = MessageStream::for_match_rule(rule, conn, None)
		.await
		.map_err(|e| tracing::error!("Failed to create state stream: {e}"))?;

	match current_unit_state(conn, unit_path).await {
		Ok(state) => {
			if let Some(state) = terminal_state(state.as_str()) {
				return Ok(state.to_string());
			}
		},
		Err(()) => return Ok("removed".to_string()),
	}

	loop {
		tokio::select! {
			message = state_stream.next() => {
				let Some(Ok(signal)) = message else {
					return Err(());
				};
				let body = signal.body();
				let (iface, changed, _): (String, HashMap<String, zvariant::Value<'_>>, Vec<String>) =
					body.deserialize()
						.map_err(|e| tracing::error!("Failed to deserialize PropertiesChanged signal: {e}"))?;
				if iface != UNIT_INTERFACE {
					continue;
				}
				if let Some(zvariant::Value::Str(state)) = changed.get(ACTIVE_STATE_PROPERTY)
					&& let Some(state) = terminal_state(state.as_str()) {
						return Ok(state.to_string());
					}
			},
			message = unit_removed_stream.next() => {
				let Some(message) = message else {
					return Err(());
				};
				let (id, _path): (String, OwnedObjectPath) = message
					.body()
					.deserialize()
					.map_err(|e| tracing::error!("Failed to deserialize UnitRemoved signal: {e}"))?;
				if id == unit_name {
					// Reloading systemd emits UnitRemoved even for running units.
					match current_unit_state(conn, unit_path).await {
						Ok(state) => {
							if let Some(state) = terminal_state(state.as_str()) {
								return Ok(state.to_string());
							}
						},
						Err(()) => return Ok("removed".to_string()),
					}
				}
			},
		}
	}
}

async fn current_unit_state(conn: &Connection, unit_path: &OwnedObjectPath) -> Result<String, ()> {
	let reply = conn
		.call_method(
			Some(SYSTEMD_BUS),
			unit_path,
			Some(PROPERTIES_INTERFACE),
			"Get",
			&(UNIT_INTERFACE, ACTIVE_STATE_PROPERTY),
		)
		.await
		.map_err(|e| tracing::error!("Failed to get unit state: {e}"))?;

	let body = reply.body();
	let (variant,): (zvariant::Value<'_>,) = body.deserialize().map_err(|e| {
		tracing::error!("Failed to deserialize unit state: {e}");
	})?;
	match variant {
		zvariant::Value::Str(state) => Ok(state.to_string()),
		_ => Ok("unknown".to_string()),
	}
}

fn terminal_state(state: &str) -> Option<&'static str> {
	match state {
		"inactive" => Some("inactive"),
		"failed" => Some("failed"),
		_ => None,
	}
}

/// Expand a configured working directory and check it before launch.
///
/// systemd needs an absolute path, and fails the unit with a bare `CHDIR`
/// status when the directory does not exist; checking here gives a clear error.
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

/// Split a systemd `StandardOutput`/`StandardError` setting into the enum value
/// and, for path-based settings, the companion path property.
///
/// Unit files accept `StandardOutput=file:/path`, but over D-Bus
/// (StartTransientUnit) the path must go in a separate property:
/// `StandardOutput=file` + `StandardOutputFile=/path`. Sending the combined
/// `file:/path` string is rejected with "Invalid StandardOutput setting".
/// Mirrors systemd's `bus_append_standard_inputs()` in bus-unit-util.c.
fn split_standard_io(value: &Option<String>) -> (String, Option<(&'static str, String)>) {
	let Some(v) = value.as_deref() else {
		return ("null".to_string(), None);
	};
	for (prefix, prop) in [
		("file:", "File"),
		("append:", "FileToAppend"),
		("truncate:", "FileToTruncate"),
		("fd:", "FileDescriptorName"),
	] {
		if let Some(path) = v.strip_prefix(prefix) {
			return (v[..prefix.len() - 1].to_string(), Some((prop, path.to_string())));
		}
	}
	(v.to_string(), None)
}

/// Launch the application as a transient systemd service unit via D-Bus.
async fn start_transient_service(conn: &Connection, options: &LaunchOptions<'_>) -> Result<OwnedObjectPath, ()> {
	// Resolve exec entries in a blocking task — `which::which` does filesystem lookups.
	let (pre_entries, main_entry, post_entries) = tokio::task::spawn_blocking({
		let pre_commands = options.pre_commands.clone();
		let post_commands = options.post_commands.clone();
		let main_program = options.program.to_string();
		let args = options.args.to_vec();
		move || -> Result<_, ()> {
			let program_for_error = main_program.clone();
			Ok((
				build_exec_entries(&pre_commands),
				build_exec_entry(main_program, args.clone()).ok_or_else(move || {
					tracing::error!("Main program '{}' not found in PATH.", program_for_error);
				})?,
				build_exec_entries(&post_commands),
			))
		}
	})
	.await
	.map_err(|e| tracing::error!("spawn_blocking panicked: {e}"))??;

	tracing::debug!(?pre_entries, ?main_entry, ?post_entries, "Building transient service");

	// Split StandardOutput/StandardError into the enum value plus an optional
	// companion path property. Unit-file syntax (`StandardOutput=file:/path`) is
	// not accepted over D-Bus; the path must be a separate property
	// (`StandardOutput=file` + `StandardOutputFile=/path`).
	let (stdout_setting, stdout_path) = split_standard_io(options.stdout_value);
	let (stderr_setting, stderr_path) = split_standard_io(options.stderr_value);

	// Properties: a(sv) — array of (property_name: s, value: v)
	// zvariant::Value has D-Bus type 'v' (variant), so Vec<(String, Value)> serialises as a(sv).
	//
	// IMPORTANT: do NOT use zvariant::Array::from(Vec<Value>) — it always produces `av`
	// (array of variant). Build typed arrays with Array::new(signature) + append() instead.
	let mut properties: Vec<(String, zvariant::Value<'_>)> = vec![
		("Type".to_string(), zvariant::Value::Str("exec".into())),
		("Slice".to_string(), zvariant::Value::Str("moonshine.slice".into())),
		// Environment: as
		("Environment".to_string(), zvariant::Value::from(options.envs.to_vec())),
		// ExecStart: a(sasb)
		("ExecStart".to_string(), build_exec_array(&[main_entry])?),
		("TimeoutStopUSec".to_string(), zvariant::Value::U64(5_000_000)),
		(
			"CollectMode".to_string(),
			zvariant::Value::Str("inactive-or-failed".into()),
		),
		// StandardOutput/StandardError: bare enum value
		(
			"StandardOutput".to_string(),
			zvariant::Value::Str(stdout_setting.into()),
		),
		("StandardError".to_string(), zvariant::Value::Str(stderr_setting.into())),
	];

	// Path-based outputs carry their path in a companion property.
	if let Some((prop, path)) = stdout_path {
		properties.push((format!("StandardOutput{prop}"), zvariant::Value::Str(path.into())));
	}
	if let Some((prop, path)) = stderr_path {
		properties.push((format!("StandardError{prop}"), zvariant::Value::Str(path.into())));
	}

	// The pre and post commands run there too, as `ExecStartPre`/`ExecStopPost` do.
	if let Some(directory) = options.working_directory {
		properties.push(("WorkingDirectory".to_string(), zvariant::Value::Str(directory.into())));
	}

	// Only include ExecStartPre/ExecStopPost when non-empty: an empty a(sasb) array still
	// needs a valid element signature, and omitting absent properties is cleaner.
	if !pre_entries.is_empty() {
		properties.push(("ExecStartPre".to_string(), build_exec_array(&pre_entries)?));
	}
	if !post_entries.is_empty() {
		properties.push(("ExecStopPost".to_string(), build_exec_array(&post_entries)?));
	}

	// Aux units: empty a(sa(sv))
	let aux: Vec<(&str, Vec<(&str, zvariant::Value)>)> = Vec::new();

	// Subscribe to JobRemoved before calling StartTransientUnit to avoid a race condition.
	let proxy = Proxy::new(conn, SYSTEMD_BUS, SYSTEMD_PATH, SYSTEMD_MANAGER)
		.await
		.map_err(|e| tracing::error!("Failed to create systemd proxy: {e}"))?;
	let mut job_stream = proxy
		.receive_signal("JobRemoved")
		.await
		.map_err(|e| tracing::error!("Failed to subscribe to JobRemoved signals: {e}"))?;

	// Call StartTransientUnit.
	let reply = conn
		.call_method(
			Some(SYSTEMD_BUS),
			SYSTEMD_PATH,
			Some(SYSTEMD_MANAGER),
			"StartTransientUnit",
			&(options.unit_name, "replace", &properties, &aux),
		)
		.await
		.map_err(|e| tracing::warn!("Failed to start transient service: {e}"))?;

	let (job_path,): (OwnedObjectPath,) = reply
		.body()
		.deserialize()
		.map_err(|e| tracing::warn!("Failed to deserialize StartTransientUnit reply: {e}"))?;

	// Wait for the launch job to complete.
	wait_for_job_signal(&mut job_stream, &job_path, START_JOB_TIMEOUT, "Application launch").await?;

	// Get the unit object path — now that the job is done, the unit should exist.
	let unit_path = conn
		.call_method(
			Some(SYSTEMD_BUS),
			SYSTEMD_PATH,
			Some(SYSTEMD_MANAGER),
			"GetUnit",
			&options.unit_name,
		)
		.await
		.map_err(|e| tracing::error!("Failed to get unit object path: {e}"))?;
	let (path,): (OwnedObjectPath,) = unit_path
		.body()
		.deserialize()
		.map_err(|e| tracing::error!("Failed to deserialize unit object path: {e}"))?;

	// Check current state before subscribing — catches apps that exit immediately.
	let state = current_unit_state(conn, &path).await?;
	if terminal_state(&state).is_some() {
		tracing::warn!(state = state, "Application exited immediately after launch.");
		return Err(());
	}

	// Subscribe to PropertiesChanged on this unit object.
	let rule = MatchRule::builder()
		.msg_type(zbus::message::Type::Signal)
		.sender(SYSTEMD_BUS)
		.map_err(|e| tracing::error!("Failed to create match rule: {e}"))?
		.path(&path)
		.map_err(|e| tracing::error!("Failed to create match rule: {e}"))?
		.interface(PROPERTIES_INTERFACE)
		.map_err(|e| tracing::error!("Failed to create match rule: {e}"))?
		.member(PROPERTIES_CHANGED)
		.map_err(|e| tracing::error!("Failed to create match rule: {e}"))?
		.build();
	let mut state_stream = MessageStream::for_match_rule(rule, conn, None)
		.await
		.map_err(|e| tracing::error!("Failed to create state stream: {e}"))?;

	// Wait for ActiveState to change to a terminal failure state.
	let failure_result = tokio::time::timeout(options.timeout, async {
		while let Some(Ok(signal)) = state_stream.next().await {
			let body = signal.body();
			let (iface, changed, _): (String, HashMap<String, zvariant::Value<'_>>, Vec<String>) =
				body.deserialize()
					.map_err(|e| tracing::error!("Failed to deserialize PropertiesChanged signal: {e}"))?;
			if iface != UNIT_INTERFACE {
				continue;
			}
			if let Some(zvariant::Value::Str(state)) = changed.get(ACTIVE_STATE_PROPERTY) {
				return match state.to_string().as_str() {
					"failed" | "inactive" => {
						tracing::warn!(state = state.to_string(), "Application exited shortly after launch.");
						Err(())
					},
					_ => continue, // e.g. "activating" → "active" — keep waiting
				};
			}
		}
		Ok(())
	})
	.await;

	match failure_result {
		Ok(Ok(())) => {
			// Timeout expired — unit is still alive, launch succeeded.
			tracing::info!("Application launched in service {}", options.unit_name);
			Ok(path)
		},
		Ok(Err(())) => Err(()),
		Err(_) => {
			// Timeout expired — unit is still alive, launch succeeded.
			tracing::info!("Application launched in service {}", options.unit_name);
			Ok(path)
		},
	}
}

/// Build a list of exec command entries from a list of command configs.
/// Each entry is (absolute_path, argv, ignore_errors=false).
fn build_exec_entries(commands: &[Vec<String>]) -> Vec<(String, Vec<String>, bool)> {
	commands
		.iter()
		.filter_map(|cmd| {
			let first = cmd.first()?;
			let abs = which::which(first).ok()?;
			let abs_str = abs.to_str()?.to_string();
			let argv: Vec<String> = std::iter::once(abs_str.clone())
				.chain(cmd[1..].iter().cloned())
				.collect();
			Some((abs_str, argv, false))
		})
		.collect()
}

/// Build a single exec command entry from a program path and args.
/// Returns (absolute_path, argv, ignore_errors=false), or None if the program is not found.
fn build_exec_entry(program: String, args: Vec<String>) -> Option<(String, Vec<String>, bool)> {
	let abs = which::which(&program).ok()?;
	let abs_str = abs.to_str()?.to_string();
	let argv: Vec<String> = std::iter::once(abs_str.clone()).chain(args.iter().cloned()).collect();
	Some((abs_str, argv, false))
}

/// Build a properly-typed `a(sasb)` array for systemd ExecStart/ExecStartPre/ExecStopPost.
///
/// Must use `Array::new(signature)` + `append()` rather than `Array::from(Vec<Value>)`,
/// which always produces `av` regardless of the element type.
fn build_exec_array(entries: &[(String, Vec<String>, bool)]) -> Result<zvariant::Value<'static>, ()> {
	let element_sig = zvariant::Signature::structure([
		zvariant::Signature::Str,
		zvariant::Signature::array(zvariant::Signature::Str),
		zvariant::Signature::Bool,
	]);
	let mut arr = zvariant::Array::new(&element_sig);
	for entry in entries {
		arr.append(zvariant::Value::from(entry.clone()))
			.map_err(|e| tracing::error!("Failed to append exec entry: {e}"))?;
	}
	Ok(zvariant::Value::Array(arr))
}

#[cfg(test)]
mod tests {
	use super::{ApplicationConfig, ApplicationContext, make_envs, resolve_working_directory, split_standard_io};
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

	#[test]
	fn test_standard_io_defaults_to_null() {
		assert_eq!(split_standard_io(&None), ("null".to_string(), None));
	}

	#[test]
	fn test_standard_io_passes_bare_enums_through() {
		assert_eq!(
			split_standard_io(&Some("journal".to_string())),
			("journal".to_string(), None)
		);
		assert_eq!(
			split_standard_io(&Some("inherit".to_string())),
			("inherit".to_string(), None)
		);
		assert_eq!(
			split_standard_io(&Some("kmsg+console".to_string())),
			("kmsg+console".to_string(), None)
		);
	}

	#[test]
	fn test_standard_io_splits_file_paths() {
		assert_eq!(
			split_standard_io(&Some("file:/var/log/app.log".to_string())),
			("file".to_string(), Some(("File", "/var/log/app.log".to_string())))
		);
	}

	#[test]
	fn test_standard_io_splits_append_and_truncate() {
		assert_eq!(
			split_standard_io(&Some("append:/var/log/app.log".to_string())),
			(
				"append".to_string(),
				Some(("FileToAppend", "/var/log/app.log".to_string()))
			)
		);
		assert_eq!(
			split_standard_io(&Some("truncate:/var/log/app.log".to_string())),
			(
				"truncate".to_string(),
				Some(("FileToTruncate", "/var/log/app.log".to_string()))
			)
		);
	}

	#[test]
	fn test_standard_io_splits_fd_names() {
		assert_eq!(
			split_standard_io(&Some("fd:stdout".to_string())),
			("fd".to_string(), Some(("FileDescriptorName", "stdout".to_string())))
		);
	}

	fn test_context() -> ApplicationContext {
		ApplicationContext {
			unit_name: "moonshine-session.service".to_string(),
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
