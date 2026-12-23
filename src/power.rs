//! Sleep PC: a paired client puts the host to sleep (`/power-actions/v1`, Vibepollo's wire format,
//! which Nightjar speaks).
//!
//! `GET /power-actions/v1` answers whether the host can sleep, whether this device may make it,
//! and, when both hold and the host is idle, a single-use token that lives
//! [`TOKEN_LIFETIME`]. `POST /power-actions/v1/sleep?token=` with an empty body spends it: the
//! host answers 202 and then suspends through logind. Both answer an XML document whose
//! `status_code` is the HTTP status:
//!
//! ```xml
//! <root status_code="200" status_message="">
//!   <PowerActionVersion>1</PowerActionVersion><SleepSupported>1</SleepSupported>
//!   <SleepAllowed>1</SleepAllowed><SleepAvailable>1</SleepAvailable>
//!   <SleepActiveSessionPolicy>idle-only</SleepActiveSessionPolicy>
//!   <SleepToken>64 hex digits</SleepToken><SleepTokenLifetimeSeconds>30</SleepTokenLifetimeSeconds>
//!   <SleepAccepted>0</SleepAccepted>
//! </root>
//! ```
//!
//! - Supported: `allow_sleep` is on and logind's `CanSuspend` answers `yes` (or `inhibited`).
//!   Moonshine runs without a login session, so that takes the polkit rule
//!   `51-moonshine-power.rules` (the `moonshine` group may suspend, restart and power off).
//! - Allowed: the device has the launch permission.
//! - Idle: no stream runs, and no other program holds a block-mode sleep inhibitor (Steam during
//!   a download, for one). The refusal names what keeps the host on, and the client shows it.
//!
//! Refusals: 400 for a request without exactly one token or with a body, 401 for a device that is
//! not paired, 403 for one without the permission, 409 while the host is busy or for a token that
//! is unknown, expired or spent, 501 when the host cannot sleep.
//!
//! Restart and shut down use the same tokens, checks and logind calls (`Reboot`, `PowerOff`)
//! through Nightjar's native API (`crate::webserver::native`), under their own setting,
//! `allow_restart_shutdown`. Hibernate (`Hibernate`) goes through the native API too, under
//! `allow_sleep`.
//!
//! With `MOONSHINE_POWER_DRY_RUN` set, the host reports that it can do every action and logs it
//! instead, for tests.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::clients::Permissions;

/// Path of the offer.
pub const CAPABILITIES_PATH: &str = "/power-actions/v1";
/// Path of the sleep request.
pub const SLEEP_PATH: &str = "/power-actions/v1/sleep";
/// The version of the wire format.
pub const VERSION: u32 = 1;
/// How long a token may be spent.
pub const TOKEN_LIFETIME: Duration = Duration::from_secs(30);
/// How long the host waits after its answer before it acts, so the answer gets out.
const ACTION_DELAY: Duration = Duration::from_millis(500);
/// The most tokens that wait at once; the oldest goes first.
const MAX_TOKENS: usize = 16;
/// The inhibitor Moonshine itself holds during a stream.
const OWN_INHIBITOR: &str = "Moonshine";

/// One of logind's inhibitors: what, who, why, mode, uid and pid.
type Inhibitor = (String, String, String, String, u32, u32);

/// The system bus, connected on first use and shared: serverinfo asks logind on each request of
/// a paired device.
async fn system_bus() -> zbus::Result<&'static zbus::Connection> {
	static BUS: tokio::sync::OnceCell<zbus::Connection> = tokio::sync::OnceCell::const_new();
	BUS.get_or_try_init(zbus::Connection::system).await
}

/// Whether tests asked for a suspend that only logs.
fn dry_run() -> bool {
	std::env::var_os("MOONSHINE_POWER_DRY_RUN").is_some()
}

/// What a client asks the host to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
	Sleep,
	Restart,
	ShutDown,
	Hibernate,
}

impl Action {
	/// logind's question whether the host may do it.
	fn can_method(self) -> &'static str {
		match self {
			Action::Sleep => "CanSuspend",
			Action::Restart => "CanReboot",
			Action::ShutDown => "CanPowerOff",
			Action::Hibernate => "CanHibernate",
		}
	}

	/// logind's method that does it.
	fn method(self) -> &'static str {
		match self {
			Action::Sleep => "Suspend",
			Action::Restart => "Reboot",
			Action::ShutDown => "PowerOff",
			Action::Hibernate => "Hibernate",
		}
	}

	/// The kind of inhibitor that blocks it.
	fn inhibitor(self) -> &'static str {
		match self {
			Action::Sleep | Action::Hibernate => "sleep",
			Action::Restart | Action::ShutDown => "shutdown",
		}
	}

	/// The words for logs.
	fn describe(self) -> &'static str {
		match self {
			Action::Sleep => "put the host to sleep",
			Action::Restart => "restart the host",
			Action::ShutDown => "shut the host down",
			Action::Hibernate => "hibernate the host",
		}
	}
}

/// Which actions a token is for: restart and shut down share theirs, as Nightjar's native API
/// has one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tokens {
	Sleep,
	RestartShutDown,
}

/// A token, for the device that got it.
struct Token {
	value: String,
	client: String,
	kind: Tokens,
	made: Instant,
}

/// The power settings and the tokens that wait.
#[derive(Clone)]
pub struct Power {
	allow_sleep: Arc<AtomicBool>,
	allow_restart_shutdown: Arc<AtomicBool>,
	tokens: Arc<Mutex<Vec<Token>>>,
}

impl Power {
	pub fn new(allow_sleep: bool, allow_restart_shutdown: bool) -> Self {
		Self {
			allow_sleep: Arc::new(AtomicBool::new(allow_sleep)),
			allow_restart_shutdown: Arc::new(AtomicBool::new(allow_restart_shutdown)),
			tokens: Arc::default(),
		}
	}

	/// Turn sleep on or off.
	pub fn set_allow_sleep(&self, allow: bool) {
		self.allow_sleep.store(allow, Ordering::Relaxed);
	}

	/// Turn restart and shut down on or off.
	pub fn set_allow_restart_shutdown(&self, allow: bool) {
		self.allow_restart_shutdown.store(allow, Ordering::Relaxed);
	}

	/// Whether the setting of `action` is on.
	pub fn allow(&self, action: Action) -> bool {
		match action {
			// Hibernate is a sleep, as in Rubylight: the same setting.
			Action::Sleep | Action::Hibernate => &self.allow_sleep,
			Action::Restart | Action::ShutDown => &self.allow_restart_shutdown,
		}
		.load(Ordering::Relaxed)
	}

	/// Whether the setting of `action` is on and logind lets Moonshine do it.
	pub async fn supported(&self, action: Action) -> bool {
		self.allow(action) && can(action).await
	}

	/// Whether a device with `permissions` may make the host sleep, restart or shut down.
	pub fn allowed(permissions: Permissions) -> bool {
		permissions.allows(Permissions::LAUNCH)
	}

	/// A new token of `kind` for `client` (its certificate fingerprint).
	pub fn issue(&self, client: &str, kind: Tokens, now: Instant) -> String {
		let mut bytes = [0u8; 32];
		aws_lc_rs::rand::SecureRandom::fill(&aws_lc_rs::rand::SystemRandom::new(), &mut bytes)
			.expect("the system random source works");
		let value = hex::encode(bytes);
		let mut tokens = self.tokens.lock().unwrap_or_else(PoisonError::into_inner);
		tokens.retain(|token| now.saturating_duration_since(token.made) < TOKEN_LIFETIME);
		if tokens.len() >= MAX_TOKENS {
			tokens.remove(0);
		}
		tokens.push(Token {
			value: value.clone(),
			client: client.to_string(),
			kind,
			made: now,
		});
		value
	}

	/// Spend `client`'s `token` of `kind`: whether it was one of its own that lived and was not
	/// spent.
	pub fn spend(&self, client: &str, kind: Tokens, token: &str, now: Instant) -> bool {
		let mut tokens = self.tokens.lock().unwrap_or_else(PoisonError::into_inner);
		let Some(at) = tokens
			.iter()
			.position(|t| t.value == token && t.client == client && t.kind == kind)
		else {
			return false;
		};
		let token = tokens.remove(at);
		now.saturating_duration_since(token.made) < TOKEN_LIFETIME
	}
}

/// What the host says about sleep to one device.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reply {
	pub status: u16,
	pub message: String,
	pub supported: bool,
	pub allowed: bool,
	pub token: Option<String>,
	pub accepted: bool,
}

impl Reply {
	/// The XML document.
	pub fn document(&self) -> String {
		let bit = |value: bool| u8::from(value);
		let token = self
			.token
			.as_ref()
			.map(|token| format!("<SleepToken>{token}</SleepToken>"))
			.unwrap_or_default();
		format!(
			"<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"{}\" status_message=\"{}\">\
			 <PowerActionVersion>{VERSION}</PowerActionVersion>\
			 <SleepSupported>{}</SleepSupported><SleepAllowed>{}</SleepAllowed>\
			 <SleepAvailable>{}</SleepAvailable>\
			 <SleepActiveSessionPolicy>idle-only</SleepActiveSessionPolicy>{token}\
			 <SleepTokenLifetimeSeconds>{}</SleepTokenLifetimeSeconds>\
			 <SleepAccepted>{}</SleepAccepted></root>",
			self.status,
			escape(&self.message),
			bit(self.supported),
			bit(self.allowed),
			bit(self.token.is_some()),
			TOKEN_LIFETIME.as_secs(),
			bit(self.accepted),
		)
	}
}

/// `text` for an XML attribute.
fn escape(text: &str) -> String {
	text.replace('&', "&amp;")
		.replace('<', "&lt;")
		.replace('>', "&gt;")
		.replace('"', "&quot;")
}

/// The token of a sleep request: its query is `token=` and 64 lowercase hex digits, nothing
/// else.
pub fn request_token(query: Option<&str>) -> Option<&str> {
	let token = query?.strip_prefix("token=")?;
	(token.len() == 64 && token.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then_some(token)
}

/// Why the host cannot do an action now, in words a client can show; `None` when it is idle.
pub fn busy_reason(stream_running: bool, blockers: &[String]) -> Option<String> {
	if stream_running {
		return Some("A stream is running on this PC.".to_string());
	}
	match blockers {
		[] => None,
		[one] => Some(format!("{one} keeps this PC on.")),
		many => Some(format!("{} keep this PC on.", many.join(", "))),
	}
}

/// Whether logind's answer to `CanSuspend` (or `CanReboot`, `CanPowerOff`) lets Moonshine do
/// it: `yes`, or `inhibited`, which newer logind answers while a program blocks it (the offer
/// then names it as busy).
fn answer_supported(answer: &str) -> bool {
	matches!(answer, "yes" | "inhibited")
}

/// Whether logind lets Moonshine do `action` (see [`answer_supported`]).
async fn can(action: Action) -> bool {
	if dry_run() {
		return true;
	}
	let answer: zbus::Result<String> = async {
		let connection = system_bus().await?;
		let reply = connection
			.call_method(
				Some("org.freedesktop.login1"),
				"/org/freedesktop/login1",
				Some("org.freedesktop.login1.Manager"),
				action.can_method(),
				&(),
			)
			.await?;
		reply.body().deserialize::<String>()
	}
	.await;
	match answer {
		Ok(answer) if answer_supported(&answer) => true,
		Ok(answer) => {
			tracing::debug!(
				"logind answers '{answer}' to {}: is the polkit rule 51-moonshine-power.rules installed, and does Moonshine run with the 'moonshine' group?",
				action.can_method()
			);
			false
		},
		Err(e) => {
			tracing::debug!("Cannot ask logind {}: {e}", action.can_method());
			false
		},
	}
}

/// The programs other than Moonshine that block `action`, as "who (why)".
pub async fn blockers(action: Action) -> Vec<String> {
	if dry_run() {
		return Vec::new();
	}
	let inhibitors: zbus::Result<Vec<Inhibitor>> = async {
		let connection = system_bus().await?;
		let reply = connection
			.call_method(
				Some("org.freedesktop.login1"),
				"/org/freedesktop/login1",
				Some("org.freedesktop.login1.Manager"),
				"ListInhibitors",
				&(),
			)
			.await?;
		reply.body().deserialize()
	}
	.await;
	match inhibitors {
		Ok(inhibitors) => blocking(&inhibitors, action.inhibitor()),
		Err(e) => {
			tracing::debug!("Cannot list logind's inhibitors: {e}");
			Vec::new()
		},
	}
}

/// Of logind's inhibitors (what, who, why, mode, uid, pid), the block-mode inhibitors of `kind`
/// (`sleep` or `shutdown`) of other programs.
fn blocking(inhibitors: &[Inhibitor], kind: &str) -> Vec<String> {
	inhibitors
		.iter()
		.filter(|(what, who, _, mode, _, _)| {
			mode == "block" && what.split(':').any(|what| what == kind) && who != OWN_INHIBITOR
		})
		.map(|(_, who, why, _, _, _)| match why.is_empty() {
			true => who.clone(),
			false => format!("{who} ({why})"),
		})
		.collect()
}

/// Do `action` after a short delay, so the answer to the request gets out first.
pub fn act_soon(action: Action) {
	tokio::spawn(async move {
		tokio::time::sleep(ACTION_DELAY).await;
		if dry_run() {
			tracing::info!("A client asked to {} (dry run: nothing happens).", action.describe());
			return;
		}
		tracing::info!("A client asked to {}.", action.describe());
		let result: zbus::Result<()> = async {
			let connection = system_bus().await?;
			connection
				.call_method(
					Some("org.freedesktop.login1"),
					"/org/freedesktop/login1",
					Some("org.freedesktop.login1.Manager"),
					action.method(),
					&(false,),
				)
				.await?;
			Ok(())
		}
		.await;
		if let Err(e) = result {
			tracing::warn!("logind did not {}: {e}", action.describe());
		}
	});
}

#[cfg(test)]
mod tests {
	use super::*;

	const A: &str = "client-a";

	#[test]
	fn a_token_is_spent_once_by_its_own_device() {
		let power = Power::new(true, true);
		let now = Instant::now();
		let token = power.issue(A, Tokens::Sleep, now);
		assert_eq!(token.len(), 64);
		assert!(!power.spend("client-b", Tokens::Sleep, &token, now), "another device");
		assert!(!power.spend(A, Tokens::RestartShutDown, &token, now), "another kind");
		assert!(power.spend(A, Tokens::Sleep, &token, now));
		assert!(!power.spend(A, Tokens::Sleep, &token, now), "spent");
	}

	#[test]
	fn a_token_expires() {
		let power = Power::new(true, true);
		let now = Instant::now();
		let token = power.issue(A, Tokens::Sleep, now);
		assert!(!power.spend(A, Tokens::Sleep, &token, now + TOKEN_LIFETIME));
	}

	#[test]
	fn the_oldest_tokens_go_past_the_limit() {
		let power = Power::new(true, true);
		let now = Instant::now();
		let first = power.issue(A, Tokens::Sleep, now);
		for _ in 0..MAX_TOKENS {
			power.issue(A, Tokens::Sleep, now);
		}
		assert!(!power.spend(A, Tokens::Sleep, &first, now));
	}

	#[test]
	fn a_request_carries_exactly_one_token() {
		let token = "0123456789abcdef".repeat(4);
		assert_eq!(request_token(Some(&format!("token={token}"))), Some(token.as_str()));
		assert_eq!(request_token(None), None);
		assert_eq!(request_token(Some(&format!("token={token}&x=1"))), None);
		assert_eq!(request_token(Some(&format!("x=1&token={token}"))), None);
		assert_eq!(request_token(Some(&format!("token={}", token.to_uppercase()))), None);
		assert_eq!(request_token(Some("token=abc")), None);
	}

	#[test]
	fn an_offer_reads_as_nightjar_expects() {
		let reply = Reply {
			status: 200,
			supported: true,
			allowed: true,
			token: Some("ab".repeat(32)),
			..Reply::default()
		};
		let document = reply.document();
		assert!(document.contains("<root status_code=\"200\" status_message=\"\">"));
		assert!(document.contains("<SleepAvailable>1</SleepAvailable>"));
		assert!(document.contains(&format!("<SleepToken>{}</SleepToken>", "ab".repeat(32))));
		assert!(document.contains("<SleepTokenLifetimeSeconds>30</SleepTokenLifetimeSeconds>"));
		assert!(document.contains("<SleepAccepted>0</SleepAccepted>"));
		let busy = Reply {
			status: 409,
			message: "Steam (\"download\") keeps this PC on.".to_string(),
			supported: true,
			allowed: true,
			..Reply::default()
		};
		let document = busy.document();
		assert!(!document.contains("SleepToken>"));
		assert!(document.contains("<SleepAvailable>0</SleepAvailable>"));
		assert!(document.contains("status_message=\"Steam (&quot;download&quot;) keeps this PC on.\""));
	}

	#[test]
	fn an_inhibited_suspend_is_supported_and_a_challenge_is_not() {
		assert!(answer_supported("yes"));
		assert!(answer_supported("inhibited"));
		for answer in ["challenge", "no", "na"] {
			assert!(!answer_supported(answer), "{answer}");
		}
	}

	#[test]
	fn other_programs_that_block_sleep_are_named() {
		let inhibitor = |what: &str, who: &str, why: &str, mode: &str| {
			(
				what.to_string(),
				who.to_string(),
				why.to_string(),
				mode.to_string(),
				1000,
				1,
			)
		};
		let inhibitors = [
			inhibitor("sleep", "Moonshine", "streaming session", "block"),
			inhibitor("shutdown:sleep", "Steam", "Downloading", "block"),
			inhibitor("sleep", "NetworkManager", "", "delay"),
			inhibitor("idle", "Firefox", "video", "block"),
			inhibitor("sleep", "backup", "", "block"),
		];
		assert_eq!(blocking(&inhibitors, "sleep"), ["Steam (Downloading)", "backup"]);
		assert_eq!(blocking(&inhibitors, "shutdown"), ["Steam (Downloading)"]);
		assert_eq!(busy_reason(false, &[]), None);
		assert_eq!(
			busy_reason(false, &["Steam (Downloading)".to_string()]),
			Some("Steam (Downloading) keeps this PC on.".to_string())
		);
		assert_eq!(
			busy_reason(true, &[]),
			Some("A stream is running on this PC.".to_string())
		);
	}
}
