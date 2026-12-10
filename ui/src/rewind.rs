//! A connection with its first byte put back.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// A stream whose first byte was already read, and is read again before the rest.
///
/// The control panel reads the first byte to tell TLS from plain HTTP. A tailnet connection
/// cannot peek, so the byte is read and then replayed.
pub(crate) struct Rewind<S> {
	first: Option<u8>,
	inner: S,
}

impl<S> Rewind<S> {
	pub(crate) fn new(first: u8, inner: S) -> Self {
		Self {
			first: Some(first),
			inner,
		}
	}
}

impl<S: AsyncRead + Unpin> AsyncRead for Rewind<S> {
	fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
		if buf.remaining() > 0
			&& let Some(first) = self.first.take()
		{
			buf.put_slice(&[first]);
			return Poll::Ready(Ok(()));
		}
		Pin::new(&mut self.inner).poll_read(cx, buf)
	}
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Rewind<S> {
	fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
		Pin::new(&mut self.inner).poll_write(cx, buf)
	}

	fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Pin::new(&mut self.inner).poll_flush(cx)
	}

	fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Pin::new(&mut self.inner).poll_shutdown(cx)
	}

	fn poll_write_vectored(
		mut self: Pin<&mut Self>,
		cx: &mut Context<'_>,
		bufs: &[io::IoSlice<'_>],
	) -> Poll<io::Result<usize>> {
		Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
	}

	fn is_write_vectored(&self) -> bool {
		self.inner.is_write_vectored()
	}
}

#[cfg(test)]
mod tests {
	use tokio::io::AsyncReadExt;

	use super::*;

	#[tokio::test]
	async fn replays_the_first_byte() {
		let mut stream = Rewind::new(b'G', &b"ET /"[..]);
		let mut read = String::new();
		stream.read_to_string(&mut read).await.unwrap();
		assert_eq!(read, "GET /");
	}
}
