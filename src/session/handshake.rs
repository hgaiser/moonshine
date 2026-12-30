//! How a client gets into the running session: from its `/resume`, over its RTSP ANNOUNCE, to its
//! RTSP PLAY. The owner's client takes the running streams over ([`ResumeState`]); another device
//! gets streams of its own beside them ([`GuestHandshake`]).

use std::mem;
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use tokio::sync::watch;

use super::manager::{GuestChoices, SessionShutdownReason, StreamContextError};
use super::{ActiveSession, GuestDevice, SessionKeyData, SessionKeysSender};
use crate::clients::Permissions;
use crate::extensions::HdrFormat;
use crate::network_link::is_jumbo;
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::cipher::SessionCiphers;
use crate::session::stream::client_ids::ClientIds;
use crate::session::stream::control::GuestPermission;
use crate::session::stream::control::guests::GuestMedia;
use crate::session::stream::video::VideoStreamContext;

/// How long a joining device has for its RTSP handshake.
pub(crate) const GUEST_HANDSHAKE: Duration = Duration::from_secs(20);

/// A device that joins the running game beside the owner's, between its `/resume` and its PLAY.
pub(super) struct GuestHandshake {
	/// Its number in the guest list.
	pub id: u32,
	/// The device's name.
	pub name: String,
	/// What it may do as a guest; `None` streams with the device's own permissions.
	pub permission: Option<GuestPermission>,
	/// What the device may do.
	pub permissions: Permissions,
	/// The certificate fingerprint of the device.
	pub fingerprint: String,
	pub choices: GuestChoices,
	keys_tx: SessionKeysSender,
	/// What the device asked for in its ANNOUNCE.
	announced: Option<(VideoStreamContext, AudioStreamContext)>,
	/// A handshake that takes longer than [`GUEST_HANDSHAKE`] is given up.
	since: Instant,
}

impl GuestHandshake {
	pub fn new(
		id: u32,
		name: &str,
		permission: Option<GuestPermission>,
		permissions: Permissions,
		fingerprint: &str,
		choices: GuestChoices,
		keys: &SessionKeyData,
	) -> Self {
		Self {
			id,
			name: name.to_string(),
			permission,
			permissions,
			fingerprint: fingerprint.to_string(),
			choices,
			keys_tx: watch::channel(keys.clone()).0,
			announced: None,
			since: Instant::now(),
		}
	}

	/// The device whose streams start. Its input goes as far as its guest permission does.
	fn device(&self) -> GuestDevice {
		// A microphone alone sends no input.
		let device_input = match self.choices.media {
			GuestMedia::MicOnly => 0,
			_ => self.permissions.0 & Permissions::SESSION,
		};
		let input = match self.permission {
			Some(permission) => {
				tracing::info!("Guest {} joins with the {permission:?} permission.", self.name);
				device_input & permission.input()
			},
			None => {
				tracing::info!(
					"Device {} streams beside the owner with its own permissions.",
					self.name
				);
				device_input
			},
		};
		GuestDevice {
			id: self.id,
			name: self.name.clone(),
			device_input,
			input,
			media: self.choices.media,
			gamepad: self.choices.gamepad,
			fingerprint: self.fingerprint.clone(),
			second_screen: self.choices.second_screen,
		}
	}
}

#[derive(Debug, PartialEq, Eq)]
enum ResumeAnnounceError {
	NoStagedResume,
	Mismatch(String),
}

#[derive(Default)]
enum PendingResume {
	#[default]
	None,
	Staged(SessionKeyData),
	/// The client announced streams that fit, with this video packet size.
	Announced(SessionKeyData, usize),
}

/// Tracks the running stream parameters and any resuming client's keys held between
/// `/resume`, RTSP ANNOUNCE, and RTSP PLAY.
pub(super) struct ResumeState {
	pub video: VideoStreamContext,
	pub audio: AudioStreamContext,
	pending: PendingResume,
}

impl ResumeState {
	pub fn new(video: VideoStreamContext, audio: AudioStreamContext) -> Self {
		Self {
			video,
			audio,
			pending: PendingResume::None,
		}
	}

	pub fn stage(&mut self, keys: SessionKeyData) {
		self.pending = PendingResume::Staged(keys);
	}

	pub fn clear(&mut self) {
		self.pending = PendingResume::None;
	}

	fn announce(&mut self, video: &VideoStreamContext, audio: &AudioStreamContext) -> Result<(), ResumeAnnounceError> {
		let keys = match mem::take(&mut self.pending) {
			PendingResume::Staged(keys) => keys,
			other => {
				self.pending = other;
				return Err(ResumeAnnounceError::NoStagedResume);
			},
		};
		if let Some(mismatch) = self.mismatch(video, audio) {
			return Err(ResumeAnnounceError::Mismatch(mismatch));
		}
		self.pending = PendingResume::Announced(keys, video.packet_size);
		Ok(())
	}

	/// The keys of the client that resumes the session, until PLAY applies them.
	fn pending_keys(&self) -> Option<&SessionKeyData> {
		match &self.pending {
			PendingResume::Staged(keys) | PendingResume::Announced(keys, _) => Some(keys),
			PendingResume::None => None,
		}
	}

	/// The ciphers that the announced client picked, for its keys.
	fn set_ciphers(&mut self, ciphers: SessionCiphers) {
		if let PendingResume::Announced(keys, _) = &mut self.pending {
			keys.ciphers = ciphers;
		}
	}

	/// The keys of the announced client, whose video packet size is the running one from now on.
	fn take_announced(&mut self) -> Option<SessionKeyData> {
		match mem::take(&mut self.pending) {
			PendingResume::Announced(keys, packet_size) => {
				self.video.packet_size = packet_size;
				Some(keys)
			},
			other => {
				self.pending = other;
				None
			},
		}
	}

	/// Why a resuming Moonlight client cannot use the running streams, if it cannot. The encoders
	/// and packetizers keep the settings they started with, and another client (or a browser)
	/// may have started them. Only the size of the video packets can change, as a client's network
	/// does, but not from or to jumbo packets: those need a link that carries them.
	fn mismatch(&self, video: &VideoStreamContext, audio: &AudioStreamContext) -> Option<String> {
		let (running, running_audio) = (&self.video, &self.audio);
		let differences = [
			(running.video_format != video.video_format)
				.then(|| format!("codec {:?} (asked: {:?})", running.video_format, video.video_format)),
			(running.dynamic_range != video.dynamic_range).then(|| {
				format!(
					"dynamic range {:?} (asked: {:?})",
					running.dynamic_range, video.dynamic_range
				)
			}),
			// Dolby Vision and HDR10+ are HDR10 for a client that does not know them.
			(running.hdr_format != video.hdr_format
				&& (running.hdr_format, video.hdr_format) != (HdrFormat::DolbyVision, HdrFormat::Pq))
				.then(|| format!("HDR format {:?} (asked: {:?})", running.hdr_format, video.hdr_format)),
			(running.packed_444 != video.packed_444)
				.then(|| format!("packed 4:4:4 {} (asked: {})", running.packed_444, video.packed_444)),
			(running.chroma_sampling_type != video.chroma_sampling_type).then(|| {
				format!(
					"chroma {:?} (asked: {:?})",
					running.chroma_sampling_type, video.chroma_sampling_type
				)
			}),
			(running.packet_size != video.packet_size
				&& (is_jumbo(running.packet_size) || is_jumbo(video.packet_size)))
			.then(|| format!("packet size {} (asked: {})", running.packet_size, video.packet_size)),
			(running.encrypt_video != video.encrypt_video).then(|| {
				format!(
					"video encryption {} (asked: {})",
					running.encrypt_video, video.encrypt_video
				)
			}),
			(running_audio.encrypt_audio != audio.encrypt_audio).then(|| {
				format!(
					"audio encryption {} (asked: {})",
					running_audio.encrypt_audio, audio.encrypt_audio
				)
			}),
			(running_audio.codec != audio.codec)
				.then(|| format!("audio codec {} (asked: {})", running_audio.codec, audio.codec)),
			(running_audio.audio_config.channels != audio.audio_config.channels
				|| running_audio.audio_config.high_quality != audio.audio_config.high_quality)
				.then(|| {
					format!(
						"audio {:?} (high quality {}) (asked: {:?}, high quality {})",
						running_audio.audio_config.channels,
						running_audio.audio_config.high_quality,
						audio.audio_config.channels,
						audio.audio_config.high_quality
					)
				}),
		];
		let differences: Vec<String> = differences.into_iter().flatten().collect();
		(!differences.is_empty()).then(|| differences.join(", "))
	}
}

impl ActiveSession {
	/// The joining guest, while its handshake has time left.
	pub(super) fn guest_handshake(&mut self) -> Option<&mut GuestHandshake> {
		if (self.guest_handshake.as_ref()).is_some_and(|guest| guest.since.elapsed() >= GUEST_HANDSHAKE) {
			tracing::info!("A joining guest's handshake took too long.");
			self.guest_handshake = None;
		}
		self.guest_handshake.as_mut()
	}

	/// The stream IDs of the client whose handshake runs, if one does.
	pub(super) fn handshake_ids(&mut self) -> Option<ClientIds> {
		if let Some(guest) = self.guest_handshake() {
			return Some(guest.keys_tx.borrow().ids);
		}
		self.resume.pending_keys().map(|keys| keys.ids)
	}

	/// The ANNOUNCE of a client that gets into the running session.
	pub(super) fn announce(
		&mut self,
		video: VideoStreamContext,
		audio: AudioStreamContext,
		ciphers: SessionCiphers,
	) -> Result<(), StreamContextError> {
		if self.guest_handshake().is_some() {
			self.announce_guest(video, audio, ciphers)
				.map_err(|()| StreamContextError::Rejected)
		} else {
			self.announce_resume(&video, &audio, ciphers)
		}
	}

	fn announce_guest(
		&mut self,
		video: VideoStreamContext,
		audio: AudioStreamContext,
		ciphers: SessionCiphers,
	) -> Result<(), ()> {
		if let Some(mismatch) = self.guest_mismatch(&video, &audio) {
			tracing::warn!("A guest cannot join: the running stream differs from what it asks for: {mismatch}.");
			self.guest_handshake = None;
			return Err(());
		}
		let guest = self.guest_handshake.as_mut().ok_or(())?;
		guest.keys_tx.send_modify(|keys| keys.ciphers = ciphers);
		guest.announced = Some((video, audio));
		tracing::debug!("Stream contexts of guest {} received via RTSP ANNOUNCE.", guest.name);
		Ok(())
	}

	/// The streams of the session keep running and learn the client's address from its PINGs. PLAY
	/// applies the keys of its `/resume`, so nothing of the ANNOUNCE is kept but its ciphers and its
	/// video packet size. A client that asks for a stream that differs from the running one is refused.
	fn announce_resume(
		&mut self,
		video: &VideoStreamContext,
		audio: &AudioStreamContext,
		ciphers: SessionCiphers,
	) -> Result<(), StreamContextError> {
		match self.resume.announce(video, audio) {
			Ok(()) => {
				tracing::info!("Resuming active session: accepting RTSP ANNOUNCE from reconnecting client.");
				self.resume.set_ciphers(ciphers);
				Ok(())
			},
			Err(ResumeAnnounceError::NoStagedResume) => {
				tracing::warn!("SetStreamContext rejected: no staged resume for active session");
				Err(StreamContextError::Rejected)
			},
			Err(ResumeAnnounceError::Mismatch(mismatch)) => {
				tracing::warn!(
					"A client cannot resume the session: the running stream differs from what it asks for: {mismatch}. Stop the session first."
				);
				Err(StreamContextError::ResumeMismatch(mismatch))
			},
		}
	}

	/// The PLAY of a client that announced its streams. `keys` go to the running streams.
	pub(super) fn play(
		&mut self,
		keys: &SessionKeysSender,
		stop: &ShutdownManager<SessionShutdownReason>,
	) -> Result<(), ()> {
		if self.guest_handshake().is_some() {
			self.play_guest(stop)
		} else {
			self.play_resume(keys)
		}
	}

	fn play_guest(&mut self, stop: &ShutdownManager<SessionShutdownReason>) -> Result<(), ()> {
		let mut guest = self.guest_handshake.take().ok_or(())?;
		let Some((video, audio)) = guest.announced.take() else {
			tracing::warn!("Guest {} sent PLAY without ANNOUNCE.", guest.name);
			return Err(());
		};
		// A paused game shows a guest nothing, and a guest keeps it from pausing.
		self.quick_suspend().resume(&format!("Guest {}'s arrival", guest.name));
		self.start_guest(guest.device(), guest.keys_tx.subscribe(), video, audio, stop)
	}

	fn play_resume(&mut self, keys_tx: &SessionKeysSender) -> Result<(), ()> {
		let running_size = self.resume.video.packet_size;
		let Some(keys) = self.resume.take_announced() else {
			tracing::warn!("StartSession rejected: no announced resume for active session");
			return Err(());
		};
		let packet_size = self.resume.video.packet_size;
		if packet_size != running_size {
			tracing::info!("The resuming client takes video packets of {packet_size} bytes (was {running_size}).");
		}
		self.controls.video.set_packet_size(packet_size);
		keys_tx.send_replace(keys);
		// A Moonlight client takes the session over from a browser.
		self.attach_gamestream();
		// The reconnecting client is a fresh Moonlight session that expects frame numbers to start
		// at 1, so reset the video frame counters and force an IDR; otherwise it sees the running
		// counter as a huge frame gap and reports a poor connection. The reset fires on the client's
		// first video PING, once its new address is known.
		self.reset_video_stream();
		tracing::info!("Resuming active session: applying resume keys and resetting video frame counter.");
		Ok(())
	}

	/// Whether a guest can join with these streams, and why not. A guest gets its own encoders on
	/// the session's capture and sound, so only what those fix has to match: the dynamic range,
	/// the audio layout and the codec of the sound.
	fn guest_mismatch(&self, video: &VideoStreamContext, audio: &AudioStreamContext) -> Option<String> {
		let (running, running_audio) = (&self.resume.video, &self.resume.audio);
		let differences = [
			(running.dynamic_range != video.dynamic_range).then(|| {
				format!(
					"dynamic range {:?} (asked: {:?})",
					running.dynamic_range, video.dynamic_range
				)
			}),
			(running_audio.codec != audio.codec)
				.then(|| format!("audio codec {} (asked: {})", running_audio.codec, audio.codec)),
			(running_audio.audio_config.channels != audio.audio_config.channels
				|| running_audio.audio_config.high_quality != audio.audio_config.high_quality)
				.then(|| {
					format!(
						"audio {:?} (asked: {:?})",
						running_audio.audio_config.channels, audio.audio_config.channels
					)
				}),
		];
		let differences: Vec<String> = differences.into_iter().flatten().collect();
		(!differences.is_empty()).then(|| differences.join(", "))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::stream::video::VideoFormat;

	fn keys(id: i64) -> SessionKeyData {
		SessionKeyData::new(vec![0x42; 16], id)
	}

	fn stream_contexts(video_format: VideoFormat) -> (VideoStreamContext, AudioStreamContext) {
		(
			VideoStreamContext {
				width: 1920,
				height: 1080,
				fps: 60,
				fps_millihz: 60_000,
				packet_size: 1392,
				bitrate: 20_000,
				minimum_fec_packets: 2,
				video_format,
				max_reference_frames: 1,
				encrypt_video: true,
				..Default::default()
			},
			AudioStreamContext {
				packet_duration_ms: 5,
				encrypt_audio: true,
				..Default::default()
			},
		)
	}

	#[test]
	fn announce_without_staged_resume_returns_no_staged_resume() -> Result<(), &'static str> {
		let (video, audio) = stream_contexts(VideoFormat::Av1);
		let (mismatched_video, mismatched_audio) = stream_contexts(VideoFormat::H264);
		let mut resume = ResumeState::new(video.clone(), audio.clone());
		assert_eq!(
			resume.announce(&mismatched_video, &mismatched_audio),
			Err(ResumeAnnounceError::NoStagedResume)
		);

		resume.stage(keys(1));
		resume
			.announce(&video, &audio)
			.map_err(|_| "first announce should succeed")?;
		assert_eq!(
			resume.announce(&mismatched_video, &mismatched_audio),
			Err(ResumeAnnounceError::NoStagedResume)
		);
		assert_eq!(
			resume
				.take_announced()
				.ok_or("announced resume should remain intact")?
				.remote_input_key_id,
			1
		);
		Ok(())
	}

	#[test]
	fn announce_mismatch_clears_staged_resume() {
		let (video, audio) = stream_contexts(VideoFormat::Av1);
		let (mismatched_video, mismatched_audio) = stream_contexts(VideoFormat::H264);
		let mut resume = ResumeState::new(video.clone(), audio.clone());
		resume.stage(keys(1));
		assert!(matches!(
			resume.announce(&mismatched_video, &mismatched_audio),
			Err(ResumeAnnounceError::Mismatch(msg)) if msg.contains("codec")
		));
		assert!(resume.take_announced().is_none());
		assert_eq!(
			resume.announce(&video, &audio),
			Err(ResumeAnnounceError::NoStagedResume)
		);
	}

	#[test]
	fn resume_requires_announce_before_play() -> Result<(), &'static str> {
		let (video, audio) = stream_contexts(VideoFormat::Av1);
		let mut resume = ResumeState::new(video.clone(), audio.clone());
		resume.stage(keys(1));
		assert!(resume.take_announced().is_none());

		resume.announce(&video, &audio).map_err(|_| "announce should succeed")?;
		assert_eq!(
			resume
				.take_announced()
				.ok_or("expected announced keys")?
				.remote_input_key_id,
			1
		);
		assert!(resume.take_announced().is_none());
		Ok(())
	}

	#[test]
	fn a_resume_can_change_the_packet_size() {
		let (video, audio) = stream_contexts(VideoFormat::Hevc);
		let asks = |packet_size| VideoStreamContext {
			packet_size,
			..video.clone()
		};
		let mut resume = ResumeState::new(asks(992), audio.clone());
		for size in [1360, 992, 992] {
			let before = resume.video.packet_size;
			resume.stage(keys(1));
			assert_eq!(resume.announce(&asks(size), &audio), Ok(()));
			// The running stream keeps its size until PLAY.
			assert_eq!(resume.video.packet_size, before);
			assert!(resume.take_announced().is_some());
			assert_eq!(resume.video.packet_size, size);
		}
	}

	#[test]
	fn a_resume_that_stops_before_play_keeps_the_packet_size() {
		let (video, audio) = stream_contexts(VideoFormat::Hevc);
		let asked = VideoStreamContext {
			packet_size: 992,
			..video.clone()
		};
		let mut resume = ResumeState::new(video, audio.clone());
		resume.stage(keys(1));
		assert_eq!(resume.announce(&asked, &audio), Ok(()));
		resume.clear();
		assert!(resume.take_announced().is_none());
		assert_eq!(resume.video.packet_size, 1392);
	}

	#[test]
	fn a_resume_cannot_change_from_or_to_jumbo_packets() {
		let (video, audio) = stream_contexts(VideoFormat::PyroWave);
		let asks = |packet_size| VideoStreamContext {
			packet_size,
			..video.clone()
		};
		for (running, asked) in [(1392, 8192), (8192, 1392), (8192, 4096)] {
			let mut resume = ResumeState::new(asks(running), audio.clone());
			resume.stage(keys(1));
			assert!(matches!(
				resume.announce(&asks(asked), &audio),
				Err(ResumeAnnounceError::Mismatch(message)) if message.contains("packet size")
			));
			assert_eq!(resume.video.packet_size, running);
		}
		let mut resume = ResumeState::new(asks(8192), audio.clone());
		resume.stage(keys(1));
		assert_eq!(resume.announce(&asks(8192), &audio), Ok(()));
	}
}
