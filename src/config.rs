use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub use crate::app_scanner::ApplicationScannerConfig;
pub use crate::app_scanner::lutris::LutrisApplicationScannerConfig;
pub use crate::app_scanner::steam::SteamApplicationScannerConfig;
pub use crate::sandbox::SandboxConfig;
pub use crate::session::application::ApplicationConfig;
use crate::session::compositor::CompositorConfig;
use crate::session::stream::StreamConfig;
pub use crate::session::stream::control::input::gamepad::GamepadConfig;
pub use crate::stats_socket::StatsConfig;
use crate::webserver::WebserverConfig;
pub use moonshine_tailscale::TailscaleConfig;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
	/// Name of the Moonshine host.
	pub name: String,

	/// Address to bind to.
	///
	/// Use IPv4 (eg. `0.0.0.0`) for IPv4-only, or IPv6 (eg. `::`) for dual-stack (IPv4 + IPv6).
	pub address: String,

	/// Configuration for the webserver.
	pub webserver: WebserverConfig,

	/// Configuration for the streams.
	pub stream: StreamConfig,

	/// List of applications to expose to clients.
	#[serde(rename = "application")]
	pub applications: Vec<ApplicationConfig>,

	/// List of scanners that dynamically adds applications when started.
	#[serde(rename = "application_scanner")]
	#[serde(skip_serializing_if = "Vec::is_empty", default)]
	pub application_scanners: Vec<ApplicationScannerConfig>,

	/// Configuration for the compositor.
	pub compositor: CompositorConfig,

	/// Inhibit system sleep (suspend) while a session is active.
	///
	/// Moonshine asks logind to block sleep for the duration of a stream. This
	/// requires the user to be in the `moonshine` group and the polkit rule
	/// shipped with Moonshine to be installed (handled by the packages). Set to
	/// `false` to disable.
	#[serde(default = "default_inhibit_sleep")]
	pub inhibit_sleep: bool,

	/// Statistics for monitoring and benchmark tools.
	#[serde(default, skip_serializing_if = "StatsConfig::is_default")]
	pub stats: StatsConfig,

	/// Titles of scanned applications that clients don't see.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub hidden_applications: Vec<String>,

	/// The web control panel.
	#[serde(default)]
	pub ui: UiConfig,

	/// The application sandbox: only the session's own gamepads, and profiles.
	#[serde(default)]
	pub sandbox: SandboxConfig,

	/// Listening on a tailnet through an embedded Tailscale node (experimental).
	#[serde(default, skip_serializing_if = "TailscaleConfig::is_default")]
	pub tailscale: TailscaleConfig,
}

/// The `[ui]` table: the web control panel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
	/// Whether to serve the control panel.
	pub enabled: bool,

	/// Port of the control panel.
	pub port: u16,

	/// Address ranges (CIDR) that can open the control panel.
	///
	/// Anyone in these ranges can change the configuration and add applications, which run
	/// commands as the user Moonshine runs as. Only loopback is allowed by default.
	pub allowed_networks: Vec<String>,

	/// More host names the control panel can be opened by, such as the name of a reverse proxy.
	///
	/// The IP addresses, `localhost` and this computer's own name always work. Other names are
	/// refused, so that a website cannot reach the control panel by DNS rebinding.
	pub allowed_hosts: Vec<String>,

	/// The certificate (PEM) for HTTPS. Without it, the control panel makes a self-signed
	/// certificate (`ui-cert.pem`, next to the certificate in the `[webserver]` table), so the
	/// browser shows a warning one time. Streaming in the browser needs HTTPS when the control
	/// panel is opened from another computer.
	pub certificate: Option<PathBuf>,

	/// The private key (PEM) for `certificate`.
	pub private_key: Option<PathBuf>,

	/// Whether the control panel can stream sessions to the browser (WebTransport, UDP on `port`).
	/// Off: no "Stream in browser" buttons, and nothing listens on the UDP port.
	///
	/// Deliberately read-only on the control panel's Settings page: whoever can open the page
	/// could otherwise turn it on. Only an edit of config.toml changes it.
	pub streaming: bool,

	/// The address or name that browsers connect to for the stream (UDP, on `port`).
	///
	/// A reverse proxy forwards only the page, not the stream, so the browser must reach this
	/// computer directly. Without this setting, a page that comes through a reverse proxy streams
	/// from the address that the proxy connected to, and any other page streams from the address
	/// in its own URL.
	pub stream_host: Option<String>,
}

impl Default for UiConfig {
	fn default() -> Self {
		Self {
			enabled: true,
			port: 47990,
			allowed_networks: vec!["127.0.0.1/32".to_string(), "::1/128".to_string()],
			allowed_hosts: Vec::new(),
			certificate: None,
			private_key: None,
			streaming: true,
			stream_host: None,
		}
	}
}

fn default_inhibit_sleep() -> bool {
	true
}

impl Config {
	#[allow(clippy::result_unit_err)]
	pub fn read_from_file<P: AsRef<Path>>(file: P) -> Result<Config, ()> {
		let config =
			std::fs::read_to_string(file).map_err(|e| tracing::warn!("Failed to open configuration file: {e}"))?;
		let config: Config =
			toml::from_str(&config).map_err(|e| tracing::warn!("Failed to parse configuration file: {e}"))?;

		Ok(config)
	}

	pub fn load_or_create(path: &PathBuf) -> Result<Config, ()> {
		let mut config = if path.exists() {
			Self::read_from_file(path)?
		} else {
			tracing::info!(
				"No config file found at {}, creating a default config file.",
				path.display()
			);
			let config = Self::default();

			let serialized =
				toml::to_string_pretty(&config).map_err(|e| tracing::error!("Failed to serialize config: {e}"))?;

			let dir = path
				.parent()
				.ok_or_else(|| tracing::error!("Failed to get parent directory of config file."))?;
			std::fs::create_dir_all(dir).map_err(|e| tracing::error!("Failed to create config directory: {e}"))?;
			std::fs::write(path, serialized).map_err(|e| tracing::error!("Failed to save config file: {e}"))?;

			config
		};

		if config.sandbox.deprecated_enabled.is_some() {
			tracing::warn!(
				"`[sandbox] enabled` has no effect: applications always run in a sandbox. Remove it from {}.",
				path.display()
			);
		}

		config.resolve_paths(path)?;
		Ok(config)
	}

	fn resolve_paths(&mut self, config_path: &Path) -> Result<(), ()> {
		let cert_path = self.webserver.certificate.to_string_lossy().to_string();
		let cert_path =
			shellexpand::full(&cert_path).map_err(|e| tracing::warn!("Failed to expand certificate path: {e}"))?;
		self.webserver.certificate = cert_path.to_string().into();

		let private_key_path = self.webserver.private_key.to_string_lossy().to_string();
		let private_key_path = shellexpand::full(&private_key_path)
			.map_err(|e| tracing::warn!("Failed to expand private key path: {e}"))?;
		self.webserver.private_key = private_key_path.to_string().into();

		for path in [&mut self.ui.certificate, &mut self.ui.private_key]
			.into_iter()
			.flatten()
		{
			let expanded = shellexpand::full(&path.to_string_lossy())
				.map_err(|e| tracing::warn!("Failed to expand control panel certificate path: {e}"))?
				.to_string();
			*path = expanded.into();
		}

		if let Some(socket) = &self.stats.socket {
			let path = shellexpand::full(&socket.to_string_lossy())
				.map_err(|e| tracing::warn!("Failed to expand statistics socket path: {e}"))?
				.to_string();
			self.stats.socket = Some(path.into());
		}

		for path in [&mut self.tailscale.state_file, &mut self.tailscale.auth_key_file]
			.into_iter()
			.flatten()
		{
			let expanded = shellexpand::full(&path.to_string_lossy())
				.map_err(|e| tracing::warn!("Failed to expand Tailscale path: {e}"))?
				.to_string();
			*path = expanded.into();
		}
		// Next to `state.toml`, not next to the config file, which may be read-only (the NixOS
		// module puts it in the Nix store).
		if self.tailscale.enabled && self.tailscale.state_file.is_none() {
			let directory = match dirs::data_dir() {
				Some(data) => data.join("moonshine"),
				None => config_path.parent().unwrap_or(Path::new(".")).to_path_buf(),
			};
			self.tailscale.state_file = Some(directory.join("tailscale-state.json"));
		}

		Ok(())
	}
}

impl Default for Config {
	fn default() -> Self {
		Self {
			name: "Moonshine".to_string(),
			// IPv4-only by default; set to `::` to bind dual-stack (the webserver
			// disables IPV6_V6ONLY, so that single address covers both).
			address: "0.0.0.0".to_string(),
			webserver: Default::default(),
			stream: Default::default(),
			applications: vec![ApplicationConfig {
				title: "Steam".to_string(),
				command: vec![
					"/usr/bin/steam".to_string(),
					"-steamos3".to_string(),
					"steam://open/bigpicture".to_string(),
				],
				boxart: None,
				steam_integration: true,
				..Default::default()
			}],
			application_scanners: vec![ApplicationScannerConfig::Steam(SteamApplicationScannerConfig {
				library: "$HOME/.local/share/Steam".into(),
				command: vec![
					"/usr/bin/steam".to_string(),
					"-steamos3".to_string(),
					"-bigpicture".to_string(),
					"steam://rungameid/{game_id}".to_string(),
				],
				pre_command: Vec::new(),
				post_command: Vec::new(),
				stdout: None,
				stderr: None,
				launch_timeout_secs: 2,
				env: Default::default(),
				profile: None,
			})],
			compositor: CompositorConfig::default(),
			inhibit_sleep: true,
			stats: StatsConfig::default(),
			hidden_applications: Vec::new(),
			ui: UiConfig::default(),
			sandbox: SandboxConfig::default(),
			tailscale: TailscaleConfig::default(),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn default_config_omits_tailscale_section() {
		let serialized = toml::to_string_pretty(&Config::default()).unwrap();
		assert!(
			!serialized.contains("tailscale"),
			"a default section must not be written"
		);
	}

	#[test]
	fn parses_tailscale_section() {
		let config: Config = toml::from_str(
			r#"
[tailscale]
enabled = true
hostname = "living-room"
state_file = "/tmp/ts-state.json"
tags = ["tag:moonshine"]
"#,
		)
		.unwrap();

		assert!(config.tailscale.enabled);
		assert_eq!(config.tailscale.hostname.as_deref(), Some("living-room"));
		assert_eq!(config.tailscale.state_file, Some("/tmp/ts-state.json".into()));
		assert_eq!(config.tailscale.tags, ["tag:moonshine"]);
	}

	#[test]
	fn tailscale_state_file_defaults_to_the_data_directory() {
		let mut config = Config::default();
		config.tailscale.enabled = true;
		config
			.resolve_paths(Path::new("/nix/store/abc-moonshine-config.toml"))
			.unwrap();
		let expected = dirs::data_dir().unwrap().join("moonshine").join("tailscale-state.json");
		assert_eq!(config.tailscale.state_file, Some(expected));
	}
}
