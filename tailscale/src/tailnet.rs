use std::net::IpAddr;
#[cfg(feature = "tailscale")]
use std::sync::Arc;

use tokio::sync::watch;

use crate::config::TailscaleConfig;
#[cfg(feature = "tailscale")]
use crate::device::TailscaleDevice;

static CURRENT: std::sync::OnceLock<Tailnet> = std::sync::OnceLock::new();

/// What the embedded Tailscale node is doing, for logs and the control panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TailnetStatus {
	/// `[tailscale] enabled` is off.
	Off,
	/// Enabled, but this build has no Tailscale support.
	Unsupported,
	/// Connecting to the control server.
	Starting,
	/// The node waits for someone to open this URL and log in.
	NeedsLogin { url: String },
	/// On the tailnet.
	Running {
		hostname: String,
		ipv4: IpAddr,
		tailnet: Option<String>,
	},
	/// The node failed to start; Moonshine runs LAN-only.
	Failed { error: String },
}

impl TailnetStatus {
	/// The names this node answers to on the tailnet (MagicDNS), while it runs: the bare
	/// hostname and the full name in the tailnet.
	pub fn dns_names(&self) -> Vec<String> {
		match self {
			Self::Running { hostname, tailnet, .. } if !hostname.is_empty() => {
				let mut names = vec![hostname.clone()];
				if let Some(tailnet) = tailnet.as_deref().map(|tailnet| tailnet.trim_matches('.')) {
					names.push(format!("{hostname}.{tailnet}"));
				}
				names
			},
			_ => Vec::new(),
		}
	}
}

// Which variants get built depends on the `tailscale` feature.
#[allow(dead_code)]
#[derive(Clone)]
enum State {
	Off,
	Unsupported,
	Starting,
	NeedsLogin(String),
	#[cfg(feature = "tailscale")]
	Running(Arc<TailscaleDevice>),
	Failed(String),
}

/// Handle to the embedded Tailscale node, which starts in the background.
///
/// Startup never waits for the tailnet: the node may need a login, or the
/// control server may be unreachable. The socket types of this crate attach to
/// the tailnet once the node is up.
#[derive(Clone)]
pub struct Tailnet {
	state: watch::Receiver<State>,
}

impl Tailnet {
	/// A handle for a disabled node.
	pub fn off() -> Self {
		let (_, state) = watch::channel(State::Off);
		Self { state }
	}

	/// Start the node described by `[tailscale]`, if it is enabled, and make it the one
	/// [`Tailnet::current`] returns. Only the first call of a process counts.
	///
	/// Must be called from within a Tokio runtime.
	pub fn start(config: &TailscaleConfig) -> Self {
		if let Some(current) = CURRENT.get() {
			tracing::warn!("The Tailscale node was started already; a restart applies changes.");
			return current.clone();
		}
		let tailnet = Self::spawn(config);
		CURRENT.get_or_init(|| tailnet).clone()
	}

	fn spawn(config: &TailscaleConfig) -> Self {
		if !config.enabled {
			return Self::off();
		}

		#[cfg(not(feature = "tailscale"))]
		{
			tracing::warn!(
				"Tailscale is enabled in the config, but this build of Moonshine has no Tailscale support. Continuing LAN-only."
			);
			let (_, state) = watch::channel(State::Unsupported);
			Self { state }
		}

		#[cfg(feature = "tailscale")]
		{
			let (tx, state) = watch::channel(State::Starting);
			let config = config.clone();
			tokio::spawn(async move {
				let login_tx = tx.clone();
				let result = TailscaleDevice::connect(&config, move |url| {
					login_tx.send_if_modified(|state| {
						if matches!(state, State::NeedsLogin(current) if *current == url) {
							return false;
						}
						tracing::warn!(
							"Tailscale needs a login. Open this link to add Moonshine to your tailnet: {url}"
						);
						*state = State::NeedsLogin(url);
						true
					});
				})
				.await;

				match result {
					Ok(device) => {
						tracing::info!(
							node = %device.hostname(),
							ipv4 = %device.ipv4(),
							"Joined the tailnet; listening there as well as on the LAN."
						);
						tx.send_replace(State::Running(Arc::new(device)));
					},
					Err(error) => {
						tracing::warn!("Tailscale failed, continuing LAN-only: {error}");
						tx.send_replace(State::Failed(error));
					},
				}

				// Keep the sender, and with it the state, alive with the process.
				tx.closed().await;
			});
			Self { state }
		}
	}

	pub fn status(&self) -> TailnetStatus {
		match &*self.state.borrow() {
			State::Off => TailnetStatus::Off,
			State::Unsupported => TailnetStatus::Unsupported,
			State::Starting => TailnetStatus::Starting,
			State::NeedsLogin(url) => TailnetStatus::NeedsLogin { url: url.clone() },
			#[cfg(feature = "tailscale")]
			State::Running(device) => TailnetStatus::Running {
				hostname: device.hostname().to_string(),
				ipv4: device.ipv4().into(),
				tailnet: device.tailnet().map(str::to_string),
			},
			State::Failed(error) => TailnetStatus::Failed { error: error.clone() },
		}
	}

	/// The handle [`Tailnet::start`] made, or an "off" handle before that.
	pub fn current() -> Self {
		CURRENT.get().cloned().unwrap_or_else(Self::off)
	}

	/// The node, if it runs now.
	#[cfg(feature = "tailscale")]
	pub(crate) fn device(&self) -> Option<Arc<TailscaleDevice>> {
		match &*self.state.borrow() {
			State::Running(device) => Some(device.clone()),
			_ => None,
		}
	}

	/// Wait until the node runs. `None` if it is off or failed to start.
	#[cfg(feature = "tailscale")]
	pub(crate) async fn wait_device(&self) -> Option<Arc<TailscaleDevice>> {
		let mut state = self.state.clone();
		loop {
			match &*state.borrow_and_update() {
				State::Off | State::Unsupported | State::Failed(_) => return None,
				State::Starting | State::NeedsLogin(_) => {},
				State::Running(device) => return Some(device.clone()),
			}
			if state.changed().await.is_err() {
				return None;
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn dns_names_include_the_full_name() {
		let status = TailnetStatus::Running {
			hostname: "moonshine".to_string(),
			ipv4: IpAddr::from([100, 64, 0, 1]),
			tailnet: Some("tail1234.ts.net.".to_string()),
		};
		assert_eq!(status.dns_names(), ["moonshine", "moonshine.tail1234.ts.net"]);
		assert!(TailnetStatus::Starting.dns_names().is_empty());
	}
}
