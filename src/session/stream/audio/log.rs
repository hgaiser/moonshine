use crate::session::stream::audio::{AudioCodec, AudioConfig, AudioStreamContext};

pub(crate) fn stream_start(ctx: &AudioStreamContext) {
	let AudioStreamContext {
		audio_config: AudioConfig {
			channels,
			channel_mask,
			high_quality,
			stream_config,
		},
		encrypt_audio,
		qos,
		packet_duration_ms,
		microphone_single_framing: _,
		codec,
		redundancy,
		dvr: _,
	} = ctx;
	if let AudioCodec::Pcm(_) = codec {
		tracing::info!(
			"Starting audio stream: ({channels} channels, mask {channel_mask:#x}), {codec}, {} µs packets, encryption {encrypt_audio}, QoS {qos}, repeats on loss {redundancy}.",
			ctx.packet_us(),
		);
		return;
	}
	let quality = if *high_quality { "high quality" } else { "low quality" };
	tracing::info!(
		"Starting audio stream: ({channels} channels, mask {channel_mask:#x}), {quality}, {} Opus stream(s) / {} coupled, {} bps, {packet_duration_ms}ms packets, encryption {encrypt_audio}, QoS {qos}, repeats on loss {redundancy}.",
		stream_config.streams,
		stream_config.coupled_streams,
		stream_config.bitrate,
	);
}
