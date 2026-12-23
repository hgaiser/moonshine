//! `GET /bandwidth-probe?bytes=<n>` (`BandwidthProbeVersion` 1): a paired client times the
//! download of `n` bytes to measure the link before it picks a bitrate.
//!
//! The host stops writing after [`SEND_FOR`], so on a slow link the body ends early and the client
//! measures what arrived; the body is sent chunked for that reason.

use std::convert::Infallible;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use hyper::body::{Body, Frame, SizeHint};

pub(crate) const PATH: &str = "/bandwidth-probe";

/// `GET /pyrowave-bandwidth-probe`: the same with a size of its own, which the client wants
/// whole.
pub(crate) const PYROWAVE_PATH: &str = "/pyrowave-bandwidth-probe";

/// The size of the PyroWave probe (`PyroWaveBandwidthProbeBytes`).
pub(crate) const PYROWAVE_BYTES: usize = 32 * 1024 * 1024;

/// How long a client waits for the PyroWave probe.
const PYROWAVE_SEND_FOR: Duration = Duration::from_secs(30);

/// The version in `/serverinfo`.
pub(crate) const VERSION: u32 = 1;

/// What a request without `bytes` gets: Nightjar asks for 4 MiB.
const DEFAULT_BYTES: usize = 4 * 1024 * 1024;

/// The most a request gets.
pub(crate) const MAX_BYTES: usize = 64 * 1024 * 1024;

/// How long the host writes.
const SEND_FOR: Duration = Duration::from_secs(3);

/// The size of each write.
const CHUNK: usize = 64 * 1024;

/// The most unsent data a connection keeps in its socket. When the probe stops writing, the
/// link has only this and what is in flight left to carry, so the body ends soon after
/// [`SEND_FOR`] on a slow link too. The other answers are small, so the limit costs them nothing.
const UNSENT_BYTES: libc::c_int = 128 * 1024;

/// The most an HTTPS connection buffers before its socket, for the same reason.
pub(crate) const BUFFER_BYTES: usize = 64 * 1024;

/// Limit the unsent data of an HTTPS connection (`TCP_NOTSENT_LOWAT`).
pub(crate) fn limit_unsent(connection: &tokio::net::TcpStream) {
	use std::os::fd::AsRawFd;
	let value = UNSENT_BYTES;
	// SAFETY: the descriptor is the open socket of `connection`, and the option takes a c_int.
	let result = unsafe {
		libc::setsockopt(
			connection.as_raw_fd(),
			libc::IPPROTO_TCP,
			libc::TCP_NOTSENT_LOWAT,
			(&raw const value).cast(),
			std::mem::size_of::<libc::c_int>() as libc::socklen_t,
		)
	};
	if result != 0 {
		tracing::debug!(
			"Failed to limit a connection's unsent data: {}",
			std::io::Error::last_os_error()
		);
	}
}

/// The bytes a request asks for, within the limits; `None` for a value that is not a number.
pub(crate) fn requested(bytes: Option<&str>) -> Option<usize> {
	match bytes {
		None => Some(DEFAULT_BYTES),
		Some(text) => text.trim().parse::<usize>().ok().map(|n| n.clamp(1, MAX_BYTES)),
	}
}

/// The body of a probe: filler bytes until `remaining` are sent or the time is up.
pub(crate) struct Probe {
	remaining: usize,
	deadline: Instant,
	chunk: Bytes,
}

impl Probe {
	pub(crate) fn new(bytes: usize) -> Self {
		Self::until(bytes, Instant::now() + SEND_FOR)
	}

	pub(crate) fn pyrowave() -> Self {
		Self::until(PYROWAVE_BYTES, Instant::now() + PYROWAVE_SEND_FOR)
	}

	fn until(bytes: usize, deadline: Instant) -> Self {
		// Bytes that do not compress, should anything on the way try.
		let mut state = 0x9E37_79B9_7F4A_7C15_u64;
		let chunk = (0..CHUNK)
			.map(|_| {
				state ^= state << 13;
				state ^= state >> 7;
				state ^= state << 17;
				state as u8
			})
			.collect::<Vec<u8>>();
		Self {
			remaining: bytes,
			deadline,
			chunk: Bytes::from(chunk),
		}
	}
}

impl Body for Probe {
	type Data = Bytes;
	type Error = Infallible;

	fn poll_frame(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
		if self.remaining == 0 || Instant::now() >= self.deadline {
			self.remaining = 0;
			return Poll::Ready(None);
		}
		let n = self.remaining.min(CHUNK);
		self.remaining -= n;
		Poll::Ready(Some(Ok(Frame::data(self.chunk.slice(..n)))))
	}

	fn is_end_stream(&self) -> bool {
		self.remaining == 0
	}

	fn size_hint(&self) -> SizeHint {
		// At most the bytes left; it may end sooner.
		let mut hint = SizeHint::new();
		hint.set_upper(self.remaining as u64);
		hint
	}
}

#[cfg(test)]
mod tests {
	use http_body_util::BodyExt;

	use super::*;

	#[test]
	fn the_request_is_clamped() {
		assert_eq!(requested(None), Some(DEFAULT_BYTES));
		assert_eq!(requested(Some("4194304")), Some(4_194_304));
		assert_eq!(requested(Some("0")), Some(1));
		assert_eq!(requested(Some("999999999999")), Some(MAX_BYTES));
		assert_eq!(requested(Some("lots")), None);
	}

	#[tokio::test]
	async fn the_body_has_the_bytes_asked_for() {
		let body = Probe::new(CHUNK * 2 + 5).collect().await.expect("body").to_bytes();
		assert_eq!(body.len(), CHUNK * 2 + 5);
	}

	#[tokio::test]
	async fn the_body_ends_when_the_time_is_up() {
		let body = Probe::until(CHUNK * 4, Instant::now())
			.collect()
			.await
			.expect("body")
			.to_bytes();
		assert!(body.is_empty());
	}
}
