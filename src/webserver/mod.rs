use std::{
	collections::HashMap,
	convert::Infallible,
	net::{IpAddr, SocketAddr, ToSocketAddrs},
	path::PathBuf,
	str::FromStr,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use async_shutdown::ShutdownManager;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
	Method, Request, Response, StatusCode,
	body::Bytes,
	header::{self, HeaderValue},
	service::service_fn,
};
use hyper_util::rt::tokio::TokioIo;
use image::ImageFormat;
use image::imageops::FilterType;
use network_interface::NetworkInterfaceConfig;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;

use crate::clients::Permissions;
use crate::network_link::NetworkLink;
use crate::power::Power;
use crate::session::stream::control::guests::GuestMedia;
use crate::{
	ShutdownReason,
	app_scanner::ApplicationManager,
	clients::ClientManager,
	session::{APP_LAUNCH_HTTP_TIMEOUT_SECS, SessionContext, SessionKeyData, SessionKeys, manager::SessionManager},
	tls::TlsAcceptor,
};

use self::pairing::handle_pair_request;

use super::session::stream::audio::{AudioChannels, SurroundParams};
use crate::session::guest_list::{self, Answer, refusal};
use crate::session::manager::{GUEST_HANDSHAKE, Join};

mod bandwidth_probe;
mod pace_probe;

/// The `BandwidthProbeVersion` of `/serverinfo`.
pub(crate) const BANDWIDTH_PROBE_VERSION: u32 = bandwidth_probe::VERSION;

/// The size of the PyroWave bandwidth probe, in `/serverinfo`.
pub(crate) const PYROWAVE_PROBE_BYTES: usize = bandwidth_probe::PYROWAVE_BYTES;

/// The body of an answer: whole, or the bandwidth probe's stream.
type ServedBody = http_body_util::Either<
	Full<Bytes>,
	http_body_util::Either<http_body_util::Either<bandwidth_probe::Probe, pace_probe::Answer>, files::FileBody>,
>;
mod clipboard;
mod doctor;
pub mod files;
mod folders;
mod hub;
mod native;
mod network_path;
mod pairing;
mod pake;
mod wake;

/// Configuration for the embedded webserver.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WebserverConfig {
	/// Port of the webserver.
	pub port: u16,

	/// Port of the HTTPS webserver.
	pub port_https: u16,

	/// Whether to allow new clients to pair.
	#[serde(default = "default_enable_pairing")]
	pub enable_pairing: bool,

	/// Path to the certificate for SSL encryption.
	pub certificate: PathBuf,

	/// Path to the private key for SSL encryption.
	pub private_key: PathBuf,
}

fn default_enable_pairing() -> bool {
	true
}

impl Default for WebserverConfig {
	fn default() -> Self {
		Self {
			port: 47989,
			port_https: 47984,
			enable_pairing: default_enable_pairing(),
			certificate: "$HOME/.config/moonshine/cert.pem".into(),
			private_key: "$HOME/.config/moonshine/key.pem".into(),
		}
	}
}

// The negative fourth value is to indicate that we are following the protocol introduced with Sunshine.
const SERVERINFO_APP_VERSION: &str = "7.1.431.-1";
const SERVERINFO_GFE_VERSION: &str = "3.23.0.74";

/// How long apart a device that joins the running game tries again while another device's RTSP
/// handshake runs. A handshake takes well under a second, and is given up after
/// `GUEST_HANDSHAKE`; the device tries for a second longer than that.
const JOIN_RETRY: std::time::Duration = std::time::Duration::from_millis(200);
/// How long `/bitrate` waits for the stream to take a bitrate.
const BITRATE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone)]
pub struct Webserver {
	name: String,
	rtsp_port: u16,
	webserver_config: WebserverConfig,
	pairing_enabled: Arc<AtomicBool>,
	application_manager: ApplicationManager,
	unique_id: String,
	client_manager: ClientManager,
	session_manager: SessionManager,
	server_certs: String,
	supported_codecs: u32,
	hdr_supported: bool,
	/// Sleep PC: the setting and the tokens that wait.
	power: Power,
	hardware_metrics: Arc<crate::hardware_metrics::Sampler>,
	/// File transfer: the setting and the uploads that run.
	files: Arc<files::FileTransfer>,
	/// Counts the changes of the streams' audio settings (`GET /audio`).
	audio_revision: Arc<std::sync::atomic::AtomicU64>,
	/// Hub Sync's profiles and cover digests.
	hub: Arc<hub::Hub>,
	/// The devices that turned headphone surround on for their next stream.
	headphones_next: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
	/// Stream Doctor 2.0: the owner's frame timings and step-down.
	doctor: Arc<doctor::Doctor>,
	/// The network test with UDP packets.
	pace_probes: pace_probe::PaceProbes,
	shutdown: ShutdownManager<ShutdownReason>,
}

/// The answer to `/cancel`.
fn cancelled() -> Response<Full<Bytes>> {
	let mut response = Response::new(Full::new(Bytes::from(
		"<root status_code=\"200\"><cancel>1</cancel></root>",
	)));
	response
		.headers_mut()
		.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
	response
}

impl Webserver {
	#[allow(clippy::result_unit_err)]
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		name: String,
		address: String,
		rtsp_port: u16,
		webserver_config: WebserverConfig,
		application_manager: ApplicationManager,
		supported_codecs: u32,
		hdr_supported: bool,
		unique_id: String,
		// Passing certificate content as string.
		server_certs: String,
		client_manager: ClientManager,
		session_manager: SessionManager,
		allow_sleep: bool,
		allow_restart_shutdown: bool,
		files: files::FilesConfig,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Result<Self, ()> {
		let doctor = doctor::Doctor::spawn(&session_manager);
		let server = Self {
			name,
			rtsp_port,
			pairing_enabled: Arc::new(AtomicBool::new(webserver_config.enable_pairing)),
			webserver_config,
			application_manager,
			unique_id,
			client_manager,
			session_manager,
			server_certs,
			supported_codecs,
			hdr_supported,
			power: Power::new(allow_sleep, allow_restart_shutdown),
			hardware_metrics: Arc::default(),
			files: Arc::new(files::FileTransfer::new(files)),
			audio_revision: Default::default(),
			hub: Arc::new(hub::Hub::new()),
			headphones_next: Default::default(),
			doctor,
			pace_probes: Default::default(),
			shutdown: shutdown.clone(),
		};

		// Run HTTP webserver.
		let http_address = (address.as_str(), server.webserver_config.port)
			.to_socket_addrs()
			.map_err(|e| {
				tracing::error!(
					"Failed to resolve address '{}' port {}: {e}",
					address,
					server.webserver_config.port
				)
			})?
			.next()
			.ok_or_else(|| {
				tracing::error!(
					"Failed to resolve address '{}' port {}",
					address,
					server.webserver_config.port
				)
			})?;

		tokio::spawn({
			let server = server.clone();
			let shutdown = shutdown.clone();

			async move {
				let server = server.clone();
				let _ = shutdown
					.wrap_cancel(
						shutdown.wrap_trigger_shutdown(ShutdownReason::HttpShutdown, async move {
							let listener = bind_listener(http_address)
								.map_err(|e| tracing::error!("Failed to bind to address {http_address}: {e}"))?;

							tracing::debug!("HTTP server listening for connections on {http_address}");
							loop {
								let (connection, address) = listener
									.accept()
									.await
									.map_err(|e| tracing::error!("Failed to accept connection: {e}"))?;
								tracing::trace!("Accepted connection from {address}.");
								let peer = PeerAddress(unmap_v4_mapped(address));

								let address = connection.local_addr().ok().map(unmap_v4_mapped);
								let mac_address = if let Some(address) = address {
									get_mac_address(address.ip()).unwrap_or(None)
								} else {
									None
								};

								let io = TokioIo::new(connection);

								tokio::spawn({
									let server = server.clone();
									let shutdown = server.shutdown.clone();
									async move {
										let _ = shutdown
											.wrap_cancel(async move {
												let _ = hyper::server::conn::http1::Builder::new()
													.serve_connection(
														io,
														service_fn(|mut request: Request<hyper::body::Incoming>| {
															request.extensions_mut().insert(peer);
															server.serve(
																request,
																address,
																mac_address.clone(),
																false,
																None,
															)
														}),
													)
													.await;
											})
											.await;
									}
								});
							}

							// Is there another way to define the return type of this function?
							#[allow(unreachable_code)]
							Ok::<(), ()>(())
						}),
					)
					.await;

				tracing::debug!("HTTP server shutting down.");
			}
		});

		// Run HTTPS webserver.
		let https_address = (address.as_str(), server.webserver_config.port_https)
			.to_socket_addrs()
			.map_err(|e| {
				tracing::error!(
					"Failed to resolve address '{}' port {}: {e}",
					address,
					server.webserver_config.port_https
				)
			})?
			.next()
			.ok_or_else(|| {
				tracing::error!(
					"Failed to resolve address '{}' port {}",
					address,
					server.webserver_config.port_https
				)
			})?;

		tokio::spawn({
			let server = server.clone();
			async move {
				let _ = shutdown
					.wrap_cancel(
						shutdown.wrap_trigger_shutdown(ShutdownReason::HttpsShutdown, async move {
							let listener = bind_listener(https_address)
								.map_err(|e| tracing::error!("Failed to bind to address '{:?}': {e}", https_address))?;
							let acceptor = std::sync::Arc::new(TlsAcceptor::from_config(
								server.webserver_config.certificate.clone(),
								server.webserver_config.private_key.clone(),
							)?);

							tracing::debug!("HTTPS server listening for connections on {https_address}");
							loop {
								let (connection, address) = listener
									.accept()
									.await
									.map_err(|e| tracing::error!("Failed to accept connection: {e}"))?;
								tracing::trace!("Accepted TLS connection from {address}.");
								let peer = PeerAddress(unmap_v4_mapped(address));
								bandwidth_probe::limit_unsent(&connection);

								// Handshake in the connection's own task, so one stalled client can't block the listener.
								tokio::spawn({
									let server = server.clone();
									let shutdown = server.shutdown.clone();
									let acceptor = acceptor.clone();
									async move {
										// The USB tunnel sends many small packets, which must not wait.
										let _ = connection.set_nodelay(true);
										let address = connection.local_addr().ok().map(unmap_v4_mapped);
										let mac_address = if let Some(address) = address {
											get_mac_address(address.ip()).unwrap_or(None)
										} else {
											None
										};

										let connection = match tokio::time::timeout(
											std::time::Duration::from_secs(10),
											acceptor.accept(connection),
										)
										.await
										{
											Ok(Ok(connection)) => connection,
											Ok(Err(())) => return,
											Err(_) => {
												tracing::debug!("TLS handshake timed out.");
												return;
											},
										};

										// Extract peer certificate fingerprint from TLS connection for mTLS verification.
										let peer_cert_fingerprint = connection
											.get_ref()
											.1
											.peer_certificates()
											.and_then(|certs| certs.first())
											.map(|cert| hex::encode(Sha256::digest(cert.as_ref())));

										let io = TokioIo::new(connection);

										let _ = shutdown
											.wrap_cancel(async move {
												let _ = hyper::server::conn::http1::Builder::new()
													// Little waits to be written, so the bandwidth probe's
													// body ends soon after it stops.
													.max_buf_size(bandwidth_probe::BUFFER_BYTES)
													.serve_connection(
														io,
														service_fn(|mut request: Request<hyper::body::Incoming>| {
															request.extensions_mut().insert(peer);
															server.serve(
																request,
																address,
																mac_address.clone(),
																true,
																peer_cert_fingerprint.clone(),
															)
														}),
													)
													// The USB tunnel leaves HTTP.
													.with_upgrades()
													.await;
											})
											.await;
									}
								});
							}

							// Is there another way to define the return type of this function?
							#[allow(unreachable_code)]
							Ok::<(), ()>(())
						}),
					)
					.await;

				tracing::debug!("HTTPS server shutting down.");
			}
		});

		Ok(server)
	}

	/// Nightjar's pairing links for a one-time PIN, one for each address of this computer:
	/// `rubylight://pair?v=1&host=…&port=…&otp=…&pass=…&id=…&fp=…&name=…`.
	pub fn pairing_links(&self, pin: &str, passphrase: &str) -> Vec<(String, String)> {
		let Some(fingerprint) = crate::pake::leaf_fingerprint(&self.server_certs) else {
			return Vec::new();
		};
		let encode = |value: &str| url::form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>();
		pairing_addresses()
			.into_iter()
			.map(|address| {
				let host = match address {
					std::net::IpAddr::V6(v6) => format!("[{v6}]"),
					v4 => v4.to_string(),
				};
				let link = format!(
					"rubylight://pair?v=1&host={}&port={}&otp={pin}&pass={}&id={}&fp={}&name={}",
					encode(&host),
					self.webserver_config.port,
					encode(passphrase),
					encode(&self.unique_id),
					hex::encode(fingerprint),
					encode(&self.name),
				);
				(address.to_string(), link)
			})
			.collect()
	}

	/// Whether new clients can pair.
	pub fn pairing_enabled(&self) -> bool {
		self.pairing_enabled.load(Ordering::Relaxed)
	}

	/// Allow or refuse new clients to pair. Paired clients are not affected.
	/// Let paired devices put the host to sleep, or not.
	pub fn set_allow_sleep(&self, allow: bool) {
		self.power.set_allow_sleep(allow);
	}

	/// Let paired devices restart and shut down the host, or not.
	pub fn set_allow_restart_shutdown(&self, allow: bool) {
		self.power.set_allow_restart_shutdown(allow);
	}

	/// Change the file transfer settings.
	pub fn set_files(&self, config: files::FilesConfig) {
		self.files.set_config(config);
	}

	pub fn set_pairing_enabled(&self, enabled: bool) {
		// Turning pairing off or on also unlocks PAKE pairing after too many attempts.
		if self.pairing_enabled.swap(enabled, Ordering::Relaxed) != enabled {
			self.client_manager.reset_pake();
		}
	}

	/// Serve a request: every route answers with a whole body, but the bandwidth probe, which
	/// streams its bytes.
	async fn serve(
		&self,
		request: Request<hyper::body::Incoming>,
		local_address: Option<SocketAddr>,
		mac_address: Option<String>,
		https: bool,
		peer_cert_fingerprint: Option<String>,
	) -> Result<Response<ServedBody>, Infallible> {
		if https && request.method() == Method::GET && request.uri().path() == bandwidth_probe::PATH {
			tracing::debug!("Received GET request for {}.", bandwidth_probe::PATH);
			return Ok(self.bandwidth_probe(request.uri().query(), &peer_cert_fingerprint));
		}
		if https && request.method() == Method::GET && request.uri().path() == bandwidth_probe::PYROWAVE_PATH {
			tracing::debug!("Received GET request for {}.", bandwidth_probe::PYROWAVE_PATH);
			return Ok(self
				.may_probe(&peer_cert_fingerprint)
				.unwrap_or_else(|| probe_response(bandwidth_probe::Probe::pyrowave())));
		}
		if https && request.method() == Method::GET && request.uri().path() == pace_probe::PATH {
			tracing::debug!("Received GET request for {}.", pace_probe::PATH);
			let peer = request.extensions().get::<PeerAddress>().map(|peer| peer.0.ip());
			return Ok(self
				.pace_probe(
					request.uri().query(),
					local_address.map(|local| local.ip()),
					peer,
					&peer_cert_fingerprint,
				)
				.await);
		}
		// File transfer streams files both ways, and a clip's download its file.
		if https
			&& let Some(route) = request.uri().path().strip_prefix(native::PREFIX)
			&& (route == files::LIST_PATH
				|| route == files::CONTENT_PATH
				|| route == folders::PATH
				|| route.starts_with("folders/")
				|| (request.method() == Method::GET && clip_content(route).is_some()))
		{
			let route = route.to_string();
			tracing::debug!("Received {} request for {}.", request.method(), request.uri().path());
			let Some(fingerprint) = peer_cert_fingerprint
				.as_deref()
				.filter(|fingerprint| self.client_manager.is_cert_paired(fingerprint).unwrap_or(false))
			else {
				let refusal = native::Refusal::new(StatusCode::FORBIDDEN, "not_paired", "This device is not paired.");
				return Ok(refusal.response().map(http_body_util::Either::Left));
			};
			self.client_manager.record_seen(fingerprint);
			let permissions = self.client_manager.permissions(fingerprint).unwrap_or(Permissions(0));
			let response = if let Some(id) = clip_content(&route) {
				let range = request
					.headers()
					.get(header::RANGE)
					.and_then(|range| range.to_str().ok());
				self.native_dvr_download(id, range, permissions)
					.await
					.unwrap_or_else(|refusal| files::whole(refusal.response()))
			} else if route.starts_with(folders::PATH) {
				let name = self.device_name(fingerprint);
				folders::serve(&self.files, request, &route, fingerprint, &name, permissions).await
			} else {
				files::serve(&self.files, request, &route, fingerprint, permissions).await
			};
			return Ok(response.map(|body| match body {
				http_body_util::Either::Left(whole) => http_body_util::Either::Left(whole),
				http_body_util::Either::Right(file) => {
					http_body_util::Either::Right(http_body_util::Either::Right(file))
				},
			}));
		}
		let response = self
			.serve_whole(request, local_address, mac_address, https, peer_cert_fingerprint)
			.await;
		response.map(|response| response.map(http_body_util::Either::Left))
	}

	/// `GET /bandwidth-probe`, for a paired device that may view or launch.
	fn bandwidth_probe(&self, query: Option<&str>, peer_cert_fingerprint: &Option<String>) -> Response<ServedBody> {
		if let Some(refusal) = self.may_probe(peer_cert_fingerprint) {
			return refusal;
		}
		let params: HashMap<String, String> = query
			.map(|query| url::form_urlencoded::parse(query.as_bytes()).into_owned().collect())
			.unwrap_or_default();
		let Some(bytes) = bandwidth_probe::requested(params.get("bytes").map(String::as_str)) else {
			return bad_request("The bytes must be a number.".to_string()).map(http_body_util::Either::Left);
		};
		probe_response(bandwidth_probe::Probe::new(bytes))
	}

	/// The refusal of a network test for a device that may not view or launch.
	fn may_probe(&self, peer_cert_fingerprint: &Option<String>) -> Option<Response<ServedBody>> {
		self.verify_paired_client(peer_cert_fingerprint)
			.or_else(|| self.verify_permission(peer_cert_fingerprint, Permissions::VIEW | Permissions::LAUNCH))
			.map(|response| response.map(http_body_util::Either::Left))
	}

	/// `GET /pyrowave-udp-probe`, while no game streams.
	async fn pace_probe(
		&self,
		query: Option<&str>,
		local: Option<IpAddr>,
		peer: Option<IpAddr>,
		peer_cert_fingerprint: &Option<String>,
	) -> Response<ServedBody> {
		if let Some(refusal) = self.may_probe(peer_cert_fingerprint) {
			return refusal;
		}
		let whole = |response: Response<Full<Bytes>>| response.map(http_body_util::Either::Left);
		let params: HashMap<String, String> = query
			.map(|query| url::form_urlencoded::parse(query.as_bytes()).into_owned().collect())
			.unwrap_or_default();
		let Some(request) = pace_probe::Request::parse(&params) else {
			return whole(bad_request(
				"The network test's settings are outside its limits.".to_string(),
			));
		};
		// Unlike a launch's, the client reads this answer's HTTP status.
		let refused = |message: &str| {
			let mut response = xml_error(503, message);
			*response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
			whole(response)
		};
		let (Some(local), Some(peer)) = (local, peer) else {
			return refused("The network test needs a direct connection.");
		};
		if !matches!(self.session_manager.get_session_context().await, Ok(None)) {
			return refused("The network test does not run while a game streams.");
		}
		let port = self.session_manager.video_port().await;
		let Some((port, answer)) = self.pace_probes.start(request, local, peer, port) else {
			return refused("Another network test runs.");
		};
		let mut response = Response::new(http_body_util::Either::Right(http_body_util::Either::Left(
			http_body_util::Either::Right(answer),
		)));
		let headers = response.headers_mut();
		headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
		headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
		headers.insert(pace_probe::PORT_HEADER, HeaderValue::from(port));
		response
	}

	async fn serve_whole(
		&self,
		request: Request<hyper::body::Incoming>,
		local_address: Option<SocketAddr>,
		mac_address: Option<String>,
		https: bool,
		peer_cert_fingerprint: Option<String>,
	) -> Result<Response<Full<Bytes>>, Infallible> {
		let params = request
			.uri()
			.query()
			.map(|v| url::form_urlencoded::parse(v.as_bytes()).into_owned().collect())
			.unwrap_or_default();

		tracing::debug!("Received {} request for {}.", request.method(), request.uri().path());

		let response = if https {
			match (request.method(), request.uri().path()) {
				(&Method::GET, "/serverinfo") => {
					self.server_info(local_address, mac_address, https, &peer_cert_fingerprint)
						.await
				},
				(&Method::GET, "/applist") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint) {
						return Ok(resp);
					}
					if let Some(resp) = self.verify_permission(&peer_cert_fingerprint, Permissions::LIST) {
						return Ok(resp);
					}
					self.app_list().await
				},
				(&Method::GET, "/appasset") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint) {
						return Ok(resp);
					}
					if let Some(resp) = self.verify_permission(&peer_cert_fingerprint, Permissions::LIST) {
						return Ok(resp);
					}
					self.app_asset(params)
				},
				(&Method::GET, "/pair") => {
					if !self.pairing_enabled() {
						tracing::warn!("Pairing is disabled in configuration.");
						return Ok(bad_request("Pairing is disabled.".to_string()));
					}
					handle_pair_request(
						request,
						params,
						local_address,
						&self.server_certs,
						&self.client_manager,
						self.webserver_config.port,
						&self.shutdown,
					)
					.await
				},
				(&Method::POST, crate::pake::START_PATH) => {
					if !self.pairing_enabled() {
						tracing::warn!("Pairing is disabled in configuration.");
						return Ok(text_response(StatusCode::FORBIDDEN, "Pairing is disabled."));
					}
					pake::start(
						request,
						&peer_cert_fingerprint,
						local_address,
						self.webserver_config.port,
						&self.client_manager,
						&self.shutdown,
					)
					.await
				},
				(&Method::POST, crate::pake::FINISH_PATH) => {
					if !self.pairing_enabled() {
						tracing::warn!("Pairing is disabled in configuration.");
						return Ok(text_response(StatusCode::FORBIDDEN, "Pairing is disabled."));
					}
					pake::finish(request, &peer_cert_fingerprint, &self.client_manager).await
				},
				(&Method::GET, network_path::PATH) => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint) {
						return Ok(resp);
					}
					let peer = request.extensions().get::<PeerAddress>().map(|peer| peer.0.ip());
					native::json_response(StatusCode::OK, &network_path::answer(peer).await)
				},
				(&Method::GET, path) if path.strip_prefix(native::PREFIX) == Some("wake") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint) {
						return Ok(resp);
					}
					let local = local_address.map(|address| address.ip());
					native::json_response(StatusCode::OK, &wake::status(local))
				},
				(_, path) if path.starts_with(native::PREFIX) => self.native_api(request, &peer_cert_fingerprint).await,
				(&Method::GET, crate::power::CAPABILITIES_PATH) => self.power_offer(&peer_cert_fingerprint).await,
				(&Method::POST, crate::power::SLEEP_PATH) => self.sleep(request, &peer_cert_fingerprint).await,
				(_, crate::power::SLEEP_PATH) => self.power_reply(crate::power::Reply {
					status: 405,
					message: "Sleep takes a POST.".to_string(),
					..Default::default()
				}),
				(&Method::GET, "/unpair") => self.unpair(params).await,
				(&Method::GET, "/launch") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint) {
						return Ok(resp);
					}
					if let Some(resp) = self.verify_permission(&peer_cert_fingerprint, Permissions::LAUNCH) {
						return Ok(resp);
					}
					self.launch(params, local_address, peer_cert_fingerprint).await
				},
				(&Method::GET, "/resume") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint) {
						return Ok(resp);
					}
					if let Some(resp) =
						self.verify_permission(&peer_cert_fingerprint, Permissions::VIEW | Permissions::LAUNCH)
					{
						return Ok(resp);
					}
					self.resume(params, local_address, peer_cert_fingerprint).await
				},
				(&Method::GET, "/api/hardware-metrics") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint) {
						return Ok(resp);
					}
					if let Some(resp) =
						self.verify_permission(&peer_cert_fingerprint, Permissions::VIEW | Permissions::LAUNCH)
					{
						return Ok(resp);
					}
					let sampler = self.hardware_metrics.clone();
					let sample = tokio::task::spawn_blocking(move || sampler.sample())
						.await
						.unwrap_or_default();
					let mut response = Response::new(Full::new(Bytes::from(sample.to_string())));
					response.headers_mut().insert(
						hyper::header::CONTENT_TYPE,
						HeaderValue::from_static("application/json"),
					);
					response
				},
				(&Method::GET, "/bitrate") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint) {
						return Ok(resp);
					}
					if let Some(resp) =
						self.verify_permission(&peer_cert_fingerprint, Permissions::VIEW | Permissions::LAUNCH)
					{
						return Ok(resp);
					}
					self.bitrate(params, peer_cert_fingerprint.as_deref()).await
				},
				(_, "/actions/clipboard") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint) {
						return Ok(resp);
					}
					let needed = if request.method() == Method::POST {
						Permissions::CLIPBOARD_SET
					} else {
						Permissions::CLIPBOARD_READ
					};
					if let Some(resp) = self.verify_permission(&peer_cert_fingerprint, needed) {
						return Ok(resp);
					}
					self.clipboard(request).await
				},
				(&Method::GET, "/cancel") => {
					if let Some(resp) = self.verify_paired_client(&peer_cert_fingerprint) {
						return Ok(resp);
					}
					if let Some(resp) = self.verify_permission(&peer_cert_fingerprint, Permissions::LAUNCH) {
						return Ok(resp);
					}
					// A second screen's quit ends the second screen alone.
					if params
						.get(crate::extensions::SECOND_SCREEN)
						.is_some_and(|value| value == "1")
					{
						let closed = match peer_cert_fingerprint.as_deref() {
							Some(fingerprint) => self.session_manager.leave_second_screen(fingerprint).await,
							None => false,
						};
						if !closed {
							tracing::debug!("A second screen that already ended asks to quit.");
						}
						return Ok(cancelled());
					}
					// As in Rubylight, only the device that started the game quits it: a guest's
					// quit ends its own streams, and Nightjar tells it that another device started
					// the game.
					if let Some(fingerprint) = peer_cert_fingerprint.as_deref()
						&& self.session_manager.leave_as_guest(fingerprint).await
					{
						return Ok(cancelled());
					}
					self.cancel().await
				},
				(method, uri) => {
					tracing::warn!("Unhandled {method} request with URI '{uri}'");
					not_found()
				},
			}
		} else {
			match (request.method(), request.uri().path()) {
				(&Method::GET, "/serverinfo") => {
					self.server_info(local_address, mac_address, https, &peer_cert_fingerprint)
						.await
				},
				(&Method::GET, "/pair") => {
					if !self.pairing_enabled() {
						tracing::warn!("Pairing is disabled in configuration.");
						return Ok(bad_request("Pairing is disabled.".to_string()));
					}
					handle_pair_request(
						request,
						params,
						local_address,
						&self.server_certs,
						&self.client_manager,
						self.webserver_config.port,
						&self.shutdown,
					)
					.await
				},
				(&Method::GET, "/pin") => {
					if !self.pairing_enabled() {
						return Ok(bad_request("Pairing is disabled.".to_string()));
					}
					self.pin(params)
				},
				(&Method::POST, "/submit-pin") => {
					if !self.pairing_enabled() {
						return Ok(bad_request("Pairing is disabled.".to_string()));
					}
					self.submit_pin(request).await
				},
				(&Method::GET, "/unpair") => self.unpair(params).await,
				(method, uri) => {
					tracing::warn!("Unhandled {method} request with URI '{uri}'");
					not_found()
				},
			}
		};

		Ok(response)
	}

	async fn app_list(&self) -> Response<Full<Bytes>> {
		// Rescan so newly installed games show up without restarting moonshine.
		self.application_manager.refresh().await;

		let mut response = "<root status_code=\"200\">".to_string();
		for application in self.application_manager.applications().iter() {
			response += "<App>";

			let hdr_supported = u8::from(self.hdr_supported);
			response += format!("<IsHdrSupported>{hdr_supported}</IsHdrSupported>").as_ref();
			response += format!("<AppTitle>{}</AppTitle>", escape_xml(&application.title)).as_ref();
			response += format!("<ID>{}</ID>", application.id()).as_ref();
			response += format!("<UUID>{}</UUID>", application.uuid()).as_ref();

			response += "</App>";
		}

		response += "</root>";

		let mut response = Response::new(Full::new(Bytes::from(response)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
		response
	}

	fn app_asset(&self, mut params: HashMap<String, String>) -> Response<Full<Bytes>> {
		let application_id = match params.remove("appid") {
			Some(application_id) => application_id,
			None => {
				let message = format!("Expected 'appasset' in launch request, got {:?}.", params.keys());
				tracing::warn!("{message}");
				return bad_request(message);
			},
		};
		let application_id: i32 = match application_id.parse() {
			Ok(application_id) => application_id,
			Err(e) => {
				let message = format!("Failed to parse application ID: {e}");
				tracing::warn!("{message}");
				return bad_request(message);
			},
		};

		let application = match self.application_manager.find(application_id) {
			Some(application) => application,
			None => {
				let message = format!("Couldn't find application with ID {}.", application_id - 1);
				tracing::warn!("{message}");
				return bad_request(message);
			},
		};

		let hero = params.remove("AssetType").and_then(|kind| kind.parse().ok()) == Some(ASSET_HERO);
		let picture = if hero {
			application.store.as_ref().and_then(|store| store.hero.as_ref())
		} else {
			application.boxart.as_ref()
		};
		let boxart_path = match picture {
			Some(boxart) => boxart,
			None => {
				let message = format!("No boxart defined for app '{}'.", application.title);
				tracing::debug!("{message}");
				return bad_request(message);
			},
		};
		let boxart_path = boxart_path.to_string_lossy();
		let boxart_path = match shellexpand::full(&boxart_path) {
			Ok(boxart_path) => boxart_path,
			Err(e) => {
				let message = format!("Failed to expand boxart path: {e}");
				tracing::warn!("{message}");
				return bad_request(message);
			},
		};
		let boxart_path = match PathBuf::from_str(&boxart_path) {
			Ok(boxart_path) => boxart_path,
			Err(e) => {
				let message = format!("Failed to create boxart path: {e}");
				tracing::warn!("{message}");
				return bad_request(message);
			},
		};

		let image_bytes = match std::fs::read(&boxart_path) {
			Ok(bytes) => bytes,
			Err(e) => {
				let message = format!("Failed to read boxart at '{}': {e}", boxart_path.display());
				tracing::warn!("{message}");
				return bad_request(message);
			},
		};

		// The wide picture goes as it is: only Nightjar asks for it.
		if hero {
			let kind = match image::guess_format(&image_bytes) {
				Ok(ImageFormat::Png) => "image/png",
				Ok(ImageFormat::Jpeg) => "image/jpeg",
				_ => return bad_request("The picture is not a PNG or JPEG.".to_string()),
			};
			let mut response = Response::new(Full::new(Bytes::from(image_bytes)));
			response
				.headers_mut()
				.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
			return response;
		}

		let asset = match image::load_from_memory(&image_bytes) {
			Ok(asset) => asset,
			Err(e) => {
				let message = format!("Failed to load boxart at '{}': {e}", boxart_path.display());
				tracing::warn!("{message}");
				return bad_request(message);
			},
		};

		// Moonlight displays box art at a fixed 200x267 pixel area using stretch mode.
		// Icons that don't match this ratio (e.g. square desktop icons) get distorted.
		// Fit the image into a 600x801 canvas (same ratio as 200:267), preserving aspect ratio, centered.
		let asset = fit_to_boxart(asset);

		let mut buffer = std::io::Cursor::new(vec![]);
		if let Err(e) = asset.write_to(&mut buffer, ImageFormat::Png) {
			let message = format!("Failed to encode boxart: {e}");
			tracing::warn!("{message}");
			return bad_request(message);
		}

		let mut response = Response::new(Full::new(Bytes::from(buffer.into_inner())));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
		response
	}

	async fn server_info(
		&self,
		local_address: Option<SocketAddr>,
		mac_address: Option<String>,
		https: bool,
		peer_cert_fingerprint: &Option<String>,
	) -> Response<Full<Bytes>> {
		let session_context = match self.session_manager.get_session_context().await {
			Ok(session_context) => session_context,
			Err(()) => {
				let message = "Failed to get session context".to_string();
				tracing::warn!("{message}");
				return bad_request(message);
			},
		};

		// Only HTTPS carries the client certificate, which is what pairing
		// registers. The `uniqueid` parameter is not unique: Moonlight clients
		// share a default one, so keying on it reports a new device as paired.
		let paired = match peer_cert_fingerprint {
			Some(fingerprint) if https && self.client_manager.is_cert_paired(fingerprint).unwrap_or(false) => "1",
			_ => "0",
		};

		let local_ip = local_address.map(|addr| addr.ip().to_string()).unwrap_or_default();

		// TODO: Check the use of some of these values, we leave most of them blank and Moonlight doesn't care.
		let mut response = "<root status_code=\"200\">".to_string();
		response += &format!("<hostname>{}</hostname>", escape_xml(&self.name));
		response += &format!("<appversion>{}</appversion>", SERVERINFO_APP_VERSION);
		response += &format!("<GfeVersion>{}</GfeVersion>", SERVERINFO_GFE_VERSION);
		response += &format!("<uniqueid>{}</uniqueid>", self.unique_id);
		response += &format!("<HttpsPort>{}</HttpsPort>", self.webserver_config.port_https);
		response += &format!("<ExternalPort>{}</ExternalPort>", self.webserver_config.port);
		response += &format!("<mac>{}</mac>", mac_address.unwrap_or("".to_string()));
		response += "<MaxLumaPixelsHEVC>1869449984</MaxLumaPixelsHEVC>"; // TODO: Check if HEVC is supported, set this to 0 if it is not.
		response += &format!("<LocalIP>{}</LocalIP>", escape_xml(local_ip));
		let server_codec_mode_support = self.supported_codecs;
		response += &format!(
			"<ServerCodecModeSupport>{}</ServerCodecModeSupport>",
			server_codec_mode_support
		);
		response += "<SupportedDisplayMode></SupportedDisplayMode>";
		response += &format!("<PairStatus>{paired}</PairStatus>");
		// Apollo's per-device permissions, for the paired device that asks.
		if let Some(permissions) = peer_cert_fingerprint
			.as_deref()
			.filter(|_| paired == "1")
			.and_then(|fingerprint| self.client_manager.permissions(fingerprint))
		{
			response += &format!("<Permission>{}</Permission>", permissions.apollo().0);
			// The server commands, in order, for a device that may run them.
			if permissions.allows(Permissions::SERVER_COMMAND) {
				for name in self.session_manager.server_commands().await {
					response += &format!("<ServerCommand>{}</ServerCommand>", escape_xml(name));
				}
			}
			// Sleep PC, for the paired device: only HTTPS carries these, as the client expects.
			response += &format!(
				"<PowerActionVersion>{}</PowerActionVersion><SleepSupported>{}</SleepSupported><SleepAllowed>{}</SleepAllowed>",
				crate::power::VERSION,
				u8::from(self.sleep_supported().await),
				u8::from(Power::allowed(permissions)),
			);
			// Nightjar's native API: restart and shut down, and the library and session it reads
			// with them.
			response += &format!("<NativeApiVersion>{}</NativeApiVersion>", native::VERSION);
			response += &format!("<NetworkPathVersion>{}</NetworkPathVersion>", network_path::VERSION);
		}
		// Why the host ended this device's stream (it removed a guest, or the game ended), as
		// Rubylight tells it: Nightjar shows it, and does not try to stream again.
		if let Some(fingerprint) = peer_cert_fingerprint.as_deref().filter(|_| paired == "1")
			&& let Some(why) = self.session_manager.last_failure(fingerprint).await
		{
			response += &format!("<RustHostLastFailure>{}</RustHostLastFailure>", escape_xml(why));
		}
		response += &crate::extensions::serverinfo_fields(self.session_manager.dynamic_hdr_on().await);
		let (fec_share, packet_cap) = self.session_manager.fec_share_and_packet_cap().await;
		let link = local_address.map_or_else(NetworkLink::default, |local| NetworkLink::of(local.ip()));
		response += &crate::extensions::network_fields(link, packet_cap, fec_share);
		if let Some(dvr) = self.session_manager.dvr().await
			&& dvr.config().enabled
		{
			response += &format!("<StreamDvrVersion>{}</StreamDvrVersion>", crate::dvr::message::VERSION);
		}
		response += &format!(
			"<SecondScreenVersion>{}</SecondScreenVersion>",
			crate::extensions::SECOND_SCREEN_VERSION
		);
		if self.session_manager.quick_suspend_on().await {
			response += &format!(
				"<QuickSuspendVersion>{}</QuickSuspendVersion>",
				crate::session::quick_suspend::VERSION
			);
		}
		// The running stream's bitrate (0 without one), for a client that changes it with /bitrate:
		// the caller's own when it streams as a guest, else the owner's.
		let caller = peer_cert_fingerprint.as_deref().filter(|_| paired == "1");
		let (current_kbps, initial_kbps) = match self.session_manager.http_bitrate(caller, false).await {
			Some(bitrate) => bitrate.kbps(),
			None => (0, 0),
		};
		response += &format!(
			"<RustHostEncoderBitrateKbps>{current_kbps}</RustHostEncoderBitrateKbps>\
			 <RustHostInitialEncoderBitrateKbps>{initial_kbps}</RustHostInitialEncoderBitrateKbps>"
		);
		// Every session has a display of its own at the client's size, as a virtual display.
		response += &crate::extensions::virtual_display_fields(
			self.supported_codecs
				& (crate::healthcheck::CODEC_HEVC_MAIN10
					| crate::healthcheck::CODEC_AV1_MAIN10
					| crate::healthcheck::CODEC_PYROWAVE_MAIN10)
				!= 0,
		);
		response += &format!(
			"<currentgame>{}</currentgame>",
			session_context.clone().map(|s| s.application_id).unwrap_or(0)
		);
		let current_uuid = session_context
			.as_ref()
			.and_then(|s| self.application_manager.find(s.application_id))
			.map(|application| application.uuid())
			.unwrap_or_default();
		response += &format!("<currentgameuuid>{current_uuid}</currentgameuuid>");
		response += &format!(
			"<state>{}</state>",
			session_context
				.map(|_| "MOONSHINE_SERVER_BUSY")
				.unwrap_or("MOONSHINE_SERVER_FREE")
		);
		response += "</root>";

		let mut response = Response::new(Full::new(Bytes::from(response)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
		response
	}

	/// `/actions/clipboard`: read or set the running session's clipboard.
	async fn clipboard(&self, request: Request<hyper::body::Incoming>) -> Response<Full<Bytes>> {
		let request = match clipboard::read(request).await {
			Ok(request) => request,
			Err(refusal) => return *refusal,
		};
		let Some(compositor) = self.session_manager.compositor().await else {
			return clipboard::no_session();
		};
		match request {
			clipboard::ClipboardRequest::Read(kind) => clipboard::answer(kind, compositor.clipboard()),
			clipboard::ClipboardRequest::Write(data) => {
				tracing::info!(
					"A client put {} bytes of {} on the clipboard over HTTP.",
					data.data.len(),
					data.mime_type
				);
				compositor.set_clipboard(data);
				clipboard::written()
			},
		}
	}

	/// `GET /bitrate?bitrate=<kb/s>`: the owner's device sets its stream's bitrate, as with
	/// control message 0x553C, and gets the bitrate set.
	async fn bitrate(&self, params: HashMap<String, String>, caller: Option<&str>) -> Response<Full<Bytes>> {
		let Some(kbps) = params
			.get("bitrate")
			.and_then(|value| value.trim().parse::<u32>().ok())
			.filter(|kbps| *kbps > 0)
		else {
			return xml_error(400, "The bitrate must be a number of kb/s above 0.");
		};
		let second_screen = params
			.get(crate::extensions::SECOND_SCREEN)
			.is_some_and(|value| value == "1");
		let bitrate = match (second_screen, caller) {
			(true, Some(caller)) => self.session_manager.second_screen_bitrate(caller).await,
			(true, None) => None,
			(false, _) => self.session_manager.http_bitrate(caller, true).await,
		};
		let Some(bitrate) = bitrate else {
			return xml_error(409, "This device does not stream a game on this PC.");
		};
		let Ok(Some(applied)) = tokio::time::timeout(BITRATE_WAIT, bitrate.request(kbps)).await else {
			return xml_error(503, "The stream did not take the bitrate.");
		};
		tracing::info!("The client set its bitrate to {applied} kb/s over HTTP (it asked for {kbps}).");
		xml_response(format!("<root status_code=\"200\"><bitrate>{applied}</bitrate></root>"))
	}

	fn pin(&self, params: HashMap<String, String>) -> Response<Full<Bytes>> {
		let unique_id = params
			.get("uniqueid")
			.cloned()
			.map(|id| {
				id.chars()
					.filter(|c| c.is_ascii_hexdigit())
					.take(16)
					.collect::<String>()
			})
			.filter(|id| !id.is_empty())
			.unwrap_or_else(|| "0123456789ABCDEF".to_string());
		let content = include_bytes!("../../assets/pin.html");
		let html = String::from_utf8_lossy(content);
		let html = html.replace("{{UNIQUE_ID}}", &unique_id);
		let mut response = Response::new(Full::new(Bytes::from(html)));
		response.headers_mut().insert(
			header::CONTENT_TYPE,
			HeaderValue::from_static("text/html; charset=UTF-8"),
		);

		response
	}

	async fn submit_pin(&self, request: Request<hyper::body::Incoming>) -> Response<Full<Bytes>> {
		// Enforce a hard 1 KB limit while reading the body to reject oversized requests early.
		let body = match Limited::new(request.into_body(), 1024).collect().await {
			Ok(body) => body.to_bytes(),
			Err(e) => {
				tracing::warn!("Failed to read request body: {e}");
				return bad_request("Bad request.".to_string());
			},
		};

		let params: HashMap<String, String> = url::form_urlencoded::parse(&body).into_owned().collect();

		let pin = match params.get("pin") {
			Some(pin) => pin,
			None => {
				tracing::warn!("Missing 'pin' in PIN submission.");
				return bad_request("Bad request.".to_string());
			},
		};
		if !crate::clients::is_valid_pin(pin) {
			tracing::warn!("Received a PIN that is not 4 digits.");
			return bad_request("The PIN must be the 4 digits that Moonlight shows.".to_string());
		}

		// Without a unique id, the PIN goes to the one request that waits for it. Moonlight clients
		// all send the same unique id, so it rarely says which request a PIN is for.
		let unique_id = match params.get("uniqueid") {
			Some(unique_id) => unique_id.clone(),
			None => match self.client_manager.pairing_requests().as_slice() {
				[request] => request.id.clone(),
				[] => {
					tracing::warn!("Received a PIN, but no pairing request waits for one.");
					return text_response(StatusCode::NOT_FOUND, "No pairing request waits for a PIN.");
				},
				_ => {
					tracing::warn!("Received a PIN without a unique id, but several pairing requests wait for one.");
					return text_response(
						StatusCode::CONFLICT,
						"Several pairing requests wait for a PIN; pass the uniqueid of one.",
					);
				},
			},
		};

		let response = self.client_manager.register_pin(&unique_id, pin);
		match response {
			Ok(()) => {
				tracing::info!("PIN registered successfully.");
				match Response::builder()
					.status(StatusCode::OK)
					.body(Full::new(Bytes::from("PIN accepted.")))
				{
					Ok(response) => response,
					Err(e) => {
						tracing::warn!("Failed to create response: {e}");
						bad_request("Bad request.".to_string())
					},
				}
			},
			Err(()) => bad_request("Failed to register PIN.".to_string()),
		}
	}

	async fn unpair(&self, _params: HashMap<String, String>) -> Response<Full<Bytes>> {
		let xml = r#"<root status_code="200"/>"#;
		let mut response = Response::new(Full::new(Bytes::from(xml)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
		response
	}

	async fn launch(
		&self,
		mut params: HashMap<String, String>,
		local_address: Option<SocketAddr>,
		peer_cert_fingerprint: Option<String>,
	) -> Response<Full<Bytes>> {
		// Input only, microphone only and a second screen join the running game; they start none.
		if params.get("input_only").is_some_and(|value| value == "1")
			|| params
				.get(crate::extensions::SECOND_SCREEN)
				.is_some_and(|value| value == "1")
		{
			return self
				.join_or_resume(params, local_address, peer_cert_fingerprint, true)
				.await;
		}
		// The game needs the network, and the video's port.
		let _no_probe = self.pace_probes.stop().await;
		let application_id = match params.remove("appid") {
			Some(application_id) => application_id,
			None => {
				let message = format!("Expected 'appid' in launch request, got {:?}.", params.keys());
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let application_id: i32 = match application_id.parse() {
			Ok(application_id) => application_id,
			Err(e) => {
				let message = format!("Failed to parse application ID: {e}");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		// A client that knows the app's UUID names it: the UUID wins over the ID.
		let application_id = params
			.remove("appuuid")
			.and_then(|uuid| {
				self.application_manager
					.applications()
					.iter()
					.find(|application| application.uuid().eq_ignore_ascii_case(uuid.trim()))
					.map(|application| application.id())
			})
			.unwrap_or(application_id);

		let mode = match params.remove("mode") {
			Some(mode) => mode,
			None => {
				let message = format!("Expected 'mode' in launch request, got {:?}.", params.keys());
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let mode_parts: Vec<&str> = mode.split('x').collect();
		if mode_parts.len() != 3 {
			let message = format!("Expected mode in format WxHxR, but got '{mode}'.");
			tracing::warn!("{message}");
			return xml_error(400, &message);
		}
		let width: u32 = match mode_parts[0].parse() {
			Ok(width) => width,
			Err(e) => {
				let message = format!("Failed to parse width: {e}");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let height: u32 = match mode_parts[1].parse() {
			Ok(height) => height,
			Err(e) => {
				let message = format!("Failed to parse height: {e}");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		// Apollo-family clients send a fractional rate, such as 59.94.
		let Some(refresh_rate_millihz) = parse_refresh_rate(mode_parts[2]) else {
			let message = format!("Failed to parse refresh rate '{}'.", mode_parts[2]);
			tracing::warn!("{message}");
			return xml_error(400, &message);
		};

		let remote_input_key = match params.remove("rikey") {
			Some(remote_input_key) => remote_input_key,
			None => {
				let message = format!("Expected 'rikey' in launch request, got {:?}.", params.keys());
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let remote_input_key = match hex::decode(remote_input_key) {
			Ok(remote_input_key) => remote_input_key,
			Err(e) => {
				let message = format!("Failed to decode remote input key: {e}");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};

		let remote_input_key_id: String = match params.remove("rikeyid") {
			Some(remote_input_key_id) => remote_input_key_id,
			None => {
				let message = format!("Expected 'rikey_id' in launch request, got {:?}.", params.keys());
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let remote_input_key_id: i64 = match remote_input_key_id.parse() {
			Ok(remote_input_key_id) => remote_input_key_id,
			Err(e) => {
				let message =
					format!("Couldn't parse 'rikey_id' in launch request, got '{remote_input_key_id}' with error: {e}");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};

		let surround_audio_info: u32 = params
			.remove("surroundAudioInfo")
			.and_then(|s| s.parse().ok())
			.unwrap_or(196610); // Default: stereo (0x30002)
		let audio_channels = AudioChannels::from_wire_or_stereo((surround_audio_info & 0xFFFF) as u8);
		let audio_channel_mask = surround_audio_info >> 16;
		let surround_params = SurroundParams::parse_optional(params.remove("surroundParams").as_deref());

		let hdr_mode: u32 = params.remove("hdrMode").and_then(|s| s.parse().ok()).unwrap_or(0);
		let hdr = hdr_mode != 0;
		let mut extensions = crate::extensions::LaunchExtensions::from_params(&mut params);
		// A device that turned headphone surround on during its last stream keeps it.
		if let Some(fingerprint) = peer_cert_fingerprint.as_deref()
			&& self.wants_headphones(fingerprint)
		{
			extensions.headphone_surround = true;
		}

		let application = match self.application_manager.find(application_id) {
			Some(application) => application,
			None => {
				let message = format!("Couldn't find application with ID {}.", application_id - 1);
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};

		// The application's limits, whatever the client asks for.
		let limits = application.stream_limits;
		let refresh_rate_millihz = limits.refresh_rate_millihz(refresh_rate_millihz);
		let refresh_rate = (refresh_rate_millihz + 500) / 1000;
		if hdr && !limits.hdr {
			tracing::info!("The application streams in SDR only; the client asked for HDR.");
		}
		let hdr = hdr && limits.hdr;

		// A client that asks its user before it closes the running game says whether they agreed.
		if let Some(agreed) = params.get("rlConfirmReplace").map(|value| value == "1")
			&& let Some(running) = self.session_manager.status().await
		{
			let own = running.client.is_some() && running.client == peer_cert_fingerprint;
			if !native::may_close_game(own, self.device_permissions(&peer_cert_fingerprint)) {
				return xml_error(
					403,
					"Another device started the running app, and this device may not close it.",
				);
			}
			if !agreed {
				tracing::info!("An app runs already; the client asks whether to close it.");
				return xml_error(410, REPLACE_PROMPT);
			}
			tracing::info!("The client confirmed to close the running app for another one.");
			if self.session_manager.stop_session().await.is_err() {
				return xml_error(500, "The running app could not be closed.");
			}
		}

		let mut application = application;
		if application.profile.is_none()
			&& let Some(profile) = self.steam_profile(&application, &peer_cert_fingerprint)
		{
			tracing::info!("Steam uses the profile {profile}, which the settings give this device.");
			application.profile = Some(profile);
		}

		let initialize_result = self
			.session_manager
			.initialize_session(SessionContext {
				application,
				application_id,
				resolution: (width, height),
				refresh_rate,
				refresh_rate_millihz,
				keys: SessionKeys::new(remote_input_key, remote_input_key_id),
				audio_channels,
				audio_channel_mask,
				surround_params,
				hdr,
				extensions,
			})
			.await;

		if initialize_result.is_err() {
			return xml_error(400, "Failed to start session");
		}
		let permissions = self.device_permissions(&peer_cert_fingerprint);
		self.session_manager
			.set_session_client(peer_cert_fingerprint, permissions)
			.await;

		match tokio::time::timeout(
			std::time::Duration::from_secs(APP_LAUNCH_HTTP_TIMEOUT_SECS),
			self.session_manager.launch_session(),
		)
		.await
		{
			Ok(Ok(())) => {},
			Ok(Err(())) => {
				let _ = self.session_manager.stop_session().await;
				return xml_error(
					503,
					"Application failed to start (check Moonshine logs for more information).",
				);
			},
			Err(_) => {
				tracing::error!("Timed out waiting for application launch result.");
				// Clean up the partially-initialized session to allow retries.
				let _ = self.session_manager.stop_session().await;
				return xml_error(
					503,
					"Application failed to start (check Moonshine logs for more information).",
				);
			},
		}

		let mut response = "<root status_code=\"200\">".to_string();
		response += "<gamesession>1</gamesession>";
		if let Some(addr) = local_address {
			response += &format!(
				"<sessionUrl0>rtsp://{}:{}</sessionUrl0>",
				rtsp_host(addr.ip()),
				self.rtsp_port
			);
		}
		response += "</root>";

		let mut response = Response::new(Full::new(Bytes::from(response)));
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));

		response
	}

	async fn resume(
		&self,
		params: HashMap<String, String>,
		local_address: Option<SocketAddr>,
		peer_cert_fingerprint: Option<String>,
	) -> Response<Full<Bytes>> {
		self.join_or_resume(params, local_address, peer_cert_fingerprint, false)
			.await
	}

	/// A resume, or a launch that joins the running game (`launched`): its answer is a launch's.
	async fn join_or_resume(
		&self,
		mut params: HashMap<String, String>,
		local_address: Option<SocketAddr>,
		peer_cert_fingerprint: Option<String>,
		launched: bool,
	) -> Response<Full<Bytes>> {
		let flag = |name: &str| params.get(name).is_some_and(|value| value == "1");
		let media = GuestMedia::of(flag("input_only"), flag("rlMicOnly"));
		// The virtual pad it picked for its pads.
		let gamepad = crate::extensions::gamepad_choice(params.get("rlGamepad").map(String::as_str));
		// The owner's device's second screen.
		let second_screen = flag(crate::extensions::SECOND_SCREEN);
		let remote_input_key = match params.remove("rikey") {
			Some(remote_input_key) => remote_input_key,
			None => {
				let message = format!("Expected 'rikey' in resume request, got {:?}.", params.keys());
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let remote_input_key = match hex::decode(remote_input_key) {
			Ok(remote_input_key) => remote_input_key,
			Err(e) => {
				let message = format!("Failed to decode remote input key: {e}");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};

		let remote_input_key_id: String = match params.remove("rikeyid") {
			Some(remote_input_key_id) => remote_input_key_id,
			None => {
				let message = format!("Expected 'rikey_id' in resume request, got {:?}.", params.keys());
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};
		let remote_input_key_id: i64 = match remote_input_key_id.parse() {
			Ok(remote_input_key_id) => remote_input_key_id,
			Err(e) => {
				let message =
					format!("Couldn't parse 'rikey_id' in resume request, got '{remote_input_key_id}' with error: {e}");
				tracing::warn!("{message}");
				return xml_error(400, &message);
			},
		};

		let layout = |channels: AudioChannels| match channels {
			AudioChannels::Stereo => "stereo",
			AudioChannels::Surround51 => "5.1",
			AudioChannels::Surround71 => "7.1",
			AudioChannels::Surround714 => "7.1.4",
		};
		// The running encoders stay as they are, so a client that wants another audio layout or
		// dynamic range could not decode the stream. (A browser can start a session that differs
		// from what this client asks for.) A device without picture and sound decodes neither.
		if let Some(status) = self
			.session_manager
			.status()
			.await
			.filter(|_| media == GuestMedia::Full)
		{
			let channels = params
				.get("surroundAudioInfo")
				.and_then(|s| s.parse::<u32>().ok())
				.map(|info| AudioChannels::from_wire_or_stereo((info & 0xFFFF) as u8));
			if let Some(channels) = channels.filter(|channels| *channels != status.context.audio_channels) {
				let message = format!(
					"The running session has {} audio, and this client asks for {}. Stop the session first, or change the client's audio setting.",
					layout(status.context.audio_channels),
					layout(channels),
				);
				tracing::warn!("{message}");
				self.session_manager
					.resume_refused(peer_cert_fingerprint.as_deref())
					.await;
				return xml_error(400, &message);
			}
			let hdr = params
				.get("hdrMode")
				.and_then(|s| s.parse::<u32>().ok())
				.map(|mode| mode != 0 && status.context.application.stream_limits.hdr);
			if let Some(hdr) = hdr.filter(|hdr| *hdr != status.context.hdr) {
				let message = format!(
					"The running session streams {}, and this client asks for {}. Stop the session first, or change the client's HDR setting.",
					if status.context.hdr { "HDR" } else { "SDR" },
					if hdr { "HDR" } else { "SDR" },
				);
				tracing::warn!("{message}");
				self.session_manager
					.resume_refused(peer_cert_fingerprint.as_deref())
					.await;
				return xml_error(400, &message);
			}
		}

		let keys = SessionKeyData::new(remote_input_key, remote_input_key_id);
		// Another device than the owner's, while the owner's streams: it joins the game.
		let choices = crate::session::manager::GuestChoices {
			media,
			gamepad,
			second_screen,
		};
		match self.join(&peer_cert_fingerprint, &keys, choices).await {
			Join::Joins => return resume_response(local_address, self.rtsp_port, launched, None),
			// A second screen needs the device's own stream; it never takes the game over.
			Join::NotAGuest if second_screen => {
				return xml_error(409, "Start the stream on the first screen before the second screen.");
			},
			Join::Refused(why) => return xml_error(403, why),
			Join::Busy => return xml_error(503, "Another device is joining the game. Try again."),
			Join::NotAGuest | Join::Wait { .. } if media != GuestMedia::Full => {
				let message =
					"Input only and microphone only join a game that another device plays. Start the game first.";
				tracing::info!("Refused a {media:?} join: no other device plays a game.");
				return xml_error(409, message);
			},
			Join::NotAGuest | Join::Wait { .. } => {},
		}

		match self.session_manager.stage_resume_keys(keys).await {
			Ok(()) => {},
			Err(()) => {
				let message = "Failed to stage resume session keys".to_string();
				tracing::warn!("{message}");
				self.session_manager
					.resume_refused(peer_cert_fingerprint.as_deref())
					.await;
				return xml_error(400, &message);
			},
		}
		let permissions = self.device_permissions(&peer_cert_fingerprint);
		self.session_manager
			.set_session_client(peer_cert_fingerprint.clone(), permissions)
			.await;

		let kept = self.session_manager.status().await.and_then(|status| {
			let application = &status.context.application;
			// A profile of the application's own comes first, at a launch too.
			let own = (self.application_manager.find(status.context.application_id))
				.is_some_and(|application| application.profile.is_some());
			let chosen = (self.steam_profile(application, &peer_cert_fingerprint)).filter(|_| !own)?;
			(application.profile.as_ref() != Some(&chosen)).then_some(STEAM_ACCOUNT_KEPT)
		});
		resume_response(local_address, self.rtsp_port, launched, kept)
	}

	/// The sandbox profile that the settings give a device for Steam, when `application` runs it.
	fn steam_profile(
		&self,
		application: &crate::session::application::ApplicationConfig,
		device: &Option<String>,
	) -> Option<String> {
		let device = device.as_deref().filter(|_| application.runs_steam())?;
		self.client_manager.steam_profile(device)
	}

	async fn cancel(&self) -> Response<Full<Bytes>> {
		if self.session_manager.stop_session().await.is_err() {
			let message = "Failed to stop session".to_string();
			tracing::warn!("{message}");
			return bad_request(message);
		}

		cancelled()
	}

	/// Verify that the connecting client has presented a TLS certificate
	/// that belongs to a paired client. Returns `None` if authorized,
	/// or `Some(response)` with a 401 response if not.
	/// A device that resumes the running game joins it beside the owner, as `guest_join` says.
	/// Under `ask` this waits for the owner's answer.
	async fn join(
		&self,
		peer_cert_fingerprint: &Option<String>,
		keys: &SessionKeyData,
		choices: crate::session::manager::GuestChoices,
	) -> Join {
		let fingerprint = peer_cert_fingerprint.as_deref();
		let name = fingerprint
			.map(|fingerprint| self.device_name(fingerprint))
			.unwrap_or_default();
		let permissions = self.device_permissions(peer_cert_fingerprint);
		// Another device's RTSP handshake goes first; this one tries again until it is done.
		let join_when_free = || async {
			let give_up = std::time::Instant::now() + GUEST_HANDSHAKE + std::time::Duration::from_secs(1);
			loop {
				let join = self
					.session_manager
					.join_as_guest(fingerprint, &name, permissions, keys, choices)
					.await;
				if !matches!(join, Join::Busy) || std::time::Instant::now() >= give_up {
					return join;
				}
				tokio::time::sleep(JOIN_RETRY).await;
			}
		};
		let join = join_when_free().await;
		let Join::Wait { id, answer } = join else {
			return join;
		};
		match tokio::time::timeout(guest_list::ASK_FOR, answer).await {
			// Let in: the device has a place now, and joins with it.
			Ok(Ok(Answer::LetIn)) => match join_when_free().await {
				Join::Wait { .. } => Join::Refused(refusal::NO_ANSWER),
				join => join,
			},
			Ok(Ok(Answer::Refused(why))) => Join::Refused(why),
			// The device asked again, and the new question replaced this one.
			Ok(Err(_)) => Join::Refused(refusal::NO_ANSWER),
			Err(_) => {
				self.session_manager.give_up_join(id).await;
				Join::Refused(refusal::NO_ANSWER)
			},
		}
	}

	/// What the device of a certificate may do; everything for one that is not paired.
	fn device_permissions(&self, peer_cert_fingerprint: &Option<String>) -> Permissions {
		peer_cert_fingerprint
			.as_deref()
			.and_then(|fingerprint| self.client_manager.permissions(fingerprint))
			.unwrap_or_default()
	}

	/// A 403 reply when the paired client may not do any of `mask`, `None` when it may.
	/// Whether the host can sleep: the setting is on and logind lets Moonshine suspend.
	async fn sleep_supported(&self) -> bool {
		self.power.supported(crate::power::Action::Sleep).await
	}

	/// The answer of a power action, with its status as the HTTP status too.
	fn power_reply(&self, reply: crate::power::Reply) -> Response<Full<Bytes>> {
		let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
		let mut response = Response::new(Full::new(Bytes::from(reply.document())));
		*response.status_mut() = status;
		response
			.headers_mut()
			.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
		response
	}

	/// What a power action may do for this device now: the refusal, or the paired device's
	/// fingerprint and a reply with what the host supports and allows it.
	async fn power_state(
		&self,
		peer_cert_fingerprint: &Option<String>,
	) -> Result<(String, crate::power::Reply), crate::power::Reply> {
		let fingerprint = peer_cert_fingerprint
			.as_deref()
			.filter(|fingerprint| self.client_manager.is_cert_paired(fingerprint).unwrap_or(false))
			.ok_or_else(|| crate::power::Reply {
				status: 401,
				message: "This device is not paired.".to_string(),
				..Default::default()
			})?;
		self.client_manager.record_seen(fingerprint);
		let allowed = self.client_manager.permissions(fingerprint).is_some_and(Power::allowed);
		let reply = crate::power::Reply {
			status: 200,
			supported: self.sleep_supported().await,
			allowed,
			..Default::default()
		};
		Ok((fingerprint.to_string(), reply))
	}

	/// Why the host cannot do `action` now, or `None` when it is idle.
	async fn power_busy(&self, action: crate::power::Action) -> Option<String> {
		let stream_running = !matches!(self.session_manager.get_session_context().await, Ok(None));
		crate::power::busy_reason(stream_running, &crate::power::blockers(action).await)
	}

	/// `GET /power-actions/v1`: the host's sleep offer for this device.
	async fn power_offer(&self, peer_cert_fingerprint: &Option<String>) -> Response<Full<Bytes>> {
		let (fingerprint, mut reply) = match self.power_state(peer_cert_fingerprint).await {
			Ok(state) => state,
			Err(refusal) => return self.power_reply(refusal),
		};
		if reply.supported && reply.allowed {
			match self.power_busy(crate::power::Action::Sleep).await {
				Some(reason) => reply.message = reason,
				None => {
					reply.token = Some(self.power.issue(
						&fingerprint,
						crate::power::Tokens::Sleep,
						std::time::Instant::now(),
					))
				},
			}
		}
		self.power_reply(reply)
	}

	/// `POST /power-actions/v1/sleep?token=`: spend a token and put the host to sleep.
	async fn sleep(
		&self,
		request: Request<hyper::body::Incoming>,
		peer_cert_fingerprint: &Option<String>,
	) -> Response<Full<Bytes>> {
		let (fingerprint, mut reply) = match self.power_state(peer_cert_fingerprint).await {
			Ok(state) => state,
			Err(refusal) => return self.power_reply(refusal),
		};
		let refuse = |mut reply: crate::power::Reply, status: u16, message: &str| {
			reply.status = status;
			reply.message = message.to_string();
			self.power_reply(reply)
		};
		let token = crate::power::request_token(request.uri().query()).map(str::to_string);
		let browser = request.headers().contains_key(header::ORIGIN);
		let body = Limited::new(request.into_body(), 1024).collect().await;
		let Some(token) = token.filter(|_| !browser && body.is_ok_and(|body| body.to_bytes().is_empty())) else {
			return refuse(reply, 400, "A sleep request carries one token and no body.");
		};
		if !reply.allowed {
			return refuse(reply, 403, "This device may not put this PC to sleep.");
		}
		if !reply.supported {
			return refuse(reply, 501, "This PC cannot sleep from a client.");
		}
		if let Some(reason) = self.power_busy(crate::power::Action::Sleep).await {
			return refuse(reply, 409, &reason);
		}
		if !self.power.spend(
			&fingerprint,
			crate::power::Tokens::Sleep,
			&token,
			std::time::Instant::now(),
		) {
			return refuse(reply, 409, "The sleep token expired or was used. Ask again.");
		}
		reply.status = 202;
		reply.accepted = true;
		crate::power::act_soon(crate::power::Action::Sleep);
		self.power_reply(reply)
	}

	fn verify_permission(&self, peer_cert_fingerprint: &Option<String>, mask: u32) -> Option<Response<Full<Bytes>>> {
		let permissions = peer_cert_fingerprint
			.as_deref()
			.and_then(|fingerprint| self.client_manager.permissions(fingerprint))?;
		if permissions.allows(mask) {
			return None;
		}
		tracing::info!("A paired device asked for something its permissions do not allow (0x{mask:08x}).");
		Some(xml_error(403, "Permission denied"))
	}

	fn verify_paired_client(&self, peer_cert_fingerprint: &Option<String>) -> Option<Response<Full<Bytes>>> {
		match peer_cert_fingerprint {
			Some(fingerprint) => match self.client_manager.is_cert_paired(fingerprint) {
				Ok(true) => {
					self.client_manager.record_seen(fingerprint);
					None
				},
				Ok(false) => {
					tracing::warn!("Client certificate not recognized (fingerprint: {fingerprint})");
					Some(unauthorized("Client certificate is not from a paired client."))
				},
				Err(()) => Some(bad_request("Failed to verify client certificate.".to_string())),
			},
			None => {
				tracing::warn!("No client certificate provided for protected endpoint.");
				Some(unauthorized("No client certificate provided."))
			},
		}
	}
}

/// Bind a TCP listener for the webserver. When the address is IPv6 we disable
/// `IPV6_V6ONLY` so the single socket also accepts IPv4-mapped connections. This
/// lets clients reach us over whichever family mDNS advertised (avahi publishes
/// both an A and AAAA record), avoiding the "online/offline" flip-flop that
/// happens when one family has no listener.
/// A refresh rate in hertz, such as `60` or `59.94`, in thousandths of a hertz. Digits after
/// the third decimal are ignored. `None` outside 1 to 1000 Hz.
fn parse_refresh_rate(value: &str) -> Option<u32> {
	let (whole, fraction) = value.trim().split_once('.').unwrap_or((value.trim(), ""));
	if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) || !fraction.bytes().all(|b| b.is_ascii_digit()) {
		return None;
	}
	let whole: u32 = whole.parse().ok().filter(|hz| *hz <= 1000)?;
	let mut thousandths = 0;
	for (i, digit) in fraction.bytes().take(3).enumerate() {
		thousandths += u32::from(digit - b'0') * 10u32.pow(2 - i as u32);
	}
	Some(whole * 1000 + thousandths).filter(|millihz| (1000..=1_000_000).contains(millihz))
}

fn bind_listener(address: SocketAddr) -> std::io::Result<TcpListener> {
	let socket = Socket::new(Domain::for_address(address), Type::STREAM, Some(Protocol::TCP))?;
	if address.is_ipv6() {
		socket.set_only_v6(false)?;
	}
	socket.set_reuse_address(true)?;
	socket.bind(&address.into())?;
	socket.listen(1024)?;
	socket.set_nonblocking(true)?;
	TcpListener::from_std(socket.into())
}

/// Collapse an IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) back to plain IPv4.
/// Connections arriving over IPv4 on a dual-stack socket report such an address;
/// normalizing keeps MAC lookups and session URLs using the real IPv4 address.
/// The address a request came from, in the request's extensions.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PeerAddress(pub SocketAddr);

fn unmap_v4_mapped(addr: SocketAddr) -> SocketAddr {
	match addr.ip() {
		IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
			Some(v4) => SocketAddr::new(IpAddr::V4(v4), addr.port()),
			None => addr,
		},
		IpAddr::V4(_) => addr,
	}
}

/// A bandwidth probe's answer.
fn probe_response(probe: bandwidth_probe::Probe) -> Response<ServedBody> {
	let mut response = Response::new(http_body_util::Either::Right(http_body_util::Either::Left(
		http_body_util::Either::Left(probe),
	)));
	let headers = response.headers_mut();
	headers.insert(
		header::CONTENT_TYPE,
		HeaderValue::from_static("application/octet-stream"),
	);
	headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
	response
}

/// The answer to a `/resume`: where the client's RTSP handshake goes.
/// The answer of a resume, or with `launched` of a launch that joined the running game.
/// The code and the text of a launch warning: the running game keeps its Steam account.
const STEAM_ACCOUNT_KEPT: (&str, &str) = (
	"steam_account_kept",
	"This game runs with the Steam account it started with, not with the one for this device.",
);

/// `warning`: what the client shows once the stream runs, as a code and a text.
fn resume_response(
	local_address: Option<SocketAddr>,
	rtsp_port: u16,
	launched: bool,
	warning: Option<(&str, &str)>,
) -> Response<Full<Bytes>> {
	let mut response = "<root status_code=\"200\">".to_string();
	if launched {
		response += "<gamesession>1</gamesession>";
	}
	if let Some(addr) = local_address {
		response += &format!(
			"<sessionUrl0>rtsp://{}:{}</sessionUrl0>",
			rtsp_host(addr.ip()),
			rtsp_port
		);
	}
	if !launched {
		response += "<resume>1</resume>";
	}
	if let Some((code, message)) = warning {
		response += &format!("<clientWarning>{code}</clientWarning>");
		response += &format!("<clientWarningMessage>{message}</clientWarningMessage>");
	}
	response += "</root>";

	let mut response = Response::new(Full::new(Bytes::from(response)));
	response
		.headers_mut()
		.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
	response
}

/// Format an IP address for use as the host part of an RTSP URL. IPv6 addresses
/// must be wrapped in brackets (`rtsp://[::1]:48010`) to be a valid URL.
fn rtsp_host(ip: IpAddr) -> String {
	match ip {
		IpAddr::V4(v4) => v4.to_string(),
		IpAddr::V6(v6) => format!("[{v6}]"),
	}
}

/// The addresses a device on the network reaches this computer at: IPv4 first, without loopback
/// and link-local addresses.
fn pairing_addresses() -> Vec<std::net::IpAddr> {
	let mut addresses: Vec<std::net::IpAddr> = if_addrs::get_if_addrs()
		.map(|interfaces| interfaces.iter().map(|interface| interface.ip()).collect())
		.unwrap_or_default();
	addresses.retain(|ip| match ip {
		std::net::IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local(),
		std::net::IpAddr::V6(v6) => !v6.is_loopback() && !v6.is_unicast_link_local(),
	});
	addresses.sort_by_key(|ip| ip.is_ipv6());
	addresses.dedup();
	addresses
}

/// The clip whose file a native route asks for (`dvr/clips/{id}/content`).
fn clip_content(route: &str) -> Option<&str> {
	route.strip_prefix("dvr/clips/")?.strip_suffix("/content")
}

fn xml_response(body: String) -> Response<Full<Bytes>> {
	let mut response = Response::new(Full::new(Bytes::from(body)));
	response
		.headers_mut()
		.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
	response
}

fn bad_request(message: String) -> Response<Full<Bytes>> {
	Response::builder()
		.status(StatusCode::BAD_REQUEST)
		.body(Full::new(Bytes::from(message)))
		.unwrap()
}

fn text_response(status: StatusCode, message: &'static str) -> Response<Full<Bytes>> {
	Response::builder()
		.status(status)
		.body(Full::new(Bytes::from(message)))
		.unwrap()
}

/// Asks a client to confirm that the running app closes. Nightjar knows the question by its exact
/// words, which are Rubylight's.
const REPLACE_PROMPT: &str =
	"An app is already running. Launch this app again within 60 seconds to confirm that you want to close it.";

fn xml_error(status_code: u16, message: &str) -> Response<Full<Bytes>> {
	// Always return HTTP 200 so that Moonlight (Qt) reads the response body.
	// Qt treats HTTP 4xx/5xx as network errors and never reads the body,
	// so the XML error would be invisible to the client.
	// The actual status code is embedded in the XML body for Moonlight to parse.
	let body = format!(
		"<root status_code=\"{status_code}\" status_message=\"{}\"></root>",
		escape_xml(message)
	);
	match Response::builder()
		.status(StatusCode::OK)
		.body(Full::new(Bytes::from(body)))
	{
		Ok(mut response) => {
			response
				.headers_mut()
				.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"));
			response
		},
		Err(e) => {
			tracing::error!("Failed to build error response: {e}");
			bad_request("Failed to build error response.".to_string())
		},
	}
}

/// The `AssetType` of an app's box art, as every client asks for it.
const ASSET_COVER: u32 = 2;
/// The `AssetType` of a game's wide picture. Only the native library names it.
const ASSET_HERO: u32 = 3;

const BOXART_WIDTH: u32 = 600;
const BOXART_HEIGHT: u32 = 801;

fn fit_to_boxart(asset: image::DynamicImage) -> image::DynamicImage {
	let (w, h) = (asset.width(), asset.height());

	// Already the right aspect ratio (within a small tolerance), return as-is.
	let target_ratio = BOXART_WIDTH as f64 / BOXART_HEIGHT as f64;
	let image_ratio = w as f64 / h as f64;
	if (image_ratio - target_ratio).abs() < 0.01 {
		return asset;
	}

	// Scale the image to fit within the box art dimensions while preserving aspect ratio.
	let scale = f64::min(BOXART_WIDTH as f64 / w as f64, BOXART_HEIGHT as f64 / h as f64);
	let new_w = (w as f64 * scale).round() as u32;
	let new_h = (h as f64 * scale).round() as u32;
	let resized = asset.resize_exact(new_w, new_h, FilterType::Lanczos3);

	// Center the resized image on a transparent canvas.
	let mut canvas = image::RgbaImage::new(BOXART_WIDTH, BOXART_HEIGHT);
	let offset_x = (BOXART_WIDTH - new_w) / 2;
	let offset_y = (BOXART_HEIGHT - new_h) / 2;
	image::imageops::overlay(&mut canvas, &resized.to_rgba8(), offset_x as i64, offset_y as i64);

	image::DynamicImage::ImageRgba8(canvas)
}

fn unauthorized(message: &str) -> Response<Full<Bytes>> {
	Response::builder()
		.status(StatusCode::UNAUTHORIZED)
		.body(Full::new(Bytes::from(message.to_string())))
		.unwrap()
}

fn not_found() -> Response<Full<Bytes>> {
	Response::builder()
		.status(StatusCode::NOT_FOUND)
		.body(Full::new(Bytes::from("NOT FOUND")))
		.unwrap()
}

fn get_mac_address(address: IpAddr) -> Result<Option<String>, ()> {
	let interfaces = network_interface::NetworkInterface::show()
		.map_err(|e| tracing::warn!("Failed to retrieve network interfaces: {e}"))?;

	for interface in interfaces {
		for interface_address in interface.addr {
			if interface_address.ip() == address {
				tracing::debug!(
					"Found MAC address for address {:?}: {:?}",
					address,
					interface.mac_addr.as_ref().unwrap_or(&"None".to_string())
				);
				return Ok(interface.mac_addr);
			}
		}
	}

	tracing::warn!("No interface found matching address {:?}", address);
	Ok(None)
}

fn escape_xml(input: impl AsRef<str>) -> String {
	input
		.as_ref()
		.replace("&", "&amp;")
		.replace("<", "&lt;")
		.replace(">", "&gt;")
		.replace("\"", "&quot;")
		.replace("'", "&apos;")
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn refresh_rates_parse_to_millihertz() {
		assert_eq!(parse_refresh_rate("60"), Some(60_000));
		assert_eq!(parse_refresh_rate("59.94"), Some(59_940));
		assert_eq!(parse_refresh_rate("119.880"), Some(119_880));
		assert_eq!(parse_refresh_rate("23.9761"), Some(23_976));
		assert_eq!(parse_refresh_rate("0"), None);
		assert_eq!(parse_refresh_rate("1001"), None);
		assert_eq!(parse_refresh_rate("-60"), None);
		assert_eq!(parse_refresh_rate("60."), Some(60_000));
		assert_eq!(parse_refresh_rate(".5"), None);
		assert_eq!(parse_refresh_rate("6O"), None);
	}
}
