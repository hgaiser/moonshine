//! PAKE pairing for Nightjar clients: a SPAKE2 exchange of the PIN that is bound to the TLS
//! certificates of both sides (`PairingPakeVersion` 1 in `/serverinfo`).
//!
//! The client sends its SPAKE2 message (role A) to `/access/v1/pake/start` on the HTTPS port.
//! The host waits for the PIN, as it does for legacy pairing, then answers with its own SPAKE2
//! message (role B) and a confirmation tag. The client checks that tag, and only then sends its
//! own tag to `/access/v1/pake/finish`. The host pairs the client certificate when that tag is
//! right.
//!
//! The SPAKE2 identities are the SHA-256 fingerprints of the client certificate (A) and of the
//! host certificate (B), as each side sees them in TLS. A man in the middle with its own
//! certificates gets a different key, even with the right PIN.
//!
//! This module has no I/O: the webserver feeds it the PIN, the peer certificate and the request
//! bodies.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use aws_lc_rs::hmac;
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use zeroize::Zeroizing;

/// The version in the `PairingPakeVersion` field of `/serverinfo`.
pub const PAKE_VERSION: u32 = 1;

/// The route that starts an exchange.
pub const START_PATH: &str = "/access/v1/pake/start";

/// The route that finishes an exchange.
pub const FINISH_PATH: &str = "/access/v1/pake/finish";

/// How many exchanges may end without a correct client confirmation before PAKE pairing is
/// locked.
pub const MAX_ATTEMPTS: u32 = 5;

/// A SPAKE2 message for the Ed25519 group: a side byte and a compressed point.
pub const MESSAGE_LEN: usize = 33;

/// An HMAC-SHA256 confirmation tag.
pub const CONFIRM_LEN: usize = 32;

/// How long the host keeps an answered exchange for its finish.
pub const SESSION_LIFETIME: Duration = Duration::from_secs(60);

/// The most answered exchanges that wait for their finish at a time.
const MAX_SESSIONS: usize = 16;

/// The label of the tag the host sends.
const HOST_CONFIRM_LABEL: &[u8] = b"rubylight-pair-host-v1";

/// The label of the tag the client sends.
const CLIENT_CONFIRM_LABEL: &[u8] = b"rubylight-pair-client-v1";

/// A SHA-256 certificate fingerprint.
pub type Fingerprint = [u8; 32];

/// The fingerprint of a DER certificate.
pub fn fingerprint(der: &[u8]) -> Fingerprint {
	Sha256::digest(der).into()
}

/// The fingerprint of the first certificate in a PEM file: the one TLS presents.
pub fn leaf_fingerprint(pem: &str) -> Option<Fingerprint> {
	let mut reader = std::io::Cursor::new(pem.as_bytes());
	let first = rustls_pemfile::certs(&mut reader).next()?.ok()?;
	Some(fingerprint(first.as_ref()))
}

/// The fingerprint from its lowercase hex form, as the webserver keeps it.
pub fn fingerprint_from_hex(hex_text: &str) -> Option<Fingerprint> {
	hex::decode(hex_text).ok()?.try_into().ok()
}

/// A confirmation tag: HMAC-SHA256 under the SPAKE2 key of the label, the client fingerprint
/// and the host fingerprint.
fn confirmation(key: &[u8], label: &[u8], client: &Fingerprint, host: &Fingerprint) -> Zeroizing<[u8; CONFIRM_LEN]> {
	let key = hmac::Key::new(hmac::HMAC_SHA256, key);
	let mut context = hmac::Context::with_key(&key);
	context.update(label);
	context.update(client);
	context.update(host);
	let mut tag = Zeroizing::new([0u8; CONFIRM_LEN]);
	tag.copy_from_slice(context.sign().as_ref());
	tag
}

/// Why a start gets no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
	/// Too many exchanges ended without a correct confirmation.
	Locked,
	/// The client message is not a SPAKE2 message.
	BadMessage,
	/// Too many exchanges wait for their finish.
	Busy,
	/// The system random source failed.
	Random,
}

/// Why a finish does not pair. The webserver gives the client the same answer for each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishError {
	/// No exchange has this id: never started, already finished, or expired.
	UnknownSession,
	/// The finish came with another client certificate than the start.
	WrongClient,
	/// The tag is wrong: another PIN, or other certificates on the two sides.
	WrongConfirmation,
}

/// The host's answer to a start.
pub struct Answer {
	/// The id the client sends back with its finish.
	pub session_id: String,
	/// The host's SPAKE2 message.
	pub host_message: Vec<u8>,
	/// The host's confirmation tag.
	pub host_confirm: [u8; CONFIRM_LEN],
}

/// An answered exchange that waits for its finish.
struct Session {
	client: Fingerprint,
	unique_id: String,
	expected: Zeroizing<[u8; CONFIRM_LEN]>,
	expires: Instant,
}

/// The host side of PAKE pairing: the answered exchanges and the attempt count.
pub struct PakeHost {
	host: Fingerprint,
	/// Exchanges answered since the last pairing that succeeded. Each answer lets its client test
	/// one PIN, and the host cannot see whether that test failed: a client that finds its guess
	/// wrong just does not finish. So an attempt counts when the host answers, not when a finish
	/// fails.
	attempts: u32,
	sessions: HashMap<String, Session>,
}

impl PakeHost {
	/// The host side for the host certificate with fingerprint `host`.
	pub fn new(host: Fingerprint) -> Self {
		Self {
			host,
			attempts: 0,
			sessions: HashMap::new(),
		}
	}

	/// Whether PAKE pairing is locked: a start is refused until [`Self::reset`].
	pub fn locked(&self) -> bool {
		self.attempts >= MAX_ATTEMPTS
	}

	/// How many attempts are left.
	pub fn attempts_left(&self) -> u32 {
		MAX_ATTEMPTS.saturating_sub(self.attempts)
	}

	/// Forget the attempts and the open exchanges.
	pub fn reset(&mut self) {
		self.attempts = 0;
		self.sessions.clear();
	}

	/// Answer the SPAKE2 message of the client with certificate `client` and the unique id it
	/// sent, for `pin`. This uses an attempt.
	pub fn answer(
		&mut self,
		pin: &str,
		client: &Fingerprint,
		unique_id: &str,
		client_message: &[u8],
		now: Instant,
	) -> Result<Answer, StartError> {
		self.sessions.retain(|_, session| session.expires > now);
		if self.locked() {
			return Err(StartError::Locked);
		}
		if client_message.len() != MESSAGE_LEN {
			return Err(StartError::BadMessage);
		}
		if self.sessions.len() >= MAX_SESSIONS {
			return Err(StartError::Busy);
		}

		let password = Password::new(pin.as_bytes());
		let (state, host_message) =
			Spake2::<Ed25519Group>::start_b(&password, &Identity::new(client), &Identity::new(&self.host));
		let key = Zeroizing::new(state.finish(client_message).map_err(|_| StartError::BadMessage)?);

		let mut id = [0u8; 16];
		SystemRandom::new().fill(&mut id).map_err(|_| StartError::Random)?;
		let session_id = hex::encode(id);

		let host_confirm = *confirmation(&key, HOST_CONFIRM_LABEL, client, &self.host);
		let expected = confirmation(&key, CLIENT_CONFIRM_LABEL, client, &self.host);
		self.attempts += 1;
		self.sessions.insert(
			session_id.clone(),
			Session {
				client: *client,
				unique_id: unique_id.to_string(),
				expected,
				expires: now + SESSION_LIFETIME,
			},
		);

		Ok(Answer {
			session_id,
			host_message,
			host_confirm,
		})
	}

	/// Check the client's tag for an answered exchange, and give the unique id of its start. The
	/// exchange ends here, whatever the result: a second finish for it fails.
	pub fn finish(
		&mut self,
		session_id: &str,
		client: &Fingerprint,
		client_confirm: &[u8],
		now: Instant,
	) -> Result<String, FinishError> {
		self.sessions.retain(|_, session| session.expires > now);
		let session = self.sessions.remove(session_id).ok_or(FinishError::UnknownSession)?;
		if session.client != *client {
			return Err(FinishError::WrongClient);
		}
		aws_lc_rs::constant_time::verify_slices_are_equal(session.expected.as_slice(), client_confirm)
			.map_err(|_| FinishError::WrongConfirmation)?;
		// The PIN was right: the attempts start over.
		self.reset();
		Ok(session.unique_id)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A client written from the wire description, to run exchanges against the host.
	struct TestClient {
		state: Spake2<Ed25519Group>,
		client: Fingerprint,
		host: Fingerprint,
	}

	impl TestClient {
		fn start(pin: &str, client: Fingerprint, host: Fingerprint) -> (Self, Vec<u8>) {
			let (state, message) = Spake2::<Ed25519Group>::start_a(
				&Password::new(pin.as_bytes()),
				&Identity::new(&client),
				&Identity::new(&host),
			);
			(Self { state, client, host }, message)
		}

		/// The client's tag, if the host's tag is right. The tags are made here with one-shot
		/// HMACs over the joined fields, apart from the host's code.
		fn finish(self, answer: &Answer) -> Option<[u8; CONFIRM_LEN]> {
			let key = self.state.finish(&answer.host_message).ok()?;
			let key = hmac::Key::new(hmac::HMAC_SHA256, &key);
			let tag = |label: &[u8]| hmac::sign(&key, &[label, &self.client, &self.host].concat());
			hmac::verify(
				&key,
				&[&b"rubylight-pair-host-v1"[..], &self.client, &self.host].concat(),
				&answer.host_confirm,
			)
			.ok()?;
			tag(b"rubylight-pair-client-v1").as_ref().try_into().ok()
		}
	}

	const CLIENT: Fingerprint = [0x11; 32];
	const HOST: Fingerprint = [0x22; 32];

	fn pair(host: &mut PakeHost, client_pin: &str, host_pin: &str, now: Instant) -> Result<String, FinishError> {
		let (client, message) = TestClient::start(client_pin, CLIENT, HOST);
		let answer = host.answer(host_pin, &CLIENT, "ID", &message, now).unwrap();
		let confirm = client.finish(&answer).unwrap_or([0; CONFIRM_LEN]);
		host.finish(&answer.session_id, &CLIENT, &confirm, now)
	}

	#[test]
	fn the_same_pin_pairs() {
		let mut host = PakeHost::new(HOST);
		assert_eq!(pair(&mut host, "1234", "1234", Instant::now()), Ok("ID".to_string()));
		assert_eq!(host.attempts_left(), MAX_ATTEMPTS);
	}

	#[test]
	fn the_answer_has_the_wire_sizes() {
		let mut host = PakeHost::new(HOST);
		let (_, message) = TestClient::start("1234", CLIENT, HOST);
		assert_eq!(message.len(), MESSAGE_LEN);
		let answer = host.answer("1234", &CLIENT, "ID", &message, Instant::now()).unwrap();
		assert_eq!(answer.host_message.len(), MESSAGE_LEN);
		assert_eq!(answer.session_id.len(), 32);
		assert!(answer.session_id.bytes().all(|b| b.is_ascii_hexdigit()));
	}

	#[test]
	fn a_wrong_pin_fails_on_both_sides() {
		let mut host = PakeHost::new(HOST);
		let now = Instant::now();
		let (client, message) = TestClient::start("0000", CLIENT, HOST);
		let answer = host.answer("1234", &CLIENT, "ID", &message, now).unwrap();
		// The client sees the wrong host tag, and does not send its own.
		assert!(client.finish(&answer).is_none());
		// A client that sends a tag anyway is refused.
		assert_eq!(
			pair(&mut host, "0000", "1234", now),
			Err(FinishError::WrongConfirmation)
		);
		assert_eq!(host.attempts_left(), MAX_ATTEMPTS - 2);
	}

	#[test]
	fn other_certificates_fail_with_the_right_pin() {
		let now = Instant::now();
		// The client sees another host certificate (a man in the middle).
		let mut host = PakeHost::new(HOST);
		let (client, message) = TestClient::start("1234", CLIENT, [0x33; 32]);
		let answer = host.answer("1234", &CLIENT, "ID", &message, now).unwrap();
		assert!(client.finish(&answer).is_none());

		// The host sees another client certificate than the client has.
		let (client, message) = TestClient::start("1234", CLIENT, HOST);
		let other = [0x44; 32];
		let answer = host.answer("1234", &other, "ID", &message, now).unwrap();
		assert!(client.finish(&answer).is_none());
	}

	#[test]
	fn a_finish_needs_the_certificate_of_its_start() {
		let mut host = PakeHost::new(HOST);
		let now = Instant::now();
		let (client, message) = TestClient::start("1234", CLIENT, HOST);
		let answer = host.answer("1234", &CLIENT, "ID", &message, now).unwrap();
		let confirm = client.finish(&answer).unwrap();
		assert_eq!(
			host.finish(&answer.session_id, &[0x55; 32], &confirm, now),
			Err(FinishError::WrongClient)
		);
		// The exchange is gone: the right client cannot use it any more.
		assert_eq!(
			host.finish(&answer.session_id, &CLIENT, &confirm, now),
			Err(FinishError::UnknownSession)
		);
	}

	#[test]
	fn a_finish_works_once() {
		let mut host = PakeHost::new(HOST);
		let now = Instant::now();
		let (client, message) = TestClient::start("1234", CLIENT, HOST);
		let answer = host.answer("1234", &CLIENT, "ID", &message, now).unwrap();
		let confirm = client.finish(&answer).unwrap();
		assert_eq!(
			host.finish(&answer.session_id, &CLIENT, &confirm, now),
			Ok("ID".to_string())
		);
		assert_eq!(
			host.finish(&answer.session_id, &CLIENT, &confirm, now),
			Err(FinishError::UnknownSession)
		);
	}

	#[test]
	fn a_finish_without_a_start_fails() {
		let mut host = PakeHost::new(HOST);
		let now = Instant::now();
		assert_eq!(
			host.finish("00112233445566778899aabbccddeeff", &CLIENT, &[0; CONFIRM_LEN], now),
			Err(FinishError::UnknownSession)
		);
		assert_eq!(host.finish("", &CLIENT, &[], now), Err(FinishError::UnknownSession));
	}

	#[test]
	fn a_late_finish_fails() {
		let mut host = PakeHost::new(HOST);
		let now = Instant::now();
		let (client, message) = TestClient::start("1234", CLIENT, HOST);
		let answer = host.answer("1234", &CLIENT, "ID", &message, now).unwrap();
		let confirm = client.finish(&answer).unwrap();
		assert_eq!(
			host.finish(&answer.session_id, &CLIENT, &confirm, now + SESSION_LIFETIME),
			Err(FinishError::UnknownSession)
		);
	}

	#[test]
	fn a_tag_of_another_length_fails() {
		let mut host = PakeHost::new(HOST);
		let now = Instant::now();
		let (client, message) = TestClient::start("1234", CLIENT, HOST);
		let answer = host.answer("1234", &CLIENT, "ID", &message, now).unwrap();
		let confirm = client.finish(&answer).unwrap();
		assert_eq!(
			host.finish(&answer.session_id, &CLIENT, &confirm[..31], now),
			Err(FinishError::WrongConfirmation)
		);
	}

	#[test]
	fn the_host_tag_is_not_the_client_tag() {
		let mut host = PakeHost::new(HOST);
		let now = Instant::now();
		let (_, message) = TestClient::start("1234", CLIENT, HOST);
		let answer = host.answer("1234", &CLIENT, "ID", &message, now).unwrap();
		// Sending the host's own tag back (a reflection) does not pair.
		assert_eq!(
			host.finish(&answer.session_id, &CLIENT, &answer.host_confirm, now),
			Err(FinishError::WrongConfirmation)
		);
	}

	#[test]
	fn bad_messages_are_refused_without_an_attempt() {
		let mut host = PakeHost::new(HOST);
		let now = Instant::now();
		for bad in [&[][..], &[0u8; 1], &[0u8; 32], &[0xff; 33], &[0u8; 34], &[0u8; 64]] {
			assert!(matches!(
				host.answer("1234", &CLIENT, "ID", bad, now),
				Err(StartError::BadMessage)
			));
		}
		// A message from role B, not A.
		let (_, reflected) =
			Spake2::<Ed25519Group>::start_b(&Password::new(b"1234"), &Identity::new(&CLIENT), &Identity::new(&HOST));
		assert!(matches!(
			host.answer("1234", &CLIENT, "ID", &reflected, now),
			Err(StartError::BadMessage)
		));
		assert_eq!(host.attempts_left(), MAX_ATTEMPTS);
	}

	#[test]
	fn the_sixth_attempt_is_refused_whatever_the_client() {
		let mut host = PakeHost::new(HOST);
		let now = Instant::now();
		// Five exchanges with other certificates, each abandoned after the host's answer.
		for i in 0..MAX_ATTEMPTS {
			let client = [i as u8 + 1; 32];
			let (_, message) = TestClient::start("0000", client, HOST);
			assert!(host.answer("1234", &client, "ID", &message, now).is_ok());
		}
		assert!(host.locked());
		// The right PIN from a new certificate, long after the old exchanges expired.
		let later = now + SESSION_LIFETIME * 10;
		let (_, message) = TestClient::start("1234", CLIENT, HOST);
		assert!(matches!(
			host.answer("1234", &CLIENT, "ID", &message, later),
			Err(StartError::Locked)
		));
		host.reset();
		assert_eq!(pair(&mut host, "1234", "1234", later), Ok("ID".to_string()));
	}

	#[test]
	fn an_open_exchange_counts_and_can_still_finish() {
		let mut host = PakeHost::new(HOST);
		let now = Instant::now();
		for _ in 0..MAX_ATTEMPTS - 1 {
			assert_eq!(
				pair(&mut host, "0000", "1234", now),
				Err(FinishError::WrongConfirmation)
			);
		}
		// The fifth exchange is answered, and pairs.
		assert_eq!(pair(&mut host, "1234", "1234", now), Ok("ID".to_string()));
		assert!(!host.locked());
	}

	#[test]
	fn the_host_fingerprint_is_of_the_first_certificate() {
		let first = rcgen::generate_simple_self_signed(vec!["a".to_string()]).unwrap().cert;
		let second = rcgen::generate_simple_self_signed(vec!["b".to_string()]).unwrap().cert;
		let pem = format!("{}{}", first.pem(), second.pem());
		assert_eq!(leaf_fingerprint(&pem), Some(fingerprint(first.der())));
		assert_eq!(leaf_fingerprint("no certificate"), None);
		let hex_text = hex::encode(fingerprint(first.der()));
		assert_eq!(fingerprint_from_hex(&hex_text), Some(fingerprint(first.der())));
		assert_eq!(fingerprint_from_hex("abcd"), None);
	}
}
