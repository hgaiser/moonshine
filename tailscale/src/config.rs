use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Configuration for the optional Tailscale transport (`[tailscale]`).
///
/// When enabled, Moonshine runs an embedded Tailscale node (no system
/// `tailscaled` required) and also accepts connections over the tailnet. The
/// LAN listeners stay up either way; if the node fails to start, Moonshine logs
/// a warning and keeps working LAN-only.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TailscaleConfig {
	/// Run the embedded Tailscale node.
	pub enabled: bool,

	/// Where the node keeps its keys (its identity on the tailnet).
	///
	/// Created on first use. Defaults to `tailscale-state.json` in Moonshine's
	/// data directory (`~/.local/share/moonshine`), next to `state.toml`.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub state_file: Option<PathBuf>,

	/// Auth key (`tskey-...`) for unattended registration.
	///
	/// Only needed for the first start: once registered, the node logs in with
	/// the keys in `state_file`. Without one (and without `auth_key_file` or the
	/// `TS_AUTH_KEY` environment variable), the first start prints a login link.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub auth_key: Option<String>,

	/// A file holding the auth key, for secret managers. Used when `auth_key`
	/// is not set.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub auth_key_file: Option<PathBuf>,

	/// Hostname to request on the tailnet. Defaults to the OS hostname.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub hostname: Option<String>,

	/// Register as an ephemeral node (removed from the tailnet shortly after
	/// it goes offline).
	pub ephemeral: bool,

	/// Tags to request for the node (needs a tag-capable auth key).
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub tags: Vec<String>,

	/// Control server URL, for example a Headscale server. Defaults to the
	/// Tailscale control plane.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub control_url: Option<String>,

	/// Serve the web control panel on the tailnet too. Anyone on the tailnet
	/// who can reach this node can then open it, whatever `[ui]
	/// allowed_networks` says, so limit who reaches it with tailnet ACLs.
	pub console: bool,
}

impl TailscaleConfig {
	pub fn is_default(&self) -> bool {
		*self == Self::default()
	}

	/// The auth key from `auth_key`, `auth_key_file` or `TS_AUTH_KEY`, in that order.
	pub fn resolve_auth_key(&self) -> Result<Option<String>, String> {
		if let Some(key) = self.auth_key.as_deref().map(str::trim).filter(|key| !key.is_empty()) {
			return Ok(Some(key.to_string()));
		}
		if let Some(path) = &self.auth_key_file {
			let key = std::fs::read_to_string(path)
				.map_err(|e| format!("Failed to read the auth key file {}: {e}", path.display()))?;
			let key = key.trim();
			return Ok((!key.is_empty()).then(|| key.to_string()));
		}
		Ok(std::env::var("TS_AUTH_KEY").ok().filter(|key| !key.trim().is_empty()))
	}
}

// Hand-written so the auth key never ends up in a log.
impl std::fmt::Debug for TailscaleConfig {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("TailscaleConfig")
			.field("enabled", &self.enabled)
			.field("state_file", &self.state_file)
			.field("auth_key", &self.auth_key.as_ref().map(|_| "<redacted>"))
			.field("auth_key_file", &self.auth_key_file)
			.field("hostname", &self.hostname)
			.field("ephemeral", &self.ephemeral)
			.field("tags", &self.tags)
			.field("control_url", &self.control_url)
			.field("console", &self.console)
			.finish()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn debug_redacts_auth_key() {
		let config = TailscaleConfig {
			auth_key: Some("tskey-secret".into()),
			..Default::default()
		};
		assert!(!format!("{config:?}").contains("tskey-secret"));
	}

	#[test]
	fn auth_key_prefers_config_over_file() {
		let dir = std::env::temp_dir().join(format!("moonshine-ts-test-{}", std::process::id()));
		std::fs::create_dir_all(&dir).unwrap();
		let file = dir.join("key");
		std::fs::write(&file, "tskey-from-file\n").unwrap();

		let mut config = TailscaleConfig {
			auth_key_file: Some(file.clone()),
			..Default::default()
		};
		assert_eq!(config.resolve_auth_key().unwrap().as_deref(), Some("tskey-from-file"));

		config.auth_key = Some("tskey-inline".into());
		assert_eq!(config.resolve_auth_key().unwrap().as_deref(), Some("tskey-inline"));

		std::fs::remove_dir_all(&dir).unwrap();
	}
}
