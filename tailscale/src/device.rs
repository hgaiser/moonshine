use std::net::Ipv4Addr;
use std::time::Duration;

use tailscale::AuthState;
use tailscale::Device;

use crate::config::TailscaleConfig;

/// How often to ask the control server again while the node waits for a login.
const LOGIN_POLL: Duration = Duration::from_secs(3);

/// A connected embedded Tailscale node.
pub struct TailscaleDevice {
	device: Device,
	ipv4: Ipv4Addr,
	hostname: String,
	tailnet: Option<String>,
}

impl TailscaleDevice {
	/// Start an embedded Tailscale node from `[tailscale]` configuration.
	///
	/// Loads (or creates) the persistent key state, connects to the control
	/// server and waits until the node is authorized. While it waits for an
	/// interactive login, `on_login` gets the login URL (again on every poll,
	/// the caller filters repeats).
	pub(crate) async fn connect(config: &TailscaleConfig, on_login: impl Fn(String)) -> Result<Self, String> {
		let auth_key = config.resolve_auth_key()?;

		if let Some(parent) = config.state_file.as_deref().and_then(std::path::Path::parent)
			&& !parent.as_os_str().is_empty()
		{
			tokio::fs::create_dir_all(parent)
				.await
				.map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
		}
		let mut ts_config = match &config.state_file {
			Some(path) => tailscale::Config::default_with_key_file(path)
				.await
				.map_err(|e| format!("Failed to load the node state from {}: {e}", path.display()))?,
			None => tailscale::Config::default(),
		};
		ts_config.client_name = Some("moonshine".to_string());
		ts_config.requested_hostname = config.hostname.clone().filter(|name| !name.trim().is_empty());
		ts_config.ephemeral = config.ephemeral;
		ts_config.requested_tags = config.tags.clone();
		if let Some(url) = config.control_url.as_deref().filter(|url| !url.trim().is_empty()) {
			ts_config.control_server_url = url
				.trim()
				.parse()
				.map_err(|e| format!("Invalid control server URL '{url}': {e}"))?;
		}

		let device = Device::new(&ts_config, auth_key)
			.await
			.map_err(|e| format!("Failed to start the node: {e}"))?;

		loop {
			match device.is_authorized().await {
				Ok(AuthState::Authorized) => break,
				Ok(AuthState::NotAuthorized(url)) => {
					on_login(url.to_string());
					tokio::time::sleep(LOGIN_POLL).await;
				},
				Err(tailscale::Error::AuthKeyRejected) => {
					return Err(
						"The control server rejected the auth key. Use a new key, or remove it to log in with a link."
							.to_string(),
					);
				},
				Err(e) => return Err(format!("Failed to register with the control server: {e}")),
			}
		}

		// Waits until the control server sent this node's own entry.
		let node = device
			.self_node()
			.await
			.map_err(|e| format!("Failed to get the node's tailnet address: {e}"))?;

		Ok(Self {
			ipv4: node.tailnet_address.ipv4.addr(),
			hostname: node.hostname,
			tailnet: node.tailnet,
			device,
		})
	}

	/// The underlying tailscale device.
	pub(crate) fn device(&self) -> &Device {
		&self.device
	}

	/// This node's tailnet IPv4 address.
	pub fn ipv4(&self) -> Ipv4Addr {
		self.ipv4
	}

	/// The node's hostname on the tailnet.
	pub fn hostname(&self) -> &str {
		&self.hostname
	}

	/// The name of the tailnet, if the control server told it.
	pub fn tailnet(&self) -> Option<&str> {
		self.tailnet.as_deref()
	}
}
