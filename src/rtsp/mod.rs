use std::net::{IpAddr, SocketAddr};

use async_shutdown::ShutdownManager;
use rtsp_types::Method;
use rtsp_types::headers;
use rtsp_types::headers::Transport;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;

mod announce;

use crate::ShutdownReason;
use crate::extensions::LaunchExtensions;
use crate::gpu::GpuContext;
use crate::network_link::NetworkLink;
use crate::session::manager::{SessionManager, StreamContextError};
use crate::session::stream::audio::ALL_AUDIO_CONFIGS;
use crate::session::stream::audio::AudioChannels;
use crate::session::stream::audio::AudioStreamConfig;
use crate::session::stream::audio::SurroundParams;
use crate::session::stream::audio::microphone_stream;
use crate::session::stream::audio::{OPUS_HIGH_SURROUND714, OPUS_SURROUND714};
use crate::session::stream::client_ids::ClientIds;
use crate::session::stream::control::ControlStreamConfig;
use crate::session::stream::video::VideoDynamicRange;
use crate::session::stream::video::VideoFormat;
use crate::session::stream::video::VideoStreamConfig;
use crate::session::stream::video::VideoStreamContext;
pub(crate) use announce::MAX_REFERENCES;
use announce::{Announce, Refusal};

/// The SETUP answer's header with the payload of the client's video or audio PINGs.
const PING_PAYLOAD_HEADER: &str = "X-SS-Ping-Payload";
/// The SETUP answer's header with the data of the client's ENet connect.
const CONNECT_DATA_HEADER: &str = "X-SS-Connect-Data";

/// Upper bound for one RTSP request (headers and SDP payload), including partial reads.
const MAX_RTSP_REQUEST_BYTES: usize = 64 * 1024;
/// Absolute deadline for receiving one RTSP request, including all partial reads.
const RTSP_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// The PyroWave bitstream revision both sides use (`a=x-ss-pyrowave.bitstream`): the upstream
/// bitstream v1 that pixelforge writes.
const PYROWAVE_BITSTREAM: &str = "186f0393";

/// Replace every occurrence of `from` in `haystack` with `to`.
fn replace_bytes(haystack: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
	let mut result = Vec::with_capacity(haystack.len());
	let mut rest = haystack;
	while let Some(position) = rest.windows(from.len()).position(|window| window == from) {
		result.extend_from_slice(&rest[..position]);
		result.extend_from_slice(to);
		rest = &rest[position + from.len()..];
	}
	result.extend_from_slice(rest);
	result
}

async fn read_rtsp_chunk<R: tokio::io::AsyncRead + Unpin>(
	reader: &mut R,
	buffer: &mut [u8],
	deadline: tokio::time::Instant,
) -> std::io::Result<usize> {
	tokio::time::timeout_at(deadline, reader.read(buffer))
		.await
		.map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "RTSP request deadline exceeded"))?
}

#[repr(u8)]
enum ServerCapabilities {
	PenTouchEvents = 0x01,
	ControllerTouchEvents = 0x02,
}

#[repr(u8)]
enum EncryptionFlags {
	ControlV2 = 0x01,
	Video = 0x02,
	Audio = 0x04,
	Microphone = 0x08,
}

#[derive(Clone)]
pub struct RtspServer {
	address: String,
	rtsp_port: u16,
	video_config: VideoStreamConfig,
	audio_config: AudioStreamConfig,
	control_config: ControlStreamConfig,
	session_manager: SessionManager,
	/// The codecs the GPU can encode, as in `ServerCodecModeSupport`.
	supported_codecs: u32,
	gpu: GpuContext,
}

impl RtspServer {
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		address: String,
		rtsp_port: u16,
		video_config: VideoStreamConfig,
		audio_config: AudioStreamConfig,
		control_config: ControlStreamConfig,
		session_manager: SessionManager,
		supported_codecs: u32,
		gpu: GpuContext,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Self {
		let server = Self {
			address,
			rtsp_port,
			video_config: video_config.clone(),
			audio_config: audio_config.clone(),
			control_config: control_config.clone(),
			session_manager,
			supported_codecs,
			gpu,
		};

		tokio::spawn({
			let server = server.clone();
			async move {
				let _ = shutdown
					.wrap_cancel(shutdown.wrap_trigger_shutdown(ShutdownReason::RtspShutdown, {
						let server = server.clone();
						async move {
							let ip = server
								.address
								.parse::<IpAddr>()
								.map_err(|e| tracing::error!("Failed to parse address '{}': {}", server.address, e))?;
							let socket_addr = SocketAddr::new(ip, server.rtsp_port);
							let listener = TcpListener::bind(socket_addr)
								.await
								.map_err(|e| tracing::error!("Failed to bind to address {}: {}", socket_addr, e))?;

							tracing::debug!("RTSP server listening on {}", socket_addr);

							loop {
								let (connection, address) = listener
									.accept()
									.await
									.map_err(|e| tracing::error!("Failed to accept connection: {}", e))?;
								tracing::trace!("Accepted connection from {}", address);

								tokio::spawn({
									let server = server.clone();
									async move {
										let _ = server.handle_connection(connection, address).await;
									}
								});
							}

							// Is there another way to define the return type of this function?
							#[allow(unreachable_code)]
							Ok::<(), ()>(())
						}
					}))
					.await;

				tracing::debug!("RTSP server shutting down.");
			}
		});

		server
	}

	fn capabilities(&self) -> u8 {
		ServerCapabilities::PenTouchEvents as u8 | ServerCapabilities::ControllerTouchEvents as u8
	}

	fn encryption_flags_supported(&self) -> u8 {
		let mut flags = EncryptionFlags::ControlV2 as u8 | EncryptionFlags::Audio as u8;
		// Microphone packets are always encrypted.
		if self.audio_config.microphone {
			flags |= EncryptionFlags::Microphone as u8;
		}
		if self.video_config.encrypt {
			flags |= EncryptionFlags::Video as u8;
		}
		flags
	}

	/// The SDP of the DESCRIBE answer, with the extensions of a session launched with `extensions`.
	fn description(
		&self,
		extensions: &LaunchExtensions,
		surround_params: Option<SurroundParams>,
		stream_dvr: bool,
		usb: bool,
	) -> String {
		// This is a very simple SDP description, the minimal that Moonlight requires.
		// TODO: Fill this based on server settings.
		// TODO: Use:
		//       "a=x-ss-general.featureFlags: <FEATURE FLAGS>"
		//       "x-nv-video[0].refPicInvalidation=1"
		//       "a=rtpmap:98 AV1/90000" (For AV1 support)
		//       "a=fmtp:97 surround-params=<SURROUND PARAMS>"
		//       "<AUDIO STREAM MAPPING>"
		let mut result = String::new();

		result.push_str(&format!("a=x-ss-general.featureFlags:{}\n", self.capabilities()));
		result.push_str(&format!(
			"a=x-ss-general.encryptionSupported:{}\n",
			self.encryption_flags_supported()
		));
		// Pen packets may carry the barrel roll (0x5500000B).
		result.push_str("a=x-ss-general.penBarrelRoll:1\n");
		result.push_str("sprop-parameter-sets=AAAAAU\n");
		result.push_str("a=x-nv-video[0].refPicInvalidation:1\n");
		result.push_str("a=rtpmap:98 AV1/90000\n");
		// PyroWave for native clients that decode it; the serverinfo codecs say whether this GPU
		// runs it.
		result.push_str("a=rtpmap:99 PYROWAVE/90000\n");
		result.push_str(&format!("a=x-ss-pyrowave.bitstream:{PYROWAVE_BITSTREAM}\n"));
		result.push_str("a=fmtp:96 packetization-mode=1\n");
		// Frames can carry their capture time, for a client that shows the latency.
		result.push_str("a=x-ss-video.captureTiming:1\n");

		result.push_str(&surround_param_lines(surround_params));

		// 7.1.4, which the digit form cannot carry: Nightjar's attributes, then the comma form of
		// `surround-params` that other 7.1.4 clients read. Stock clients look for `6` or `8` only.
		result.push_str(&format!("a=x-rl-audio.layout714:{}\n", OPUS_SURROUND714.comma_params()));
		result.push_str(&format!(
			"a=x-rl-audio.layout714Hq:{}\n",
			OPUS_HIGH_SURROUND714.comma_params()
		));
		for config in [OPUS_SURROUND714, OPUS_HIGH_SURROUND714] {
			result.push_str(&format!("a=fmtp:97 surround-params={}\n", config.comma_params()));
		}

		if self.audio_config.microphone {
			result.push_str(&microphone_stream::describe_lines(self.audio_config.microphone_port));
		}

		result.push_str(&crate::extensions::describe_lines(
			extensions,
			&crate::extensions::HostOffers {
				adaptive_bitrate: self.video_config.adaptive_bitrate,
				quick_suspend: self.control_config.quick_suspend,
				stream_dvr,
				usb,
				dynamic_hdr: self.video_config.dynamic_hdr,
				packed444_modes: crate::extensions::packed444_modes(self.supported_codecs),
			},
		));

		result
	}

	fn handle_options_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
	) -> rtsp_types::Response<Vec<u8>> {
		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.header(headers::PUBLIC, "OPTIONS DESCRIBE SETUP PLAY")
			.build(Vec::new())
	}

	/// Answer a SETUP. `ids` are the stream IDs of the client that launched or resumed last: the
	/// client puts them in its PINGs and its connect, so its streams are told apart from others.
	fn handle_setup_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
		ids: Option<ClientIds>,
	) -> rtsp_types::Response<Vec<u8>> {
		let transports = match request.typed_header::<rtsp_types::headers::Transports>() {
			Ok(transports) => transports,
			Err(e) => {
				tracing::warn!("Failed to parse transport information from SETUP request: {e}");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let transports = match transports {
			Some(transports) => transports,
			None => {
				tracing::warn!("No transport information in SETUP request.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};

		if let Some(transport) = (*transports).first() {
			match transport {
				Transport::Other(_transport) => {
					let request_uri = match request.request_uri() {
						Some(query) => query,
						None => {
							tracing::warn!("No request URI in SETUP request.");
							return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
						},
					};
					let query = match request_uri.query_pairs().next() {
						Some(query) => query,
						None => {
							tracing::warn!("No query in request URI in SETUP request.");
							return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
						},
					};
					if query.0 != "streamid" {
						tracing::warn!("Expected only one query parameter with 'streamid', but didn't find it.");
						return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
					}

					// Example query: streamid=control/13/0
					let (stream_id, port) = match query.1.split('/').next() {
						Some("video") => ("video", self.video_config.port),
						Some("audio") => ("audio", self.audio_config.port),
						Some("control") => ("control", self.control_config.port),
						Some("mic") if self.audio_config.microphone => {
							tracing::debug!(
								"Responding with server_port={} for stream 'mic'.",
								self.audio_config.microphone_port
							);
							return rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
								.header(headers::CSEQ, cseq.to_string())
								.header(headers::SESSION, "MoonshineSession;timeout = 90".to_string())
								.header(
									headers::TRANSPORT,
									format!("server_port={}", self.audio_config.microphone_port),
								)
								.header(
									rtsp_types::HeaderName::from_static_str(microphone_stream::FRAMING_HEADER)
										.expect("a valid header name"),
									"1".to_string(),
								)
								.build(Vec::new());
						},
						Some(stream) => {
							tracing::warn!("Unknown stream '{stream}'");
							return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
						},
						None => {
							tracing::warn!("Unexpected query format for query '{}'", query.1);
							return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
						},
					};

					tracing::debug!("Responding with server_port={port} for stream '{stream_id}'.");

					let mut response = rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
						.header(headers::CSEQ, cseq.to_string())
						.header(headers::SESSION, "MoonshineSession;timeout = 90".to_string())
						.header(headers::TRANSPORT, format!("server_port={port}"));
					if let Some(ids) = ids {
						let (name, value) = match stream_id {
							"video" => (PING_PAYLOAD_HEADER, ids.video_ping_header()),
							"audio" => (PING_PAYLOAD_HEADER, ids.audio_ping_header()),
							_ => (CONNECT_DATA_HEADER, ids.connect_data.to_string()),
						};
						response = response.header(
							rtsp_types::HeaderName::from_static_str(name).expect("a valid header name"),
							value,
						);
					}
					return response.build(Vec::new());
				},
				t => {
					tracing::warn!("Received request for unsupported transport: {:?}", t);
					return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
				},
			}
		}

		tracing::warn!("No transports found in SETUP request.");
		rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest)
	}

	async fn handle_describe_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
		link: NetworkLink,
	) -> rtsp_types::Response<Vec<u8>> {
		let context = self.session_manager.get_session_context().await.ok().flatten();
		let surround_params = context.as_ref().and_then(|context| context.surround_params);
		let extensions = context.map(|context| context.extensions).unwrap_or_default();
		let stream_dvr = match self.session_manager.dvr().await {
			Some(dvr) => dvr.config().enabled,
			None => false,
		};
		let usb = self.session_manager.usb().await.is_some();
		let mut description = self.description(&extensions, surround_params, stream_dvr, usb);
		// Larger packets, for a client whose own link and path carry them too.
		if let Some(size) = link.jumbo_packet(self.video_config.max_packet_size) {
			description.push_str(&format!("a=x-rl-max-packet-size:{size}\n"));
		}
		tracing::debug!("SDP session data: \n{}", description.trim());
		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.build(description.into_bytes())
	}

	async fn handle_announce_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
		link: NetworkLink,
	) -> rtsp_types::Response<Vec<u8>> {
		let sdp_session = match sdp_types::Session::parse(request.body()) {
			Ok(sdp_session) => sdp_session,
			Err(e) => {
				tracing::warn!("Failed to parse ANNOUNCE request as SDP session: {e}");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};

		tracing::trace!("Received SDP session from ANNOUNCE request: {sdp_session:#?}");

		let launch = self.session_manager.get_session_context().await.ok().flatten();
		let streams = Announce::parse(&sdp_session)
			.and_then(|announce| announce.negotiate(&self.video_config, link, launch.as_ref()));
		let streams = match streams {
			Ok(streams) if self.packed_444_fits(&streams.video).await => streams,
			Ok(_) => {
				return refusal_response(
					cseq,
					request.version(),
					"packed 4:4:4 is too large for this GPU at this resolution",
				);
			},
			Err(Refusal::Reason(reason)) => return refusal_response(cseq, request.version(), reason),
			Err(Refusal::Invalid) => {
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};

		let result = self
			.session_manager
			.announce_streams(streams.video, streams.audio, streams.ciphers)
			.await;
		announce_response(cseq, request.version(), result)
	}

	/// Whether the GPU encodes the picture, when it is packed 4:4:4: that is twice as high, which can
	/// be over the GPU's limit.
	async fn packed_444_fits(&self, video: &VideoStreamContext) -> bool {
		if !video.packed_444 {
			return true;
		}
		let gpu = self.gpu.clone();
		let (format, width, height) = (video.video_format, video.width, video.height);
		let ten_bit = video.dynamic_range == VideoDynamicRange::Hdr;
		let fits = tokio::task::spawn_blocking(move || packed_444_fits(&gpu, format, ten_bit, width, height)).await;
		let fits = matches!(fits, Ok(true));
		if !fits {
			tracing::warn!("Refusing packed 4:4:4 at {width}x{height}: the GPU cannot encode a picture that high.");
		}
		fits
	}

	async fn handle_play_request(
		&self,
		request: &rtsp_types::Request<Vec<u8>>,
		cseq: i32,
	) -> rtsp_types::Response<Vec<u8>> {
		if self.session_manager.start_session().await.is_err() {
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::InternalServerError);
		}

		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.build(Vec::new())
	}

	async fn handle_connection(&self, mut connection: TcpStream, address: SocketAddr) -> Result<(), ()> {
		// Gate RTSP access: only process requests when a session has been initialized
		// via the authenticated /launch or /resume endpoint (H-3 mitigation).
		match self.session_manager.get_session_context().await {
			Ok(Some(_)) => {},
			_ => {
				tracing::warn!("Rejected RTSP connection from {}: no active session", address);
				return Ok(());
			},
		}

		let mut message_buffer = Vec::new();
		let deadline = tokio::time::Instant::now() + RTSP_REQUEST_TIMEOUT;

		let message = loop {
			let mut buffer = [0u8; 2048];
			let bytes_read = read_rtsp_chunk(&mut connection, &mut buffer, deadline)
				.await
				.map_err(|e| tracing::warn!("Failed to read from connection '{}': {}", address, e))?;
			if bytes_read == 0 {
				tracing::warn!("Received empty RTSP request.");
				return Ok(());
			}
			if message_buffer.len() + bytes_read > MAX_RTSP_REQUEST_BYTES {
				tracing::warn!("Rejected RTSP request exceeding {MAX_RTSP_REQUEST_BYTES} bytes from {address}");
				return Err(());
			}
			message_buffer.extend_from_slice(&buffer[..bytes_read]);

			// Hacky workaround to fix rtsp_types parsing SETUP/PLAY requests from Moonlight.
			let message_buffer = replace_bytes(&message_buffer, b"streamid", b"rtsp://localhost?streamid");
			let message_buffer = replace_bytes(&message_buffer, b"PLAY /", b"PLAY rtsp://localhost/");

			tracing::trace!("Request: {}", String::from_utf8_lossy(&message_buffer));
			let result = rtsp_types::Message::parse(&message_buffer);

			break match result {
				Ok((message, _consumed)) => message,
				Err(rtsp_types::ParseError::Incomplete(_)) => {
					tracing::debug!("Incomplete RTSP message received, waiting for more data.");
					continue;
				},
				Err(e) => {
					tracing::warn!("Failed to parse request as RTSP message: {}", e);
					return Err(());
				},
			};
		};

		// tracing::trace!("Consumed {} bytes into RTSP request: {:#?}", consumed, message);

		let response = match message {
			rtsp_types::Message::Request(ref request) => {
				tracing::debug!("Received RTSP {:?} request", request.method());

				let cseq: i32 = request
					.header(&headers::CSEQ)
					.ok_or_else(|| tracing::warn!("RTSP request has no CSeq header"))?
					.as_str()
					.parse()
					.map_err(|e| tracing::warn!("Failed to parse CSeq header: {}", e))?;

				let link = connection
					.local_addr()
					.map_or_else(|_| NetworkLink::default(), |local| NetworkLink::of(local.ip()));
				match request.method() {
					Method::Announce => self.handle_announce_request(request, cseq, link).await,
					Method::Describe => self.handle_describe_request(request, cseq, link).await,
					Method::Options => self.handle_options_request(request, cseq),
					Method::Setup => {
						let ids = self.session_manager.client_ids().await;
						self.handle_setup_request(request, cseq, ids)
					},
					Method::Play => self.handle_play_request(request, cseq).await,
					method => {
						tracing::warn!("Received request with unsupported method {:?}", method);
						rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest)
					},
				}
			},
			_ => {
				tracing::warn!("Unknown RTSP message type received");
				rtsp_response(0, rtsp_types::Version::V2_0, rtsp_types::StatusCode::BadRequest)
			},
		};

		tracing::debug!("Sending RTSP response");
		tracing::trace!("{:#?}", response);

		let mut buffer = Vec::new();
		response
			.write(&mut buffer)
			.map_err(|e| tracing::warn!("Failed to serialize RTSP response: {}", e))?;

		connection
			.write_all(&buffer)
			.await
			.map_err(|e| tracing::warn!("Failed to send RTSP response: {}", e))?;

		// For some reason, Moonlight expects a connection per request, so we close the connection here.
		connection
			.shutdown()
			.await
			.map_err(|e| tracing::warn!("Failed to shutdown the connection: {e}"))?;

		Ok(())
	}
}

/// The Opus layouts of the DESCRIBE answer. The client's own `surround_params` replace the layout with
/// the same channels.
fn surround_param_lines(surround_params: Option<SurroundParams>) -> String {
	let mut result = String::new();

	// Emit surround-params for each Opus configuration.
	// Moonlight selects the appropriate config at ANNOUNCE based on channel count and quality.
	// Values are packed as single digits with no separators, matching moonlight-common-c's
	// parseOpusConfigFromParamString() which reads one digit character at a time.
	for (i, config) in ALL_AUDIO_CONFIGS.iter().enumerate() {
		let (streams, coupled_streams, mut mapping) = match surround_params {
			Some(sp) if sp.channels == config.channels => (sp.streams, sp.coupled_streams, sp.mapping),
			_ => (config.streams, config.coupled_streams, config.mapping),
		};

		// GFE advertises an incorrect mapping for normal quality surround configurations,
		// rotating LFE (index 3) to the end. Moonlight undoes this rotation after parsing.
		// We must apply the same rotation for normal quality 5.1 and 7.1 configs.
		let is_normal_surround = i == 2 || i == 4; // SURROUND51 or SURROUND71
		if is_normal_surround && config.channels >= AudioChannels::Surround51 {
			mapping[3..config.channels as usize].rotate_left(1);
		}

		let mut params = format!("{}{}{}", config.channels as usize, streams, coupled_streams);
		for &m in mapping.iter().take(config.channels as usize) {
			params.push_str(&format!("{m}"));
		}
		result.push_str(&format!("a=fmtp:97 surround-params={params}\n"));
	}

	result
}

fn announce_response(
	cseq: i32,
	version: rtsp_types::Version,
	result: Result<(), StreamContextError>,
) -> rtsp_types::Response<Vec<u8>> {
	match result {
		Ok(()) => rtsp_response(cseq, version, rtsp_types::StatusCode::Ok),
		Err(StreamContextError::ResumeMismatch(mismatch)) => {
			let reason = format!("The running stream differs: {mismatch}. Stop the session first.");
			refusal_response(cseq, version, &reason)
		},
		Err(StreamContextError::Rejected) => rtsp_response(cseq, version, rtsp_types::StatusCode::InternalServerError),
	}
}

fn rtsp_response(
	cseq: i32,
	version: rtsp_types::Version,
	status: rtsp_types::StatusCode,
) -> rtsp_types::Response<Vec<u8>> {
	rtsp_types::Response::builder(version, status)
		.header(headers::CSEQ, cseq.to_string())
		.build(Vec::new())
}

/// A refusal with a reason, so that the client can tell the player.
fn refusal_response(cseq: i32, version: rtsp_types::Version, reason: &str) -> rtsp_types::Response<Vec<u8>> {
	rtsp_types::Response::builder(version, rtsp_types::StatusCode::BadRequest)
		.reason_phrase(reason)
		.header(headers::CSEQ, cseq.to_string())
		.build(Vec::new())
}

/// Whether the GPU encodes a picture of `width` x `height` as packed 4:4:4.
fn packed_444_fits(gpu: &GpuContext, format: VideoFormat, ten_bit: bool, width: u32, height: u32) -> bool {
	let codec = match format {
		VideoFormat::Hevc => pixelforge::Codec::H265,
		VideoFormat::Av1 => pixelforge::Codec::AV1,
		_ => return false,
	};
	let depth = if ten_bit {
		pixelforge::BitDepth::Ten
	} else {
		pixelforge::BitDepth::Eight
	};
	let (width, height) = pixelforge::packed_yuv444_size(width, height);
	match gpu.video_context() {
		Ok(context) => context.supports_encode_size(codec, pixelforge::ChromaFormat::Yuv420, depth, width, height),
		Err(e) => {
			tracing::warn!("Failed to ask the GPU for its size limit: {e}");
			false
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn resume_mismatch_explains_why_announce_was_refused() {
		let mismatch = "codec Hevc (asked: H264), dynamic range Hdr (asked: Sdr)";
		let error = StreamContextError::ResumeMismatch(mismatch.into());
		let response = announce_response(7, rtsp_types::Version::V1_0, Err(error));
		assert_eq!(response.status(), rtsp_types::StatusCode::BadRequest);
		assert_eq!(response.header(&headers::CSEQ).unwrap().as_str(), "7");
		assert!(response.reason_phrase().contains(mismatch));
		assert!(response.reason_phrase().contains("Stop the session first"));
	}

	#[tokio::test]
	async fn partial_reads_do_not_reset_request_deadline() {
		let (mut reader, mut writer) = tokio::io::duplex(16);
		writer.write_all(b"RT").await.unwrap();
		let mut buffer = [0u8; 16];
		let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(100);

		assert_eq!(read_rtsp_chunk(&mut reader, &mut buffer, deadline).await.unwrap(), 2);
		let error = read_rtsp_chunk(&mut reader, &mut buffer, deadline).await.unwrap_err();
		assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
	}

	#[test]
	fn describe_advertises_negotiated_51_surround_params_for_moonlight() {
		// Default (no surroundParams): emits standard normal (rotated) and high-quality (6 uncoupled).
		let default_sdp = surround_param_lines(None);
		let default_51: Vec<&str> = default_sdp
			.lines()
			.filter_map(|line| line.strip_prefix("a=fmtp:97 surround-params="))
			.filter(|val| val.starts_with('6'))
			.collect();
		assert_eq!(default_51, vec!["642014235", "660012345"]);

		// With webOS surroundParams=642014523:
		// 1st 6-ch entry (normal quality) is GFE-rotated so moonlight-common-c un-rotates to [0,1,4,5,2,3].
		// 2nd 6-ch entry (high quality) is unrotated so moonlight-common-c parses [0,1,4,5,2,3] directly.
		let sp = SurroundParams::parse("642014523").unwrap();
		let sdp = surround_param_lines(Some(sp));
		let negotiated_51: Vec<&str> = sdp
			.lines()
			.filter_map(|line| line.strip_prefix("a=fmtp:97 surround-params="))
			.filter(|val| val.starts_with('6'))
			.collect();
		assert_eq!(negotiated_51, vec!["642014235", "642014523"]);

		// Simulate moonlight-common-c parseOpusConfigurations() on the 2nd (high-quality) entry:
		let hq_bytes = negotiated_51[1].as_bytes();
		let hq_channels = hq_bytes[0] - b'0';
		let hq_streams = hq_bytes[1] - b'0';
		let hq_coupled = hq_bytes[2] - b'0';
		let hq_mapping: Vec<u8> = hq_bytes[3..].iter().map(|b| b - b'0').collect();
		assert_eq!(hq_channels, 6);
		assert_eq!(hq_streams, 4);
		assert_eq!(hq_coupled, 2);
		assert_eq!(hq_mapping, vec![0, 1, 4, 5, 2, 3]);
	}
}
