use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[cfg(feature = "tailscale")]
use crate::tailnet::Tailnet;

/// A TCP listener on the native stack that also accepts on the tailnet.
///
/// The tailnet side listens on the same port and attaches in the background
/// once the node runs, so a listener made at startup picks up the tailnet
/// whenever it comes up. Errors on the tailnet side only stop that side.
pub struct Listener {
	native: tokio::net::TcpListener,
	#[cfg(feature = "tailscale")]
	tailnet: Option<TailnetAccept>,
}

/// The tailnet side of a [`Listener`]: connections that a background task accepts.
#[cfg(feature = "tailscale")]
struct TailnetAccept {
	connections: tokio::sync::mpsc::Receiver<(tailscale::netstack::TcpStream, SocketAddr)>,
	task: tokio::task::JoinHandle<()>,
}

#[cfg(feature = "tailscale")]
impl Drop for TailnetAccept {
	fn drop(&mut self) {
		self.task.abort();
	}
}

impl Listener {
	/// Bind a native listener on `addr`, plus the tailnet when it runs.
	pub async fn bind(addr: impl tokio::net::ToSocketAddrs) -> io::Result<Self> {
		Ok(Self::new(tokio::net::TcpListener::bind(addr).await?))
	}

	/// Serve the tailnet as well as `native`, on the same port.
	///
	/// Must be called from within a Tokio runtime.
	pub fn new(native: tokio::net::TcpListener) -> Self {
		#[cfg(feature = "tailscale")]
		{
			let port = native.local_addr().map(|address| address.port()).unwrap_or(0);
			Self {
				native,
				tailnet: Some(TailnetAccept::spawn(port)),
			}
		}
		#[cfg(not(feature = "tailscale"))]
		Self { native }
	}

	/// Serve `native` only, never the tailnet.
	pub fn native_only(native: tokio::net::TcpListener) -> Self {
		Self {
			native,
			#[cfg(feature = "tailscale")]
			tailnet: None,
		}
	}

	/// Accept a connection from either stack. Errors come from the native side.
	pub async fn accept(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
		#[cfg(feature = "tailscale")]
		if let Some(tailnet) = &mut self.tailnet {
			return tokio::select! {
				accepted = self.native.accept() => accepted.map(|(stream, peer)| (TcpStream::Native(stream), peer)),
				Some((stream, peer)) = tailnet.connections.recv() => Ok((TcpStream::Tailnet(stream), peer)),
			};
		}
		self.native
			.accept()
			.await
			.map(|(stream, peer)| (TcpStream::Native(stream), peer))
	}

	/// The native listener's address.
	pub fn local_addr(&self) -> io::Result<SocketAddr> {
		self.native.local_addr()
	}
}

#[cfg(feature = "tailscale")]
impl TailnetAccept {
	/// Listen on the tailnet on `port` once the node runs.
	fn spawn(port: u16) -> Self {
		let (tx, connections) = tokio::sync::mpsc::channel(16);
		let task = tokio::spawn(async move {
			let Some(device) = Tailnet::current().wait_device().await else {
				return;
			};
			let address = SocketAddr::new(device.ipv4().into(), port);
			let listener = match device.device().tcp_listen(address).await {
				Ok(listener) => listener,
				Err(e) => {
					tracing::warn!("Failed to listen on the tailnet, port {port}: {e}");
					return;
				},
			};
			tracing::debug!("Listening on the tailnet, port {port}.");
			loop {
				match listener.accept().await {
					Ok(stream) => {
						let peer = stream.remote_addr();
						if tx.send((stream, peer)).await.is_err() {
							return;
						}
					},
					Err(e) => {
						tracing::warn!("Failed to accept on the tailnet, port {port}: {e}");
						return;
					},
				}
			}
		});
		Self { connections, task }
	}
}

/// A TCP connection on either stack.
pub enum TcpStream {
	Native(tokio::net::TcpStream),
	#[cfg(feature = "tailscale")]
	Tailnet(tailscale::netstack::TcpStream),
}

impl TcpStream {
	/// Whether the connection came in over the tailnet.
	pub fn is_tailnet(&self) -> bool {
		!matches!(self, Self::Native(_))
	}

	pub fn local_addr(&self) -> io::Result<SocketAddr> {
		match self {
			Self::Native(stream) => stream.local_addr(),
			#[cfg(feature = "tailscale")]
			Self::Tailnet(stream) => Ok(stream.local_addr()),
		}
	}

	pub fn peer_addr(&self) -> io::Result<SocketAddr> {
		match self {
			Self::Native(stream) => stream.peer_addr(),
			#[cfg(feature = "tailscale")]
			Self::Tailnet(stream) => Ok(stream.remote_addr()),
		}
	}
}

macro_rules! forward {
	($self:ident, $stream:ident => $call:expr) => {
		match $self.get_mut() {
			TcpStream::Native($stream) => $call,
			#[cfg(feature = "tailscale")]
			TcpStream::Tailnet($stream) => $call,
		}
	};
}

impl AsyncRead for TcpStream {
	fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
		forward!(self, stream => Pin::new(stream).poll_read(cx, buf))
	}
}

impl AsyncWrite for TcpStream {
	fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
		forward!(self, stream => Pin::new(stream).poll_write(cx, buf))
	}

	fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		forward!(self, stream => Pin::new(stream).poll_flush(cx))
	}

	fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		forward!(self, stream => Pin::new(stream).poll_shutdown(cx))
	}
}

/// A UDP socket on the native stack that also serves the tailnet.
///
/// When the node runs at bind time, a tailnet socket is bound on the same
/// port. Datagrams are received from both; a reply goes out on the side its
/// peer last sent from, so a client is answered over the network it used.
/// Socket options (ToS, buffers, GSO) apply to [`UdpSocket::native`] only: the
/// tailnet's userspace stack has none of them.
pub struct UdpSocket {
	native: tokio::net::UdpSocket,
	#[cfg(feature = "tailscale")]
	tailnet: Option<tailscale::netstack::UdpSocket>,
	#[cfg(feature = "tailscale")]
	tailnet_peers: std::sync::Mutex<std::collections::HashSet<SocketAddr>>,
}

impl UdpSocket {
	/// Bind a native socket on `addr`, plus the tailnet when it runs.
	pub async fn bind(addr: impl tokio::net::ToSocketAddrs) -> io::Result<Self> {
		Ok(Self::new(tokio::net::UdpSocket::bind(addr).await?).await)
	}

	/// Serve the tailnet as well as `native`, on the same port, when it runs.
	pub async fn new(native: tokio::net::UdpSocket) -> Self {
		#[cfg(feature = "tailscale")]
		{
			let mut tailnet = None;
			if let (Some(device), Ok(local)) = (Tailnet::current().device(), native.local_addr()) {
				let address = SocketAddr::new(device.ipv4().into(), local.port());
				match device.device().udp_bind(address).await {
					Ok(socket) => tailnet = Some(socket),
					Err(e) => tracing::warn!("Failed to bind UDP port {} on the tailnet: {e}", local.port()),
				}
			}
			Self {
				native,
				tailnet,
				tailnet_peers: Default::default(),
			}
		}
		#[cfg(not(feature = "tailscale"))]
		Self { native }
	}

	/// The native socket, for socket options.
	pub fn native(&self) -> &tokio::net::UdpSocket {
		&self.native
	}

	pub fn local_addr(&self) -> io::Result<SocketAddr> {
		self.native.local_addr()
	}

	/// Whether replies to `peer` go over the tailnet.
	pub fn is_tailnet_peer(&self, peer: SocketAddr) -> bool {
		#[cfg(feature = "tailscale")]
		return self.tailnet.is_some() && self.peers().contains(&peer);
		#[cfg(not(feature = "tailscale"))]
		{
			let _ = peer;
			false
		}
	}

	#[cfg(feature = "tailscale")]
	fn peers(&self) -> std::sync::MutexGuard<'_, std::collections::HashSet<SocketAddr>> {
		self.tailnet_peers
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	/// Receive a datagram from either stack. Cancel safe.
	pub async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
		#[cfg(feature = "tailscale")]
		if let Some(tailnet) = &self.tailnet {
			return tokio::select! {
				received = self.native.recv_from(buf) => {
					if let Ok((_, peer)) = &received {
						self.peers().remove(peer);
					}
					received
				},
				received = tailnet.recv_from_bytes() => {
					let (peer, bytes) = received.map_err(io::Error::other)?;
					let len = bytes.len().min(buf.len());
					buf[..len].copy_from_slice(&bytes[..len]);
					self.peers().insert(peer);
					Ok((len, peer))
				},
			};
		}
		self.native.recv_from(buf).await
	}

	/// Send a datagram to `target`, over the side it last sent from.
	pub async fn send_to(&self, buf: &[u8], target: SocketAddr) -> io::Result<usize> {
		#[cfg(feature = "tailscale")]
		if let Some(tailnet) = &self.tailnet
			&& self.is_tailnet_peer(target)
		{
			tailnet.send_to(target, buf).await.map_err(io::Error::other)?;
			return Ok(buf.len());
		}
		self.native.send_to(buf, target).await
	}
}
