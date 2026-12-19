//! One-time PIN pairing, as Apollo, Rubylight and Nightjar do it.
//!
//! The control panel makes a 4-digit PIN and a passphrase that work once, for 3 minutes. The
//! user types both into the client, or scans them in a pairing link. The client then pairs as
//! usual, but adds `otpauth` (classic pairing) or `salt_hex` and `otp_auth` (PAKE pairing): the
//! SHA-256, in hex, of the PIN, the salt in uppercase hex and the passphrase. When that matches,
//! the host takes the PIN as if the user typed it, and nobody has to type it on the host.

use std::time::{Duration, Instant};

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// How long a one-time PIN works.
pub const LIFETIME: Duration = Duration::from_secs(3 * 60);

/// Wrong answers after which the PIN stops working.
const MAX_WRONG: u8 = 3;

/// The characters of a passphrase: lowercase letters and digits that are not easily mistaken
/// for each other.
const PASSPHRASE_ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";

/// The length of a passphrase.
const PASSPHRASE_LEN: usize = 6;

/// A one-time PIN as the control panel shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
	pub pin: String,
	pub passphrase: String,
	/// The time left.
	pub left: Duration,
}

/// Why a one-time PIN answer is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
	/// No one-time PIN waits, or it has expired or been used.
	NoPin,
	/// The answer does not match.
	Wrong,
}

struct Pin {
	pin: Zeroizing<String>,
	passphrase: Zeroizing<String>,
	expires: Instant,
	wrong: u8,
}

/// The one-time PIN that waits, if any.
#[derive(Default)]
pub struct OneTimePin {
	current: Option<Pin>,
}

/// The answer a client sends for `pin`, `salt` and `passphrase`, in uppercase hex.
pub fn answer(pin: &str, salt: &[u8], passphrase: &str) -> String {
	let text = Zeroizing::new(format!("{pin}{}{passphrase}", hex::encode_upper(salt)));
	hex::encode_upper(Sha256::digest(text.as_bytes()))
}

/// Whether two byte strings are equal, in a time that does not depend on where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
	a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

impl OneTimePin {
	/// Make a new one-time PIN; it replaces the one that waits.
	pub fn create(&mut self, now: Instant) -> Result<Shown, ()> {
		let random = SystemRandom::new();
		let mut bytes = [0u8; 2 + PASSPHRASE_LEN];
		random
			.fill(&mut bytes)
			.map_err(|_| tracing::error!("Failed to make a random one-time PIN."))?;
		let pin = format!("{:04}", u16::from_le_bytes([bytes[0], bytes[1]]) % 10_000);
		// The alphabet has 31 characters: the small bias of `% 31` does not matter here.
		let passphrase: String = bytes[2..]
			.iter()
			.map(|b| PASSPHRASE_ALPHABET[usize::from(*b) % PASSPHRASE_ALPHABET.len()] as char)
			.collect();
		bytes.fill(0);
		self.current = Some(Pin {
			pin: Zeroizing::new(pin),
			passphrase: Zeroizing::new(passphrase),
			expires: now + LIFETIME,
			wrong: 0,
		});
		Ok(self.shown(now).expect("just made"))
	}

	/// The one-time PIN that waits, for the control panel.
	pub fn shown(&mut self, now: Instant) -> Option<Shown> {
		self.drop_expired(now);
		self.current.as_ref().map(|pin| Shown {
			pin: pin.pin.to_string(),
			passphrase: pin.passphrase.to_string(),
			left: pin.expires.saturating_duration_since(now),
		})
	}

	/// Stop the one-time PIN that waits.
	pub fn cancel(&mut self) {
		self.current = None;
	}

	/// A client's answer `auth` (hex) for its `salt`. A matching answer uses the PIN up and gives
	/// it; after three wrong answers the PIN stops working.
	pub fn redeem(&mut self, salt: &[u8], auth: &str, now: Instant) -> Result<Zeroizing<String>, Refusal> {
		self.drop_expired(now);
		let pin = self.current.as_mut().ok_or(Refusal::NoPin)?;
		let expected = Zeroizing::new(answer(&pin.pin, salt, &pin.passphrase));
		if same(expected.as_bytes(), auth.trim().to_ascii_uppercase().as_bytes()) {
			let pin = self.current.take().expect("checked");
			return Ok(pin.pin);
		}
		pin.wrong += 1;
		if pin.wrong >= MAX_WRONG {
			tracing::warn!("The one-time PIN stops working after {MAX_WRONG} wrong answers.");
			self.current = None;
		}
		Err(Refusal::Wrong)
	}

	fn drop_expired(&mut self, now: Instant) {
		if self.current.as_ref().is_some_and(|pin| now >= pin.expires) {
			self.current = None;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const SALT: [u8; 16] = [0xAB; 16];

	#[test]
	fn the_answer_is_the_hash_of_pin_salt_and_passphrase() {
		let text = format!("1234{}secret", "AB".repeat(16));
		assert_eq!(
			answer("1234", &SALT, "secret"),
			hex::encode_upper(Sha256::digest(text.as_bytes()))
		);
	}

	#[test]
	fn a_matching_answer_gives_the_pin_once() {
		let now = Instant::now();
		let mut otp = OneTimePin::default();
		let shown = otp.create(now).unwrap();
		assert_eq!(shown.pin.len(), 4);
		assert!(shown.pin.bytes().all(|b| b.is_ascii_digit()));
		assert_eq!(shown.passphrase.len(), PASSPHRASE_LEN);
		assert_eq!(shown.left, LIFETIME);
		// Nightjar sends uppercase hex; lowercase is taken too.
		let auth = answer(&shown.pin, &SALT, &shown.passphrase).to_ascii_lowercase();
		assert_eq!(otp.redeem(&SALT, &auth, now).unwrap().as_str(), shown.pin);
		assert_eq!(otp.redeem(&SALT, &auth, now), Err(Refusal::NoPin));
		assert_eq!(otp.shown(now), None);
	}

	#[test]
	fn another_salt_or_passphrase_is_wrong_and_three_wrong_answers_end_it() {
		let now = Instant::now();
		let mut otp = OneTimePin::default();
		let shown = otp.create(now).unwrap();
		assert_eq!(
			otp.redeem(&[0; 16], &answer(&shown.pin, &SALT, &shown.passphrase), now),
			Err(Refusal::Wrong)
		);
		assert_eq!(
			otp.redeem(&SALT, &answer(&shown.pin, &SALT, "nope"), now),
			Err(Refusal::Wrong)
		);
		assert_eq!(otp.redeem(&SALT, "", now), Err(Refusal::Wrong));
		assert_eq!(
			otp.redeem(&SALT, &answer(&shown.pin, &SALT, &shown.passphrase), now),
			Err(Refusal::NoPin)
		);
	}

	#[test]
	fn a_pin_expires_after_three_minutes_and_a_new_one_replaces_it() {
		let now = Instant::now();
		let mut otp = OneTimePin::default();
		let first = otp.create(now).unwrap();
		let later = now + LIFETIME;
		assert_eq!(
			otp.shown(later - Duration::from_secs(1)).unwrap().left,
			Duration::from_secs(1)
		);
		assert_eq!(
			otp.redeem(&SALT, &answer(&first.pin, &SALT, &first.passphrase), later),
			Err(Refusal::NoPin)
		);
		let second = otp.create(later).unwrap();
		otp.cancel();
		assert_eq!(
			otp.redeem(&SALT, &answer(&second.pin, &SALT, &second.passphrase), later),
			Err(Refusal::NoPin)
		);
	}
}
