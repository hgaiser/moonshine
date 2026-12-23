//! The current session: everything that lives as long as one game does.

use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::time::SystemTime;

use async_shutdown::ShutdownManager;

use super::manager::{SessionPhase, SessionShutdownReason, StreamMove};
use super::{ActiveSession, InitializedSession, LaunchedSession, SessionContext, SessionKeysSender};
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::video::VideoStreamContext;

/// Where the session is in its lifecycle, with what each step needs.
pub(super) enum SessionState {
	/// Session initialized; compositor and app not yet started.
	Initialized(Box<InitializedSession>),
	/// Compositor and app launched; waiting for RTSP ANNOUNCE and PLAY.
	Launched {
		session: Box<LaunchedSession>,
		/// What the client asked for in its ANNOUNCE, for PLAY.
		announced: Option<Box<(VideoStreamContext, AudioStreamContext)>>,
	},
	/// Streams active.
	Active(Box<ActiveSession>),
	/// On its way to the next state: the call that starts it holds the session's parts.
	Changing,
}

pub(super) struct CurrentSession {
	/// Tells this session from the next one, for a call that waited without the lock.
	pub number: u64,
	pub state: SessionState,
	/// Stops the session's compositor and streams.
	pub stop: ShutdownManager<SessionShutdownReason>,
	/// Publishes a resuming client's keys to the running video, audio, and control streams.
	pub keys_tx: SessionKeysSender,
	/// Ends the session when a part of it stops unexpectedly.
	pub watchdog: Option<tokio::task::JoinHandle<()>>,
	/// Certificate fingerprint of the client that streams the session, if known.
	pub owner: Option<String>,
	/// The last move of the stream to another device (Continue here).
	pub moved: Option<StreamMove>,
	/// The inputs the owner's client may send ([`crate::clients::Permissions`] bits). The input
	/// handler shares it, so a resume by another device applies its own.
	pub input_permissions: Arc<AtomicU32>,
	pub started: SystemTime,
}

impl CurrentSession {
	/// The session's application and parameters, except while it changes its state.
	pub fn context(&self) -> Option<&SessionContext> {
		match &self.state {
			SessionState::Initialized(session) => Some(session.context()),
			SessionState::Launched { session, .. } => Some(session.context()),
			SessionState::Active(active) => Some(active.context()),
			SessionState::Changing => None,
		}
	}

	pub fn phase(&self) -> SessionPhase {
		match &self.state {
			SessionState::Initialized(_) => SessionPhase::Initialized,
			SessionState::Launched { .. } | SessionState::Changing => SessionPhase::Launched,
			SessionState::Active(_) => SessionPhase::Active,
		}
	}

	pub fn active(&self) -> Option<&ActiveSession> {
		match &self.state {
			SessionState::Active(active) => Some(active),
			_ => None,
		}
	}

	pub fn active_mut(&mut self) -> Option<&mut ActiveSession> {
		match &mut self.state {
			SessionState::Active(active) => Some(active),
			_ => None,
		}
	}

	/// End the session: first the application, which can take as long as the sandbox's stop
	/// timeout, then the compositor and the streams. Returns their shutdown, to wait for.
	pub fn end(self, reason: SessionShutdownReason) -> ShutdownManager<SessionShutdownReason> {
		let Self {
			state, stop, keys_tx, ..
		} = self;
		drop(keys_tx);
		drop(state);
		let _ = stop.trigger_shutdown(reason);
		stop
	}
}
