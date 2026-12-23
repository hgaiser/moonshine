//! The part of Nightjar's native API (`/api/native/v1`) that Moonshine serves: what the host
//! offers this device, its library, its session, Continue here, and restart and shut down.
//!
//! Nightjar reads the capabilities, the library and the session in one pass, and drops all three
//! when one fails, so the library and the session are here for restart and shut down to show.
//! The library lists the same apps as `/applist`, with the same ids: covers still come from
//! `/appasset?appid=`. The session has no actions, so Nightjar keeps quitting through
//! `/cancel`. Continue here (`session/continue-here`) ends another device's stream of the game,
//! which keeps running, so the caller can resume it; the session tells the device whose stream
//! moved where it went.
//!
//! Every route takes a paired device (its certificate) and answers JSON. A refusal has the real
//! HTTP status and the body `{"error":{"code":…,"message":…,"setting":null,"retry_after_ms":null}}`.
//! Nightjar adds `uniqueid` and `uuid` to every query; the routes ignore them.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
use crate::app_scanner::store::{GameUpdate, steam_games};
use crate::clients::Permissions;
use crate::config::ApplicationConfig;
use crate::power::{Action, Power, Tokens};
use crate::session::guest_list::{self, ActionError};
use crate::session::manager::{SessionPhase, SessionStatus};
use crate::session::stream::control::{GuestJoin, GuestPermission};

/// How long a device whose stream moved is told where it went, while the other device streams.
const MOVED_FOR: Duration = Duration::from_secs(120);
/// How long it is told so while the other device has not resumed yet: a device that never comes
/// (it crashed, or lost its network) gives the game back after this.
const ON_ITS_WAY_FOR: Duration = Duration::from_secs(20);

/// Path prefix of every route.
pub const PREFIX: &str = "/api/native/v1/";
/// The version in `/serverinfo`'s `NativeApiVersion` and in the capabilities.
pub const VERSION: u32 = 1;

/// A refusal, as the native API words it.
#[derive(Debug)]
pub(super) struct Refusal {
	status: StatusCode,
	code: &'static str,
	message: String,
}

impl Refusal {
	pub(super) fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
		Self {
			status,
			code,
			message: message.into(),
		}
	}

	pub(super) fn response(self) -> Response<Full<Bytes>> {
		let body = json!({
			"error": { "code": self.code, "message": self.message, "setting": null, "retry_after_ms": null }
		});
		json_response(self.status, &body)
	}
}

pub(super) fn json_response(status: StatusCode, body: &impl Serialize) -> Response<Full<Bytes>> {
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
	file_upload: bool,
	file_download: bool,
	shared_folders: bool,
	restart_shutdown: bool,
	sleep: bool,
	pairing_approve: bool,
	usb: bool,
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
	store: Option<GameStore>,
	installed: Option<bool>,
	running: bool,
	artwork: Artwork,
	#[serde(skip_serializing_if = "Option::is_none")]
	last_played: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	playtime_minutes: Option<u64>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	collections: Vec<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	update: Option<GameUpdate>,
}

#[derive(Serialize, Debug, PartialEq, Eq, Hash)]
struct GameStore {
	source: &'static str,
	id: String,
	name: &'static str,
}

#[derive(Serialize, Debug, PartialEq, Eq, Hash)]
struct Artwork {
	#[serde(skip_serializing_if = "Option::is_none")]
	cover: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	hero: Option<String>,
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
	/// The game and the device that plays it, when that is another device.
	#[serde(skip_serializing_if = "Option::is_none")]
	playing_on: Option<PlayingOn>,
	/// Where the caller's stream went, within [`MOVED_FOR`].
	#[serde(skip_serializing_if = "Option::is_none")]
	moved_to: Option<MovedTo>,
	/// The running game is the caller's.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	owns_game: bool,
	/// The caller's microphone reaches the host while another device's plays.
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	microphone_busy: bool,
	actions: Vec<SessionAction>,
}

/// A session action and whether the caller may take it.
#[derive(Serialize, Debug, PartialEq, Eq)]
struct SessionAction {
	id: &'static str,
	allowed: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	reason: Option<&'static str>,
}

impl SessionAction {
	fn new(id: &'static str, refusal: Option<&'static str>) -> Self {
		Self {
			id,
			allowed: refusal.is_none(),
			reason: refusal,
		}
	}
}

/// Whether a device may close the running game: its own with the launch permission, and anyone's
/// with Host control.
pub(super) fn may_close_game(own: bool, permissions: Permissions) -> bool {
	permissions.allows(Permissions::HOST_CONTROL) || (own && permissions.allows(Permissions::LAUNCH))
}

/// The session actions for the caller, `owner` as [`session`] says it. The device that plays may
/// disconnect (the game runs on), and end the session or close the game with the launch
/// permission; a device with Host control may close the game anyone plays.
fn actions(owner: &str, streaming: bool, permissions: Permissions) -> Vec<SessionAction> {
	let launch = permissions.allows(Permissions::LAUNCH);
	let own = owner == "you";
	let owner_only = |allowed: bool| {
		if !own {
			Some("not_session_owner")
		} else if !allowed {
			Some("permission_required")
		} else {
			None
		}
	};
	let close = if may_close_game(own, permissions) {
		None
	} else if own {
		Some("permission_required")
	} else {
		Some("host_control_required")
	};
	vec![
		SessionAction::new("disconnect", owner_only(streaming)),
		SessionAction::new("end", owner_only(launch)),
		SessionAction::new("close_game", close),
	]
}

#[derive(Serialize, Debug, PartialEq, Eq)]
struct PlayingOn {
	device: String,
	app: SessionApp,
}

#[derive(Serialize, Debug, PartialEq, Eq)]
struct MovedTo {
	device: String,
	since_unix_ms: u64,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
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

/// What changes when an app's pictures change: a hash of the path, size and time of each file.
fn art_version(application: &ApplicationConfig) -> String {
	let hero = application.store.as_ref().and_then(|store| store.hero.clone());
	let paths: Vec<_> = boxart_path(application).into_iter().chain(hero).collect();
	if paths.is_empty() {
		return String::new();
	}
	let mut hash = Sha256::new();
	for path in paths {
		hash.update(path.to_string_lossy().as_bytes());
		if let Ok(metadata) = std::fs::metadata(&path) {
			hash.update(metadata.len().to_le_bytes());
			if let Ok(modified) = metadata
				.modified()
				.and_then(|t| t.duration_since(UNIX_EPOCH).map_err(std::io::Error::other))
			{
				hash.update(modified.as_nanos().to_le_bytes());
			}
		}
	}
	hex::encode(&hash.finalize()[..8])
}

/// The library of `applications`, with `running` the app of the session.
///
/// It reads the pictures' times and Steam's files, so it blocks.
fn library(applications: &[ApplicationConfig], running: Option<i32>) -> Library {
	let steam = steam_games(applications.iter().filter_map(|application| {
		let store = application.store.as_ref()?;
		Some((store.id.as_str(), store.steam.as_ref()?))
	}));
	let games: Vec<Game> = applications
		.iter()
		.map(|application| {
			let store = application.store.as_ref();
			let steam = store
				.and_then(|store| steam.get(&store.steam.as_ref()?.manifest).cloned())
				.unwrap_or_default();
			let played = store.map(|store| store.played).unwrap_or_default();
			let asset = |kind: u32| format!("/appasset?appid={}&AssetType={kind}&AssetIdx=0", application.id());
			Game {
				install_id: install_id(application),
				app_id: application.id() as u32,
				title: application.title.clone(),
				game_id: store.map(|store| format!("{}:{}", store.source, store.id)),
				store: store.map(|store| GameStore {
					source: store.source,
					id: store.id.clone(),
					name: store.store_name(),
				}),
				// The scanners list only installed games.
				installed: store.map(|_| true),
				running: running == Some(application.id()),
				artwork: Artwork {
					cover: application.boxart.as_ref().map(|_| asset(super::ASSET_COVER)),
					hero: store
						.and_then(|store| store.hero.as_ref())
						.map(|_| asset(super::ASSET_HERO)),
					version: art_version(application),
				},
				last_played: steam.played.last.or(played.last),
				playtime_minutes: steam.played.minutes.or(played.minutes),
				collections: steam.collections,
				update: steam.update,
			}
		})
		.collect();
	// The revision leaves `running` out, so a game that starts does not reload Home's apps.
	let mut hash = Sha256::new();
	for game in &games {
		let mut game = serde_json::to_value(game).unwrap_or_default();
		if let Some(game) = game.as_object_mut() {
			game.remove("running");
		}
		hash.update(game.to_string().as_bytes());
		hash.update([0]);
	}
	Library {
		revision: hex::encode(&hash.finalize()[..8]),
		games,
	}
}

/// The session as `caller` sees it.
///
/// The owner is `you` for the device that launched or last resumed the stream, `other_device`
/// for another paired device, and `unknown` when the session does not know its device (a browser
/// started it). The app goes to a device that may view or launch, except for `other_device`:
/// then `playing_on` names the game and the device, for a device that may list or view, and
/// Nightjar offers Continue here. `moved_to` tells a device whose stream moved where it went, for
/// [`ON_ITS_WAY_FOR`] while the other device is on its way, and [`MOVED_FOR`] while it streams. `name` gives a device's name.
fn session(
	status: Option<&SessionStatus>,
	caller: &str,
	permissions: Permissions,
	name: &dyn Fn(&str) -> String,
	now: SystemTime,
) -> Session {
	let Some(status) = status else {
		return Session {
			revision: 0,
			state: "idle",
			owner: "none",
			app: None,
			game_running: false,
			since_unix_ms: None,
			playing_on: None,
			moved_to: None,
			owns_game: false,
			microphone_busy: false,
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
		Some(_) => "other_device",
		None => "unknown",
	};
	let unix_ms = |time: SystemTime| time.duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).ok();
	let application = &status.context.application;
	let app = SessionApp {
		install_id: install_id(application),
		app_id: status.context.application_id as u32,
		title: application.title.clone(),
	};
	let may_see_devices = permissions.allows(Permissions::LIST | Permissions::VIEW);
	let playing_on = (owner == "other_device" && may_see_devices).then(|| PlayingOn {
		device: name(status.client.as_deref().unwrap_or_default()),
		app: app.clone(),
	});
	let moved_to = status
		.moved
		.as_ref()
		.filter(|moved| {
			let age = now.duration_since(moved.since).unwrap_or_default();
			// On its way (the caller still holds the session) or streaming.
			let current = if status.client.as_deref() == Some(caller) {
				age < ON_ITS_WAY_FOR
			} else {
				status.client.as_deref() == Some(moved.to.as_str()) && age < MOVED_FOR
			};
			moved.from.as_deref() == Some(caller) && moved.to != caller && current
		})
		.map(|moved| MovedTo {
			device: if may_see_devices {
				name(&moved.to)
			} else {
				String::new()
			},
			since_unix_ms: unix_ms(moved.since).unwrap_or(0),
		});
	let since = unix_ms(status.started);
	let mut revision = Sha256::new();
	revision.update(state.as_bytes());
	revision.update(owner.as_bytes());
	revision.update(status.context.application_id.to_le_bytes());
	revision.update(since.unwrap_or(0).to_le_bytes());
	revision.update(moved_to.as_ref().map_or(0, |moved| moved.since_unix_ms).to_le_bytes());
	let revision = u64::from_le_bytes(revision.finalize()[..8].try_into().expect("eight bytes"));
	let sees_app = owner != "other_device" && permissions.allows(Permissions::VIEW | Permissions::LAUNCH);
	let streaming = matches!(status.phase, SessionPhase::Active);
	Session {
		revision,
		state,
		owner,
		app: sees_app.then_some(app),
		game_running: true,
		since_unix_ms: since,
		playing_on,
		moved_to,
		owns_game: owner == "you",
		microphone_busy: false,
		actions: actions(owner, streaming, permissions),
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
			(Method::GET, "capabilities") => Ok(self.native_capabilities(fingerprint, permissions).await),
			(Method::GET, "library") => self.native_library(permissions).await,
			(Method::GET, "session") => {
				let mut session = session(
					self.session_manager.status().await.as_ref(),
					fingerprint,
					permissions,
					&|device| self.device_name(device),
					SystemTime::now(),
				);
				session.microphone_busy = self.session_manager.microphone_busy(fingerprint).await;
				Ok(json_response(StatusCode::OK, &session))
			},
			(Method::POST, action @ ("session/disconnect" | "session/end" | "session/close-game")) => {
				self.native_session_action(&action["session/".len()..], fingerprint, permissions)
					.await
			},
			(Method::POST, "session/continue-here") => self.native_continue_here(fingerprint, permissions).await,
			(Method::GET, "session/curtain") => self.native_curtain(None, fingerprint, permissions).await,
			(Method::POST, "session/curtain/dismiss") => {
				self.native_curtain(Some(request), fingerprint, permissions).await
			},
			(Method::GET, "session/guests") => self.native_guests(fingerprint, permissions).await,
			(Method::POST, route) if route.starts_with("session/guests/") => {
				self.native_guest_action(request, &route["session/guests/".len()..], fingerprint, permissions)
					.await
			},
			(Method::GET, crate::usb::TUNNEL_ROUTE) => self.native_usb_tunnel(request, fingerprint).await,
			(Method::GET, "dvr") => self.native_dvr_status(permissions).await,
			(Method::POST, "dvr/clip") => self.native_dvr_clip(request, fingerprint, permissions).await,
			(Method::POST, "dvr/record") => self.native_dvr_record(request, fingerprint, permissions).await,
			(Method::GET, "dvr/clips") => self.native_dvr_clips(&request, permissions).await,
			(Method::DELETE, route) if route.starts_with("dvr/clips/") => {
				let id = route["dvr/clips/".len()..].to_string();
				self.native_dvr_delete(&id, permissions).await
			},
			(Method::GET, "stream/doctor") => self.native_doctor(None, fingerprint, permissions).await,
			(Method::POST, "stream/doctor/apply") => self.native_doctor(Some(request), fingerprint, permissions).await,
			(Method::GET, "hub/snapshot") => self.native_hub_snapshot(&request, fingerprint, permissions).await,
			(Method::PUT | Method::DELETE, route) if route.starts_with("hub/profiles/") => {
				let id = route["hub/profiles/".len()..].to_string();
				self.native_hub_profile(request, &id, fingerprint, permissions).await
			},
			(Method::GET, route) if route.starts_with("hub/covers/") => {
				let id = route["hub/covers/".len()..].to_string();
				self.native_hub_cover(&request, &id, permissions).await
			},
			(Method::GET, "audio") => self.native_audio(None, fingerprint, permissions).await,
			(Method::POST, "audio/settings") => self.native_audio(Some(request), fingerprint, permissions).await,
			(Method::GET, "session/suspend") => self.native_quick_suspend(None, fingerprint, permissions).await,
			(Method::POST, "session/suspend") => {
				self.native_quick_suspend(Some((request, true)), fingerprint, permissions)
					.await
			},
			(Method::POST, "session/resume") => {
				self.native_quick_suspend(Some((request, false)), fingerprint, permissions)
					.await
			},
			(Method::GET, "pairing/requests") => self.native_pairing_requests(permissions),
			(Method::POST, "pairing/approve") => self.native_pairing_approve(request, permissions).await,
			(Method::POST, "pairing/deny") => self.native_pairing_deny(request, permissions).await,
			(Method::GET, "power") => Ok(self.native_power(fingerprint, permissions).await),
			(Method::POST, "power/restart") => {
				self.native_power_action(request, fingerprint, permissions, Action::Restart)
					.await
			},
			(Method::POST, "power/shutdown") => {
				self.native_power_action(request, fingerprint, permissions, Action::ShutDown)
					.await
			},
			(Method::POST, "power/hibernate") => {
				self.native_power_action(request, fingerprint, permissions, Action::Hibernate)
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

	async fn native_capabilities(&self, fingerprint: &str, permissions: Permissions) -> Response<Full<Bytes>> {
		json_response(StatusCode::OK, &self.capabilities(fingerprint, permissions).await)
	}

	/// The tunnel of a USB device: a connection that leaves HTTP, for the token that the control
	/// stream gave the client.
	async fn native_usb_tunnel(
		&self,
		mut request: Request<hyper::body::Incoming>,
		fingerprint: &str,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		let Some(usb) = self.session_manager.usb().await else {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"usb_disabled",
				"USB forwarding is off on this PC.",
			));
		};
		let header = |name: &str| request.headers().get(name).and_then(|value| value.to_str().ok());
		if !header("upgrade").is_some_and(|value| value.eq_ignore_ascii_case(crate::usb::UPGRADE)) {
			return Err(Refusal::new(
				StatusCode::BAD_REQUEST,
				"invalid_request",
				"The USB tunnel needs an upgrade.",
			));
		}
		// Only the device that streams gets tokens; another one that has it gets nothing.
		let owner = self.session_manager.stream_role(fingerprint).await == Some(true);
		let tunnel = header(crate::usb::TOKEN_HEADER)
			.filter(|_| owner)
			.and_then(|token| usb.open(token));
		let Some(tunnel) = tunnel else {
			return Err(Refusal::new(
				StatusCode::NOT_FOUND,
				"not_found",
				"No USB device waits for this tunnel.",
			));
		};
		let upgrade = hyper::upgrade::on(&mut request);
		tokio::spawn(async move {
			match upgrade.await {
				Ok(connection) => tunnel.run(hyper_util::rt::TokioIo::new(connection)).await,
				Err(e) => {
					tracing::warn!("The tunnel of a USB device failed: {e}");
					tunnel.failed();
				},
			}
		});
		Ok(Response::builder()
			.status(StatusCode::SWITCHING_PROTOCOLS)
			.header(hyper::header::CONNECTION, "Upgrade")
			.header(hyper::header::UPGRADE, crate::usb::UPGRADE)
			.body(Full::default())
			.expect("the response is valid"))
	}

	/// What the PC offers the device: `GET capabilities`, and Hub Sync's snapshot.
	async fn capabilities(&self, fingerprint: &str, permissions: Permissions) -> Capabilities {
		// `clipboard.image`: PNGs on `/actions/clipboard?type=png`, with the clipboard permissions.
		// `session.mic_only`: a device joins the running game with its microphone alone.
		let mut features = vec![
			"library",
			"session",
			"session.continue_here",
			"session.close_game",
			"session.launch_curtain",
			"wake",
			"clipboard.image",
			"session.mic_only",
			"audio.night_mode",
			"audio.headphone_surround",
			"hub.sync",
			"stream.doctor_v2",
		];
		// Guests have a list to manage only when they join as guests.
		if self.session_manager.guest_join().await != GuestJoin::Off {
			features.push("session.guests");
		}
		// As for sleep: listed while the setting is on and logind lets Moonshine do it.
		if self.power.supported(Action::Restart).await {
			features.push("power.restart");
		}
		if self.power.supported(Action::ShutDown).await {
			features.push("power.shutdown");
		}
		if self.power.supported(Action::Hibernate).await {
			features.push("power.hibernate");
		}
		// File transfer: while its setting is on.
		let files = self.files.enabled();
		if files {
			features.extend(["files.upload", "files.download"]);
		}
		// Shared folders: while the PC shares one; the device sees whether it has a grant.
		let file_config = self.files.config();
		if !file_config.shared_folders.is_empty() {
			features.push("folders");
		}
		let shared_folders =
			!super::folders::granted(&file_config, fingerprint, &self.device_name(fingerprint), permissions).is_empty();
		// Quick Suspend: while its setting is on.
		if self.session_manager.quick_suspend_on().await {
			features.push("session.quick_suspend");
		}
		// Stream DVR: while its setting is on.
		if let Some(dvr) = self.session_manager.dvr().await
			&& dvr.config().enabled
		{
			features.extend(["stream.dvr", "stream.dvr.download"]);
		}
		// USB forwarding: while its setting is on and the kernel's driver is there.
		let usb = self.session_manager.usb().await.is_some();
		if usb {
			features.push("usb");
		}
		// Approve new devices: while pairing is on, for devices the user let do it.
		if self.pairing_enabled() {
			features.push("pairing.approve");
		}
		// Only the owner of a stream attaches USB devices.
		let may_usb = usb
			&& permissions.0 & Permissions::INPUT == Permissions::INPUT
			&& self.session_manager.stream_role(fingerprint).await != Some(false);
		let may_power = Power::allowed(permissions);
		let restart_shutdown = may_power && features.iter().any(|feature| feature.starts_with("power."));
		{
			Capabilities {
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
					host_control: permissions.allows(Permissions::HOST_CONTROL),
					file_upload: files && permissions.allows(Permissions::FILE_UPLOAD),
					file_download: files && permissions.allows(Permissions::FILE_DOWNLOAD),
					shared_folders,
					restart_shutdown,
					sleep: may_power,
					pairing_approve: permissions.allows(Permissions::APPROVE_PAIRING),
					usb: may_usb,
				},
			}
		}
	}

	/// A paired device's name, or a stand-in while the user has not named it.
	pub(super) fn device_name(&self, fingerprint: &str) -> String {
		self.client_manager
			.paired_devices()
			.ok()
			.and_then(|devices| devices.into_iter().find(|device| device.fingerprint == fingerprint))
			.map(|device| device.name)
			.filter(|name| !name.trim().is_empty())
			.unwrap_or_else(|| UNNAMED.to_string())
	}

	/// `GET session/curtain`: where the start of the app is, and with a `dismiss` request
	/// `POST session/curtain/dismiss`, with which the device that plays lifts the curtain.
	async fn native_curtain(
		&self,
		dismiss: Option<Request<hyper::body::Incoming>>,
		fingerprint: &str,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		if !permissions.allows(Permissions::VIEW | Permissions::LAUNCH) {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not do that.",
			));
		}
		let status = self.session_manager.status().await;
		let curtain = self.session_manager.launch_curtain().await;
		let owner = status
			.as_ref()
			.is_some_and(|status| status.client.as_deref() == Some(fingerprint));
		if let Some(request) = dismiss {
			let EmptyBody {} = read_body(request).await?;
			if !owner {
				return Err(Refusal::new(
					StatusCode::CONFLICT,
					"not_session_owner",
					"Another device plays this game.",
				));
			}
			if curtain.as_ref().is_some_and(|curtain| curtain.dismiss()) {
				tracing::info!("The player lifted the launch curtain.");
			}
		}
		let snapshot = curtain.map(|curtain| curtain.snapshot(Instant::now()));
		// Before the stream runs, the session's own phase says where the start is.
		let starting = status.filter(|_| snapshot.is_none()).map(|status| {
			let phase = match status.phase {
				SessionPhase::Initialized => "preparing",
				_ => "starting_app",
			};
			let asked = status.context.extensions.launch_curtain;
			(asked, phase, status.started.elapsed().unwrap_or_default())
		});
		let (revision, active, phase, elapsed, reason) = match (snapshot, starting) {
			(Some(shown), _) => (
				u64::from(shown.sequence) + 2,
				shown.active,
				shown.phase,
				shown.elapsed,
				shown.reason,
			),
			(None, Some((true, phase, elapsed))) => (1, true, phase, elapsed, None),
			_ => (0, false, "ready", Duration::ZERO, None),
		};
		let answer = json!({
			"revision": revision,
			"active": active,
			"phase": phase,
			// Only a curtain of a running stream has a client to tell.
			"dismissible": active && owner && revision > 1,
			"elapsed_ms": elapsed.as_millis() as u64,
			"prompt": null,
			"reason": reason,
		});
		Ok(json_response(StatusCode::OK, &answer))
	}

	/// Continue here: the stream of the device that plays ends, the game keeps running, and the
	/// caller resumes it next with the normal `/resume`.
	/// `POST session/disconnect`, `session/end` and `session/close-game`, as [`actions`] allows
	/// them: the session after.
	async fn native_session_action(
		&self,
		action: &str,
		fingerprint: &str,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		let status = self.session_manager.status().await;
		let Some(current) = status.as_ref() else {
			return Err(Refusal::new(
				StatusCode::CONFLICT,
				"no_session",
				"No game runs on this PC.",
			));
		};
		let id = if action == "close-game" { "close_game" } else { action };
		let owner = match current.client.as_deref() {
			Some(client) if client == fingerprint => "you",
			Some(_) => "other_device",
			None => "unknown",
		};
		let streaming = matches!(current.phase, SessionPhase::Active);
		let allowed = actions(owner, streaming, permissions)
			.into_iter()
			.find(|candidate| candidate.id == id)
			.expect("a listed action");
		if let Some(reason) = allowed.reason {
			let (status, message) = match reason {
				"not_session_owner" => (StatusCode::CONFLICT, "Another device plays this game."),
				"host_control_required" => (
					StatusCode::FORBIDDEN,
					"This device may not close another device's game.",
				),
				"permission_required" if id == "disconnect" => (StatusCode::CONFLICT, "The game does not stream yet."),
				_ => (StatusCode::FORBIDDEN, "This device may not stop the game."),
			};
			return Err(Refusal::new(status, reason, message));
		}
		match id {
			"disconnect" => {
				tracing::info!("The device that plays disconnects; the game runs on.");
				self.session_manager.end_client_stream().await;
			},
			_ => {
				tracing::info!("A device stops the session's game (`{id}`).");
				if self.session_manager.stop_session().await.is_err() {
					return Err(Refusal::new(
						StatusCode::INTERNAL_SERVER_ERROR,
						"internal",
						"The game could not be stopped.",
					));
				}
			},
		}
		let status = self.session_manager.status().await;
		Ok(json_response(
			StatusCode::OK,
			&session(
				status.as_ref(),
				fingerprint,
				permissions,
				&|device| self.device_name(device),
				SystemTime::now(),
			),
		))
	}

	async fn native_continue_here(
		&self,
		fingerprint: &str,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		if !(permissions.allows(Permissions::VIEW) && permissions.allows(Permissions::LAUNCH)) {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not take over the game.",
			));
		}
		let Some(status) = self.session_manager.continue_here(fingerprint).await else {
			return Err(Refusal::new(
				StatusCode::CONFLICT,
				"no_session",
				"No game runs on this PC.",
			));
		};
		Ok(json_response(
			StatusCode::OK,
			&session(
				Some(&status),
				fingerprint,
				permissions,
				&|device| self.device_name(device),
				SystemTime::now(),
			),
		))
	}

	/// The guests of the running game, for every device that may see the game.
	/// The DVR, for a device that may see it.
	async fn dvr(&self, permissions: Permissions) -> Result<std::sync::Arc<crate::dvr::Dvr>, Refusal> {
		if !permissions.allows(Permissions::VIEW | Permissions::LAUNCH) {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not see the stream's clips.",
			));
		}
		self.session_manager
			.dvr()
			.await
			.ok_or_else(|| Refusal::new(StatusCode::NOT_FOUND, "not_found", "This PC does not offer that."))
	}

	/// The DVR, for a device that streams the game.
	async fn streaming_dvr(
		&self,
		fingerprint: &str,
		permissions: Permissions,
	) -> Result<std::sync::Arc<crate::dvr::Dvr>, Refusal> {
		let dvr = self.dvr(permissions).await?;
		if self.session_manager.stream_role(fingerprint).await.is_none() {
			return Err(dvr_refusal(crate::dvr::Reason::NotStreaming));
		}
		Ok(dvr)
	}

	/// `GET dvr`.
	async fn native_dvr_status(&self, permissions: Permissions) -> Result<Response<Full<Bytes>>, Refusal> {
		let dvr = self.dvr(permissions).await?;
		let status = tokio::task::spawn_blocking(move || dvr.status())
			.await
			.map_err(|_| dvr_refusal(crate::dvr::Reason::IoError))?;
		Ok(json_response(StatusCode::OK, &status))
	}

	/// `POST dvr/clip`: save the replay buffer's last seconds.
	async fn native_dvr_clip(
		&self,
		request: Request<hyper::body::Incoming>,
		fingerprint: &str,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		let dvr = self.streaming_dvr(fingerprint, permissions).await?;
		let write = read_body::<ClipRequest>(request).await?;
		let clip = dvr
			.save_clip(write.duration_secs.map(u32::from))
			.await
			.map_err(dvr_refusal)?;
		Ok(json_response(StatusCode::OK, &json!({ "clip": clip })))
	}

	/// `POST dvr/record`: start or stop a recording.
	async fn native_dvr_record(
		&self,
		request: Request<hyper::body::Incoming>,
		fingerprint: &str,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		let dvr = self.streaming_dvr(fingerprint, permissions).await?;
		let write = read_body::<RecordRequest>(request).await?;
		let clip = match write.action.as_str() {
			"start" => {
				dvr.start_recording().map_err(dvr_refusal)?;
				None
			},
			"stop" => Some(dvr.stop_recording().await.map_err(dvr_refusal)?),
			_ => {
				return Err(Refusal::new(
					StatusCode::BAD_REQUEST,
					"invalid_request",
					"A recording starts or stops.",
				));
			},
		};
		Ok(json_response(
			StatusCode::OK,
			&json!({ "status": dvr.status(), "clip": clip }),
		))
	}

	/// `GET dvr/clips?limit=&cursor=`: the saved clips, newest first.
	async fn native_dvr_clips(
		&self,
		request: &Request<hyper::body::Incoming>,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		let dvr = self.dvr(permissions).await?;
		let query = request.uri().query().unwrap_or_default();
		let value = |key: &str| {
			query
				.split('&')
				.find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
				.and_then(|value| value.parse::<usize>().ok())
		};
		let limit = value("limit").unwrap_or(50).clamp(1, 200);
		let offset = value("cursor").unwrap_or(0);
		let (clips, status) = tokio::task::spawn_blocking(move || (dvr.clips(), dvr.status()))
			.await
			.map_err(|_| dvr_refusal(crate::dvr::Reason::IoError))?;
		let page: Vec<_> = clips.iter().skip(offset).take(limit).collect();
		let next = (offset + limit < clips.len()).then(|| (offset + limit).to_string());
		Ok(json_response(
			StatusCode::OK,
			&json!({
				"clips": page,
				"next_cursor": next,
				"quota_used_bytes": status.quota_used_bytes,
				"quota_limit_bytes": status.quota_limit_bytes,
			}),
		))
	}

	/// `GET dvr/clips/{id}/content`: a clip's MP4 file, or the part a `Range` header asks for.
	pub(super) async fn native_dvr_download(
		&self,
		id: &str,
		range: Option<&str>,
		permissions: Permissions,
	) -> Result<super::files::FileResponse, Refusal> {
		let clip = self
			.dvr(permissions)
			.await?
			.clip_file(id)
			.ok_or_else(|| Refusal::new(StatusCode::NOT_FOUND, "not_found", "No such clip."))?;
		super::files::download_range(&clip, "video/mp4", range).await
	}

	/// `DELETE dvr/clips/{id}`.
	async fn native_dvr_delete(&self, id: &str, permissions: Permissions) -> Result<Response<Full<Bytes>>, Refusal> {
		let dvr = self.dvr(permissions).await?;
		if !permissions.allows(Permissions::LAUNCH) {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not delete clips.",
			));
		}
		if !dvr.delete(id) {
			return Err(Refusal::new(StatusCode::NOT_FOUND, "not_found", "No such clip."));
		}
		Ok(json_response(StatusCode::OK, &json!({ "deleted": true })))
	}

	/// `GET stream/doctor` and `POST stream/doctor/apply`: Stream Doctor 2.0.
	async fn native_doctor(
		&self,
		request: Option<Request<hyper::body::Incoming>>,
		fingerprint: &str,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		use super::doctor::{Remedy, stepdown_target};
		use crate::session::stream::video::keep_awake;
		if !permissions.allows(Permissions::VIEW | Permissions::LAUNCH) {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not see its stream's health.",
			));
		}
		let apply = match request {
			Some(request) => Some(read_body::<DoctorApply>(request).await?),
			None => None,
		};
		let role = self.session_manager.stream_role(fingerprint).await;
		let owner = role == Some(true);
		let bitrate = match role {
			Some(_) => self.session_manager.http_bitrate(Some(fingerprint), true).await,
			None => None,
		};
		let current_kbps = || bitrate.as_ref().map_or(0, |bitrate| bitrate.kbps().0);
		let video = match owner {
			true => self.session_manager.owner_video().await,
			false => None,
		};
		let gap_ms = || {
			video
				.as_ref()
				.and_then(|video| video.keep_awake())
				.map_or(0, |gap| gap.as_millis() as u32)
		};
		// What a remedy changes now: the stream's value, and why it cannot be applied, if it
		// cannot, or the value it sets.
		let state_of = |remedy: Remedy| -> (u32, Result<u32, (&'static str, &'static str)>) {
			let current = match remedy {
				Remedy::BitrateStepdown => current_kbps(),
				Remedy::WifiKeepAwake => gap_ms(),
			};
			let offer = if !owner {
				Err((
					"not_owner",
					"Only the device that owns the game changes the host's stream.",
				))
			} else if self.doctor.trials().iter().any(|trial| trial.remedy == remedy) {
				Err(("trial_active", "This remedy is in force already."))
			} else {
				match remedy {
					Remedy::BitrateStepdown if current == 0 => {
						Err(("bitrate_unknown", "The stream's bitrate is not known yet."))
					},
					Remedy::BitrateStepdown => {
						stepdown_target(current).ok_or(("at_minimum", "The bitrate is at its lowest already."))
					},
					Remedy::WifiKeepAwake if current != 0 => {
						Err(("already_on", "The stream keeps the Wi-Fi awake already."))
					},
					Remedy::WifiKeepAwake => Ok(keep_awake::TRIAL_GAP.as_millis() as u32),
				}
			};
			(current, offer)
		};
		if let Some(apply) = apply {
			let Some(remedy) = Remedy::ALL.into_iter().find(|remedy| remedy.id() == apply.remedy) else {
				return Err(Refusal::new(
					StatusCode::UNPROCESSABLE_ENTITY,
					"invalid_value",
					"This PC does not offer that remedy.",
				));
			};
			let ended = || {
				Refusal::new(
					StatusCode::CONFLICT,
					"no_session",
					"This device does not stream a game.",
				)
			};
			let bitrate = bitrate.as_ref().ok_or_else(ended)?;
			let set = async |value: u32| match (remedy, &video) {
				(Remedy::BitrateStepdown, _) => bitrate.request(value).await,
				(Remedy::WifiKeepAwake, Some(video)) => {
					video.set_keep_awake(keep_awake::interval(value));
					Some(value)
				},
				(Remedy::WifiKeepAwake, None) => None,
			};
			match (apply.action.as_str(), apply.trial_id) {
				("apply", None) => {
					let (current, offer) = state_of(remedy);
					let refuse = |(reason, message)| Refusal::new(StatusCode::CONFLICT, reason, message);
					let target = offer.map_err(refuse)?;
					let trial = self
						.doctor
						.start_trial(remedy, current, target)
						.ok_or_else(|| refuse(("trial_active", "This remedy is in force already.")))?;
					match set(target).await {
						Some(applied) => self.doctor.set_applied(&trial.id, applied),
						None => {
							self.doctor.end_trial(&trial.id);
							return Err(ended());
						},
					}
				},
				("undo", Some(id)) => {
					let trials = self.doctor.trials();
					let trial = trials
						.iter()
						.find(|trial| trial.id == id && trial.remedy == remedy)
						.ok_or_else(|| {
							Refusal::new(StatusCode::NOT_FOUND, "not_found", "No such remedy is in force.")
						})?;
					if !owner {
						return Err(Refusal::new(
							StatusCode::CONFLICT,
							"not_owner",
							"Only the device that owns the game changes the host's stream.",
						));
					}
					if state_of(remedy).0 != trial.applied {
						return Err(Refusal::new(
							StatusCode::CONFLICT,
							"undo_unavailable",
							"The setting changed since: undoing the remedy would overwrite that.",
						));
					}
					set(trial.previous).await;
					self.doctor.end_trial(&trial.id);
				},
				_ => {
					return Err(Refusal::new(
						StatusCode::BAD_REQUEST,
						"invalid_request",
						"Apply takes no trial; undo names one.",
					));
				},
			}
		}
		let current = current_kbps();
		let (stream, stages) = match owner {
			true => self.doctor.window(std::time::Instant::now()),
			false => (None, None),
		};
		let encoder = stream.map(|stream| {
			use crate::session::stream::video::{VideoDynamicRange, VideoFormat};
			let (backend, codec) = match stream.video_format {
				VideoFormat::H264 => ("vulkan", "h264"),
				VideoFormat::Hevc => ("vulkan", "hevc"),
				VideoFormat::Av1 => ("vulkan", "av1"),
				VideoFormat::PyroWave => ("pyrowave", "pyrowave"),
			};
			json!({
				"backend": backend,
				"codec": codec,
				"hdr": stream.dynamic_range == VideoDynamicRange::Hdr,
				"width": stream.width,
				"height": stream.height,
				"fps": stream.fps,
				"live_bitrate_kbps": current,
			})
		});
		let encoder = match encoder {
			Some(mut encoder) => {
				encoder["fec_percent"] = self.session_manager.fec_percentage().await.into();
				Some(encoder)
			},
			None => None,
		};
		let trials = match owner {
			true => self.doctor.trials(),
			false => Vec::new(),
		};
		let active_trials: Vec<serde_json::Value> = trials
			.iter()
			.map(|trial| {
				json!({
					"trial_id": trial.id,
					"remedy": trial.remedy.id(),
					"applied_value": trial.applied,
					"previous_value": trial.previous,
					"can_undo": state_of(trial.remedy).0 == trial.applied,
				})
			})
			.collect();
		let eligible_remedies: Vec<serde_json::Value> = Remedy::ALL
			.into_iter()
			.filter(|_| role.is_some())
			.map(|remedy| match (remedy, state_of(remedy).1) {
				(Remedy::BitrateStepdown, Ok(target)) => {
					json!({ "id": remedy.id(), "configurable": true, "target_kbps": target })
				},
				(_, Ok(_)) => json!({ "id": remedy.id(), "configurable": true }),
				(_, Err((reason, message))) => {
					json!({ "id": remedy.id(), "configurable": false, "reason": reason, "message": message })
				},
			})
			.collect();
		let problems = self.session_manager.stream_problems(fingerprint).await;
		Ok(json_response(
			StatusCode::OK,
			&json!({
				"schema_version": 1,
				"session_active": role.is_some(),
				"caller_is_owner": owner,
				"window_seconds": super::doctor::WINDOW_SECONDS,
				"encoder": encoder,
				"host_stages": stages,
				"active_trials": active_trials,
				"eligible_remedies": eligible_remedies,
				"problems": problems,
			}),
		))
	}

	/// `GET hub/snapshot`: the caller's and the shared profiles (every device's with
	/// `?all_devices=1`), the covers' digests and what the PC offers, for a device to sync.
	async fn native_hub_snapshot(
		&self,
		request: &Request<hyper::body::Incoming>,
		fingerprint: &str,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		if !permissions.allows(Permissions::LIST | Permissions::VIEW | Permissions::LAUNCH) {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not sync with this PC.",
			));
		}
		let all_devices = request
			.uri()
			.query()
			.is_some_and(|query| query.split('&').any(|pair| pair == "all_devices=1"));
		let (profiles, revision) = self.hub.profiles(fingerprint, all_devices);
		let covers: Vec<serde_json::Value> = if permissions.allows(Permissions::LIST) {
			self.application_manager.refresh().await;
			self.application_manager
				.applications()
				.iter()
				.filter_map(|application| {
					let cover = self.hub.cover(&boxart_path(application)?)?;
					let mut entry = serde_json::to_value(cover).ok()?;
					entry["app_id"] = application.id().into();
					entry["app_uuid"] = install_id(application).into();
					Some(entry)
				})
				.collect()
		} else {
			Vec::new()
		};
		// The applications' limits: the settings Nightjar cannot change for each.
		let overrides: Vec<serde_json::Value> = self
			.application_manager
			.applications()
			.iter()
			.filter(|application| !application.stream_limits.is_empty())
			.map(|application| {
				json!({
					"app_id": application.id(),
					"source": "app",
					"locked_keys": application.stream_limits.locked_keys(),
				})
			})
			.collect();
		let capabilities = self.capabilities(fingerprint, permissions).await;
		let codecs: Vec<&str> = [
			(crate::healthcheck::CODEC_H264, "h264"),
			(crate::healthcheck::CODEC_HEVC, "hevc"),
			(crate::healthcheck::CODEC_AV1_MAIN8, "av1"),
		]
		.into_iter()
		.filter(|(bit, _)| self.supported_codecs & bit != 0)
		.map(|(_, name)| name)
		.collect();
		let mut snapshot = json!({
			"schema_version": super::hub::SCHEMA_VERSION,
			"snapshot_revision": revision,
			"host_unique_id": self.unique_id,
			"generated_unix_ms": 0,
			"caller_device_uuid": fingerprint,
			"capabilities_snapshot": {
				"api_version": capabilities.api_version,
				"features": capabilities.features,
				"permissions": capabilities.permissions,
				"codecs": codecs,
				"virtual_display": true,
				"hdr": self.hdr_supported,
			},
			"covers": covers,
			"profiles": profiles,
			"input_decks": [],
			"host_overrides_summary": overrides,
		});
		// The tag covers what the snapshot says, not when it was made.
		let etag = format!(
			"\"sha256:{}\"",
			hex::encode(&Sha256::digest(snapshot.to_string().as_bytes())[..16])
		);
		if super::hub::none_match(header(request, hyper::header::IF_NONE_MATCH), &etag) {
			return Ok(not_modified(&etag));
		}
		snapshot["generated_unix_ms"] = now_ms().into();
		let mut response = json_response(StatusCode::OK, &snapshot);
		insert_header(&mut response, hyper::header::ETAG, &etag);
		Ok(response)
	}

	/// `PUT` and `DELETE hub/profiles/{id}`, from the revision in `If-Match`.
	async fn native_hub_profile(
		&self,
		request: Request<hyper::body::Incoming>,
		id: &str,
		fingerprint: &str,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		use super::hub::Refused;
		if !permissions.allows(Permissions::VIEW | Permissions::LAUNCH) {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not change the synced profiles.",
			));
		}
		if !super::hub::valid_id(id) {
			return Err(Refusal::new(
				StatusCode::BAD_REQUEST,
				"invalid_argument",
				"A profile id has lowercase letters, digits, - and _.",
			));
		}
		let base = header(&request, hyper::header::IF_MATCH)
			.and_then(super::hub::parse_if_match)
			.ok_or_else(|| {
				Refusal::new(
					StatusCode::PRECONDITION_REQUIRED,
					"invalid_request",
					"A change names the revision it starts from in If-Match.",
				)
			})?;
		let result = if request.method() == Method::PUT {
			let body = Limited::new(request.into_body(), super::hub::MAX_PROFILE_BYTES)
				.collect()
				.await
				.map_err(|_| {
					Refusal::new(
						StatusCode::PAYLOAD_TOO_LARGE,
						"payload_too_large",
						"The profile is too large.",
					)
				})?
				.to_bytes();
			let write = serde_json::from_slice(&body)
				.map_err(|error| Refusal::new(StatusCode::BAD_REQUEST, "invalid_request", error.to_string()))?;
			self.hub.put(id, base, write, fingerprint, now_ms()).map(|profile| {
				let etag = format!("\"{}\"", profile.revision);
				let mut response = json_response(StatusCode::OK, &profile);
				insert_header(&mut response, hyper::header::ETAG, &etag);
				response
			})
		} else {
			self.hub.delete(id, base, fingerprint).map(|(deleted, revision)| {
				json_response(
					StatusCode::OK,
					&json!({ "deleted": deleted, "snapshot_revision": revision }),
				)
			})
		};
		result.or_else(|refused| match refused {
			Refused::Conflict(current) => {
				let mut response = Refusal::new(
					StatusCode::CONFLICT,
					"revision_conflict",
					"Another device changed this profile.",
				)
				.response();
				insert_header(
					&mut response,
					hyper::header::HeaderName::from_static(super::hub::CURRENT_REVISION_HEADER),
					&current.to_string(),
				);
				Ok(response)
			},
			Refused::NotOwner => Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"forbidden",
				"This profile belongs to another device.",
			)),
			Refused::Invalid(message) => Err(Refusal::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_value", message)),
		})
	}

	/// `GET hub/covers/{app_id}`: an app's cover, unless `If-None-Match` names it.
	async fn native_hub_cover(
		&self,
		request: &Request<hyper::body::Incoming>,
		id: &str,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		if !permissions.allows(Permissions::LIST) {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not list the apps of this PC.",
			));
		}
		let not_found = || Refusal::new(StatusCode::NOT_FOUND, "not_found", "This app has no cover.");
		let id: i32 = id.parse().map_err(|_| not_found())?;
		let path = self
			.application_manager
			.applications()
			.iter()
			.find(|application| application.id() == id)
			.and_then(boxart_path)
			.ok_or_else(not_found)?;
		let data = std::fs::read(&path).map_err(|_| not_found())?;
		let cover = super::hub::describe_cover(&data, 0).ok_or_else(not_found)?;
		let etag = format!("\"{}\"", cover.etag);
		if super::hub::none_match(header(request, hyper::header::IF_NONE_MATCH), &etag) {
			return Ok(not_modified(&etag));
		}
		let mut response = Response::new(Full::new(Bytes::from(data)));
		insert_header(&mut response, hyper::header::CONTENT_TYPE, &cover.mime);
		insert_header(&mut response, hyper::header::ETAG, &etag);
		Ok(response)
	}

	/// `GET /audio` and `POST /audio/settings`: night mode and headphone surround of the caller's
	/// own stream.
	async fn native_audio(
		&self,
		request: Option<Request<hyper::body::Incoming>>,
		fingerprint: &str,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		use std::sync::atomic::Ordering;
		if !permissions.allows(Permissions::VIEW | Permissions::LAUNCH) {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not change its stream.",
			));
		}
		let write = match request {
			Some(request) => Some(read_body::<AudioWrite>(request).await?),
			None => None,
		};
		let settings = self.session_manager.night_mode(fingerprint).await;
		if let Some(write) = write {
			let Some(settings) = &settings else {
				return Err(Refusal::new(
					StatusCode::CONFLICT,
					"no_session",
					"This device does not stream a game.",
				));
			};
			// Check every change before applying any.
			let mut changes = Vec::new();
			for change in &write.changes {
				let switch = match change.id.as_str() {
					NIGHT_MODE => &settings.night,
					HEADPHONE_SURROUND => &settings.headphones,
					_ => {
						return Err(Refusal::new(
							StatusCode::UNPROCESSABLE_ENTITY,
							"invalid_value",
							"This PC has no such audio setting.",
						));
					},
				};
				let serde_json::Value::Bool(on) = change.value else {
					return Err(Refusal::new(
						StatusCode::UNPROCESSABLE_ENTITY,
						"invalid_value",
						"This setting is on or off.",
					));
				};
				changes.push((change.id.as_str(), switch, on));
			}
			for (id, switch, on) in changes {
				if switch.swap(on, Ordering::Relaxed) != on {
					self.audio_revision.fetch_add(1, Ordering::Relaxed);
				}
				// Headphone surround without 7.1 capture: the device's next stream captures it.
				if id == HEADPHONE_SURROUND {
					let mut next = self.headphones_next.lock().unwrap();
					if on {
						next.insert(fingerprint.to_string());
					} else {
						next.remove(fingerprint);
					}
				}
			}
		}
		let view = settings.map(|settings| AudioView {
			night: settings.night.load(Ordering::Relaxed),
			headphones: settings.headphones.load(Ordering::Relaxed),
			stream_channels: settings.stream_channels,
			capture_channels: settings.capture_channels,
		});
		let revision = self.audio_revision.load(Ordering::Relaxed);
		Ok(json_response(StatusCode::OK, &audio_json(revision, view)))
	}

	/// Whether device `fingerprint` turned headphone surround on for its next stream.
	pub(super) fn wants_headphones(&self, fingerprint: &str) -> bool {
		self.headphones_next.lock().unwrap().contains(fingerprint)
	}

	/// `GET session/suspend` (view or launch), and `POST session/suspend` (`suspend`) or
	/// `session/resume` (launch). A refusal is an answer: `state` `refused`, with its reason.
	async fn native_quick_suspend(
		&self,
		action: Option<(Request<hyper::body::Incoming>, bool)>,
		fingerprint: &str,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		use crate::session::quick_suspend::{Reason, Status};
		let needed = if action.is_some() {
			Permissions::LAUNCH
		} else {
			Permissions::VIEW | Permissions::LAUNCH
		};
		if !permissions.allows(needed) {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not do that.",
			));
		}
		let action = match action {
			Some((request, suspend)) => {
				// `{}`: a field is refused.
				let EmptyBody {} = read_body(request).await?;
				Some(suspend)
			},
			None => None,
		};
		let handle = self
			.session_manager
			.quick_suspend(fingerprint)
			.await
			.map_err(|()| Refusal::new(StatusCode::NOT_FOUND, "not_found", "This PC does not offer that."))?;
		let Some(handle) = handle else {
			let status = match action {
				Some(_) => Status::refused(Reason::NoSession),
				None => Status::unavailable(Reason::NoSession),
			};
			return Ok(json_response(StatusCode::OK, &status.json(None)));
		};
		let name = self.device_name(fingerprint);
		let mut status = match action {
			None => handle.quick_suspend.status(),
			Some(true) if !handle.owner => Status::refused(Reason::NotOwner),
			Some(true) if handle.guests => Status::refused(Reason::GuestsActive),
			Some(true) => handle.quick_suspend.suspend(Some(&name)),
			Some(false) => handle.quick_suspend.resume(&name),
		};
		// Paused from the stream: by the device that plays.
		if status.state == crate::session::quick_suspend::State::Suspended && status.by.is_none() {
			status.by = handle.owner_device.as_deref().map(|device| self.device_name(device));
		}
		Ok(json_response(StatusCode::OK, &status.json(Some(&handle.app_title))))
	}

	async fn native_guests(
		&self,
		fingerprint: &str,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		may_see_guests(permissions)?;
		let view = self
			.session_manager
			.guests(fingerprint, |device| self.device_name(device))
			.await;
		Ok(json_response(StatusCode::OK, &view))
	}

	/// The owner's device answers a join or manages a guest; the answer is the list.
	async fn native_guest_action(
		&self,
		request: Request<hyper::body::Incoming>,
		action: &str,
		fingerprint: &str,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		may_see_guests(permissions)?;
		let body = Limited::new(request.into_body(), 1024)
			.collect()
			.await
			.map_err(|_| Refusal::new(StatusCode::BAD_REQUEST, "invalid_request", "The request is too large."))?
			.to_bytes();
		let action = guest_action(action, &body)?;
		let expires = self
			.session_manager
			.guest_action(fingerprint, action)
			.await
			.map_err(|error| match error {
				ActionError::NoGame => Refusal::new(StatusCode::CONFLICT, "no_session", "No game runs on this PC."),
				ActionError::NotOwner => Refusal::new(
					StatusCode::CONFLICT,
					"not_session_owner",
					"Only the device that plays manages its guests.",
				),
				ActionError::NotFound => Refusal::new(
					StatusCode::NOT_FOUND,
					"not_found",
					"No guest or waiting device has that number.",
				),
				ActionError::Invalid(why) => Refusal::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_value", why),
			})?;
		// A guest's time ends on its own.
		if let Some(expires) = expires {
			let session_manager = self.session_manager.clone();
			let wait = expires.duration_since(SystemTime::now()).unwrap_or_default();
			tokio::spawn(async move {
				tokio::time::sleep(wait).await;
				session_manager.expire_guests().await;
			});
		}
		self.native_guests(fingerprint, permissions).await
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
		let applications = self.application_manager.applications();
		let library = tokio::task::spawn_blocking(move || library(&applications, running))
			.await
			.map_err(|_| {
				Refusal::new(
					StatusCode::INTERNAL_SERVER_ERROR,
					"internal_error",
					"This PC could not read its library.",
				)
			})?;
		Ok(json_response(StatusCode::OK, &library))
	}

	/// Whether a device with `permissions` may answer pairing requests now.
	fn may_approve_pairing(&self, permissions: Permissions) -> Result<(), Refusal> {
		if !self.pairing_enabled() {
			return Err(Refusal::new(
				StatusCode::NOT_FOUND,
				"not_found",
				"Pairing is off on this PC.",
			));
		}
		if !permissions.allows(Permissions::APPROVE_PAIRING | Permissions::HOST_CONTROL) {
			return Err(Refusal::new(
				StatusCode::FORBIDDEN,
				"permission_required",
				"This device may not approve new devices.",
			));
		}
		Ok(())
	}

	fn pairing_requests(&self) -> Response<Full<Bytes>> {
		json_response(
			StatusCode::OK,
			&pairing_requests(&self.client_manager.pairing_requests(), SystemTime::now()),
		)
	}

	fn native_pairing_requests(&self, permissions: Permissions) -> Result<Response<Full<Bytes>>, Refusal> {
		self.may_approve_pairing(permissions)?;
		Ok(self.pairing_requests())
	}

	/// Approve a waiting device with the PIN it shows, and answer once it has paired: within Nightjar's 15 s wait for an action.
	async fn native_pairing_approve(
		&self,
		request: Request<hyper::body::Incoming>,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		self.may_approve_pairing(permissions)?;
		let approve: PairingApprove = read_body(request).await?;
		if !crate::clients::is_valid_pin(&approve.pin) {
			return Err(Refusal::new(
				StatusCode::UNPROCESSABLE_ENTITY,
				"invalid_value",
				"A PIN has four digits.",
			));
		}
		let waiting = self
			.client_manager
			.pairing_requests()
			.into_iter()
			.find(|waiting| waiting.id == approve.id);
		let (Some(waiting), Some(fingerprint)) = (waiting, self.client_manager.waiting_fingerprint(&approve.id)) else {
			return Err(Refusal::new(
				StatusCode::NOT_FOUND,
				"not_found",
				"That device no longer waits to pair.",
			));
		};
		if self.client_manager.submit_pin(&approve.id, &approve.pin).is_err() {
			return Err(Refusal::new(
				StatusCode::NOT_FOUND,
				"not_found",
				"That device no longer waits to pair.",
			));
		}
		tracing::info!("A paired device approved the pairing request of {}.", approve.id);
		let deadline = Instant::now() + APPROVAL_WAIT;
		while Instant::now() < deadline {
			if self.client_manager.is_cert_paired(&fingerprint).unwrap_or(false) {
				// The new device's own name, until the user gives it another.
				let name = waiting.name.trim().to_string();
				if !name.is_empty() && self.device_name(&fingerprint) == UNNAMED {
					let _ = self.client_manager.rename_device(&fingerprint, &name);
				}
				let name = if name.is_empty() { UNNAMED.to_string() } else { name };
				return Ok(json_response(StatusCode::OK, &json!({ "name": name })));
			}
			tokio::time::sleep(Duration::from_millis(200)).await;
		}
		Err(Refusal::new(
			StatusCode::CONFLICT,
			"pairing_unconfirmed",
			"The new device did not finish pairing. Check that the PIN is the one it shows, and try again.",
		))
	}

	/// Deny a waiting device, and answer the devices that still wait.
	async fn native_pairing_deny(
		&self,
		request: Request<hyper::body::Incoming>,
		permissions: Permissions,
	) -> Result<Response<Full<Bytes>>, Refusal> {
		self.may_approve_pairing(permissions)?;
		let deny: PairingDeny = read_body(request).await?;
		if !self.client_manager.deny_pairing(&deny.id) {
			return Err(Refusal::new(
				StatusCode::NOT_FOUND,
				"not_found",
				"That device no longer waits to pair.",
			));
		}
		tracing::info!("A paired device denied the pairing request of {}.", deny.id);
		Ok(self.pairing_requests())
	}

	/// Whether `action` can run now for a device with `permissions`, and why not.
	async fn power_availability(&self, permissions: Permissions, action: Action) -> Availability {
		let reason = if !Power::allowed(permissions) {
			Some("This device may not restart or shut down this PC.".to_string())
		} else if !self.power.supported(action).await {
			Some(match action {
				Action::Restart => "This PC cannot restart from a client.".to_string(),
				Action::Hibernate => "This PC cannot hibernate from a client.".to_string(),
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
		let hibernate = self.power_availability(permissions, Action::Hibernate).await;
		let token = (restart.available || shutdown.available || hibernate.available)
			.then(|| self.power.issue(fingerprint, Tokens::RestartShutDown, Instant::now()));
		json_response(
			StatusCode::OK,
			&PowerOffer {
				restart,
				shutdown,
				hibernate,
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
				match action {
					Action::Hibernate => "Sleep is off on this PC.",
					_ => "Restart and shut down are off on this PC.",
				},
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
			Action::Hibernate => "hibernate",
			_ => "shutdown",
		};
		Ok(json_response(StatusCode::ACCEPTED, &json!({ "action": name })))
	}
}

/// What a device without a name is called.
const UNNAMED: &str = "Unnamed device";

/// How long an approval waits for the new device to finish pairing.
const APPROVAL_WAIT: Duration = Duration::from_secs(10);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairingApprove {
	id: String,
	pin: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairingDeny {
	id: String,
}

/// `GET pairing/requests`: the devices that wait for their PIN, oldest first.
fn pairing_requests(requests: &[crate::clients::PairingRequest], now: SystemTime) -> serde_json::Value {
	let requests: Vec<serde_json::Value> = requests
		.iter()
		.map(|request| {
			json!({
				"id": request.id,
				"name": request.name,
				"address": request.address.map(|address| address.to_string()).unwrap_or_default(),
				"age_seconds": now.duration_since(request.since).map(|age| age.as_secs()).unwrap_or(0),
			})
		})
		.collect();
	json!({ "requests": requests })
}

/// A small JSON body.
async fn read_body<T: serde::de::DeserializeOwned>(request: Request<hyper::body::Incoming>) -> Result<T, Refusal> {
	let body = Limited::new(request.into_body(), 1024)
		.collect()
		.await
		.map_err(|_| Refusal::new(StatusCode::BAD_REQUEST, "invalid_request", "The request is too large."))?
		.to_bytes();
	serde_json::from_slice(&body)
		.map_err(|error| Refusal::new(StatusCode::BAD_REQUEST, "invalid_request", error.to_string()))
}

/// The body of an action that takes nothing.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyBody {}

/// Every device that may see the game (view or launch) sees its guests.
fn may_see_guests(permissions: Permissions) -> Result<(), Refusal> {
	if permissions.allows(Permissions::VIEW) || permissions.allows(Permissions::LAUNCH) {
		return Ok(());
	}
	Err(Refusal::new(
		StatusCode::FORBIDDEN,
		"permission_required",
		"This device may not see the games of this PC.",
	))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestApprove {
	id: u32,
	#[serde(default)]
	permission: Option<String>,
	#[serde(default)]
	seconds: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestId {
	id: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestPermissionChange {
	id: u32,
	permission: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestKeyboardMouse {
	#[serde(default)]
	id: Option<u32>,
}

/// The guest action `action` (the route after `session/guests/`) with `body`.
fn guest_action(action: &str, body: &[u8]) -> Result<guest_list::Action, Refusal> {
	use guest_list::Action;
	fn read<'a, T: Deserialize<'a>>(body: &'a [u8]) -> Result<T, Refusal> {
		serde_json::from_slice(body)
			.map_err(|error| Refusal::new(StatusCode::BAD_REQUEST, "invalid_request", error.to_string()))
	}
	let permission = |text: &str| {
		GuestPermission::parse(text).ok_or_else(|| {
			Refusal::new(
				StatusCode::UNPROCESSABLE_ENTITY,
				"invalid_value",
				format!("A guest's permission is view, controller or controller-keyboard-mouse, not {text:?}."),
			)
		})
	};
	Ok(match action {
		"approve" => {
			let approve: GuestApprove = read(body)?;
			Action::Approve {
				id: approve.id,
				permission: approve.permission.as_deref().map(permission).transpose()?,
				seconds: approve.seconds,
			}
		},
		"deny" => Action::Deny(read::<GuestId>(body)?.id),
		"kick" => Action::Kick(read::<GuestId>(body)?.id),
		"revoke" => Action::Revoke(read::<GuestId>(body)?.id),
		"permission" => {
			let change: GuestPermissionChange = read(body)?;
			Action::Permission {
				id: change.id,
				permission: permission(&change.permission)?,
			}
		},
		"keyboard-mouse" => Action::KeyboardMouse(read::<GuestKeyboardMouse>(body)?.id),
		_ => {
			return Err(Refusal::new(
				StatusCode::NOT_FOUND,
				"not_found",
				"This PC does not offer that.",
			));
		},
	})
}

/// A DVR refusal, by its reason's name.
fn dvr_refusal(reason: crate::dvr::Reason) -> Refusal {
	use crate::dvr::Reason;
	let (status, message) = match reason {
		Reason::Disabled => (StatusCode::FORBIDDEN, "Stream DVR is off on this PC."),
		Reason::NotStreaming => (StatusCode::CONFLICT, "This device does not stream a game."),
		Reason::Pyrowave => (StatusCode::CONFLICT, "A PyroWave stream cannot be clipped."),
		Reason::NoKeyframeYet => (
			StatusCode::CONFLICT,
			"The replay buffer has no picture to start from yet.",
		),
		Reason::Busy => (StatusCode::CONFLICT, "The DVR is busy with another clip or recording."),
		Reason::QuotaExceeded => (StatusCode::CONFLICT, "The clips take all the room they may."),
		Reason::DiskFull => (StatusCode::INSUFFICIENT_STORAGE, "The disk is full."),
		Reason::PermissionDenied => (StatusCode::FORBIDDEN, "The PC may not write to the clips folder."),
		Reason::AudioCodecUnsupported | Reason::IoError | Reason::None => {
			(StatusCode::INTERNAL_SERVER_ERROR, "The PC failed to write the clip.")
		},
	};
	Refusal::new(status, reason.as_str(), message)
}

/// `POST dvr/clip`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClipRequest {
	#[serde(default)]
	duration_secs: Option<u16>,
}

/// `POST dvr/record`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordRequest {
	action: String,
}

/// `POST stream/doctor/apply`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DoctorApply {
	action: String,
	remedy: String,
	#[serde(default)]
	trial_id: Option<String>,
}

/// A request header's value, when it is text.
fn header(request: &Request<hyper::body::Incoming>, name: hyper::header::HeaderName) -> Option<&str> {
	request.headers().get(name).and_then(|value| value.to_str().ok())
}

fn insert_header(response: &mut Response<Full<Bytes>>, name: hyper::header::HeaderName, value: &str) {
	if let Ok(value) = hyper::header::HeaderValue::from_str(value) {
		response.headers_mut().insert(name, value);
	}
}

/// `304 Not Modified` for `etag`.
fn not_modified(etag: &str) -> Response<Full<Bytes>> {
	let mut response = Response::new(Full::new(Bytes::new()));
	*response.status_mut() = StatusCode::NOT_MODIFIED;
	insert_header(&mut response, hyper::header::ETAG, etag);
	response
}

fn now_ms() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |time| time.as_millis() as u64)
}

/// The file of an app's box art, with `~` and variables expanded.
fn boxart_path(application: &ApplicationConfig) -> Option<std::path::PathBuf> {
	let path = application.boxart.as_ref()?;
	Some(
		shellexpand::full(&path.to_string_lossy())
			.map(|path| std::path::PathBuf::from(path.into_owned()))
			.unwrap_or_else(|_| path.clone()),
	)
}

/// `audio.night_mode`, the night mode setting.
const NIGHT_MODE: &str = "audio.night_mode";

/// `POST /audio/settings`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AudioWrite {
	changes: Vec<SettingChange>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingChange {
	id: String,
	value: serde_json::Value,
}

/// `audio.headphone_surround`, the headphone surround setting.
const HEADPHONE_SURROUND: &str = "audio.headphone_surround";

/// A stream's audio settings, for `GET /audio`.
struct AudioView {
	night: bool,
	headphones: bool,
	stream_channels: u8,
	capture_channels: u8,
}

/// `GET /audio`: the caller's stream's settings; `None` without one.
fn audio_json(revision: u64, view: Option<AudioView>) -> serde_json::Value {
	let setting = |id: &str, value: Option<bool>, note: Option<(&str, &str)>| {
		let mut setting = serde_json::json!({ "id": id, "group": "sound", "kind": "toggle" });
		match value {
			Some(on) => {
				setting["state"] = "configurable".into();
				setting["value"] = on.into();
			},
			None => {
				setting["state"] = "temporarily_unavailable".into();
			},
		}
		if let Some((reason, message)) = note {
			setting["reason"] = reason.into();
			setting["message"] = message.into();
		}
		setting
	};
	let no_session = Some(("no_session", "This device does not stream a game."));
	let settings = match view {
		None => vec![
			setting(NIGHT_MODE, None, no_session),
			setting(HEADPHONE_SURROUND, None, no_session),
		],
		Some(view) => {
			// Why headphone surround does not apply to this stream, if it does not.
			let note = if view.stream_channels > 2 {
				Some((
					"client_surround",
					"This device asked for surround sound and renders its own speakers.",
				))
			} else if view.headphones && view.capture_channels <= 2 {
				Some(("next_stream", "Headphone surround applies from the next stream."))
			} else {
				None
			};
			vec![
				setting(NIGHT_MODE, Some(view.night), None),
				setting(HEADPHONE_SURROUND, Some(view.headphones), note),
			]
		},
	};
	serde_json::json!({ "revision": revision, "settings": settings })
}

#[cfg(test)]
mod tests {
	#[test]
	fn audio_lists_night_mode() {
		let view = |headphones, stream_channels, capture_channels| super::AudioView {
			night: true,
			headphones,
			stream_channels,
			capture_channels,
		};
		let streaming = super::audio_json(3, Some(view(false, 2, 8)));
		assert_eq!(streaming["settings"][1]["id"], "audio.headphone_surround");
		assert!(streaming["settings"][1].get("reason").is_none());
		let pending = super::audio_json(3, Some(view(true, 2, 2)));
		assert_eq!(pending["settings"][1]["reason"], "next_stream");
		let surround = super::audio_json(3, Some(view(false, 8, 8)));
		assert_eq!(surround["settings"][1]["reason"], "client_surround");
		assert_eq!(streaming["revision"], 3);
		let setting = &streaming["settings"][0];
		assert_eq!(setting["id"], "audio.night_mode");
		assert_eq!(setting["kind"], "toggle");
		assert_eq!(setting["state"], "configurable");
		assert_eq!(setting["value"], true);
		let idle = super::audio_json(0, None);
		assert_eq!(idle["settings"][0]["state"], "temporarily_unavailable");
		assert_eq!(idle["settings"][0]["reason"], "no_session");
		assert!(idle["settings"][0].get("value").is_none());
		assert!(
			serde_json::from_str::<super::AudioWrite>(r#"{"changes":[{"id":"audio.night_mode","value":true}],"x":1}"#)
				.is_err()
		);
	}

	use super::*;
	use crate::app_scanner::store::{Played, SteamFiles, StoreGame};
	use crate::session::SessionContext;
	use crate::session::manager::StreamMove;

	#[test]
	fn pairing_requests_carry_no_certificate() {
		let since = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
		let requests = [crate::clients::PairingRequest {
			id: "ABC".to_string(),
			since,
			name: "Phone".to_string(),
			address: Some(std::net::IpAddr::from([10, 0, 0, 7])),
		}];
		assert_eq!(
			pairing_requests(&requests, since + Duration::from_secs(12)),
			json!({ "requests": [{ "id": "ABC", "name": "Phone", "address": "10.0.0.7", "age_seconds": 12 }] })
		);
	}

	fn name(fingerprint: &str) -> String {
		format!("device {fingerprint}")
	}

	/// A streaming session of `client`, with the stream's last move.
	fn streaming(client: Option<&str>, moved: Option<StreamMove>) -> SessionStatus {
		SessionStatus {
			phase: SessionPhase::Active,
			context: SessionContext {
				application: app("Game"),
				application_id: 7,
				resolution: (1280, 720),
				refresh_rate: 60,
				refresh_rate_millihz: 60_000,
				keys: crate::session::SessionKeys::new(vec![0; 16], 1),
				audio_channels: Default::default(),
				audio_channel_mask: 0,
				surround_params: None,
				hdr: false,
				extensions: Default::default(),
			},
			client: client.map(str::to_string),
			started: UNIX_EPOCH + Duration::from_secs(1000),
			stream: None,
			browser_rejoin: false,
			moved,
		}
	}

	fn view(status: &SessionStatus, caller: &str, permissions: u32, now: SystemTime) -> serde_json::Value {
		serde_json::to_value(session(Some(status), caller, Permissions(permissions), &name, now)).unwrap()
	}

	const ALL: u32 = u32::MAX;

	#[test]
	fn the_owner_sees_its_game() {
		let value = view(&streaming(Some("a"), None), "a", ALL, SystemTime::now());
		assert_eq!(value["owner"], "you");
		assert_eq!(value["app"]["app_id"], 7);
		assert_eq!(value["owns_game"], true);
		assert!(value.get("playing_on").is_none() && value.get("moved_to").is_none());
	}

	#[test]
	fn another_device_is_offered_continue_here() {
		let value = view(&streaming(Some("a"), None), "b", ALL, SystemTime::now());
		assert_eq!(value["owner"], "other_device");
		assert_eq!(value["app"], serde_json::Value::Null);
		assert_eq!(value["playing_on"]["device"], "device a");
		assert_eq!(value["playing_on"]["app"]["title"], "Game");
		assert!(value.get("owns_game").is_none());
		// Without List or View, the device is not named.
		let value = view(&streaming(Some("a"), None), "b", Permissions::LAUNCH, SystemTime::now());
		assert!(value.get("playing_on").is_none());
	}

	#[test]
	fn a_session_without_a_device_keeps_its_game_for_everyone() {
		let value = view(&streaming(None, None), "b", ALL, SystemTime::now());
		assert_eq!(value["owner"], "unknown");
		assert_eq!(value["app"]["app_id"], 7);
	}

	#[test]
	fn a_device_whose_stream_moved_is_told_where_while_the_move_holds() {
		let since = UNIX_EPOCH + Duration::from_secs(2000);
		let moved = StreamMove {
			from: Some("a".into()),
			to: "b".into(),
			since,
		};
		let soon = since + Duration::from_secs(5);
		// On its way: "a" still holds the session.
		let value = view(&streaming(Some("a"), Some(moved.clone())), "a", ALL, soon);
		assert_eq!(value["moved_to"]["device"], "device b");
		assert_eq!(value["moved_to"]["since_unix_ms"], 2_000_000);
		// Streaming on "b".
		let value = view(&streaming(Some("b"), Some(moved.clone())), "a", ALL, soon);
		assert_eq!(value["moved_to"]["device"], "device b");
		assert_eq!(value["owner"], "other_device");
		// Only "a" is told.
		let value = view(&streaming(Some("b"), Some(moved.clone())), "c", ALL, soon);
		assert!(value.get("moved_to").is_none());
		// A third device took it.
		let value = view(&streaming(Some("c"), Some(moved.clone())), "a", ALL, soon);
		assert!(value.get("moved_to").is_none());
		// "b" never resumed: the game came back after 20 s.
		let late = since + ON_ITS_WAY_FOR;
		let value = view(&streaming(Some("a"), Some(moved.clone())), "a", ALL, late);
		assert!(value.get("moved_to").is_none());
		assert_eq!(value["owns_game"], true);
		// While "b" streams, two minutes.
		let value = view(&streaming(Some("b"), Some(moved.clone())), "a", ALL, late);
		assert!(value.get("moved_to").is_some());
		let value = view(&streaming(Some("b"), Some(moved.clone())), "a", ALL, since + MOVED_FOR);
		assert!(value.get("moved_to").is_none());
		// Without List or View, the device is not named.
		let value = view(&streaming(Some("b"), Some(moved)), "a", Permissions::LAUNCH, soon);
		assert_eq!(value["moved_to"]["device"], "");
	}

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
		for absent in ["last_played", "playtime_minutes", "collections", "update"] {
			assert!(game.get(absent).is_none(), "{absent}");
		}
		assert!(game["artwork"].get("hero").is_none());

		let mut portal = app("Portal");
		let folder = tempfile::tempdir().unwrap();
		let manifest = folder.path().join("appmanifest_400.acf");
		let flags = |flags: u32| {
			let text = format!("\"AppState\" {{ \"StateFlags\" \"{flags}\" \"BytesToDownload\" \"9\" }}");
			std::fs::write(&manifest, text).unwrap();
		};
		portal.store = Some(StoreGame {
			played: Played {
				last: Some(5),
				minutes: Some(7),
			},
			hero: Some(folder.path().join("hero.jpg")),
			steam: Some(SteamFiles {
				root: folder.path().to_path_buf(),
				manifest: manifest.clone(),
			}),
			..StoreGame::new("steam", "400")
		});
		flags(6);
		let waiting = library(&[portal.clone()], None);
		let value = serde_json::to_value(&waiting).unwrap();
		let game = &value["games"][0];
		assert_eq!(game["game_id"], "steam:400");
		assert_eq!(game["store"], json!({"source": "steam", "id": "400", "name": "Steam"}));
		assert_eq!(game["installed"], true);
		assert_eq!(game["last_played"], 5);
		assert_eq!(game["playtime_minutes"], 7);
		assert_eq!(
			game["update"],
			json!({"state": "waiting", "bytes_total": 9, "bytes_done": 0})
		);
		assert_eq!(
			game["artwork"]["hero"],
			format!("/appasset?appid={}&AssetType=3&AssetIdx=0", portal.id())
		);
		// A client reloads its library when an update ends.
		flags(4);
		let updated = library(&[portal], None);
		assert_eq!(updated.games[0].update, None);
		assert_ne!(waiting.revision, updated.revision);
	}

	/// Reads the Steam library of this computer, and prints counts only.
	#[test]
	#[ignore = "needs a Steam library"]
	fn this_computers_steam_library_reads() {
		let config = serde_json::from_value(json!({"library": "~/.local/share/Steam", "command": ["steam"]})).unwrap();
		let apps = crate::app_scanner::steam::scan_steam_applications(&config).unwrap();
		let started = std::time::Instant::now();
		let library = library(&apps, None);
		let count = |of: &dyn Fn(&Game) -> bool| library.games.iter().filter(|game| of(game)).count();
		println!(
			"{} games in {:?}: {} with a date, {} played, {} in collections, {} with an update, {} with a wide picture",
			apps.len(),
			started.elapsed(),
			count(&|game| game.last_played.is_some_and(|last| last > 0)),
			count(&|game| game.playtime_minutes.is_some_and(|minutes| minutes > 0)),
			count(&|game| !game.collections.is_empty()),
			count(&|game| game.update.is_some()),
			count(&|game| game.artwork.hero.is_some()),
		);
		assert!(!apps.is_empty());
	}

	#[test]
	fn an_idle_host_has_an_idle_session() {
		let value = serde_json::to_value(session(None, "a", Permissions(u32::MAX), &name, SystemTime::now())).unwrap();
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

	#[test]
	fn guest_actions_read_as_nightjar_writes_them() {
		use guest_list::Action;
		let read = |action: &str, body: &str| guest_action(action, body.as_bytes());
		assert_eq!(
			read("approve", r#"{"id":4}"#).ok(),
			Some(Action::Approve {
				id: 4,
				permission: None,
				seconds: None
			})
		);
		assert_eq!(
			read("approve", r#"{"id":4,"permission":"view","seconds":3600}"#).ok(),
			Some(Action::Approve {
				id: 4,
				permission: Some(GuestPermission::View),
				seconds: Some(3600)
			})
		);
		assert_eq!(read("deny", r#"{"id":1}"#).ok(), Some(Action::Deny(1)));
		assert_eq!(read("kick", r#"{"id":1}"#).ok(), Some(Action::Kick(1)));
		assert_eq!(read("revoke", r#"{"id":1}"#).ok(), Some(Action::Revoke(1)));
		assert_eq!(
			read("permission", r#"{"id":2,"permission":"controller-keyboard-mouse"}"#).ok(),
			Some(Action::Permission {
				id: 2,
				permission: GuestPermission::ControllerKeyboardMouse
			})
		);
		assert_eq!(
			read("keyboard-mouse", r#"{"id":null}"#).ok(),
			Some(Action::KeyboardMouse(None))
		);
		assert_eq!(
			read("keyboard-mouse", r#"{"id":3}"#).ok(),
			Some(Action::KeyboardMouse(Some(3)))
		);
		let refusal = |action: &str, body: &str| read(action, body).err().map(|refusal| (refusal.status, refusal.code));
		assert_eq!(
			refusal("kick", r#"{"id":1,"extra":true}"#),
			Some((StatusCode::BAD_REQUEST, "invalid_request"))
		);
		assert_eq!(
			refusal("permission", r#"{"id":1,"permission":"keyboard"}"#),
			Some((StatusCode::UNPROCESSABLE_ENTITY, "invalid_value"))
		);
		assert_eq!(refusal("invites", "{}"), Some((StatusCode::NOT_FOUND, "not_found")));
	}

	#[test]
	fn the_session_actions_follow_the_owner_and_host_control() {
		let launch = Permissions(Permissions::LAUNCH | Permissions::VIEW);
		let allowed = |actions: Vec<SessionAction>| -> Vec<(&'static str, bool, Option<&'static str>)> {
			actions.into_iter().map(|a| (a.id, a.allowed, a.reason)).collect()
		};
		assert_eq!(
			allowed(actions("you", true, launch)),
			[
				("disconnect", true, None),
				("end", true, None),
				("close_game", true, None)
			]
		);
		// Not streaming yet: nothing to disconnect.
		assert_eq!(actions("you", false, launch)[0].reason, Some("permission_required"));
		assert_eq!(
			allowed(actions("other_device", true, launch)),
			[
				("disconnect", false, Some("not_session_owner")),
				("end", false, Some("not_session_owner")),
				("close_game", false, Some("host_control_required")),
			]
		);
		let host_control = Permissions(Permissions::VIEW | Permissions::HOST_CONTROL);
		assert!(actions("other_device", true, host_control)[2].allowed);
		// Without the launch permission the device that plays may still disconnect.
		assert_eq!(
			allowed(actions("you", true, Permissions(Permissions::VIEW))),
			[
				("disconnect", true, None),
				("end", false, Some("permission_required")),
				("close_game", false, Some("permission_required")),
			]
		);
	}
}
