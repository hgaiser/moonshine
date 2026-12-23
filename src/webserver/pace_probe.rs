//! `GET /pyrowave-udp-probe`: a paired client measures at which pace frames of UDP packets reach
//! it whole, to calibrate PyroWave's pace, and before it asks for jumbo packets.
//!
//! The host answers with the headers first: `X-PyroWave-Udp-Port` is the port the client sends
//! its token to. The first datagram with the token shows the host where the client listens. The
//! host then sends two seconds of packets shaped as a video stream: each frame at its time, its
//! packets in groups of one millisecond at the pace. A packet is the token, its number (u32, big
//! endian) and filler, together 48 bytes more than the packet size. The answer's body comes last:
//! how many packets there should be, how many were sent, and how long it took.
//!
//! One test runs at a time, none while a game streams, and only to the device that asked.

use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use hyper::body::{Body, Frame};
use tokio::sync::oneshot;

pub(crate) const PATH: &str = "/pyrowave-udp-probe";
/// The answer's header with the port for the client's token.
pub(crate) const PORT_HEADER: &str = "X-PyroWave-Udp-Port";

/// How long the packets go.
const RUNS_FOR: Duration = Duration::from_secs(2);
/// How long the host waits for the client's token.
const HELLO_WITHIN: Duration = Duration::from_millis(1500);
/// What each packet has beyond the packet size, as the stream's packets do.
const FRAMING: usize = 48;
/// What a packet takes on the wire beyond the packet size, all headers included.
const WIRE_OVERHEAD: u64 = 134;
const TOKEN_LEN: usize = 32;

/// What the client wants measured.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Request {
	/// The rate of the packets, in kb/s on the wire.
	kbps: u64,
	/// The rate within a frame.
	pace_kbps: u64,
	packet_size: usize,
	fps: u64,
	token: String,
}

impl Request {
	/// The test a query asks for; `None` for one outside the limits, or without the handshake.
	pub(crate) fn parse(params: &std::collections::HashMap<String, String>) -> Option<Self> {
		let number = |name: &str| params.get(name)?.parse::<u64>().ok();
		let token = params
			.get("token")
			.filter(|token| token.len() == TOKEN_LEN && token.bytes().all(|b| b.is_ascii_hexdigit()))?;
		let kbps = number("kbps").filter(|kbps| (5_000..=3_000_000).contains(kbps))?;
		let request = Self {
			kbps,
			pace_kbps: match params.contains_key("pacekbps") {
				true => number("pacekbps").filter(|pace| (kbps..=9_999_999).contains(pace))?,
				false => kbps,
			},
			packet_size: number("packetsize").filter(|size| (256..=8192).contains(size))? as usize,
			fps: match params.contains_key("fps") {
				true => number("fps").filter(|fps| (10..=500).contains(fps))?,
				false => 60,
			},
			token: token.clone(),
		};
		(number("handshake") == Some(1)).then_some(request)
	}

	/// How many packets the rate gives in [`RUNS_FOR`].
	fn packets(&self) -> u64 {
		self.kbps * RUNS_FOR.as_millis() as u64 / (8 * (self.packet_size as u64 + WIRE_OVERHEAD))
	}

	/// The packets of one millisecond at the pace.
	fn group(&self, ipv6: bool) -> u64 {
		// UDP, IP, and Ethernet with its gap and preamble.
		let headers = 8 + if ipv6 { 40 } else { 20 } + 38;
		(self.pace_kbps / 8 / ((self.packet_size + FRAMING) as u64 + headers)).max(1)
	}
}

/// What was sent.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Sent {
	expected: u64,
	sent: u64,
	took: Duration,
}

impl Sent {
	fn xml(self) -> String {
		format!(
			"<?xml version=\"1.0\" encoding=\"utf-8\"?><root status_code=\"200\"><expected>{}</expected><sent>{}</sent><elapsedMs>{:.3}</elapsedMs></root>",
			self.expected,
			self.sent,
			self.took.as_secs_f64() * 1000.0
		)
	}
}

/// The host's one test at a time.
#[derive(Clone, Default)]
pub(crate) struct PaceProbes {
	/// Held while a test runs.
	running: Arc<tokio::sync::Mutex<()>>,
	stop: Arc<AtomicBool>,
}

impl PaceProbes {
	/// Start the test for the client at `peer`: the port for its token and the answer's body.
	/// The test uses `port`, which firewalls let through for the video, when it is free. `None`
	/// while another test runs, or without a socket.
	pub(crate) fn start(&self, request: Request, local: IpAddr, peer: IpAddr, port: u16) -> Option<(u16, Answer)> {
		let turn = self.running.clone().try_lock_owned().ok()?;
		let socket = UdpSocket::bind((local, port))
			.or_else(|_| UdpSocket::bind((local, 0)))
			.map_err(|e| tracing::warn!("Failed to open a socket for the pace test: {e}"))
			.ok()?;
		crate::network_link::refuse_fragments(&socket);
		let port = socket.local_addr().ok()?.port();
		self.stop.store(false, Ordering::Relaxed);
		let stop = self.stop.clone();
		let (answer_tx, answer) = oneshot::channel();
		tokio::task::spawn_blocking(move || {
			let stopped = || stop.load(Ordering::Relaxed) || answer_tx.is_closed();
			let sent = match greeted(&socket, &request, peer, stopped) {
				Some(client) => send(&socket, &request, client, stopped),
				None => {
					tracing::debug!("The pace test's client did not send its token.");
					Sent {
						expected: request.packets(),
						..Sent::default()
					}
				},
			};
			// The port is free again before the client may start a stream.
			drop(socket);
			drop(turn);
			tracing::debug!("Pace test {request:?}: {sent:?}.");
			let _ = answer_tx.send(Bytes::from(sent.xml()));
		});
		Some((port, Answer(Some(answer))))
	}

	/// End a running test, and wait until its port is free. No test starts while the returned
	/// guard lives.
	pub(crate) async fn stop(&self) -> tokio::sync::OwnedMutexGuard<()> {
		self.stop.store(true, Ordering::Relaxed);
		self.running.clone().lock_owned().await
	}
}

/// Wait for the token from `peer`: where the client listens.
fn greeted(socket: &UdpSocket, request: &Request, peer: IpAddr, stopped: impl Fn() -> bool) -> Option<SocketAddr> {
	socket.set_read_timeout(Some(Duration::from_millis(50))).ok()?;
	let deadline = Instant::now() + HELLO_WITHIN;
	let mut buffer = [0; TOKEN_LEN + 1];
	while Instant::now() < deadline && !stopped() {
		if let Ok((n, from)) = socket.recv_from(&mut buffer)
			&& from.ip().to_canonical() == peer.to_canonical()
			&& buffer[..n] == *request.token.as_bytes()
		{
			return Some(from);
		}
	}
	None
}

fn send(socket: &UdpSocket, request: &Request, client: SocketAddr, stopped: impl Fn() -> bool) -> Sent {
	let _ = socket.set_write_timeout(Some(Duration::from_millis(50)));
	let _ = socket2::SockRef::from(socket).set_send_buffer_size(4 * 1024 * 1024);
	let mut packet = vec![0; request.packet_size + FRAMING];
	packet[..TOKEN_LEN].copy_from_slice(request.token.as_bytes());
	let expected = request.packets();
	let frames = request.fps * RUNS_FOR.as_secs();
	let group = request.group(client.is_ipv6());
	let start = Instant::now();
	let wait_until = |at: Duration| {
		if let Some(left) = at.checked_sub(start.elapsed()) {
			std::thread::sleep(left);
		}
	};
	let mut sent = 0;
	'frames: for frame in 0..frames {
		let frame_at = RUNS_FOR.mul_f64(frame as f64 / frames as f64);
		let numbers = expected * frame / frames..expected * (frame + 1) / frames;
		for (index, number) in numbers.enumerate() {
			if (index as u64).is_multiple_of(group) {
				if stopped() {
					break 'frames;
				}
				wait_until(frame_at + Duration::from_millis(index as u64 / group));
			}
			packet[TOKEN_LEN..TOKEN_LEN + 4].copy_from_slice(&(number as u32).to_be_bytes());
			sent += u64::from(socket.send_to(&packet, client).is_ok());
		}
	}
	if !stopped() {
		wait_until(RUNS_FOR);
	}
	Sent {
		expected,
		sent,
		took: start.elapsed(),
	}
}

/// The answer's body, which comes when the test is over. The client that hangs up drops it, and
/// so ends the test.
pub(crate) struct Answer(Option<oneshot::Receiver<Bytes>>);

impl Body for Answer {
	type Data = Bytes;
	type Error = Infallible;

	fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
		let Some(answer) = self.0.as_mut() else {
			return Poll::Ready(None);
		};
		let bytes = std::task::ready!(Pin::new(answer).poll(cx));
		self.0 = None;
		Poll::Ready(bytes.ok().map(|bytes| Ok(Frame::data(bytes))))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn query(text: &str) -> std::collections::HashMap<String, String> {
		url::form_urlencoded::parse(text.as_bytes()).into_owned().collect()
	}

	const TOKEN: &str = "0123456789abcdef0123456789abcdef";

	#[test]
	fn a_test_stays_within_its_limits() {
		let good = format!("kbps=100000&port=5000&packetsize=1392&token={TOKEN}&handshake=1&fps=60&pacekbps=200000");
		let request = Request::parse(&query(&good)).unwrap();
		assert_eq!(request.packets(), 16_382);
		assert_eq!(request.group(false), 16);
		assert_eq!(request.group(true), 16);
		for (from, to) in [
			("kbps=100000", "kbps=4999"),
			("kbps=100000", "kbps=3000001"),
			("packetsize=1392", "packetsize=8193"),
			("fps=60", "fps=501"),
			("pacekbps=200000", "pacekbps=99999"),
			("handshake=1", "handshake=0"),
			(TOKEN, "short"),
		] {
			assert_eq!(Request::parse(&query(&good.replacen(from, to, 1))), None, "{to}");
		}
	}

	#[tokio::test]
	async fn only_the_client_with_the_token_gets_packets() {
		let localhost = IpAddr::from([127, 0, 0, 1]);
		let request = Request::parse(&query(&format!(
			"kbps=5000&packetsize=256&token={TOKEN}&handshake=1&fps=100"
		)))
		.unwrap();
		let probes = PaceProbes::default();
		let (port, mut answer) = probes.start(request.clone(), localhost, localhost, 0).unwrap();
		assert!(
			probes.start(request.clone(), localhost, localhost, 0).is_none(),
			"one at a time"
		);
		let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		client
			.send_to(b"ffffffffffffffffffffffffffffffff", ("127.0.0.1", port))
			.await
			.unwrap();
		client.send_to(TOKEN.as_bytes(), ("127.0.0.1", port)).await.unwrap();
		let mut buffer = [0; 512];
		let (n, _) = client.recv_from(&mut buffer).await.unwrap();
		assert_eq!(n, 256 + FRAMING);
		assert_eq!(&buffer[..TOKEN_LEN], TOKEN.as_bytes());
		assert_eq!(buffer[TOKEN_LEN..TOKEN_LEN + 4], [0; 4]);
		// A launch ends the test early, and the answer says what went.
		let guard = probes.stop().await;
		assert!(probes.start(request.clone(), localhost, localhost, 0).is_none());
		drop(guard);
		let frame = std::future::poll_fn(|cx| Pin::new(&mut answer).poll_frame(cx)).await;
		let body = frame.unwrap().unwrap().into_data().unwrap();
		let body = std::str::from_utf8(&body).unwrap();
		assert!(
			body.contains(&format!("<expected>{}</expected>", request.packets())),
			"{body}"
		);
	}
}
