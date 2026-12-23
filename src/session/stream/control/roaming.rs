//! Client roaming: a client whose address changed proves its new address, and the session moves
//! there without a new connection (`a=x-rl-roaming:1`).
//!
//! The datagrams share the control port with ENet and start with a magic no ENet peer has. The
//! client sends a PROBE from its new address; the host answers with a CHALLENGE only the holder
//! of the launch key can read; the client returns it in a CONFIRM from the same address, and
//! only then does the host move the session and answer MIGRATED. Every datagram is 52 bytes,
//! sealed with AES-128-GCM under a key derived from the launch key.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use aes::Aes128;
use aes::cipher::{Array, BlockCipherEncrypt, KeyInit as _};
use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce, Tag};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};

/// The magic every roaming datagram starts with.
const MAGIC: [u8; 4] = [0x0F, 0xFE, 0x52, 0x4D];

/// The wire format version.
const VERSION: u8 = 1;

/// The size of every roaming datagram.
const DATAGRAM_BYTES: usize = 52;

const PROBE: u8 = 1;
const CHALLENGE: u8 = 2;
const CONFIRM: u8 = 3;
const MIGRATED: u8 = 4;

const CLIENT_TO_HOST: u8 = 1;
const HOST_TO_CLIENT: u8 = 2;

/// How long a candidate address may take to confirm.
const CANDIDATE_LIFETIME: Duration = Duration::from_secs(3);

/// The most PROBEs handled per second.
const PROBES_PER_SECOND: u32 = 10;

/// The least time between two moves of the session.
const COMMIT_INTERVAL: Duration = Duration::from_secs(1);

/// Whether a datagram on the control port is a roaming datagram rather than ENet's.
pub fn is_roaming(datagram: &[u8]) -> bool {
	datagram.len() == DATAGRAM_BYTES && datagram[..4] == MAGIC
}

/// The keys of one launch key.
#[derive(Clone)]
struct Keys {
	/// The launch key they come from.
	launch_key: Vec<u8>,
	cipher: Aes128Gcm,
	/// Sent in the clear, so the host can tell the session.
	session_tag: [u8; 8],
}

impl Keys {
	/// The roaming key is the launch key's AES encryption of `"RLROAM-KEY-v1"`, the session tag
	/// the first 8 bytes of its encryption of `"RLROAM-TAG-v1"` (both padded with zero bytes).
	fn derive(launch_key: &[u8]) -> Option<Self> {
		let launch: [u8; 16] = launch_key.try_into().ok()?;
		let aes = Aes128::new(&Array::from(launch));
		let block = |label: &[u8; 13]| {
			let mut block = [0u8; 16];
			block[..13].copy_from_slice(label);
			let mut block = Array::from(block);
			aes.encrypt_block(&mut block);
			<[u8; 16]>::from(block)
		};
		let key = block(b"RLROAM-KEY-v1");
		let tag = block(b"RLROAM-TAG-v1");
		Some(Self {
			launch_key: launch_key.to_vec(),
			cipher: Aes128Gcm::new_from_slice(&key).ok()?,
			session_tag: tag[..8].try_into().expect("eight bytes"),
		})
	}

	fn nonce(kind: u8, direction: u8, seq: u32) -> [u8; 12] {
		let mut nonce = [0u8; 12];
		nonce[0] = kind;
		nonce[1] = direction;
		nonce[4..8].copy_from_slice(&seq.to_le_bytes());
		nonce
	}

	/// A datagram of `kind` with `payload`: the header, the GCM tag, then the ciphertext.
	fn seal(&self, kind: u8, direction: u8, seq: u32, payload: [u8; 16]) -> Vec<u8> {
		let mut datagram = vec![0u8; DATAGRAM_BYTES];
		datagram[..4].copy_from_slice(&MAGIC);
		datagram[4] = VERSION;
		datagram[5] = kind;
		datagram[8..16].copy_from_slice(&self.session_tag);
		datagram[16..20].copy_from_slice(&seq.to_le_bytes());
		let mut ciphertext = payload;
		let nonce = Self::nonce(kind, direction, seq);
		let tag = self
			.cipher
			.encrypt_in_place_detached(Nonce::from_slice(&nonce), &datagram[..20], &mut ciphertext)
			.expect("a 16-byte payload always seals");
		datagram[20..36].copy_from_slice(&tag);
		datagram[36..].copy_from_slice(&ciphertext);
		datagram
	}

	/// The kind, seq and payload of a datagram from `direction`, when it is well formed, for
	/// this session, and its tag verifies.
	fn open(&self, datagram: &[u8], direction: u8) -> Option<(u8, u32, [u8; 16])> {
		if !is_roaming(datagram) || datagram[4] != VERSION || datagram[6..8] != [0, 0] {
			return None;
		}
		let kind = datagram[5];
		if !(PROBE..=MIGRATED).contains(&kind) || datagram[8..16] != self.session_tag {
			return None;
		}
		let seq = u32::from_le_bytes(datagram[16..20].try_into().expect("four bytes"));
		if seq == 0 {
			return None;
		}
		let mut payload: [u8; 16] = datagram[36..].try_into().expect("sixteen bytes");
		let nonce = Self::nonce(kind, direction, seq);
		self.cipher
			.decrypt_in_place_detached(
				Nonce::from_slice(&nonce),
				&datagram[..20],
				&mut payload,
				Tag::from_slice(&datagram[20..36]),
			)
			.ok()?;
		Some((kind, seq, payload))
	}
}

/// An address that sent a PROBE and has not confirmed yet.
struct Candidate {
	address: SocketAddr,
	nonce: u64,
	challenge: u64,
	until: Instant,
}

/// What the control stream does for a roaming datagram.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
	/// Send this datagram back to the source.
	Reply(Vec<u8>),
	/// Move the session to the source address, then send this datagram (MIGRATED) there.
	Move(Vec<u8>),
}

/// The host's side of roaming for one session.
pub(crate) struct Roaming {
	keys: Option<Keys>,
	/// The highest seq the client used under the current launch key.
	client_seq: u32,
	/// The seq of the host's last datagram under the current launch key.
	host_seq: u32,
	candidate: Option<Candidate>,
	/// The address the session moved to last, and the challenge that moved it.
	moved: Option<(SocketAddr, u64)>,
	last_move: Option<Instant>,
	/// The start of the current second of PROBEs, and how many came in it.
	probes: (Instant, u32),
	random: SystemRandom,
}

impl Roaming {
	pub fn new() -> Self {
		Self {
			keys: None,
			client_seq: 0,
			host_seq: 0,
			candidate: None,
			moved: None,
			last_move: None,
			probes: (Instant::now(), 0),
			random: SystemRandom::new(),
		}
	}

	/// Handles a roaming datagram from `source`. `launch_key` is the session's current launch
	/// key, `current` the address of the session's client now (`None` without a client: nothing
	/// to move). Datagrams it drops get no answer.
	pub fn handle(
		&mut self,
		launch_key: &[u8],
		datagram: &[u8],
		source: SocketAddr,
		current: Option<SocketAddr>,
		now: Instant,
	) -> Option<Action> {
		let current = current?;
		if self.keys.as_ref().is_none_or(|keys| keys.launch_key != launch_key) {
			// A new launch key: its seqs start again.
			*self = Self {
				keys: Some(Keys::derive(launch_key)?),
				..Self::new()
			};
		}
		let keys = self.keys.clone()?;
		let (kind, seq, payload) = keys.open(datagram, CLIENT_TO_HOST)?;
		if seq <= self.client_seq {
			return None;
		}
		let word = |at: usize| u64::from_le_bytes(payload[at..at + 8].try_into().expect("eight bytes"));
		match kind {
			// The nonce, flags (u32) and 4 zero bytes.
			PROBE if payload[12..] == [0; 4] => {
				if now.saturating_duration_since(self.probes.0) >= Duration::from_secs(1) {
					self.probes = (now, 0);
				}
				if self.probes.1 >= PROBES_PER_SECOND {
					return None;
				}
				self.probes.1 += 1;
				self.client_seq = seq;
				let nonce = word(0);
				let challenge = if source == current {
					// Nothing to move; answer anyway.
					self.random_u64()?
				} else {
					match &self.candidate {
						// A PROBE still in flight gets the challenge the client is confirming.
						Some(candidate)
							if candidate.address == source && candidate.nonce == nonce && now < candidate.until =>
						{
							candidate.challenge
						},
						_ => {
							let challenge = self.random_u64()?;
							self.candidate = Some(Candidate {
								address: source,
								nonce,
								challenge,
								until: now + CANDIDATE_LIFETIME,
							});
							challenge
						},
					}
				};
				Some(Action::Reply(self.sealed(CHALLENGE, nonce, challenge)))
			},
			// The challenge and 8 zero bytes.
			CONFIRM if payload[8..] == [0; 8] => {
				self.client_seq = seq;
				let challenge = word(0);
				if self.moved == Some((source, challenge)) {
					return Some(Action::Reply(self.sealed(MIGRATED, challenge, 0)));
				}
				let candidate = self.candidate.as_ref()?;
				let confirmed =
					candidate.address == source && candidate.challenge == challenge && now < candidate.until;
				let allowed = self
					.last_move
					.is_none_or(|at| now.saturating_duration_since(at) >= COMMIT_INTERVAL);
				if !confirmed || !allowed {
					return None;
				}
				self.candidate = None;
				self.moved = Some((source, challenge));
				self.last_move = Some(now);
				Some(Action::Move(self.sealed(MIGRATED, challenge, 0)))
			},
			_ => None,
		}
	}

	/// A host datagram with the next seq.
	fn sealed(&mut self, kind: u8, first: u64, second: u64) -> Vec<u8> {
		self.host_seq += 1;
		let mut payload = [0u8; 16];
		payload[..8].copy_from_slice(&first.to_le_bytes());
		payload[8..].copy_from_slice(&second.to_le_bytes());
		self.keys
			.as_ref()
			.expect("keys are set before a datagram is answered")
			.seal(kind, HOST_TO_CLIENT, self.host_seq, payload)
	}

	fn random_u64(&self) -> Option<u64> {
		let mut bytes = [0u8; 8];
		self.random.fill(&mut bytes).ok()?;
		Some(u64::from_le_bytes(bytes))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn hex(text: &str) -> Vec<u8> {
		(0..text.len())
			.step_by(2)
			.map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
			.collect()
	}

	const LAUNCH_KEY: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
	const NONCE: u64 = 0x0123_4567_89ab_cdef;
	const CHALLENGE_VALUE: u64 = 0xfedc_ba98_7654_3210;

	// The known answers of the specification (`docs/protocol/client-roaming.md` in Nightjar).
	const PROBE_SEQ1: &str =
		"0ffe524d0101000052d89ae18eeb023201000000275f7b4c17bd8fa9b0467587697c1a022c64e82c54fdbd5b9645a4373c755ab8";
	const CHALLENGE_SEQ1: &str =
		"0ffe524d0102000052d89ae18eeb0232010000002954b77944af32c4e11d538346b6a81ec5035975a9ad5739a4f02740e81f59e9";
	const CONFIRM_SEQ2: &str =
		"0ffe524d0103000052d89ae18eeb02320200000049a23e8d3d0ab0db81e9b7c106334d238d38b827e46b1abf7a143a1063a29d9c";
	const MIGRATED_SEQ2: &str =
		"0ffe524d0104000052d89ae18eeb0232020000007e1ab6560eb57e87dd9d21d46c85fb7430202c7441ef5e9e4cbe141ac2ee8d80";

	fn payload(first: u64, second: u64) -> [u8; 16] {
		let mut payload = [0u8; 16];
		payload[..8].copy_from_slice(&first.to_le_bytes());
		payload[8..].copy_from_slice(&second.to_le_bytes());
		payload
	}

	#[test]
	fn the_known_answers_match() {
		let keys = Keys::derive(&LAUNCH_KEY).unwrap();
		assert_eq!(keys.session_tag.to_vec(), hex("52d89ae18eeb0232"));
		assert_eq!(keys.seal(PROBE, CLIENT_TO_HOST, 1, payload(NONCE, 1)), hex(PROBE_SEQ1));
		assert_eq!(
			keys.seal(CHALLENGE, HOST_TO_CLIENT, 1, payload(NONCE, CHALLENGE_VALUE)),
			hex(CHALLENGE_SEQ1)
		);
		assert_eq!(
			keys.seal(CONFIRM, CLIENT_TO_HOST, 2, payload(CHALLENGE_VALUE, 0)),
			hex(CONFIRM_SEQ2)
		);
		assert_eq!(
			keys.seal(MIGRATED, HOST_TO_CLIENT, 2, payload(CHALLENGE_VALUE, 0)),
			hex(MIGRATED_SEQ2)
		);
		assert_eq!(
			keys.open(&hex(PROBE_SEQ1), CLIENT_TO_HOST),
			Some((PROBE, 1, payload(NONCE, 1)))
		);
		// The wrong direction, or a changed byte, does not verify.
		assert_eq!(keys.open(&hex(PROBE_SEQ1), HOST_TO_CLIENT), None);
		let mut forged = hex(PROBE_SEQ1);
		forged[40] ^= 1;
		assert_eq!(keys.open(&forged, CLIENT_TO_HOST), None);
	}

	fn challenge_of(keys: &Keys, reply: &Action) -> u64 {
		let Action::Reply(datagram) = reply else {
			panic!("expected a reply, got {reply:?}");
		};
		let (kind, _, payload) = keys.open(datagram, HOST_TO_CLIENT).unwrap();
		assert_eq!(kind, CHALLENGE);
		u64::from_le_bytes(payload[8..].try_into().unwrap())
	}

	#[test]
	fn a_confirmed_address_moves_the_session() {
		let keys = Keys::derive(&LAUNCH_KEY).unwrap();
		let old: SocketAddr = "10.0.0.2:5000".parse().unwrap();
		let new: SocketAddr = "192.168.1.9:6000".parse().unwrap();
		let mut roaming = Roaming::new();
		let now = Instant::now();
		let probe = |seq| keys.seal(PROBE, CLIENT_TO_HOST, seq, payload(NONCE, 1));
		let confirm = |seq, challenge| keys.seal(CONFIRM, CLIENT_TO_HOST, seq, payload(challenge, 0));

		// No client: nothing to move.
		assert_eq!(roaming.handle(&LAUNCH_KEY, &probe(1), new, None, now), None);

		let reply = roaming.handle(&LAUNCH_KEY, &probe(1), new, Some(old), now).unwrap();
		let challenge = challenge_of(&keys, &reply);
		// A replayed PROBE is dropped; a new one with the same nonce gets the same challenge.
		assert_eq!(roaming.handle(&LAUNCH_KEY, &probe(1), new, Some(old), now), None);
		let reply = roaming.handle(&LAUNCH_KEY, &probe(2), new, Some(old), now).unwrap();
		assert_eq!(challenge_of(&keys, &reply), challenge);

		// A wrong challenge, or the right one from another address, moves nothing.
		assert_eq!(
			roaming.handle(&LAUNCH_KEY, &confirm(3, challenge ^ 1), new, Some(old), now),
			None
		);
		assert_eq!(
			roaming.handle(&LAUNCH_KEY, &confirm(4, challenge), old, Some(old), now),
			None
		);

		let moved = roaming.handle(&LAUNCH_KEY, &confirm(5, challenge), new, Some(old), now);
		let Some(Action::Move(datagram)) = moved else {
			panic!("expected a move, got {moved:?}");
		};
		assert_eq!(
			keys.open(&datagram, HOST_TO_CLIENT),
			Some((MIGRATED, 3, payload(challenge, 0)))
		);
		// A repeated CONFIRM from the new address gets MIGRATED again, and moves nothing.
		assert!(matches!(
			roaming.handle(&LAUNCH_KEY, &confirm(6, challenge), new, Some(new), now),
			Some(Action::Reply(_))
		));
	}

	#[test]
	fn a_late_confirm_moves_nothing() {
		let keys = Keys::derive(&LAUNCH_KEY).unwrap();
		let old: SocketAddr = "10.0.0.2:5000".parse().unwrap();
		let new: SocketAddr = "192.168.1.9:6000".parse().unwrap();
		let mut roaming = Roaming::new();
		let now = Instant::now();
		let reply = roaming
			.handle(
				&LAUNCH_KEY,
				&keys.seal(PROBE, CLIENT_TO_HOST, 1, payload(NONCE, 0)),
				new,
				Some(old),
				now,
			)
			.unwrap();
		let challenge = challenge_of(&keys, &reply);
		let late = now + CANDIDATE_LIFETIME;
		assert_eq!(
			roaming.handle(
				&LAUNCH_KEY,
				&keys.seal(CONFIRM, CLIENT_TO_HOST, 2, payload(challenge, 0)),
				new,
				Some(old),
				late
			),
			None
		);
	}
}
