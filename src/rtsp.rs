use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;

use async_shutdown::ShutdownManager;
use rtsp_types::Method;
use rtsp_types::headers;
use rtsp_types::headers::Transport;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;

use crate::ShutdownReason;
use crate::extensions::{HdrFormat, LaunchExtensions, hdr_format as hdr_format_of};
use crate::gpu::GpuContext;
use crate::network_link::{self, NetworkLink};
use crate::session::manager::SessionManager;
use crate::session::stream::audio::ALL_AUDIO_CONFIGS;
use crate::session::stream::audio::AudioChannels;
use crate::session::stream::audio::AudioConfig;
use crate::session::stream::audio::AudioStreamConfig;
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::audio::SurroundParams;
use crate::session::stream::audio::microphone_stream;
use crate::session::stream::audio::pcm;
use crate::session::stream::audio::{OPUS_HIGH_SURROUND714, OPUS_SURROUND714};
use crate::session::stream::cipher::{self, Cipher, SessionCiphers};
use crate::session::stream::client_ids::ClientIds;
use crate::session::stream::control::ControlStreamConfig;
use crate::session::stream::video::VideoChromaSampling;
use crate::session::stream::video::VideoDynamicRange;
use crate::session::stream::video::VideoFormat;
use crate::session::stream::video::VideoStreamConfig;
use crate::session::stream::video::VideoStreamContext;
use crate::session::stream::video::pacing;
use crate::session::stream::video::video_bitrate_within;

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

fn video_bitrate_bps(kbps: usize) -> Option<usize> {
	kbps.checked_mul(1_000).filter(|bps| u32::try_from(*bps).is_ok())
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

		let width = match get_sdp_attribute(&sdp_session, "x-nv-video[0].clientViewportWd") {
			Ok(width) => width,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-video[0].clientViewportWd in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let height = match get_sdp_attribute(&sdp_session, "x-nv-video[0].clientViewportHt") {
			Ok(height) => height,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-video[0].clientViewportHt in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let fps = match get_sdp_attribute(&sdp_session, "x-nv-video[0].maxFPS") {
			Ok(fps) => fps,
			Err(()) => {
				tracing::warn!("Failed to parse xx-nv-video[0].maxFPS in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		if fps == 0 {
			tracing::warn!("Rejected zero client video frame rate");
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
		}
		let requested_packet_size: usize = match get_sdp_attribute(&sdp_session, "x-nv-video[0].packetSize") {
			Ok(packet_size) => packet_size,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-video[0].packetSize in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let packet_size = self.video_config.clamp_packet_size(requested_packet_size);
		if !VideoStreamConfig::valid_packet_size(packet_size) {
			tracing::warn!("Rejected invalid client video packet size: {packet_size}");
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
		}
		if packet_size != requested_packet_size {
			tracing::info!("Clamping client video packet size from {requested_packet_size} to {packet_size} bytes.");
		}
		let bitrate_kbps: usize = match get_sdp_attribute(&sdp_session, "x-ml-video.configuredBitrateKbps") {
			Ok(bitrate) => bitrate,
			Err(()) => {
				tracing::warn!("Failed to parse x-ml-video.configuredBitrateKbps in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		// The application's limits, whatever the client asks for.
		let limits = match self.session_manager.get_session_context().await {
			Ok(Some(context)) => context.application.stream_limits,
			_ => Default::default(),
		};
		let (fps, bitrate_kbps) = {
			let (limited_fps, limited_kbps) = (limits.fps(fps), limits.bitrate_kbps(bitrate_kbps));
			if (limited_fps, limited_kbps) != (fps, bitrate_kbps) {
				tracing::info!(
					"The application's limits hold the stream to {limited_fps} fps and {limited_kbps} kb/s (the client asked for {fps} fps and {bitrate_kbps} kb/s)."
				);
			}
			(limited_fps, limited_kbps)
		};
		let Some(bitrate) = video_bitrate_bps(bitrate_kbps) else {
			tracing::warn!("Client video bitrate {bitrate_kbps} kbps overflows bits per second");
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
		};
		let minimum_fec_packets = match get_sdp_attribute(&sdp_session, "x-nv-vqos[0].fec.minRequiredFecPackets") {
			Ok(minimum_fec_packets) => minimum_fec_packets,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-vqos[0].fec.minRequiredFecPackets in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let video_qos_type: String = match get_sdp_attribute(&sdp_session, "x-nv-vqos[0].qosTrafficType") {
			Ok(video_qos_type) => video_qos_type,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-vqos[0].qosTrafficType in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let video_format: u32 = match get_sdp_attribute(&sdp_session, "x-nv-vqos[0].bitStreamFormat") {
			Ok(video_format) => video_format,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-vqos[0].bitStreamFormat in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let video_format = match VideoFormat::try_from(video_format) {
			Ok(video_format) => video_format,
			Err(()) => {
				tracing::warn!("Invalid video format: {}", video_format);
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};

		let dynamic_range: u32 =
			get_optional_sdp_attribute(&sdp_session, "x-nv-video[0].dynamicRangeMode").unwrap_or_default();
		let dynamic_range = VideoDynamicRange::try_from(dynamic_range).unwrap_or_default();
		let dynamic_range = if limits.hdr {
			dynamic_range
		} else {
			VideoDynamicRange::default()
		};

		// The HDR format a Nightjar client picked from `x-rl-video.hdrFormats`.
		let hdr_format: u8 = get_optional_sdp_attribute(&sdp_session, "x-rl-video[0].hdrFormat").unwrap_or(0);
		let hdr_format = match hdr_format_of(hdr_format, video_format, self.video_config.dynamic_hdr) {
			_ if dynamic_range == VideoDynamicRange::Sdr => HdrFormat::default(),
			Some(format) => format,
			None => {
				tracing::warn!("Client asked for HDR format {hdr_format}, which is not offered; using PQ.");
				HdrFormat::default()
			},
		};

		// Record framing lets a PyroWave frame with lost packets still be shown.
		let pyrowave_features: u32 =
			get_optional_sdp_attribute(&sdp_session, "x-ss-video[0].pyrowaveFeatures").unwrap_or_default();
		let pyrowave_records = video_format == VideoFormat::PyroWave && pyrowave_features & 1 != 0;
		let capture_timing: u32 = get_optional_sdp_attribute(&sdp_session, "x-ml-video.captureTiming").unwrap_or(0);
		let capture_timing = capture_timing == 1;
		let fec_gf16: u32 = get_optional_sdp_attribute(&sdp_session, "x-rl-video[0].fecGf16").unwrap_or(0);
		let fec_gf16 = fec_gf16 == 1;
		if fec_gf16 {
			tracing::info!("Client asks for GF(2^16) video FEC.");
		}
		let mbps = |name| get_optional_sdp_attribute(&sdp_session, name).unwrap_or(0);
		let pace = pacing::pace(
			mbps("x-ss-video[0].pyrowaveLinkMbps"),
			match video_format {
				VideoFormat::PyroWave => mbps("x-ss-video[0].pyrowavePaceMbps"),
				_ => 0,
			},
			link.mbps,
			bitrate,
		);
		let wifi_keep_awake = crate::session::stream::video::keep_awake::interval(
			get_optional_sdp_attribute(&sdp_session, "x-rl-video[0].wifiKeepAwake").unwrap_or(0),
		);

		let chroma_sampling_type: u32 =
			get_optional_sdp_attribute(&sdp_session, "x-ss-video[0].chromaSamplingType").unwrap_or_default();
		let chroma_sampling_type = VideoChromaSampling::try_from(chroma_sampling_type).unwrap_or_default();
		// Packed 4:4:4, version 1. A refusal that names it lets the client tell why.
		let packed_444 = match get_optional_sdp_attribute(&sdp_session, "x-rl-video[0].chromaPacking").unwrap_or(0u8) {
			0 => false,
			1 if chroma_sampling_type == VideoChromaSampling::Yuv420
				&& matches!(video_format, VideoFormat::Hevc | VideoFormat::Av1)
				&& hdr_format == HdrFormat::Pq =>
			{
				tracing::info!("Client asks for packed 4:4:4 in {video_format:?}.");
				true
			},
			version => {
				tracing::warn!(
					"Client asked for packed 4:4:4 version {version} in {video_format:?}, which is not offered."
				);
				return packed_refusal(cseq, request.version(), "packed 4:4:4 is not offered for this stream");
			},
		};
		// The packed picture is twice as high, which can be over the GPU's limit.
		if packed_444 {
			let gpu = self.gpu.clone();
			let ten_bit = dynamic_range == VideoDynamicRange::Hdr;
			let fits =
				tokio::task::spawn_blocking(move || packed_444_fits(&gpu, video_format, ten_bit, width, height)).await;
			if !matches!(fits, Ok(true)) {
				tracing::warn!("Refusing packed 4:4:4 at {width}x{height}: the GPU cannot encode a picture that high.");
				return packed_refusal(
					cseq,
					request.version(),
					"packed 4:4:4 is too large for this GPU at this resolution",
				);
			}
		}
		let packed_hdr10_plus =
			get_optional_sdp_attribute(&sdp_session, "x-rl-video[0].packed444Hdr10Plus") == Some(1u8);
		if video_format == VideoFormat::PyroWave {
			tracing::info!(
				"Client asks for PyroWave: {chroma_sampling_type:?}, {dynamic_range:?}, record framing {pyrowave_records}."
			);
		}

		let max_reference_frames = reference_frames(
			get_optional_sdp_attribute(&sdp_session, "x-nv-video[0].maxNumReferenceFrames").unwrap_or(1),
			fps,
		);
		tracing::info!("Requesting {max_reference_frames} reference frames (the encoder may hold fewer).");

		// Bit 0 selects full-range luma, the remaining bits an SDR colorspace.
		// Sunshine: `colorspace_from_client_config()`
		const CSC_COLORSPACE_REC601: u32 = 0;
		const CSC_COLORSPACE_REC709: u32 = 1;
		let encoder_csc_mode: Option<u32> = get_optional_sdp_attribute(&sdp_session, "x-nv-video[0].encoderCscMode");
		// Dolby Vision is offered in limited range only.
		let full_range = encoder_csc_mode.unwrap_or_default() & 0x1 != 0 && hdr_format != HdrFormat::DolbyVision;

		// Only Rec.709 is encoded. Rec.601 doubles as the protocol default for
		// clients that never chose a colorspace, so it stays quiet; higher
		// values are explicit requests worth a warning.
		match encoder_csc_mode.map(|mode| mode >> 1) {
			Some(CSC_COLORSPACE_REC601) => {
				tracing::debug!("Client sent SDR colorspace Rec.601 (the protocol default), encoding Rec.709.");
			},
			Some(colorspace) if colorspace != CSC_COLORSPACE_REC709 => {
				tracing::warn!(
					"Client requested SDR colorspace {colorspace} via encoderCscMode, encoding Rec.709 instead."
				);
			},
			_ => {},
		}
		tracing::debug!(
			"Client requested {} range video.",
			if full_range { "full" } else { "limited" }
		);

		// Parse the client's encryption flags from the ANNOUNCE SDP.
		let client_encryption_flags: u8 =
			get_optional_sdp_attribute(&sdp_session, "x-ss-general.encryptionEnabled").unwrap_or(0);

		// The session ciphers a Nightjar client picked from `x-rl-cipher`. A choice the host did not
		// offer is refused: the client would decrypt with it, and every packet would fail.
		let choice = sdp_attribute_text(&sdp_session, cipher::CHOICE_ATTRIBUTE);
		let Some(cipher) = Cipher::from_choice(choice) else {
			tracing::warn!("Client asked for session cipher {choice:?}, which is not offered.");
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
		};
		let audio_aead = cipher::audio_aead_requested(sdp_attribute_text(&sdp_session, cipher::AUDIO_AEAD_ATTRIBUTE));
		if cipher != Cipher::default() || audio_aead {
			tracing::info!("Client asks for {cipher:?} video and control, AEAD audio and microphone {audio_aead}.");
		}

		// The launch's `mode` may carry the exact rate (59.94); ANNOUNCE carries it rounded.
		let (launch_rate, fec_choice, acknowledged_references, display_luminance, no_dynamic_hdr) =
			match self.session_manager.get_session_context().await {
				Ok(Some(context)) => (
					Some(context.refresh_rate_millihz),
					context.extensions.fec,
					context.extensions.ltr_ack,
					context
						.extensions
						.hdr_calibration
						.map(|calibration| calibration.display_luminance()),
					context.extensions.no_dynamic_hdr,
				),
				_ => (None, Default::default(), false, None, false),
			};

		let mut video_stream_context = VideoStreamContext {
			width,
			height,
			fps,
			fps_millihz: exact_frame_rate(fps, launch_rate),
			packet_size,
			bitrate,
			minimum_fec_packets,
			qos: video_qos_type != "0",
			video_format,
			dynamic_range,
			hdr_format,
			hdr10_plus: self.video_config.dynamic_hdr
				&& !no_dynamic_hdr
				&& dynamic_range == VideoDynamicRange::Hdr
				&& hdr_format == HdrFormat::Pq
				&& matches!(video_format, VideoFormat::Hevc | VideoFormat::Av1)
				&& (!packed_444 || packed_hdr10_plus),
			packed_444,
			pyrowave_records,
			capture_timing,
			fec_gf16,
			wifi_keep_awake,
			chroma_sampling_type,
			max_reference_frames,
			full_range,
			encrypt_video: self.video_config.encrypt && (client_encryption_flags & EncryptionFlags::Video as u8 != 0),
			launch_bitrate_kbps: bitrate_kbps as u32,
			audio_bitrate: None,
			audio_repeat_bps: None,
			counters: Default::default(),
			timing: Default::default(),
			pace,
			jumbo_packets: network_link::is_jumbo(packet_size)
				&& link.jumbo_packet(self.video_config.max_packet_size).is_some(),
			fec_choice,
			acknowledged_references,
			fec_percent: Default::default(),
			away: Default::default(),
			display_luminance,
			dvr: None,
		};

		let packet_duration: u32 = match get_sdp_attribute(&sdp_session, "x-nv-aqos.packetDuration") {
			Ok(packet_duration) => packet_duration,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-aqos.packetDuration in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let audio_qos_type: String = match get_sdp_attribute(&sdp_session, "x-nv-aqos.qosTrafficType") {
			Ok(audio_qos_type) => audio_qos_type,
			Err(()) => {
				tracing::warn!("Failed to parse x-nv-aqos.qosTrafficType in SDP session.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};

		// Parse surround audio attributes from SDP.
		let surround_channels: u8 =
			get_optional_sdp_attribute(&sdp_session, "x-nv-audio.surround.numChannels").unwrap_or(2);
		let surround_mask: u32 =
			get_optional_sdp_attribute(&sdp_session, "x-nv-audio.surround.channelMask").unwrap_or(0x3);
		let surround_enable: u8 = get_optional_sdp_attribute(&sdp_session, "x-nv-audio.surround.enable").unwrap_or(0);
		let audio_quality: u8 =
			get_optional_sdp_attribute(&sdp_session, "x-nv-audio.surround.AudioQuality").unwrap_or(1);

		let session_ctx = self.session_manager.get_session_context().await.ok().flatten();
		let (channels, channel_mask) = if surround_enable != 0 {
			let audio_channels = AudioChannels::from_wire_or_stereo(surround_channels);

			(audio_channels, surround_mask)
		} else {
			// Fall back to the values from the HTTP launch request.
			match session_ctx.as_ref() {
				Some(session_ctx) => (session_ctx.audio_channels, session_ctx.audio_channel_mask),
				None => (AudioChannels::Stereo, 0x3),
			}
		};
		let surround_params = session_ctx.and_then(|ctx| ctx.surround_params);
		let high_quality = audio_quality != 0;
		let audio_config =
			AudioConfig::from_channels_with_surround_params(channels, channel_mask, high_quality, surround_params);

		// The codec a Nightjar client picked from `x-rl-audio.codecs`, Opus otherwise.
		let audio_attribute = |name: &str| get_optional_sdp_attribute::<String>(&sdp_session, name);
		let audio_choice = match pcm::negotiate(
			audio_attribute(pcm::CODEC_ATTRIBUTE).as_deref(),
			audio_attribute(pcm::PCM_FORMAT_ATTRIBUTE).as_deref(),
			audio_attribute(pcm::REDUNDANCY_ATTRIBUTE).as_deref(),
		) {
			Ok(choice) => choice,
			Err(reason) => {
				// The client does not wait for an answer to its choice: it would misread any other
				// audio, so the stream does not start.
				tracing::warn!("Refusing the stream: {reason}.");
				return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::BadRequest);
			},
		};
		let audio_bitrate = audio_choice.codec.bitrate(&audio_config) as usize;

		tracing::debug!(
			"Audio config: {} channels, mask=0x{:x}, high_quality={}, config={:?}",
			audio_config.channels,
			audio_config.channel_mask,
			audio_config.high_quality,
			audio_config.stream_config
		);

		// Moonlight sends the bitrate the user picked so the host can fit the
		// stream's FEC and other traffic inside it.
		let video_bitrate = video_bitrate_within(bitrate, self.video_config.fec_percentage, audio_bitrate);
		tracing::info!(
			"Encoding video at {} kb/s to keep the stream, with FEC, audio and packet overhead, within the client's {bitrate_kbps} kb/s.",
			video_bitrate / 1_000
		);
		video_stream_context.bitrate = video_bitrate;
		video_stream_context.audio_bitrate = Some(audio_bitrate);

		let mut audio_stream_context = AudioStreamContext {
			packet_duration_ms: packet_duration,
			qos: audio_qos_type != "0",
			audio_config,
			encrypt_audio: client_encryption_flags & EncryptionFlags::Audio as u8 != 0,
			microphone_single_framing: get_optional_sdp_attribute::<u8>(
				&sdp_session,
				microphone_stream::FRAMING_ATTRIBUTE,
			) == Some(1),
			codec: audio_choice.codec,
			redundancy: false,
			dvr: None,
		};
		if audio_choice.redundancy {
			audio_stream_context.redundancy = audio_stream_context.repeats_fit(bitrate_kbps as u32);
			if audio_stream_context.redundancy {
				video_stream_context.audio_repeat_bps = Some(audio_stream_context.data_wire_bps());
			}
			if !audio_stream_context.redundancy {
				tracing::info!(
					"The client takes repeated audio packets, but {} kb/s of repeats do not fit in its {bitrate_kbps} kb/s.",
					audio_stream_context.data_wire_bps() / 1000
				);
			}
		}

		if self
			.session_manager
			.set_stream_context(
				video_stream_context,
				audio_stream_context,
				SessionCiphers { cipher, audio_aead },
			)
			.await
			.is_err()
		{
			return rtsp_response(cseq, request.version(), rtsp_types::StatusCode::InternalServerError);
		}

		rtsp_types::Response::builder(request.version(), rtsp_types::StatusCode::Ok)
			.header(headers::CSEQ, cseq.to_string())
			.build(Vec::new())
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

fn rtsp_response(
	cseq: i32,
	version: rtsp_types::Version,
	status: rtsp_types::StatusCode,
) -> rtsp_types::Response<Vec<u8>> {
	rtsp_types::Response::builder(version, status)
		.header(headers::CSEQ, cseq.to_string())
		.build(Vec::new())
}

/// A refusal of packed 4:4:4. The reason names it, so that the client can tell the player.
fn packed_refusal(cseq: i32, version: rtsp_types::Version, reason: &str) -> rtsp_types::Response<Vec<u8>> {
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

/// The text of an SDP attribute, or `None` when it is absent or has no value.
fn sdp_attribute_text<'a>(sdp_session: &'a sdp_types::Session, attribute: &str) -> Option<&'a str> {
	sdp_session.get_first_attribute_value(attribute).ok().flatten()
}

fn get_optional_sdp_attribute<F: FromStr>(sdp_session: &sdp_types::Session, attribute: &str) -> Option<F> {
	sdp_session
		.get_first_attribute_value(attribute)
		.ok()
		.flatten()
		.map(|s| s.trim())
		.and_then(|s| s.parse().ok())
}

fn get_sdp_attribute<F: FromStr>(sdp_session: &sdp_types::Session, attribute: &str) -> Result<F, ()> {
	sdp_session
		.get_first_attribute_value(attribute)
		.map_err(|e| tracing::warn!("Failed to attribute {attribute} from request: {e}"))?
		.ok_or_else(|| tracing::warn!("No {attribute} attribute in request"))?
		.trim()
		.parse()
		.map_err(|_| tracing::warn!("Attribute {attribute} can't be parsed."))
}

/// How long ago a lost frame can be and still be recovered by invalidation when the host
/// chooses the count. It has to cover the round trip, the client's loss detection and the
/// frames already in flight.
const INVALIDATION_WINDOW_MS: u32 = 150;
/// Fewest references held for invalidation, for low frame rates.
const MIN_INVALIDATION_REFERENCES: u32 = 4;
/// Most references the codecs can hold (H.264 `max_num_ref_frames`).
pub(crate) const MAX_REFERENCES: u32 = 16;

/// The reference frames to hold for a client's `maxNumReferenceFrames`.
///
/// moonlight-common-c sends 0, "host's choice", when its decoder supports reference frame
/// invalidation, and 1 otherwise. The encoder predicts from one; the rest let invalidation
/// reach back to a frame before the loss.
/// The exact frame rate in thousandths of a frame per second: the launch's when it rounds to
/// `fps`, the stream's frame rate, and `fps` itself otherwise.
fn exact_frame_rate(fps: u32, launch_millihz: Option<u32>) -> u32 {
	match launch_millihz {
		Some(millihz) if millihz.saturating_add(500) / 1000 == fps => millihz,
		_ => fps.saturating_mul(1000),
	}
}

fn reference_frames(requested: u32, fps: u32) -> u32 {
	match requested {
		0 => (fps * INVALIDATION_WINDOW_MS)
			.div_ceil(1000)
			.clamp(MIN_INVALIDATION_REFERENCES, MAX_REFERENCES),
		n => n,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn replace_bytes_matches_str_replace() {
		let text = "PLAY / RTSP/1.0\r\nstreamid=0 streamid=1\r\n";
		let replaced = replace_bytes(text.as_bytes(), b"streamid", b"rtsp://localhost?streamid");
		assert_eq!(
			replaced,
			text.replace("streamid", "rtsp://localhost?streamid").as_bytes()
		);
		assert_eq!(replace_bytes(b"no match", b"PLAY /", b"x"), b"no match");
		assert_eq!(
			replace_bytes(&[0xff, b'P', b'L', b'A', b'Y', b' ', b'/'], b"PLAY /", b"Y"),
			[0xff, b'Y']
		);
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
	fn exact_frame_rate_follows_a_matching_launch() {
		assert_eq!(exact_frame_rate(60, Some(59_940)), 59_940);
		assert_eq!(exact_frame_rate(120, Some(119_880)), 119_880);
		// The stream runs at another rate than the launch asked for.
		assert_eq!(exact_frame_rate(30, Some(59_940)), 30_000);
		assert_eq!(exact_frame_rate(60, None), 60_000);
	}

	#[test]
	fn client_bitrate_conversion_rejects_overflow() {
		assert_eq!(video_bitrate_bps(150_000), Some(150_000_000));
		// The encoder accepts u32 bits/sec, so the RTSP value must fit this too.
		let largest_kbps = (u32::MAX as usize) / 1_000;
		assert_eq!(video_bitrate_bps(largest_kbps), Some(largest_kbps * 1_000));
		assert_eq!(video_bitrate_bps(largest_kbps + 1), None);
		assert_eq!(video_bitrate_bps(usize::MAX), None);
	}

	#[test]
	fn host_choice_holds_the_invalidation_window() {
		assert_eq!(reference_frames(0, 60), 9);
		assert_eq!(reference_frames(0, 120), 16);
		assert_eq!(reference_frames(0, 10), 4);
		assert_eq!(reference_frames(3, 60), 3);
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
