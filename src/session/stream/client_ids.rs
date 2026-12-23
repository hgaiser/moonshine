//! The IDs that tell a client's streams apart on the shared ports.
//!
//! RTSP SETUP gives each client a ping payload for its video and audio streams
//! (`X-SS-Ping-Payload`) and a value for its ENet connect (`X-SS-Connect-Data`). The client puts
//! the payload in its PINGs and the value in its connect, so the host knows whose stream a PING
//! or a connect is for, whatever address it comes from. A client that does not know these sends
//! the plain `PING` and connects with 0.

use aws_lc_rs::rand::{SecureRandom, SystemRandom};

/// Length of a ping payload.
pub const PING_PAYLOAD_LEN: usize = 16;

/// What a client's PING datagram is: a 16-byte payload, then a big-endian sequence number.
const PING_LEN: usize = PING_PAYLOAD_LEN + 4;

/// The plain PING of a client without IDs.
const LEGACY_PING: &[u8] = b"PING";

/// One client's stream IDs. Each `/launch` and `/resume` makes new ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientIds {
	/// The payload of the client's video PINGs.
	pub video_ping: [u8; PING_PAYLOAD_LEN],
	/// The payload of the client's audio PINGs.
	pub audio_ping: [u8; PING_PAYLOAD_LEN],
	/// The data of the client's ENet connect. Never 0, which a client without IDs sends.
	pub connect_data: u32,
}

/// What a datagram on a media port is, for a client's IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ping {
	/// A PING with this client's payload.
	Ours,
	/// A plain PING, from a client without IDs.
	Legacy,
	/// A PING with another payload: another client's, or one from an earlier connection.
	Other,
	/// No PING.
	Unknown,
}

/// Whose an ENet connect is, for a client's IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connect {
	/// The connect carries this client's value.
	Ours,
	/// The connect carries no value: a client without IDs.
	Legacy,
	/// The connect carries another value.
	Other,
}

impl ClientIds {
	/// New random IDs.
	pub fn generate() -> Self {
		let random = SystemRandom::new();
		Self {
			video_ping: ping_payload(&random),
			audio_ping: ping_payload(&random),
			connect_data: connect_data(&random),
		}
	}

	/// The video ping payload, as RTSP sends it.
	pub fn video_ping_header(&self) -> String {
		String::from_utf8_lossy(&self.video_ping).into_owned()
	}

	/// The audio ping payload, as RTSP sends it.
	pub fn audio_ping_header(&self) -> String {
		String::from_utf8_lossy(&self.audio_ping).into_owned()
	}

	/// What a datagram on the video port is.
	pub fn video_ping(&self, datagram: &[u8]) -> Ping {
		classify_ping(&self.video_ping, datagram)
	}

	/// What a datagram on the audio port is.
	pub fn audio_ping(&self, datagram: &[u8]) -> Ping {
		classify_ping(&self.audio_ping, datagram)
	}

	/// Whose an ENet connect with this data is.
	pub fn connect(&self, data: u32) -> Connect {
		if data == 0 {
			Connect::Legacy
		} else if data == self.connect_data {
			Connect::Ours
		} else {
			Connect::Other
		}
	}
}

fn classify_ping(payload: &[u8; PING_PAYLOAD_LEN], datagram: &[u8]) -> Ping {
	if datagram == LEGACY_PING {
		Ping::Legacy
	} else if datagram.len() == PING_LEN {
		if datagram[..PING_PAYLOAD_LEN] == payload[..] {
			Ping::Ours
		} else {
			Ping::Other
		}
	} else {
		Ping::Unknown
	}
}

/// 16 random letters and digits. Clients take the header's text as the payload, and they treat a
/// payload with a 0 first byte as none.
fn ping_payload(random: &SystemRandom) -> [u8; PING_PAYLOAD_LEN] {
	const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
	let mut bytes = [0u8; PING_PAYLOAD_LEN];
	random.fill(&mut bytes).expect("the system random source works");
	// 256 is a multiple of 64 but not of 62; the small bias does not matter for an ID.
	bytes.map(|byte| ALPHABET[usize::from(byte) % ALPHABET.len()])
}

/// A random value in 1..=i32::MAX: clients parse the header with `strtol`, and 0 means none.
fn connect_data(random: &SystemRandom) -> u32 {
	loop {
		let mut bytes = [0u8; 4];
		random.fill(&mut bytes).expect("the system random source works");
		let value = u32::from_le_bytes(bytes) & 0x7fff_ffff;
		if value != 0 {
			return value;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn ping(payload: &[u8; PING_PAYLOAD_LEN], sequence: u32) -> Vec<u8> {
		let mut datagram = payload.to_vec();
		datagram.extend_from_slice(&sequence.to_be_bytes());
		datagram
	}

	#[test]
	fn ids_are_printable_and_differ() {
		let a = ClientIds::generate();
		let b = ClientIds::generate();
		assert_ne!(a, b);
		for payload in [a.video_ping, a.audio_ping] {
			assert!(payload.iter().all(u8::is_ascii_alphanumeric));
			assert_eq!(String::from_utf8(payload.to_vec()).unwrap().len(), PING_PAYLOAD_LEN);
		}
		assert_ne!(a.connect_data, 0);
		assert!(a.connect_data <= i32::MAX as u32);
	}

	#[test]
	fn a_ping_is_ours_only_with_our_payload() {
		let ids = ClientIds::generate();
		let other = ClientIds::generate();
		assert_eq!(ids.video_ping(&ping(&ids.video_ping, 7)), Ping::Ours);
		assert_eq!(ids.audio_ping(&ping(&ids.audio_ping, 7)), Ping::Ours);
		assert_eq!(ids.video_ping(&ping(&ids.audio_ping, 7)), Ping::Other);
		assert_eq!(ids.video_ping(&ping(&other.video_ping, 1)), Ping::Other);
		assert_eq!(ids.video_ping(b"PING"), Ping::Legacy);
		assert_eq!(ids.video_ping(b"PONG"), Ping::Unknown);
		assert_eq!(ids.video_ping(&ids.video_ping), Ping::Unknown);
	}

	#[test]
	fn a_connect_is_ours_only_with_our_data() {
		let ids = ClientIds::generate();
		assert_eq!(ids.connect(ids.connect_data), Connect::Ours);
		assert_eq!(ids.connect(0), Connect::Legacy);
		assert_eq!(ids.connect(ids.connect_data ^ 1), Connect::Other);
	}
}
