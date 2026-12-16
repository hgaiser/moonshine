//! The part of Nightjar's native API (`/api/native/v1`) that Moonshine serves: what the host
//! offers this device, its library, its session, and restart and shut down.
//!
//! Nightjar reads the capabilities, the library and the session in one pass, and drops all three
//! when one fails, so the library and the session are here for restart and shut down to show.
//! The library lists the same apps as `/applist`, with the same ids: covers still come from
//! `/appasset?appid=`. The session has no actions, so Nightjar keeps quitting through
//! `/cancel`.
//!
//! Every route takes a paired device (its certificate) and answers JSON. A refusal has the real
//! HTTP status and the body `{"error":{"code":…,"message":…,"setting":null,"retry_after_ms":null}}`.
//! Nightjar adds `uniqueid` and `uuid` to every query; the routes ignore them.

use std::time::{Instant, UNIX_EPOCH};

use http_body_util::{BodyExt, Full, Limited};
use hyper::{
	Method, Request, Response, StatusCode,
	body::Bytes,
	header::{self, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::Webserver;
use crate::clients::Permissions;
use crate::config::ApplicationConfig;
use crate::power::{Action, Power, Tokens};
use crate::session::manager::{SessionPhase, SessionStatus};

/// Path prefix of every route.
pub const PREFIX: &str = "/api/native/v1/";
/// The version in `/serverinfo`'s `NativeApiVersion` and in the capabilities.
pub const VERSION: u32 = 1;

/// A refusal, as the native API words it.
struct Refusal {
	status: StatusCode,
	code: &'static str,
	message: String,
}

impl Refusal {
	fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
		Self {
			status,
			code,
			message: message.into(),
		}
	}

	fn response(self) -> Response<Full<Bytes>> {
		let body = json!({
			"error": { "code": self.code, "message": self.message, "setting": null, "retry_after_ms": null }
		});
		json_response(self.status, &body)
	}
}

fn json_response(status: StatusCode, body: &impl Serialize) -> Response<Full<Bytes>> {
	let body = serde_json::to_vec(body).unwrap_or_default();
	let mut response = Response::new(Full::new(Bytes::from(body)));
	*response.status_mut() = status;
	response
		.headers_mut()
		.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
	response
}

#[derive(Serialize)]
struct Capabilities {
	api_version: u32,
	host: HostInfo,
	features: Vec<&'static str>,
	permissions: NativePermissions,
}

#[derive(Serialize)]
struct HostInfo {
	name: String,
	version: &'static str,
	unique_id: String,
}

#[derive(Serialize, Default)]
struct NativePermissions {
	list: bool,
	view: bool,
	launch: bool,
	host_control: bool,
	restart_shutdown: bool,
	sleep: bool,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
struct Library {
	revision: String,
	games: Vec<Game>,
}

#[derive(Serialize, Debug, PartialEq, Eq, Hash)]
struct Game {
	install_id: String,
	app_id: u32,
	title: String,
	game_id: Option<String>,
	store: Option<()>,
	installed: Option<bool>,
	running: bool,
	artwork: Artwork,
}

#[derive(Serialize, Debug, PartialEq, Eq, Hash)]
struct Artwork {
	#[serde(skip_serializing_if = "Option::is_none")]
	cover: Option<String>,
	version: String,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
struct Session {
	revision: u64,
	state: &'static str,
	owner: &'static str,
	app: Option<SessionApp>,
	game_running: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	since_unix_ms: Option<u64>,
	actions: Vec<()>,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
struct SessionApp {
	install_id: String,
	app_id: u32,
	title: String,
}

#[derive(Serialize, Debug, Default, PartialEq, Eq)]
struct Availability {
	available: bool,
	reason: Option<String>,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
struct PowerOffer {
	restart: Availability,
	shutdown: Availability,
	hibernate: Availability,
	token: Option<String>,
	token_lifetime_s: u64,
	wake_from_off: bool,
	last_refusal: Option<String>,
	last_refusal_unconfirmed: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PowerRequest {
	token: String,
}

/// The library's key of an app: the UUID that `/applist` gives it. Nightjar finds the library's
/// game in the app list by this value, and takes the numeric id only for an entry with no UUID.
fn install_id(application: &ApplicationConfig) -> String {
	application.uuid()
}

/// What changes when an app's box art file changes: a hash of its path, size and time.
fn art_version(application: &ApplicationConfig) -> String {
	let Some(path) = &application.boxart else {
		return String::new();
	};
	let path = shellexpand::full(&path.to_string_lossy())
		.map(|path| path.into_owned())
		.unwrap_or_else(|_| path.to_string_lossy().into_owned());
	let mut hash = Sha256::new();
	hash.update(path.as_bytes());
	if let Ok(metadata) = std::fs::metadata(&path) {
		hash.update(metadata.len().to_le_bytes());
		if let Ok(modified) = metadata
			.modified()
			.and_then(|t| t.duration_since(UNIX_EPOCH).map_err(std::io::Error::other))
		{
			hash.update(modified.as_nanos().to_le_bytes());
		}
	}
	hex::encode(&hash.finalize()[..8])
}

/// The library of `applications`, with `running` the app of the session.
fn library(applications: &[ApplicationConfig], running: Option<i32>) -> Library {
	let games: Vec<Game> = applications
		.iter()
		.map(|application| Game {
			install_id: install_id(application),
			app_id: application.id() as u32,
			title: application.title.clone(),
			game_id: None,
			store: None,
			installed: None,
			running: running == Some(application.id()),
			artwork: Artwork {
				cover: application
					.boxart
					.as_ref()
					.map(|_| format!("/appasset?appid={}&AssetType=2&AssetIdx=0", application.id())),
				version: art_version(application),
			},
		})
		.collect();
	// The revision leaves `running` out, so a game that starts does not reload Home's apps.
	let mut hash = Sha256::new();
	for game in &games {
		hash.update(game.install_id.as_bytes());
		hash.update([0]);
		hash.update(game.title.as_bytes());
		hash.update([0]);
		hash.update(game.artwork.cover.as_deref().unwrap_or("").as_bytes());
		hash.update([0]);
		hash.update(game.artwork.version.as_bytes());
		hash.update([0]);
	}
	Library {
		revision: hex::encode(&hash.finalize()[..8]),
		games,
	}
}

/// The session as `caller` sees it, with the app for a device that may view or launch.
///
/// The owner is `you` for the device that launched or last resumed the stream, and `unknown` for
/// any other: Nightjar then shows the game as running and lets that device resume it, as with
/// `/serverinfo`'s `currentgame`. `other_device` would mark the game as held by another device,
/// without a way to take it over.
fn session(status: Option<&SessionStatus>, caller: &str, permissions: Permissions) -> Session {
	let Some(status) = status else {
		return Session {
			revision: 0,
			state: "idle",
			owner: "none",
			app: None,
			game_running: false,
			since_unix_ms: None,
			actions: Vec::new(),
		};
	};
	let state = match status.phase {
		SessionPhase::Initialized => "preparing",
		SessionPhase::Launched => "launching",
		SessionPhase::Active => "streaming",
	};
	let owner = match status.client.as_deref() {
		Some(client) if client == caller => "you",
		_ => "unknown",
	};
	let sees_app = permissions.allows(Permissions::VIEW | Permissions::LAUNCH);
	let application = &status.context.application;
	let since = status
		.started
		.duration_since(UNIX_EPOCH)
		.map(|d| d.as_millis() as u64)
		.ok();
	let mut revision = Sha256::new();
	revision.update(state.as_bytes());
	revision.update(owner.as_bytes());
	revision.update(status.context.application_id.to_le_bytes());
	revision.update(since.unwrap_or(0).to_le_bytes());
	let revision = u64::from_le_bytes(revision.finalize()[..8].try_into().expect("eight bytes"));
	Session {
		revision,
		state,
		owner,
		app: sees_app.then(|| SessionApp {
			install_id: install_id(application),
			app_id: status.context.application_id as u32,
			title: application.title.clone(),
		}),
		game_running: true,
		since_unix_ms: since,
		actions: Vec::new(),
	}
}

impl Webserver {
	/// A route under [`PREFIX`].
	pub(super) async fn native_api(
		&self,
		request: Request<hyper::body::Incoming>,
		peer_cert_fingerprint: &Option<String>,
	) -> Response<Full<Bytes>> {
		let Some(fingerprint) = peer_cert_fingerprint
			.as_deref()
			.filter(|fingerprint| self.client_manager.is_cert_paired(fingerprint).unwrap_or(false))
		else {
			return Refusal::new(StatusCode::FORBIDDEN, "not_paired", "This device is not paired.").response();
		};
		self.client_manager.record_seen(fingerprint);
		let permissions = self.client_manager.permissions(fingerprint).unwrap_or(Permissions(0));
		let route = request
			.uri()
			.path()
			.strip_prefix(PREFIX)
			.unwrap_or_default()
			.to_string();
		let result = match (request.method().clone(), route.as_str()) {
			(Method::GET, "capabilities") => Ok(self.native_capabilities(permissions).await),
			(Method::GET, "library") => self.native_library(permissions).await,
			(Method::GET, "session") => Ok(json_response(
				StatusCode::OK,
				&session(self.session_manager.status().await.as_ref(), fingerprint, permissions),
			)),
			(Method::GET, "power") => Ok(self.native_power(fingerprint, permissions).await),
			(Method::POST, "power/restart") => {
				self.native_power_action(request, fingerprint, permissions, Action::Restart)
					.await
			},
			(Method::POST, "power/shutdown") => {
				self.native_power_action(request, fingerprint, permissions, Action::ShutDown)
					.await
			},
			_ => Err(Refusal::new(
				StatusCode::NOT_FOUND,
				"not_found",
				"This PC does not offer that.",
			)),
		};
		result.unwrap_or_else(Refusal::response)
	}

	async fn native_capabilities(&self, permissions: Permissions) -> Response<Full<Bytes>> {
		let mut features = vec!["library", "session"];
		// As for sleep: listed while the setting is on and logind lets Moonshine do it.
		if self.power.supported(Action::Restart).await {
			features.push("power.restart");
		}
		if self.power.supported(Action::ShutDown).await {
			features.push("power.shutdown");
		}
		let may_power = Power::allowed(permissions);
		let restart_shutdown = may_power && features.len() > 2;
		json_response(
			StatusCode::OK,
			&Capabilities {
				api_version: VERSION,
				host: HostInfo {
					name: self.name.clone(),
					version: env!("CARGO_PKG_VERSION"),
					unique_id: self.unique_id.clone(),
				},
				features,
				permissions: NativePermissions {
					list: permissions.allows(Permissions::LIST),
					view: permissions.allows(Permissions::VIEW),
					launch: permissions.allows(Permissions::LAUNCH),
					host_control: false,
					restart_shutdown,
					sleep: may_power,
				},
			},
		)
	}

	async fn native_library(&self, permissions: Permissions) -> Result<Response<Full<Bytes>>, Refusal> {
		if !permissions.allows(Permissions::LIST) {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not list the apps of this PC.",
			));
		}
		self.application_manager.refresh().await;
		let running = self
			.session_manager
			.status()
			.await
			.map(|status| status.context.application_id);
		Ok(json_response(
			StatusCode::OK,
			&library(&self.application_manager.applications(), running),
		))
	}

	/// Whether `action` can run now for a device with `permissions`, and why not.
	async fn power_availability(&self, permissions: Permissions, action: Action) -> Availability {
		let reason = if !Power::allowed(permissions) {
			Some("This device may not restart or shut down this PC.".to_string())
		} else if !self.power.supported(action).await {
			Some(match action {
				Action::Restart => "This PC cannot restart from a client.".to_string(),
				_ => "This PC cannot shut down from a client.".to_string(),
			})
		} else {
			self.power_busy(action).await
		};
		Availability {
			available: reason.is_none(),
			reason,
		}
	}

	async fn native_power(&self, fingerprint: &str, permissions: Permissions) -> Response<Full<Bytes>> {
		let restart = self.power_availability(permissions, Action::Restart).await;
		let shutdown = self.power_availability(permissions, Action::ShutDown).await;
		let token = (restart.available || shutdown.available)
			.then(|| self.power.issue(fingerprint, Tokens::RestartShutDown, Instant::now()));
		json_response(
			StatusCode::OK,
			&PowerOffer {
				restart,
				shutdown,
				hibernate: Availability {
					available: false,
					reason: Some("This PC does not hibernate from a client.".to_string()),
				},
				token,
				token_lifetime_s: crate::power::TOKEN_LIFETIME.as_secs(),
				wake_from_off: false,
				last_refusal: None,
				last_refusal_unconfirmed: false,
			},
		)
	}

	async fn native_power_action(
		&self,
		request: Request<hyper::body::Incoming>,
		fingerprint: &str,
		permissions: Permissions,
		action: Action,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		let invalid = || {
			Refusal::new(
				StatusCode::BAD_REQUEST,
				"invalid_request",
				"The request carries one token.",
			)
		};
		let body = Limited::new(request.into_body(), 1024)
			.collect()
			.await
			.map_err(|_| invalid())?
			.to_bytes();
		let token = serde_json::from_slice::<PowerRequest>(&body)
			.map_err(|_| invalid())?
			.token;
		if !self.power.allow(action) {
			return Err(Refusal::new(
				StatusCode::NOT_FOUND,
				"not_found",
				"Restart and shut down are off on this PC.",
			));
		}
		let availability = self.power_availability(permissions, action).await;
		if !Power::allowed(permissions) {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				availability.reason.unwrap_or_default(),
			));
		}
		if let Some(reason) = availability.reason {
			return Err(Refusal::new(StatusCode::CONFLICT, "host_in_use", reason));
		}
		if !self
			.power
			.spend(fingerprint, Tokens::RestartShutDown, &token, Instant::now())
		{
			return Err(Refusal::new(
				StatusCode::CONFLICT,
				"token_expired",
				"The confirmation expired or was used. Confirm again.",
			));
		}
		crate::power::act_soon(action);
		let name = match action {
			Action::Restart => "restart",
			_ => "shutdown",
		};
		Ok(json_response(StatusCode::ACCEPTED, &json!({ "action": name })))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn app(title: &str) -> ApplicationConfig {
		ApplicationConfig {
			title: title.to_string(),
			..Default::default()
		}
	}

	#[test]
	fn the_library_lists_the_app_list_ids_and_a_revision_without_running() {
		let apps = [app("Steam"), app("Desktop")];
		let idle = library(&apps, None);
		let playing = library(&apps, Some(apps[1].id()));
		assert_eq!(idle.games.len(), 2);
		assert_eq!(idle.games[0].app_id, apps[0].id() as u32);
		assert_eq!(idle.games[0].title, "Steam");
		assert!(idle.games[0].artwork.cover.is_none(), "no box art, no cover");
		assert!(!idle.games[1].running);
		assert!(playing.games[1].running);
		assert_eq!(idle.revision, playing.revision);
		assert_ne!(idle.revision, library(&apps[..1], None).revision);
	}

	#[test]
	fn the_library_reads_as_nightjar_expects() {
		let mut steam = app("Steam");
		steam.boxart = Some("/nonexistent/steam.png".into());
		let value = serde_json::to_value(library(&[steam.clone()], None)).unwrap();
		let game = &value["games"][0];
		assert_eq!(game["install_id"], steam.uuid());
		assert_eq!(game["game_id"], serde_json::Value::Null);
		assert_eq!(game["installed"], serde_json::Value::Null);
		assert_eq!(
			game["artwork"]["cover"],
			format!("/appasset?appid={}&AssetType=2&AssetIdx=0", steam.id())
		);
		assert!(game["artwork"].get("hero").is_none(), "Moonshine has no hero art");
	}

	#[test]
	fn an_idle_host_has_an_idle_session() {
		let value = serde_json::to_value(session(None, "a", Permissions(u32::MAX))).unwrap();
		assert_eq!(value["state"], "idle");
		assert_eq!(value["owner"], "none");
		assert_eq!(value["app"], serde_json::Value::Null);
		assert_eq!(value["actions"], json!([]));
	}

	#[test]
	fn a_refusal_carries_its_code() {
		let response = Refusal::new(StatusCode::CONFLICT, "token_expired", "Confirm again.").response();
		assert_eq!(response.status(), StatusCode::CONFLICT);
	}
}
