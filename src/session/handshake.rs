//! How a client gets into the running session: from its `/resume`, over its RTSP ANNOUNCE, to its
//! RTSP PLAY. The owner's client takes the running streams over ([`ResumeState`]); another device
//! gets streams of its own beside them ([`GuestHandshake`]).

use std::mem;
use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use tokio::sync::watch;

use super::manager::{GuestChoices, SessionShutdownReason};
use super::{ActiveSession, GuestDevice, SessionKeyData, SessionKeysSender};
use crate::clients::Permissions;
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

#[derive(Default)]
enum PendingResume {
	#[default]
	None,
	Staged(SessionKeyData),
	/// The client announced its streams.
	Announced(SessionKeyData, Box<(VideoStreamContext, AudioStreamContext)>),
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

	fn announce(&mut self, video: VideoStreamContext, audio: AudioStreamContext) -> Result<(), ()> {
		let keys = match mem::take(&mut self.pending) {
			PendingResume::Staged(keys) => keys,
			other => {
				self.pending = other;
				return Err(());
			},
		};
		// The capture keeps its size and rate, and the encoder follows them.
		let video = VideoStreamContext {
			width: self.video.width,
			height: self.video.height,
			fps: self.video.fps,
			fps_millihz: self.video.fps_millihz,
			..video
		};
		self.pending = PendingResume::Announced(keys, Box::new((video, audio)));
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

	/// The keys of the announced client, whose streams are the running ones from now on.
	fn take_announced(&mut self) -> Option<SessionKeyData> {
		match mem::take(&mut self.pending) {
			PendingResume::Announced(keys, streams) => {
				(self.video, self.audio) = *streams;
				Some(keys)
			},
			other => {
				self.pending = other;
				None
			},
		}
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
	) -> Result<(), ()> {
		if self.guest_handshake().is_some() {
			self.announce_guest(video, audio, ciphers)
		} else {
			self.announce_resume(video, audio, ciphers)
		}
	}

	fn announce_guest(
		&mut self,
		video: VideoStreamContext,
		audio: AudioStreamContext,
		ciphers: SessionCiphers,
	) -> Result<(), ()> {
		let guest = self.guest_handshake.as_mut().ok_or(())?;
		guest.keys_tx.send_modify(|keys| keys.ciphers = ciphers);
		guest.announced = Some((video, audio));
		tracing::debug!("Stream contexts of guest {} received via RTSP ANNOUNCE.", guest.name);
		Ok(())
	}

	/// The threads of the session's streams keep running and learn the client's address from its
	/// PINGs. PLAY applies the keys of its `/resume` and the streams of its ANNOUNCE.
	fn announce_resume(
		&mut self,
		video: VideoStreamContext,
		audio: AudioStreamContext,
		ciphers: SessionCiphers,
	) -> Result<(), ()> {
		self.resume
			.announce(video, audio)
			.map_err(|()| tracing::warn!("SetStreamContext rejected: no staged resume for active session"))?;
		tracing::info!("Resuming active session: accepting RTSP ANNOUNCE from reconnecting client.");
		self.resume.set_ciphers(ciphers);
		Ok(())
	}

	/// The recorder's tap on the running streams, when streams as `video` and `audio` say go on in
	/// the same clip.
	pub(super) fn tap_for(
		&self,
		video: &VideoStreamContext,
		audio: &AudioStreamContext,
	) -> Option<std::sync::Arc<crate::dvr::Tap>> {
		let clip = |video: &VideoStreamContext, audio: &AudioStreamContext| {
			(
				(
					video.video_format,
					video.dynamic_range,
					video.hdr_format,
					video.packed_444,
				),
				(video.chroma_sampling_type, video.max_reference_frames),
				(video.full_range, video.rec601, video.bitrate),
				(
					audio.codec,
					audio.audio_config.channels,
					audio.audio_config.high_quality,
				),
				audio.packet_duration_ms,
			)
		};
		let running = &self.resume;
		(clip(&running.video, &running.audio) == clip(video, audio))
			.then(|| running.video.dvr.clone())
			.flatten()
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
		let Some(keys) = self.resume.take_announced() else {
			tracing::warn!("StartSession rejected: no announced resume for active session");
			return Err(());
		};
		self.controls.video.set_context(self.resume.video.clone());
		keys_tx.send_replace(keys);
		self.audio_port.resume(&self.resume.audio)?;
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
	fn a_resume_takes_the_streams_it_announced_at_play() {
		let (video, audio) = stream_contexts(VideoFormat::Av1);
		let (mut next_video, next_audio) = stream_contexts(VideoFormat::H264);
		next_video.width = 1280;
		let mut resume = ResumeState::new(video, audio);
		// Not without a `/resume`.
		assert!(resume.announce(next_video.clone(), next_audio.clone()).is_err());
		resume.stage(keys(1));
		assert!(resume.take_announced().is_none());
		assert!(resume.announce(next_video, next_audio).is_ok());
		// The running stream keeps its format until PLAY.
		assert_eq!(resume.video.video_format, VideoFormat::Av1);
		assert_eq!(resume.take_announced().unwrap().remote_input_key_id, 1);
		assert_eq!(resume.video.video_format, VideoFormat::H264);
		// The capture keeps its size.
		assert_eq!(resume.video.width, 1920);
		assert!(resume.take_announced().is_none());
	}
}
