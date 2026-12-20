use std::ffi::{CStr, CString};
use std::time;

use pulseaudio::protocol::{self as pulse, ClientInfoList};

use crate::session::stream::audio::buffer::PlaybackBuffer;
use crate::session::stream::audio::microphone::MICROPHONE_RATE;
use crate::session::stream::audio::pulse_server::{
	Client, ClientWriter, Error, PlaybackStream, RecordStream, SINK_INDEX, SINK_NAME, SOURCE_INDEX, SOURCE_NAME,
	ServerState, StreamState, microphone_spec, pop_missing,
};
use crate::session::stream::audio::record::RecordBuffer;
use crate::session::stream::audio::{AudioChannels, log};

pub(super) fn handle_command(
	client: &mut Client,
	server: &mut ServerState,
	seq: u32,
	cmd: pulse::Command,
) -> Result<(), Error> {
	tracing::trace!("got command [{}]: {:#?}", seq, cmd);

	match cmd {
		pulse::Command::Auth(pulse::AuthParams { version, .. }) => {
			let version = std::cmp::min(version, pulse::MAX_VERSION);
			client.protocol_version = version;
			tracing::trace!("client protocol version: {}", version);

			write_reply(
				client,
				seq,
				&pulse::AuthReply {
					version: pulse::MAX_VERSION,
					..Default::default()
				},
				client.protocol_version,
			)?;

			Ok(())
		},
		pulse::Command::SetClientName(props) => {
			client.props = Some(props);

			write_reply(
				client,
				seq,
				&pulse::SetClientNameReply { client_id: client.id },
				client.protocol_version,
			)?;

			Ok(())
		},
		pulse::Command::GetServerInfo => {
			write_reply(client, seq, &server.server_info, client.protocol_version)?;
			Ok(())
		},
		pulse::Command::GetClientInfo(id) => {
			let reply = pulse::ClientInfo {
				index: id,
				..Default::default()
			};
			write_reply(client, seq, &reply, client.protocol_version)?;
			Ok(())
		},
		pulse::Command::GetClientInfoList => {
			let reply: ClientInfoList = Vec::new();
			write_reply(client, seq, &reply, client.protocol_version)?;
			Ok(())
		},
		pulse::Command::GetCardInfo(_) => {
			pulse::write_error(
				&mut ClientWriter(&mut client.outgoing),
				seq,
				&pulse::PulseError::NoEntity,
			)?;
			Ok(())
		},
		pulse::Command::GetCardInfoList => {
			let reply: Vec<pulse::CardInfo> = Vec::new();
			write_reply(client, seq, &reply, client.protocol_version)?;
			Ok(())
		},
		pulse::Command::GetSinkInfo(_) => {
			write_reply(client, seq, &server.sinks[0], client.protocol_version)?;
			Ok(())
		},
		pulse::Command::GetSinkInfoList => {
			write_reply(client, seq, &server.sinks, client.protocol_version)?;
			Ok(())
		},
		pulse::Command::GetSourceInfo(params) => {
			if server.microphone && is_microphone(params.index, params.name.as_deref()) {
				let info = server.source_info(client_records(client));
				write_reply(client, seq, &info, client.protocol_version)?;
			} else {
				write_error(client, seq, pulse::PulseError::NoEntity)?;
			}
			Ok(())
		},
		pulse::Command::LookupSource(name) => {
			if server.microphone && is_microphone(None, Some(&name)) {
				write_reply(client, seq, &pulse::LookupReply(SOURCE_INDEX), client.protocol_version)?;
			} else {
				write_error(client, seq, pulse::PulseError::NoEntity)?;
			}
			Ok(())
		},
		pulse::Command::CreateRecordStream(params) => create_record_stream(client, server, seq, params),
		pulse::Command::DeleteRecordStream(channel) => {
			if let Some(stream) = client.record_streams.remove(&channel) {
				client.log_record_stream_closed(channel, &stream, "deleted by client");
			}
			ack(client, seq)
		},
		pulse::Command::CorkRecordStream(params) => {
			if let Some(stream) = client.record_streams.get_mut(&params.channel) {
				stream.corked = params.cork;
			}
			ack(client, seq)
		},
		pulse::Command::FlushRecordStream(channel) => {
			if let Some(stream) = client.record_streams.get_mut(&channel) {
				stream.buffer.clear();
			}
			ack(client, seq)
		},
		pulse::Command::GetRecordLatency(pulse::LatencyParams { channel, now }) => {
			if let Some(stream) = client.record_streams.get(&channel) {
				let reply = pulse::RecordLatency {
					sink_usec: 0,
					source_usec: 1_000_000 / server.clock_rate_hz as u64,
					playing: !stream.corked,
					local_time: now,
					remote_time: time::SystemTime::now(),
					write_offset: (stream.sent_bytes + stream.buffer.len() as u64) as i64,
					read_offset: stream.sent_bytes as i64,
				};
				write_reply(client, seq, &reply, client.protocol_version)?;
			} else {
				write_error(client, seq, pulse::PulseError::NoEntity)?;
			}
			Ok(())
		},
		pulse::Command::SetRecordStreamBufferAttr(params) => {
			if let Some(stream) = client.record_streams.get_mut(&params.index) {
				stream.buffer_attr = params.buffer_attr;
				configure_record_buffer(&mut stream.buffer_attr, &stream.buffer.spec(), server.tick_frames);
				let buffer_attr = stream.buffer_attr;
				write_reply(
					client,
					seq,
					&pulse::SetRecordStreamBufferAttrReply {
						buffer_attr,
						configured_source_latency: 1_000_000 / server.clock_rate_hz as u64,
					},
					client.protocol_version,
				)?;
			} else {
				write_error(client, seq, pulse::PulseError::NoEntity)?;
			}
			Ok(())
		},
		pulse::Command::UpdateRecordStreamProplist(_)
		| pulse::Command::RemoveRecordStreamProplist(_)
		| pulse::Command::SetRecordStreamName(_) => ack(client, seq),
		pulse::Command::SetSourceVolume(params) => {
			if server.microphone && is_microphone(params.device_index, params.device_name.as_deref()) {
				server.source_volume = average_linear(&params.volume);
			}
			ack(client, seq)
		},
		pulse::Command::SetSourceMute(params) => {
			if server.microphone && is_microphone(params.device_index, params.device_name.as_deref()) {
				server.source_muted = params.mute;
			}
			ack(client, seq)
		},
		pulse::Command::SetSourceOutputVolume(params) => {
			for stream in client.record_streams.values_mut() {
				if stream.stream_index == params.index {
					stream.volume = average_linear(&params.volume);
				}
			}
			ack(client, seq)
		},
		pulse::Command::SetSourceOutputMute(params) => {
			for stream in client.record_streams.values_mut() {
				if stream.stream_index == params.index {
					stream.muted = params.mute;
				}
			}
			ack(client, seq)
		},
		pulse::Command::GetSourceOutputInfoList => {
			let reply: pulse::SourceOutputInfoList = Vec::new();
			write_reply(client, seq, &reply, client.protocol_version)?;
			Ok(())
		},
		pulse::Command::GetSourceInfoList => {
			let reply: pulse::SourceInfoList = if server.microphone {
				vec![server.source_info(client_records(client))]
			} else {
				Vec::new()
			};
			write_reply(client, seq, &reply, client.protocol_version)?;
			Ok(())
		},
		pulse::Command::Subscribe(_) => {
			pulse::write_ack_message(&mut ClientWriter(&mut client.outgoing), seq)?;
			Ok(())
		},
		pulse::Command::CreatePlaybackStream(params) => {
			let mut stream_spec = params.sample_spec;
			if stream_spec.format == pulse::SampleFormat::Invalid
				&& let Some(format) = params.formats.iter().find_map(|f| match sample_spec_from_format(f) {
					Ok(ss) => Some(ss),
					Err(e) => {
						tracing::warn!("rejecting invalid format: {:#}", e);
						None
					},
				}) {
				stream_spec = format;
			}

			if !is_supported_format(stream_spec.format) {
				tracing::warn!("rejecting unsupported sample format {:?}", stream_spec.format);
				pulse::write_error(
					&mut ClientWriter(&mut client.outgoing),
					seq,
					&pulse::PulseError::NotSupported,
				)?;
				return Ok(());
			}

			// When fix_channels is set, the client expects the stream to be fixed
			// to the sink's channel configuration (used by winepulse for probing).
			let (stream_spec, stream_channel_map) = if params.flags.fix_channels {
				let mut fixed_spec = stream_spec;
				fixed_spec.channels = server.sink_spec.channels as u8;
				(fixed_spec, server.sink_spec.channels.map())
			} else {
				(stream_spec, params.channel_map)
			};

			let mut buffer_attr = params.buffer_attr;
			configure_buffer(&mut buffer_attr, &stream_spec);

			let target_length = buffer_attr.target_length;
			let flags = params.flags;

			let cvolume = params
				.cvolume
				.unwrap_or_else(|| pulse::ChannelVolume::norm(stream_spec.channels));
			let volume = cvolume_to_linear(&cvolume, server.sink_spec.channels);
			let muted = params.flags.start_muted == Some(true);

			let buffer =
				match PlaybackBuffer::new(stream_spec, stream_channel_map, server.sink_spec, server.clock_rate_hz) {
					Ok(buffer) => buffer,
					Err(err) => {
						tracing::warn!("rejecting playback stream: {err}");
						pulse::write_error(
							&mut ClientWriter(&mut client.outgoing),
							seq,
							&pulse::PulseError::NotSupported,
						)?;
						return Ok(());
					},
				};
			let mut stream = PlaybackStream {
				stream_index: server.next_stream_index,
				state: StreamState::Prebuffering(buffer_attr.pre_buffering as u64),
				buffer_attr,
				buffer,
				volume,
				muted,
				// Mirrors pa_memblockq_set_tlength: seed missing = tlength so the first
				// pop_missing() immediately issues the initial REQUEST for a full buffer-fill.
				missing: target_length as i64,
				requested: 0,
				played_bytes: 0,
				write_offset: 0,
				read_offset: 0,
				opened_at: time::Instant::now(),
			};

			if buffer_attr.pre_buffering == 0 || flags.start_corked {
				stream.state = StreamState::Corked;
			}

			let channel = server.next_playback_channel_index;
			server.next_playback_channel_index += 1;

			log::pulse_create_stream_cmd(
				client.stream_owner(channel),
				&params.props,
				stream_spec,
				server.sink_spec,
				flags,
				buffer_attr,
			);

			let stream_index = server.next_stream_index;
			server.next_stream_index += 1;

			client.playback_streams.insert(channel, stream);

			// Pop the initial missing demand so the wire reply carries the correct seeding
			// REQUEST size, mirroring PA's playback_stream_new() → pop_missing() call.
			let initial_req = {
				let stream = client.playback_streams.get_mut(&channel).unwrap();
				let in_prebuf = matches!(stream.state, StreamState::Prebuffering(_));
				let min_req = stream.buffer_attr.minimum_request_length as usize;
				pop_missing(&mut stream.missing, &mut stream.requested, min_req, in_prebuf)
			};

			let sink_name = CString::new(SINK_NAME).unwrap();
			let reply = pulse::CreatePlaybackStreamReply {
				channel,
				stream_index,
				sample_spec: stream_spec,
				channel_map: stream_channel_map,
				buffer_attr,
				requested_bytes: initial_req as u32,
				sink_name: Some(sink_name),
				format: server.default_format_info.clone(),
				stream_latency: 10000,
				..Default::default()
			};

			write_reply(client, seq, &reply, client.protocol_version)?;
			Ok(())
		},
		pulse::Command::DrainPlaybackStream(channel) => {
			if let Some(stream) = client.playback_streams.get_mut(&channel) {
				stream.state = StreamState::Draining(seq);
			} else {
				pulse::write_error(
					&mut ClientWriter(&mut client.outgoing),
					seq,
					&pulse::PulseError::NoEntity,
				)?;
			}
			Ok(())
		},
		pulse::Command::GetPlaybackLatency(pulse::LatencyParams { channel, now, .. }) => {
			if let Some(stream) = client.playback_streams.get_mut(&channel) {
				let reply = pulse::PlaybackLatency {
					sink_usec: 10000,
					source_usec: 0,
					playing: matches!(stream.state, StreamState::Playing),
					local_time: now,
					remote_time: time::SystemTime::now(),
					write_offset: stream.write_offset as i64,
					read_offset: stream.read_offset as i64,
					underrun_for: u64::MAX,
					playing_for: stream.played_bytes,
				};

				write_reply(client, seq, &reply, client.protocol_version)?;
			} else {
				pulse::write_error(
					&mut ClientWriter(&mut client.outgoing),
					seq,
					&pulse::PulseError::NoEntity,
				)?;
			}

			Ok(())
		},
		pulse::Command::UpdatePlaybackStreamProplist(_) => {
			pulse::write_ack_message(&mut ClientWriter(&mut client.outgoing), seq)?;
			Ok(())
		},
		pulse::Command::CorkPlaybackStream(params) => {
			if let Some(stream) = client.playback_streams.get_mut(&params.channel) {
				if params.cork {
					// Cork: pause the stream from any playing-like state.
					if matches!(stream.state, StreamState::Playing | StreamState::Prebuffering(_)) {
						stream.state = StreamState::Corked;
					}
				} else {
					// Uncork: resume from corked state.
					// Mirrors PA's PA_SINK_INPUT_MESSAGE_SET_STATE handler:
					//   prebuf_force() sets in_prebuf=true, then handle_seek() → pop_missing()
					//   immediately issues a seeding REQUEST from the command handler (not
					//   deferred to the audio clock) for low startup latency.
					if stream.state == StreamState::Corked {
						let buf_len = stream.buffer.len_bytes();
						let target = stream.buffer_attr.target_length as usize;
						let min_req = stream.buffer_attr.minimum_request_length as usize;

						// Reset accounting — any pre-cork in-flight requests are stale.
						stream.missing = (target.saturating_sub(buf_len)) as i64;
						stream.requested = 0;

						// pop_missing with in_prebuf=true bypasses the min_req gate,
						// ensuring an immediate REQUEST even when missing < min_req.
						let req = pop_missing(&mut stream.missing, &mut stream.requested, min_req, true);

						stream.state = if req > 0 {
							pulse::write_command_message(
								&mut ClientWriter(&mut client.outgoing),
								u32::MAX,
								&pulse::Command::Request(pulse::Request {
									channel: params.channel,
									length: req as u32,
								}),
								client.protocol_version,
							)?;
							StreamState::Prebuffering(req as u64)
						} else {
							StreamState::Playing
						};
					}
				}
			}

			pulse::write_ack_message(&mut ClientWriter(&mut client.outgoing), seq)?;
			Ok(())
		},
		pulse::Command::FlushPlaybackStream(channel) => {
			if let Some(stream) = client.playback_streams.get_mut(&channel) {
				stream.buffer.clear();
				// Discard all in-flight credit and accumulated demand, then re-seed
				// missing = target_length so pop_missing immediately issues a fresh
				// REQUEST on the next clock tick — mirroring PA's flush + handle_seek
				// path which calls pop_missing right after flushing the queue.
				stream.missing = stream.buffer_attr.target_length as i64;
				stream.requested = 0;
				stream.played_bytes = 0;
				stream.read_offset = stream.write_offset;
			}

			pulse::write_ack_message(&mut ClientWriter(&mut client.outgoing), seq)?;
			Ok(())
		},
		pulse::Command::Extension(_) => {
			pulse::write_error(
				&mut ClientWriter(&mut client.outgoing),
				seq,
				&pulse::PulseError::NoExtension,
			)?;
			Ok(())
		},
		pulse::Command::SetSinkInputVolume(params) => {
			for stream in client.playback_streams.values_mut() {
				if stream.stream_index == params.index {
					stream.volume = cvolume_to_linear(&params.volume, server.sink_spec.channels);
				}
			}
			pulse::write_ack_message(&mut ClientWriter(&mut client.outgoing), seq)?;
			Ok(())
		},
		pulse::Command::SetSinkInputMute(params) => {
			for stream in client.playback_streams.values_mut() {
				if stream.stream_index == params.index {
					stream.muted = params.mute;
				}
			}
			pulse::write_ack_message(&mut ClientWriter(&mut client.outgoing), seq)?;
			Ok(())
		},
		pulse::Command::SetSinkVolume(params) => {
			server.sink_volume = cvolume_to_linear(&params.volume, server.sink_spec.channels);
			pulse::write_ack_message(&mut ClientWriter(&mut client.outgoing), seq)?;
			Ok(())
		},
		pulse::Command::SetSinkMute(params) => {
			server.sink_muted = params.mute;
			pulse::write_ack_message(&mut ClientWriter(&mut client.outgoing), seq)?;
			Ok(())
		},
		pulse::Command::DeletePlaybackStream(channel) => {
			if let Some(stream) = client.playback_streams.remove(&channel) {
				client.log_stream_closed(channel, &stream, "deleted by client");
			}
			pulse::write_ack_message(&mut ClientWriter(&mut client.outgoing), seq)?;
			Ok(())
		},
		pulse::Command::LookupSink(name) => {
			let sink_name = CString::new(SINK_NAME).unwrap();
			if name == sink_name {
				write_reply(client, seq, &pulse::LookupReply(SINK_INDEX), client.protocol_version)?;
			} else {
				pulse::write_error(
					&mut ClientWriter(&mut client.outgoing),
					seq,
					&pulse::PulseError::NoEntity,
				)?;
			}
			Ok(())
		},
		pulse::Command::Stat => {
			write_reply(client, seq, &pulse::StatInfo::default(), client.protocol_version)?;
			Ok(())
		},
		pulse::Command::TriggerPlaybackStream(channel) => {
			if let Some(stream) = client.playback_streams.get_mut(&channel)
				&& matches!(stream.state, StreamState::Prebuffering(_))
			{
				stream.state = StreamState::Playing;
			}
			pulse::write_ack_message(&mut ClientWriter(&mut client.outgoing), seq)?;
			Ok(())
		},
		pulse::Command::PrebufPlaybackStream(channel) => {
			if let Some(stream) = client.playback_streams.get_mut(&channel)
				&& matches!(stream.state, StreamState::Playing)
			{
				stream.state = StreamState::Prebuffering(stream.buffer_attr.pre_buffering as u64);
				// Mirror the underflow re-entry path: seed missing so pop_missing
				// immediately issues a seeding REQUEST on the next clock tick, and
				// discard stale in-flight credit accumulated while Playing.
				stream.missing = stream.buffer_attr.pre_buffering as i64;
				stream.requested = 0;
			}
			pulse::write_ack_message(&mut ClientWriter(&mut client.outgoing), seq)?;
			Ok(())
		},
		pulse::Command::GetSinkInputInfo(index) => {
			let info = client
				.playback_streams
				.values()
				.find(|s| s.stream_index == index)
				.map(|s| sink_input_info_from_stream(s, client.id));

			if let Some(info) = info {
				write_reply(client, seq, &info, client.protocol_version)?;
			} else {
				pulse::write_error(
					&mut ClientWriter(&mut client.outgoing),
					seq,
					&pulse::PulseError::NoEntity,
				)?;
			}
			Ok(())
		},
		pulse::Command::GetSinkInputInfoList => {
			let list: pulse::SinkInputInfoList = client
				.playback_streams
				.values()
				.map(|s| sink_input_info_from_stream(s, client.id))
				.collect();
			write_reply(client, seq, &list, client.protocol_version)?;
			Ok(())
		},
		pulse::Command::SetPlaybackStreamBufferAttr(params) => {
			if let Some(stream) = client.playback_streams.get_mut(&params.index) {
				stream.buffer_attr = params.buffer_attr;
				let sample_spec = stream.buffer.stream_spec();
				configure_buffer(&mut stream.buffer_attr, &sample_spec);

				// Re-seed missing based on the new target so the next pop_missing()
				// issues a correctly-sized REQUEST.
				let new_target = stream.buffer_attr.target_length as usize;
				let buf_len = stream.buffer.len_bytes();
				stream.missing = (new_target.saturating_sub(buf_len + stream.requested)) as i64;

				let buffer_attr = stream.buffer_attr;
				write_reply(
					client,
					seq,
					&pulse::SetPlaybackStreamBufferAttrReply {
						buffer_attr,
						configured_sink_latency: 10000,
					},
					client.protocol_version,
				)?;
			} else {
				pulse::write_error(
					&mut ClientWriter(&mut client.outgoing),
					seq,
					&pulse::PulseError::NoEntity,
				)?;
			}
			Ok(())
		},
		pulse::Command::GetModuleInfoList => {
			let reply: pulse::ModuleInfoList = Vec::new();
			write_reply(client, seq, &reply, client.protocol_version)?;
			Ok(())
		},
		pulse::Command::GetSampleInfoList => {
			let reply: pulse::SampleInfoList = Vec::new();
			write_reply(client, seq, &reply, client.protocol_version)?;
			Ok(())
		},
		_ => {
			tracing::warn!("ignoring command {:?}", cmd.tag());
			pulse::write_error(
				&mut ClientWriter(&mut client.outgoing),
				seq,
				&pulse::PulseError::NotImplemented,
			)?;
			Ok(())
		},
	}
}

fn create_record_stream(
	client: &mut Client,
	server: &mut ServerState,
	seq: u32,
	params: pulse::RecordStreamParams,
) -> Result<(), Error> {
	if !server.microphone {
		tracing::info!("An application wants to record, but the microphone is off ([stream.audio] microphone).");
		return write_error(client, seq, pulse::PulseError::NoEntity);
	}
	let monitor = params
		.source_name
		.as_deref()
		.and_then(|name| name.to_str().ok())
		.is_some_and(|name| name.ends_with(".monitor") || name == "@DEFAULT_MONITOR@");
	if monitor || params.direct_on_input_index.is_some() {
		// Only the microphone exists: no app can record what the session plays. Such a request
		// must not open the client's microphone.
		tracing::info!(
			"Rejected a record stream of the session's playback (source {:?}, sink input {:?}).",
			params.source_name,
			params.direct_on_input_index
		);
		return write_error(client, seq, pulse::PulseError::NoEntity);
	}

	let mut spec = params.sample_spec;
	if spec.format == pulse::SampleFormat::Invalid
		&& let Some(format) = params.formats.iter().find_map(|f| sample_spec_from_format(f).ok())
	{
		spec = format;
	}
	let source = microphone_spec();
	if params.flags.fix_format {
		spec.format = source.format;
	}
	if params.flags.fix_rate {
		spec.sample_rate = source.sample_rate;
	}
	let channel_map = if params.flags.fix_channels || params.channel_map.num_channels() != spec.channels {
		if !params.flags.fix_channels && spec.channels != 1 {
			// An app that gives no usable map for its channels: copy the microphone into all.
			let mut map = pulse::ChannelMap::empty();
			for _ in 0..spec.channels {
				map.push(pulse::ChannelPosition::Mono);
			}
			map
		} else {
			spec.channels = 1;
			pulse::ChannelMap::mono()
		}
	} else {
		params.channel_map
	};

	if !is_supported_format(spec.format) {
		tracing::warn!(
			"Rejected a record stream with the unsupported sample format {:?}.",
			spec.format
		);
		return write_error(client, seq, pulse::PulseError::NotSupported);
	}
	let buffer = match RecordBuffer::new(spec, server.tick_frames) {
		Ok(buffer) => buffer,
		Err(e) => {
			tracing::warn!("Rejected a record stream: {e}");
			return write_error(client, seq, pulse::PulseError::NotSupported);
		},
	};

	let mut buffer_attr = params.buffer_attr;
	configure_record_buffer(&mut buffer_attr, &spec, server.tick_frames);

	let channel = server.next_record_channel_index;
	server.next_record_channel_index += 1;
	let stream_index = server.next_stream_index;
	server.next_stream_index += 1;

	log::pulse_create_record_stream_cmd(
		client.stream_owner(channel),
		&params.props,
		spec,
		params.source_name.as_deref(),
		params.flags,
		buffer_attr,
	);

	let application = log::prop_string(&params.props, pulse::Prop::ApplicationName);
	client.record_streams.insert(
		channel,
		RecordStream {
			stream_index,
			buffer_attr,
			buffer,
			corked: params.flags.start_corked,
			volume: params.cvolume.as_ref().map(average_linear).unwrap_or(1.0),
			muted: params.flags.start_muted == Some(true),
			sent_bytes: 0,
			application,
			opened_at: time::Instant::now(),
		},
	);

	let reply = pulse::CreateRecordStreamReply {
		channel,
		stream_index,
		buffer_attr,
		sample_spec: spec,
		channel_map,
		stream_latency: 1_000_000 / server.clock_rate_hz as u64,
		sink_index: SOURCE_INDEX,
		sink_name: Some(CString::new(SOURCE_NAME).unwrap()),
		suspended: false,
		format: pulse::FormatInfo {
			encoding: pulse::FormatEncoding::Pcm,
			props: pulse::Props::new(),
		},
	};
	write_reply(client, seq, &reply, client.protocol_version)
}

/// Whether a source index or name (none: the default) names the microphone.
fn is_microphone(index: Option<u32>, name: Option<&CStr>) -> bool {
	match (index, name) {
		(Some(index), _) => index == SOURCE_INDEX,
		(None, None) => true,
		(None, Some(name)) => name.to_bytes() == SOURCE_NAME.as_bytes() || name.to_bytes() == b"@DEFAULT_SOURCE@",
	}
}

/// Whether one of the client's record streams records now.
fn client_records(client: &Client) -> bool {
	client.record_streams.values().any(|s| !s.corked)
}

/// Mirrors PulseAudio's record buffer defaults: the app gets audio in fragments of
/// `fragment_size`, and at most `max_length` waits for it.
fn configure_record_buffer(attr: &mut pulse::stream::BufferAttr, spec: &pulse::SampleSpec, tick_frames: usize) {
	let frame_size = (spec.channels as usize * spec.format.bytes_per_sample()) as u32;
	let len_10ms = frame_size * spec.sample_rate / 100;
	// One clock tick of the stream: no fragment can come sooner.
	let tick = (frame_size as u64 * tick_frames as u64 * spec.sample_rate as u64 / MICROPHONE_RATE as u64)
		.max(frame_size as u64) as u32;

	if attr.max_length == u32::MAX || attr.max_length == 0 {
		attr.max_length = len_10ms * 200;
	} else {
		attr.max_length = attr.max_length.next_multiple_of(frame_size).min(len_10ms * 200);
	}

	if attr.fragment_size == u32::MAX || attr.fragment_size == 0 {
		attr.fragment_size = len_10ms * 2;
	}
	attr.fragment_size = attr
		.fragment_size
		.next_multiple_of(frame_size)
		.max(tick.next_multiple_of(frame_size))
		.min(attr.max_length);
}

fn write_error(client: &mut Client, seq: u32, error: pulse::PulseError) -> Result<(), Error> {
	pulse::write_error(&mut ClientWriter(&mut client.outgoing), seq, &error)?;
	Ok(())
}

fn ack(client: &mut Client, seq: u32) -> Result<(), Error> {
	pulse::write_ack_message(&mut ClientWriter(&mut client.outgoing), seq)?;
	Ok(())
}

fn average_linear(volume: &pulse::ChannelVolume) -> f32 {
	let channels = volume.channels();
	if channels.is_empty() {
		return 1.0;
	}
	channels.iter().map(|v| v.to_linear()).sum::<f32>() / channels.len() as f32
}

fn is_supported_format(format: pulse::SampleFormat) -> bool {
	matches!(
		format,
		pulse::SampleFormat::U8
			| pulse::SampleFormat::S16Le
			| pulse::SampleFormat::S16Be
			| pulse::SampleFormat::Float32Le
			| pulse::SampleFormat::Float32Be
			| pulse::SampleFormat::S32Le
			| pulse::SampleFormat::S32Be
			| pulse::SampleFormat::S24Le
			| pulse::SampleFormat::S24Be
	)
}

fn sample_spec_from_format(f: &pulse::FormatInfo) -> Result<pulse::SampleSpec, Error> {
	let format = f
		.props
		.get(pulse::Prop::FormatSampleFormat)
		.ok_or_else(|| -> Error { "missing sample format".into() })?;
	let rate = f
		.props
		.get(pulse::Prop::FormatRate)
		.ok_or_else(|| -> Error { "missing sample rate".into() })?;
	let channels = f
		.props
		.get(pulse::Prop::FormatChannels)
		.ok_or_else(|| -> Error { "missing channel count".into() })?;

	let format_str = sanitize_prop_str(format)?;
	let format = match format_str {
		"s16le" => pulse::SampleFormat::S16Le,
		"s16be" => pulse::SampleFormat::S16Be,
		"u8" => pulse::SampleFormat::U8,
		"s32le" => pulse::SampleFormat::S32Le,
		"s32be" => pulse::SampleFormat::S32Be,
		"s24le" => pulse::SampleFormat::S24Le,
		"s24be" => pulse::SampleFormat::S24Be,
		"float32le" => pulse::SampleFormat::Float32Le,
		"float32be" => pulse::SampleFormat::Float32Be,
		_ => return Err(format!("unsupported sample format: {format_str:?}").into()),
	};

	let rate = sanitize_prop_str(rate)?
		.parse()
		.map_err(|e| -> Error { format!("invalid sample rate {rate:?}: {e}").into() })?;

	let channels = sanitize_prop_str(channels)?
		.parse()
		.map_err(|e| -> Error { format!("invalid channel count {channels:?}: {e}").into() })?;

	Ok(pulse::SampleSpec {
		format,
		sample_rate: rate,
		channels,
	})
}

fn sanitize_prop_str(b: &[u8]) -> Result<&str, Error> {
	let s = CStr::from_bytes_with_nul(b).map_err(|e| -> Error { format!("invalid string: {e}").into() })?;
	let s = s
		.to_str()
		.map_err(|e| -> Error { format!("invalid utf-8: {e}").into() })?;
	Ok(s.trim_matches('"'))
}

pub(super) fn handle_stream_write(client: &mut Client, desc: pulse::Descriptor, payload: &[u8]) -> Result<(), Error> {
	let stream = client
		.playback_streams
		.get_mut(&desc.channel)
		.ok_or_else(|| -> Error { format!("invalid channel {}", desc.channel).into() })?;

	if desc.offset != 0 {
		tracing::warn!("seeking not supported, ignoring offset {}", desc.offset);
	}

	let buffer_len = stream.buffer.len_bytes();
	let remaining = (stream.buffer_attr.max_length as usize).saturating_sub(buffer_len);
	let payload = if payload.len() > remaining {
		pulse::write_command_message(
			&mut ClientWriter(&mut client.outgoing),
			u32::MAX,
			&pulse::Command::Overflow(payload.len().saturating_sub(remaining) as u32),
			client.protocol_version,
		)?;
		&payload[..remaining]
	} else {
		payload
	};

	if let StreamState::Prebuffering(n) = stream.state {
		let needed = n.saturating_sub(payload.len() as u64);
		if needed > 0 {
			stream.state = StreamState::Prebuffering(needed);
		} else {
			tracing::debug!("Starting playback for stream {}", desc.channel);
			pulse::write_command_message(
				&mut ClientWriter(&mut client.outgoing),
				u32::MAX,
				&pulse::Command::Started(desc.channel),
				client.protocol_version,
			)?;
			stream.state = StreamState::Playing;
		}
	}

	stream.buffer.write(payload);
	stream.requested = stream.requested.saturating_sub(payload.len());
	stream.write_offset += payload.len() as u64;

	Ok(())
}

fn configure_buffer(attr: &mut pulse::stream::BufferAttr, spec: &pulse::SampleSpec) {
	let sample_size = spec.format.bytes_per_sample();
	let frame_size = spec.channels as usize * sample_size;
	let len_10ms = (frame_size * spec.sample_rate as usize / 100) as u32;

	if attr.max_length == u32::MAX {
		attr.max_length = len_10ms * 20;
	} else {
		attr.max_length = attr.max_length.next_multiple_of(frame_size as u32).min(len_10ms * 100);
	}

	if attr.minimum_request_length == u32::MAX {
		attr.minimum_request_length = (len_10ms / 2).next_multiple_of(frame_size as u32);
	} else {
		attr.minimum_request_length = attr
			.minimum_request_length
			.next_multiple_of(frame_size as u32)
			.max(len_10ms / 2);
	}

	if attr.target_length == u32::MAX {
		attr.target_length = (len_10ms * 6)
			.next_multiple_of(attr.minimum_request_length)
			.min(attr.max_length);
	} else {
		attr.target_length = attr
			.target_length
			.next_multiple_of(attr.minimum_request_length)
			.max(len_10ms * 6)
			.min(attr.max_length);

		if attr.target_length < (attr.minimum_request_length * 2) {
			attr.target_length = attr.minimum_request_length * 2;
		}
	}

	if attr.pre_buffering == u32::MAX {
		attr.pre_buffering = attr.target_length;
	} else {
		attr.pre_buffering = attr
			.pre_buffering
			.next_multiple_of(attr.minimum_request_length)
			.min(attr.target_length);
	}

	// Mirrors PulseAudio's cap: a client that writes only in whole blocks can stop just short
	// of the target, so playback must start before the buffer is completely full.
	// A small max_length can push the target below minreq; never cap to 0, which would cork.
	let max_prebuf = (attr.target_length + frame_size as u32)
		.saturating_sub(attr.minimum_request_length)
		.max(frame_size as u32);
	attr.pre_buffering = attr.pre_buffering.min(max_prebuf);
}

fn write_reply<T: pulse::CommandReply + std::fmt::Debug>(
	client: &mut Client,
	seq: u32,
	reply: &T,
	version: u16,
) -> Result<(), Error> {
	tracing::trace!("sending reply [{}] ({}): {:#?}", seq, version, reply);
	pulse::write_reply_message(&mut ClientWriter(&mut client.outgoing), seq, reply, version)?;
	Ok(())
}

/// Convert a PulseAudio `ChannelVolume` to N linear gain values.
/// If the volume has fewer channels than `out_channels`, the last
/// volume value is repeated. If more, only the first `out_channels` are taken.
fn cvolume_to_linear(cv: &pulse::ChannelVolume, out_channels: AudioChannels) -> Vec<f32> {
	let vols = cv.channels();
	let n = out_channels as usize;
	(0..n)
		.map(|i| {
			if i < vols.len() {
				vols[i].to_linear()
			} else if !vols.is_empty() {
				vols[vols.len() - 1].to_linear()
			} else {
				1.0
			}
		})
		.collect()
}

pub(super) fn linear_to_cvolume(vol: &[f32]) -> pulse::ChannelVolume {
	let mut cv = pulse::ChannelVolume::empty();
	for &v in vol {
		cv.push(pulse::Volume::from_linear(v));
	}
	cv
}

fn sink_input_info_from_stream(stream: &PlaybackStream, client_id: u32) -> pulse::SinkInputInfo {
	let sample_spec = stream.buffer.stream_spec();
	pulse::SinkInputInfo {
		index: stream.stream_index,
		name: CString::new(format!("stream-{}", stream.stream_index)).unwrap(),
		client_index: Some(client_id),
		sink_index: SINK_INDEX,
		sample_spec,
		cvolume: linear_to_cvolume(&stream.volume),
		muted: stream.muted,
		corked: matches!(stream.state, StreamState::Corked),
		has_volume: true,
		volume_writable: true,
		..Default::default()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Celeste's SDL 2.0.14 writes only whole blocks. The 60 ms floor raises its target to
	/// a length that is not a multiple of its blocks, so it must not need a full target to start.
	#[test]
	fn prebuffering_starts_short_of_the_target() {
		let spec = pulse::SampleSpec {
			format: pulse::SampleFormat::S16Le,
			channels: 2,
			sample_rate: 48000,
		};
		let mut attr = pulse::stream::BufferAttr {
			max_length: u32::MAX,
			target_length: 8192,
			pre_buffering: u32::MAX,
			minimum_request_length: 2048,
			fragment_size: u32::MAX,
		};
		configure_buffer(&mut attr, &spec);

		assert_eq!(attr.target_length, 11520);
		assert_eq!(attr.pre_buffering, 11520 + 4 - 2048);
	}
}
