mod commands;

use std::collections::BTreeMap;
use std::io::{Cursor, Read, Write};
use std::os::unix::io::AsRawFd;
use std::time;

use async_shutdown::ShutdownManager;
use bytes::{Buf, BytesMut};
use mio::net::UnixListener;
use pulseaudio::protocol::{self as pulse};

use super::buffer::PlaybackBuffer;
use super::microphone::{MICROPHONE_RATE, Microphone};
use super::record::RecordBuffer;
use super::{AudioChannels, SINK_SAMPLE_RATE, SinkSpec, log};
use crate::session::manager::SessionShutdownReason;

type Error = Box<dyn std::error::Error + Send + Sync>;

const LISTENER: mio::Token = mio::Token(0);
const CLOCK: mio::Token = mio::Token(1);

/// Cap on per-client pending outgoing data. A buffer exceeding this means the
/// client has stopped reading; the stuck client is dropped rather than letting
/// the buffer grow unboundedly, and the session survives.
const MAX_OUTGOING_BUFFER: usize = 64 * 1024 * 1024;

/// Clock tick rate. Determines audio frame size sent to the encoder.
/// For 5ms frames: 200 Hz; for 10ms frames: 100 Hz.
pub(crate) const DEFAULT_CLOCK_RATE_HZ: u32 = 200;

const SINK_NAME: &str = "moonshine";

/// The source that plays the client's microphone.
const SOURCE_NAME: &str = "moonshine-microphone";

/// The source's index (sources and sinks are numbered apart).
const SOURCE_INDEX: u32 = 1;

/// Pre-allocated zero-volume slice for muted streams (up to 8 channels).
const ZERO_VOL: [f32; 8] = [0.0; 8];

/// A buffer of interleaved f32 samples ready for Opus encoding.
pub(crate) struct AudioFrame {
	/// Interleaved f32 samples for the negotiated channel count.
	pub buf: Vec<f32>,

	/// Capture timestamp in milliseconds since process start.
	pub capture_ts_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamState {
	Prebuffering(u64),
	Corked,
	Playing,
	Draining(u32),
}

struct PlaybackStream {
	stream_index: u32,
	state: StreamState,
	buffer_attr: pulse::stream::BufferAttr,
	buffer: PlaybackBuffer,
	volume: Vec<f32>,
	muted: bool,
	/// Bytes consumed by the audio clock since the last REQUEST was sent.
	/// Grows on every successful drain. Zeroed atomically when a REQUEST is issued.
	/// Mirrors `pa_memblockq::missing`. Negative while the buffer and the client's
	/// outstanding credit together hold more than the target length.
	missing: i64,

	/// Bytes we have sent a REQUEST for but have not yet received from the client.
	/// Grows when a REQUEST is sent. Shrinks when the client writes data.
	/// Mirrors `pa_memblockq::requested`. Negative when the client wrote ahead of
	/// a REQUEST: libpulse debits every byte it sends from its writable balance,
	/// and waits until REQUESTs make that balance positive again.
	requested: i64,
	played_bytes: u64,
	write_offset: u64,
	read_offset: u64,
	opened_at: time::Instant,
}

/// An app's record stream from the microphone source.
struct RecordStream {
	stream_index: u32,
	buffer_attr: pulse::stream::BufferAttr,
	buffer: RecordBuffer,
	corked: bool,
	volume: f32,
	muted: bool,
	/// Bytes sent to the app.
	sent_bytes: u64,
	/// The app's name, for the client.
	application: Option<String>,
	opened_at: time::Instant,
}

struct Client {
	id: u32,
	socket: mio::net::UnixStream,
	protocol_version: u16,
	props: Option<pulse::Props>,
	incoming: BytesMut,
	outgoing: BytesMut,
	writable_registered: bool,
	playback_streams: BTreeMap<u32, PlaybackStream>,
	record_streams: BTreeMap<u32, RecordStream>,
}

/// Outcome of attempting to flush a client's outgoing buffer.
enum FlushResult {
	/// Buffer fully drained; socket is idle.
	Done,
	/// Socket send buffer is full; retry when the socket becomes writable.
	Blocked,
	/// Socket write failed (peer gone, etc.); the client should be dropped.
	Dead,
}

impl Client {
	fn stream_owner(&self, channel: u32) -> log::StreamOwner<'_> {
		log::StreamOwner {
			client_id: self.id,
			client_props: self.props.as_ref(),
			channel,
		}
	}

	fn log_stream_closed(&self, channel: u32, stream: &PlaybackStream, reason: &str) {
		log::pulse_stream_closed(
			self.stream_owner(channel),
			reason,
			stream.buffer.stream_spec(),
			stream.opened_at.elapsed(),
			stream.played_bytes,
		);
	}

	fn log_record_stream_closed(&self, channel: u32, stream: &RecordStream, reason: &str) {
		log::pulse_record_stream_closed(
			self.stream_owner(channel),
			reason,
			stream.buffer.spec(),
			stream.opened_at.elapsed(),
			stream.sent_bytes,
		);
	}

	/// Write as much of the outgoing buffer to the socket as possible.
	///
	/// `WouldBlock` is not an error: the remainder stays buffered and the
	/// caller arms `WRITABLE` interest. A real write error only ever kills the
	/// offending client, never the server.
	fn flush(&mut self) -> FlushResult {
		loop {
			if self.outgoing.is_empty() {
				return FlushResult::Done;
			}
			match self.socket.write(&self.outgoing) {
				Ok(0) => return FlushResult::Dead,
				Ok(n) => self.outgoing.advance(n),
				Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return FlushResult::Blocked,
				Err(_) => return FlushResult::Dead,
			}
		}
	}
}

/// Adapter that lets the `pulseaudio` protocol writers append directly into a
/// client's outgoing buffer instead of hitting a nonblocking socket.
struct ClientWriter<'a>(&'a mut BytesMut);

impl std::io::Write for ClientWriter<'_> {
	fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
		self.0.extend_from_slice(buf);
		Ok(buf.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

struct ServerState {
	server_info: pulse::ServerInfo,
	clock_rate_hz: u32,
	sinks: Vec<pulse::SinkInfo>,
	default_format_info: pulse::FormatInfo,
	next_playback_channel_index: u32,
	next_stream_index: u32,
	sink_volume: Vec<f32>,
	sink_muted: bool,
	sink_spec: SinkSpec,
	/// Whether the microphone source exists.
	microphone: bool,
	next_record_channel_index: u32,
	source_volume: f32,
	source_muted: bool,
	/// Frames per clock tick, at the sink's and the microphone's rate.
	tick_frames: usize,
}

impl ServerState {
	/// The microphone source, as PulseAudio describes it.
	fn source_info(&self, running: bool) -> pulse::SourceInfo {
		let mut format_props = pulse::Props::new();
		format_props.set(pulse::Prop::FormatChannels, c"1");
		format_props.set(pulse::Prop::FormatChannelMap, c"mono");
		format_props.set(pulse::Prop::FormatSampleFormat, c"float32le");
		format_props.set(
			pulse::Prop::FormatRate,
			std::ffi::CString::new(MICROPHONE_RATE.to_string()).unwrap(),
		);
		pulse::SourceInfo {
			index: SOURCE_INDEX,
			name: std::ffi::CString::new(SOURCE_NAME).unwrap(),
			description: Some(std::ffi::CString::new("Moonshine client microphone").unwrap()),
			state: if running {
				pulse::SourceState::Running
			} else {
				pulse::SourceState::Idle
			},
			sample_spec: microphone_spec(),
			channel_map: pulse::ChannelMap::mono(),
			cvolume: commands::linear_to_cvolume(&[self.source_volume]),
			base_volume: pulse::Volume::NORM,
			muted: self.source_muted,
			flags: pulse::SourceFlags::DECIBEL_VOLUME,
			// No ports: the `pulseaudio` crate writes a source's ports without the fields of
			// protocol version 34 (availability group, type), which breaks clients.
			ports: Vec::new(),
			formats: vec![pulse::FormatInfo {
				encoding: pulse::FormatEncoding::Pcm,
				props: format_props,
			}],
			..Default::default()
		}
	}
}

/// What the microphone source produces.
fn microphone_spec() -> pulse::SampleSpec {
	pulse::SampleSpec {
		format: pulse::SampleFormat::Float32Le,
		channels: 1,
		sample_rate: MICROPHONE_RATE,
	}
}

pub(crate) struct PulseServer {
	listener: UnixListener,
	poll: mio::Poll,
	clock: mio_timerfd::TimerFd,

	frame_tx: crossbeam_channel::Sender<AudioFrame>,
	frame_recycle_rx: crossbeam_channel::Receiver<AudioFrame>,
	spare_frame: Option<AudioFrame>,

	clients: BTreeMap<mio::Token, Client>,
	server_state: ServerState,

	microphone: Option<Microphone>,
	/// One clock tick of microphone samples.
	microphone_samples: Vec<f32>,

	epoch: time::Instant,
}

/// Mirrors `pa_memblockq_pop_missing`.
///
/// Transfers accumulated demand (`missing`) into in-flight credit (`requested`)
/// and returns the number of bytes to include in the next REQUEST message.
/// Returns 0 if there is nothing to request yet.
///
/// The `in_prebuf` flag bypasses the `min_req` gate — when re-filling after
/// an underrun the server should not wait for a full `min_req` chunk to
/// accumulate before asking; any positive demand should be requested immediately.
fn pop_missing(missing: &mut i64, requested: &mut i64, min_req: usize, in_prebuf: bool) -> usize {
	if *missing <= 0 {
		return 0;
	}
	if (*missing as usize) < min_req && !in_prebuf {
		return 0;
	}
	// One native REQUEST carries a u32 length. Keep any remaining demand.
	let l = (*missing).min(i64::from(u32::MAX)) as usize;
	*requested += l as i64;
	*missing -= l as i64;
	l
}

/// The demand that brings the client's balance back to `target`.
///
/// `outstanding` is the signed in-flight credit (`PlaybackStream::requested`).
/// It is kept, not discarded: the client still holds that credit, so a REQUEST
/// for it again would grow the client's balance on every underrun.
fn refill_demand(target: u32, buffered: usize, outstanding: i64) -> i64 {
	i64::from(target) - buffered as i64 - outstanding
}

/// The bytes to buffer before playback starts again, and the demand to request.
fn refill_after_underrun(prebuffer: u32, target: u32, buffered: usize, outstanding: i64) -> (usize, i64) {
	(
		(prebuffer as usize).saturating_sub(buffered),
		refill_demand(target, buffered, outstanding),
	)
}

#[cfg(test)]
mod refill_tests {
	use super::{pop_missing, refill_after_underrun};

	#[test]
	fn repeated_underruns_preserve_credit_for_a_late_writer() {
		let mut outstanding = 23_040;
		for _ in 0..8 {
			let (needed, demand) = refill_after_underrun(23_040, 23_040, 0, outstanding);
			let mut missing = demand;
			assert_eq!(needed, 23_040);
			assert_eq!(pop_missing(&mut missing, &mut outstanding, 1_920, true), 0);
			assert_eq!(outstanding, 23_040);
		}
	}

	#[test]
	fn partial_buffer_and_outstanding_writes_count_toward_refill() {
		assert_eq!(refill_after_underrun(12_000, 24_000, 960, 9_600), (11_040, 13_440));
		assert_eq!(refill_after_underrun(960, 24_000, 960, 24_000), (0, -960));
	}

	#[test]
	fn requests_restore_the_clients_signed_balance_after_a_write_ahead() {
		// A burst wrote 76,800 bytes after a 23,040-byte request. Pulse
		// clients wait until their writable balance becomes positive again.
		let mut outstanding = 23_040i64 - 76_800;
		let (needed, mut missing) = refill_after_underrun(23_040, 23_040, 0, outstanding);
		assert_eq!(needed, 23_040);
		assert_eq!(pop_missing(&mut missing, &mut outstanding, 1920, true), 76_800);
		assert_eq!(outstanding, 23_040);
	}
}

impl PulseServer {
	pub fn spawn(
		listener: std::os::unix::net::UnixListener,
		sink_channels: AudioChannels,
		packet_duration_ms: u32,
		frame_tx: crossbeam_channel::Sender<AudioFrame>,
		frame_recycle_rx: crossbeam_channel::Receiver<AudioFrame>,
		microphone: Option<Microphone>,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<(), Error> {
		listener.set_nonblocking(true)?;
		let listener = UnixListener::from_std(listener);
		let poll = mio::Poll::new()?;

		let clock_rate_hz = match packet_duration_ms {
			5 | 10 => 1000 / packet_duration_ms,
			_ => {
				if packet_duration_ms != 0 {
					tracing::warn!(
						"Unsupported packet_duration_ms {}, falling back to default {}Hz",
						packet_duration_ms,
						DEFAULT_CLOCK_RATE_HZ,
					);
				}
				DEFAULT_CLOCK_RATE_HZ
			},
		};

		let mut clock = mio_timerfd::TimerFd::new(mio_timerfd::ClockId::Monotonic)?;
		clock.set_timeout_interval(&time::Duration::from_nanos(1_000_000_000 / clock_rate_hz as u64))?;

		let sink_name = std::ffi::CString::new(SINK_NAME).unwrap();

		let sink_spec = SinkSpec::new(sink_channels);

		let mut dummy_sink = pulse::SinkInfo::new_dummy(1);
		dummy_sink.name = sink_name.clone();
		dummy_sink.description = Some(std::ffi::CString::new("Moonshine virtual output").unwrap());
		dummy_sink.sample_spec = sink_spec.as_pulse_spec();
		dummy_sink.channel_map = sink_channels.map();
		dummy_sink.base_volume = pulse::Volume::NORM;
		dummy_sink.cvolume = pulse::ChannelVolume::norm(sink_channels as u8);

		let server_info = pulse::ServerInfo {
			server_name: Some(std::ffi::CString::new("Moonshine").unwrap()),
			server_version: Some(std::ffi::CString::new(env!("CARGO_PKG_VERSION")).unwrap()),
			host_name: Some(std::ffi::CString::new("moonshine").unwrap()),
			default_sink_name: Some(sink_name.clone()),
			default_source_name: Some(
				std::ffi::CString::new(if microphone.is_some() { SOURCE_NAME } else { "" }).unwrap(),
			),
			sample_spec: sink_spec.as_pulse_spec(),
			channel_map: sink_channels.map(),
			..Default::default()
		};

		dummy_sink.ports[0].name = sink_channels.port_as_cstr().into();
		dummy_sink.ports[0].port_type = pulse::port_info::PortType::Network;
		dummy_sink.ports[0].description = Some(std::ffi::CString::new("virtual output").unwrap());

		let mut format_props = pulse::Props::new();
		format_props.set(pulse::Prop::FormatChannels, sink_channels.count_as_cstr());
		format_props.set(pulse::Prop::FormatChannelMap, sink_channels.map_cstr());
		format_props.set(pulse::Prop::FormatSampleFormat, c"float32le");
		format_props.set(
			pulse::Prop::FormatRate,
			std::ffi::CString::new(SINK_SAMPLE_RATE.to_string()).unwrap(),
		);

		let default_format_info = pulse::FormatInfo {
			encoding: pulse::FormatEncoding::Pcm,
			props: format_props,
		};

		dummy_sink.formats[0] = default_format_info.clone();

		let server = Self {
			listener,
			poll,
			clock,
			frame_tx,
			frame_recycle_rx,
			spare_frame: None,
			clients: BTreeMap::new(),
			server_state: ServerState {
				server_info,
				clock_rate_hz,
				sinks: vec![dummy_sink],
				default_format_info,
				next_playback_channel_index: 0,
				next_stream_index: 0,
				sink_volume: vec![1.0; sink_channels as usize],
				sink_muted: false,
				sink_spec,
				microphone: microphone.is_some(),
				next_record_channel_index: 0,
				source_volume: 1.0,
				source_muted: false,
				tick_frames: (sink_spec.sample_rate / clock_rate_hz) as usize,
			},
			microphone_samples: vec![0.0; (MICROPHONE_RATE / clock_rate_hz) as usize],
			microphone,
			epoch: time::Instant::now(),
		};

		std::thread::Builder::new()
			.name("pulse-server".to_string())
			.spawn(move || {
				if let Err(e) = server.run(stop.clone()) {
					tracing::error!("PulseServer error: {e}");
					let _ = stop.trigger_shutdown(SessionShutdownReason::PulseServerStopped);
				}
			})
			.expect("Failed to spawn pulse server thread");

		Ok(())
	}

	fn run(mut self, stop: ShutdownManager<SessionShutdownReason>) -> Result<(), Error> {
		let mut next_client_token = 1024u64;

		self.poll.registry().register(
			&mut mio::unix::SourceFd(&self.clock.as_raw_fd()),
			CLOCK,
			mio::Interest::READABLE,
		)?;
		self.poll
			.registry()
			.register(&mut self.listener, LISTENER, mio::Interest::READABLE)?;

		let mut events = mio::Events::with_capacity(1024);

		loop {
			match self.poll.poll(&mut events, Some(time::Duration::from_secs(1))) {
				Ok(_) => (),
				Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
				Err(e) => return Err(e.into()),
			}

			if stop.is_shutdown_triggered() {
				return Ok(());
			}

			for event in events.iter() {
				match event.token() {
					CLOCK => {
						// A wakeup can race its own drain and find no expirations
						// left to read (EAGAIN); skip the tick, don't kill the session.
						match self.clock.read() {
							Ok(_) => self.clock_tick()?,
							Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
							Err(e) => return Err(e.into()),
						}
					},
					LISTENER => loop {
						let (mut socket, _) = match self.listener.accept() {
							Ok(conn) => conn,
							Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
							Err(e) => return Err(e.into()),
						};
						let id = next_client_token as u32;
						let token = mio::Token(next_client_token as usize);
						next_client_token += 1;

						tracing::debug!("PulseAudio client connected (id={})", id);

						self.poll
							.registry()
							.register(&mut socket, token, mio::Interest::READABLE)?;

						self.clients.insert(
							token,
							Client {
								id,
								socket,
								protocol_version: pulse::MAX_VERSION,
								props: None,
								incoming: BytesMut::new(),
								outgoing: BytesMut::new(),
								writable_registered: false,
								playback_streams: BTreeMap::new(),
								record_streams: BTreeMap::new(),
							},
						);
					},
					client_token if event.is_read_closed() => {
						self.remove_client(client_token);
					},
					client_token if event.is_readable() && self.clients.contains_key(&client_token) => {
						if let Err(e) = self.recv(client_token) {
							tracing::error!("PulseAudio client error: {:#}", e);
							self.remove_client(client_token);
						}
					},
					client_token if event.is_writable() => {
						self.flush_client(client_token);
					},
					_ => (),
				}
			}
		}
	}

	fn recv(&mut self, client_token: mio::Token) -> Result<(), Error> {
		let result = (|| -> Result<(), Error> {
			let client = self.clients.get_mut(&client_token).unwrap();

			let mut read_size = 8192;

			'read: loop {
				let off = client.incoming.len();
				client.incoming.resize(off + read_size, 0);
				let n = match client.socket.read(&mut client.incoming[off..]) {
					Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
						client.incoming.truncate(off);
						return Ok(());
					},
					v => v.map_err(|e| -> Error { format!("recv error: {e}").into() })?,
				};

				client.incoming.truncate(off + n);

				loop {
					if client.incoming.len() < pulse::DESCRIPTOR_SIZE {
						read_size = 8192;
						continue 'read;
					}

					let desc = pulse::read_descriptor(&mut Cursor::new(&client.incoming[..pulse::DESCRIPTOR_SIZE]))?;

					// Guard against excessively large payloads (max 4 MiB).
					const MAX_PAYLOAD_SIZE: u32 = 4 * 1024 * 1024;
					if desc.length > MAX_PAYLOAD_SIZE {
						return Err(format!("payload too large: {} bytes", desc.length).into());
					}

					if client.incoming.len() < (desc.length as usize + pulse::DESCRIPTOR_SIZE) {
						read_size = desc.length as usize + pulse::DESCRIPTOR_SIZE - client.incoming.len();
						continue 'read;
					}

					let _desc_bytes = client.incoming.split_to(pulse::DESCRIPTOR_SIZE);
					let payload = client.incoming.split_to(desc.length as usize).freeze();

					if desc.channel == u32::MAX {
						let (seq, cmd) =
							match pulse::Command::read_tag_prefixed(&mut Cursor::new(payload), client.protocol_version)
							{
								// No object has message handlers. Steam asks for some; PulseAudio
								// answers an unknown object path with "no such entity".
								Err(pulse::ProtocolError::Unimplemented(seq, pulse::CommandTag::SendObjectMessage)) => {
									tracing::debug!("No handler for SendObjectMessage");
									pulse::write_error(
										&mut ClientWriter(&mut client.outgoing),
										seq,
										&pulse::PulseError::NoEntity,
									)?;
									continue;
								},
								Err(pulse::ProtocolError::Unimplemented(seq, cmd)) => {
									tracing::warn!("Unimplemented PA command: {:?}", cmd);
									pulse::write_error(
										&mut ClientWriter(&mut client.outgoing),
										seq,
										&pulse::PulseError::NotImplemented,
									)?;
									continue;
								},
								v => v.map_err(|e| -> Error { format!("decoding command: {e}").into() })?,
							};

						match commands::handle_command(client, &mut self.server_state, seq, cmd) {
							Ok(()) => (),
							Err(e) => {
								let _ = pulse::write_error(
									&mut ClientWriter(&mut client.outgoing),
									seq,
									&pulse::PulseError::Internal,
								);
								return Err(e);
							},
						}
					} else {
						commands::handle_stream_write(client, desc, &payload)?;
					}
				}
			}
		})();

		if result.is_ok() {
			self.flush_client(client_token);
		}
		self.update_microphone_wanted();

		result
	}

	/// Tell the client whether an app records: one has a record stream that is not corked.
	fn update_microphone_wanted(&mut self) {
		let Some(microphone) = &mut self.microphone else { return };
		let recording = self.clients.values().find_map(|client| {
			client.record_streams.values().find(|s| !s.corked).map(|s| {
				s.application
					.clone()
					.or_else(|| client_application(client))
					.unwrap_or_else(|| "An application".to_string())
			})
		});
		microphone.set_wanted(recording);
	}

	/// Flush a client's pending outgoing data, managing `WRITABLE` interest and
	/// dropping clients that are stuck or whose socket has failed.
	fn flush_client(&mut self, client_token: mio::Token) {
		let remove = {
			let client = match self.clients.get_mut(&client_token) {
				Some(client) => client,
				None => return,
			};

			if client.outgoing.len() > MAX_OUTGOING_BUFFER {
				tracing::warn!(
					"PulseAudio client {} is stuck (outgoing buffer {} B exceeds cap), dropping",
					client.id,
					MAX_OUTGOING_BUFFER,
				);
				true
			} else {
				match client.flush() {
					FlushResult::Done => {
						if client.writable_registered {
							client.writable_registered = false;
							let _ = self.poll.registry().reregister(
								&mut client.socket,
								client_token,
								mio::Interest::READABLE,
							);
						}
						false
					},
					FlushResult::Blocked => {
						if !client.writable_registered {
							client.writable_registered = true;
							let _ = self.poll.registry().reregister(
								&mut client.socket,
								client_token,
								mio::Interest::READABLE | mio::Interest::WRITABLE,
							);
						}
						false
					},
					FlushResult::Dead => true,
				}
			}
		};

		if remove {
			self.remove_client(client_token);
		}
	}

	fn remove_client(&mut self, client_token: mio::Token) {
		if let Some(mut client) = self.clients.remove(&client_token) {
			tracing::debug!("PulseAudio client disconnected (id={})", client.id);
			for (channel, stream) in &client.playback_streams {
				client.log_stream_closed(*channel, stream, "client disconnected");
			}
			for (channel, stream) in &client.record_streams {
				client.log_record_stream_closed(*channel, stream, "client disconnected");
			}
			let _ = self.poll.registry().deregister(&mut client.socket);
		}
		self.update_microphone_wanted();
	}

	fn clock_tick(&mut self) -> Result<(), Error> {
		let mut done_draining = Vec::new();

		let capture_ts = self.epoch.elapsed().as_millis() as u64;
		let num_frames = self.server_state.sink_spec.sample_rate / self.server_state.clock_rate_hz;
		let encode_len = num_frames * self.server_state.sink_spec.channels as u32;

		let mut frame = match self.frame_recycle_rx.try_recv() {
			Ok(mut frame) => {
				frame.buf.resize(encode_len as usize, 0.0);
				frame.buf.fill(0.0);
				frame
			},
			Err(crossbeam_channel::TryRecvError::Empty) => {
				if let Some(mut frame) = self.spare_frame.take() {
					frame.buf.resize(encode_len as usize, 0.0);
					frame.buf.fill(0.0);
					frame
				} else {
					// Recycle pool temporarily exhausted; allocate a fresh frame to avoid
					// deadlocking the encoder which is blocked on frame_rx.recv().
					AudioFrame {
						buf: vec![0.0; encode_len as usize],
						capture_ts_ms: 0,
					}
				}
			},
			Err(crossbeam_channel::TryRecvError::Disconnected) => return Ok(()),
		};

		for client in self.clients.values_mut() {
			done_draining.clear();
			for (id, stream) in client.playback_streams.iter_mut() {
				// ── Drain phase ─────────────────────────────────────────────────────
				// Only Playing and Draining streams consume audio data each tick.
				// Prebuffering and Corked streams do not drain.
				if matches!(stream.state, StreamState::Playing | StreamState::Draining(_)) {
					let buffer_len = stream.buffer.len_bytes();

					let drained = if stream.muted {
						stream.buffer.drain_and_mix(
							num_frames as usize,
							&mut frame.buf,
							&ZERO_VOL[..stream.volume.len()],
						)
					} else {
						stream
							.buffer
							.drain_and_mix(num_frames as usize, &mut frame.buf, &stream.volume)
					};

					if !drained {
						// Buffer underrun: notify client and (re-)enter prebuffering.
						tracing::warn!("Buffer underrun for stream {}", id);
						pulse::write_command_message(
							&mut ClientWriter(&mut client.outgoing),
							u32::MAX,
							&pulse::Command::Underflow(pulse::Underflow {
								channel: *id,
								offset: 0,
							}),
							client.protocol_version,
						)?;

						if stream.buffer_attr.pre_buffering > 0 && matches!(stream.state, StreamState::Playing) {
							// Outstanding REQUESTs stay: a late writer still holds
							// that credit, so only the rest of the target is requested.
							let (needed, missing) = refill_after_underrun(
								stream.buffer_attr.pre_buffering,
								stream.buffer_attr.target_length,
								buffer_len,
								stream.requested,
							);
							if needed > 0 {
								stream.state = StreamState::Prebuffering(needed as u64);
							}
							stream.missing = missing;
						}
						// Fall through to REQUEST phase — do NOT continue.
					} else {
						// Successful drain: accumulate demand.
						// Mirrors pa_memblockq::read_index_changed → missing += delta.
						let read_len = buffer_len - stream.buffer.len_bytes();
						stream.read_offset += read_len as u64;
						stream.played_bytes += read_len as u64;
						stream.missing += read_len as i64;

						if matches!(stream.state, StreamState::Draining(_)) && stream.buffer.is_empty() {
							done_draining.push(*id);
						}
					}
				}

				// ── Request phase ────────────────────────────────────────────────────
				// Issue a REQUEST if enough demand has accumulated.
				// Draining streams are excluded — they are emptying, not refilling.
				if matches!(
					stream.state,
					StreamState::Playing | StreamState::Corked | StreamState::Prebuffering(_)
				) {
					let min_req = stream.buffer_attr.minimum_request_length as usize;
					let in_prebuf = matches!(stream.state, StreamState::Prebuffering(_));
					let req = pop_missing(&mut stream.missing, &mut stream.requested, min_req, in_prebuf);
					if req > 0 {
						pulse::write_command_message(
							&mut ClientWriter(&mut client.outgoing),
							u32::MAX,
							&pulse::Command::Request(pulse::Request {
								channel: *id,
								length: req as u32,
							}),
							client.protocol_version,
						)?;
					}
				}
			}

			for id in done_draining.iter() {
				let stream = client.playback_streams.remove(id).unwrap();
				client.log_stream_closed(*id, &stream, "drained");
				if let StreamState::Draining(drain_seq) = stream.state {
					pulse::write_ack_message(&mut ClientWriter(&mut client.outgoing), drain_seq)?;
				}
			}
		}

		self.record_tick()?;

		// Flush pending output for all clients. WouldBlock is handled gracefully
		// (buffered + WRITABLE interest); a stuck client is dropped, never the
		// whole server.
		let tokens: Vec<mio::Token> = self.clients.keys().copied().collect();
		for token in tokens {
			self.flush_client(token);
		}

		// Apply sink-level volume.
		if self.server_state.sink_muted {
			frame.buf.fill(0.0);
		} else if self.server_state.sink_volume.iter().any(|&v| v != 1.0) {
			let vol = &self.server_state.sink_volume;
			for (i, sample) in frame.buf.iter_mut().enumerate() {
				*sample *= vol[i % vol.len()];
			}
		}

		frame.capture_ts_ms = capture_ts;
		match self.frame_tx.try_send(frame) {
			Ok(()) => {},
			Err(crossbeam_channel::TrySendError::Full(frame)) => {
				// Encoder is behind; stash the frame so we don't lose the allocation.
				self.spare_frame = Some(frame);
			},
			Err(crossbeam_channel::TrySendError::Disconnected(_)) => return Ok(()),
		}

		Ok(())
	}

	/// Give one clock tick of the microphone to the record streams, in fragments of the size that
	/// each app asked for.
	fn record_tick(&mut self) -> Result<(), Error> {
		let Some(microphone) = &mut self.microphone else {
			return Ok(());
		};
		microphone.read(&mut self.microphone_samples);

		let source_gain = if self.server_state.source_muted {
			0.0
		} else {
			self.server_state.source_volume
		};
		for client in self.clients.values_mut() {
			for (channel, stream) in client.record_streams.iter_mut() {
				if stream.corked {
					continue;
				}
				let gain = if stream.muted { 0.0 } else { source_gain * stream.volume };
				stream.buffer.push(&self.microphone_samples, gain);
				let fragment = stream.buffer_attr.fragment_size as usize;
				while stream.buffer.len() >= fragment {
					let chunk = stream.buffer.take(fragment);
					pulse::write_memblock(&mut ClientWriter(&mut client.outgoing), *channel, &chunk, 0)?;
					stream.sent_bytes += chunk.len() as u64;
				}
			}
		}
		Ok(())
	}
}

/// The name that a client gave itself.
fn client_application(client: &Client) -> Option<String> {
	log::prop_string(client.props.as_ref()?, pulse::Prop::ApplicationName)
}

#[cfg(test)]
mod tests {
	use std::process::Command;
	use std::time::Duration;

	use super::*;
	use crate::session::stream::audio::microphone::MicrophonePacket;

	/// A real PulseAudio client records the microphone: `parecord` (skipped when it is not
	/// installed) records a tone that arrives as Opus packets, and the client learns that an
	/// application records while it does.
	#[test]
	fn parecord_records_the_microphone() {
		if Command::new("parecord").arg("--version").output().is_err() {
			eprintln!("parecord is not installed; skipped");
			return;
		}
		let dir = tempfile::tempdir().unwrap();
		let socket = dir.path().join("native");
		let output = dir.path().join("recording.raw");
		let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

		let (frame_tx, _frame_rx) = crossbeam_channel::bounded(3);
		let (_frame_recycle_tx, frame_recycle_rx) = crossbeam_channel::bounded(3);
		let (microphone, handle) = Microphone::new();
		let stop = ShutdownManager::new();
		PulseServer::spawn(
			listener,
			AudioChannels::Stereo,
			10,
			frame_tx,
			frame_recycle_rx,
			Some(microphone),
			stop.clone(),
		)
		.unwrap();

		// The client: a 440 Hz tone, in packets of 10 ms.
		let sender = handle.clone();
		let feeding = std::thread::spawn(move || {
			let mut encoder =
				opus::Encoder::new(MICROPHONE_RATE, opus::Channels::Mono, opus::Application::Voip).unwrap();
			for sequence in 0..250u32 {
				let pcm: Vec<f32> = (0..480)
					.map(|n| {
						let t = (sequence as usize * 480 + n) as f32 / MICROPHONE_RATE as f32;
						0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
					})
					.collect();
				let data = encoder.encode_vec_float(&pcm, 1000).unwrap();
				sender.send(MicrophonePacket { sequence, data });
				std::thread::sleep(Duration::from_millis(10));
			}
		});

		let pactl = |args: &[&str]| {
			let output = Command::new("pactl")
				.arg(format!("--server=unix:{}", socket.display()))
				.args(args)
				.output()
				.unwrap();
			String::from_utf8_lossy(&output.stdout).into_owned()
		};
		if Command::new("pactl").arg("--version").output().is_ok() {
			assert!(pactl(&["info"]).contains(&format!("Default Source: {SOURCE_NAME}")));
			assert!(pactl(&["list", "sources", "short"]).contains(SOURCE_NAME));
		}

		let wanted = handle.wanted();
		assert_eq!(*wanted.borrow(), None);

		// Recordings of the session's playback fail, and do not open the client's microphone.
		for args in [
			&["--device=@DEFAULT_MONITOR@"][..],
			&["--device=moonshine.monitor"],
			&["--monitor-stream=0"],
		] {
			let status = Command::new("parecord")
				.arg(format!("--server=unix:{}", socket.display()))
				.args(args)
				.args(["--raw", "/dev/null"])
				.stderr(std::process::Stdio::null())
				.status()
				.unwrap();
			assert!(!status.success(), "parecord {args:?} recorded");
			assert_eq!(*wanted.borrow(), None, "parecord {args:?} opened the microphone");
		}

		let mut recorder = Command::new("parecord")
			.arg(format!("--server=unix:{}", socket.display()))
			.args(["--raw", "--format=s16le", "--rate=16000", "--channels=1"])
			.arg(&output)
			.spawn()
			.unwrap();
		std::thread::sleep(Duration::from_millis(1500));
		let recording = wanted.borrow().clone();
		recorder.kill().unwrap();
		recorder.wait().unwrap();
		std::thread::sleep(Duration::from_millis(200));
		let after = wanted.borrow().clone();
		feeding.join().unwrap();
		stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown).unwrap();

		assert!(recording.is_some(), "the client did not learn that parecord records");
		assert_eq!(after, None, "parecord stopped, but the microphone stays wanted");

		let bytes = std::fs::read(&output).unwrap();
		let samples: Vec<f32> = bytes
			.as_chunks::<2>()
			.0
			.iter()
			.map(|b| i16::from_le_bytes(*b) as f32 / 32768.0)
			.collect();
		assert!(samples.len() > 8000, "only {} samples recorded", samples.len());
		// The last half second: the jitter buffer has started, and the tone plays.
		let tail = &samples[samples.len() - 8000..];
		let rms = (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).sqrt();
		assert!(rms > 0.2, "the recording is too quiet (RMS {rms})");
	}
}
