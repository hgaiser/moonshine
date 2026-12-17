//! Session ciphers, a Nightjar extension: ChaCha20-Poly1305 in place of AES-128-GCM for video and
//! control, and authenticated (AEAD) audio and microphone packets in place of AES-128-CBC.
//!
//! The host offers them in `/serverinfo` (`SessionCiphers`) and in the DESCRIBE answer
//! (`a=x-rl-cipher`), both a mask: 1 AES-128-GCM, 2 ChaCha20-Poly1305, 4 AEAD audio and
//! microphone. A client picks with two ANNOUNCE attributes:
//!
//! - `x-rl-cipher.choice`: 0 or 1 (or no attribute) keeps AES-128-GCM, 2 picks ChaCha20-Poly1305
//!   for video and control. Its key comes from the launch key: HKDF-SHA256 with the key id (u32,
//!   big-endian) as salt and `rubylight chacha20-poly1305 v1` as info. The packets keep their
//!   layout, nonces and (empty) associated data; only the AEAD changes.
//! - `x-rl-audio.aead:1`: audio and microphone packets are sealed with the AEAD of the choice
//!   (AES-128-GCM, or ChaCha20-Poly1305 for choice 2). Each stream has its own key: HKDF-Expand
//!   with the launch key (padded with zeros to 32 bytes) as pseudorandom key, and the stream's
//!   label then the key id (u32, big-endian) as info. The nonce is the key id (big-endian), then
//!   the packet's 64-bit counter (big-endian). The packet's header is the associated data and the
//!   tag follows the ciphertext. The counter is the 16-bit sequence number with a 32-bit rollover
//!   count above it, which the header carries: in the SSRC of an audio packet (big-endian) and
//!   after the magic of a microphone packet (little-endian).
//!
//! A client that sends neither attribute, such as stock Moonlight, gets the stock ciphers.

use aes_gcm::Aes128Gcm;
use aes_gcm::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::ChaCha20Poly1305;
use hkdf::Hkdf;
use sha2::Sha256;

use crate::session::SessionKeyData;

/// The `SessionCiphers` field of `/serverinfo` and the `a=x-rl-cipher` line of DESCRIBE: all three
/// bits.
pub(crate) const OFFERED: u8 = 1 | 2 | 4;

/// The ANNOUNCE attribute with which a client picks the cipher of video and control.
pub(crate) const CHOICE_ATTRIBUTE: &str = "x-rl-cipher.choice";

/// The ANNOUNCE attribute with which a client asks for AEAD audio and microphone packets.
pub(crate) const AUDIO_AEAD_ATTRIBUTE: &str = "x-rl-audio.aead";

/// The size of an authentication tag.
pub(crate) const TAG_SIZE: usize = 16;

/// The HKDF info of the ChaCha20-Poly1305 key for video and control.
const CHACHA20_KEY_INFO: &[u8] = b"rubylight chacha20-poly1305 v1";

/// The HKDF label of the audio key.
const AUDIO_LABEL: &[u8] = b"rl-audio-aead-v1";

/// The HKDF label of the microphone key.
const MICROPHONE_LABEL: &[u8] = b"rl-mic-aead-v1";

/// The cipher a client picked for video and control (and for AEAD audio and microphone).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cipher {
	#[default]
	Aes128Gcm,
	ChaCha20Poly1305,
}

impl Cipher {
	/// The cipher of an `x-rl-cipher.choice` value: no value, 0 and 1 are AES-128-GCM, 2 is
	/// ChaCha20-Poly1305. `None` for anything else, which the host did not offer.
	pub fn from_choice(value: Option<&str>) -> Option<Self> {
		let Some(value) = value else {
			return Some(Self::Aes128Gcm);
		};
		match value.trim().parse::<u8>().ok()? {
			0 | 1 => Some(Self::Aes128Gcm),
			2 => Some(Self::ChaCha20Poly1305),
			_ => None,
		}
	}
}

/// The session ciphers of a client: what it picked in its ANNOUNCE. The default is stock
/// Moonlight's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionCiphers {
	/// The cipher of video and control, and of AEAD audio and microphone packets.
	pub cipher: Cipher,
	/// Whether audio (when encrypted) and microphone packets are AEAD.
	pub audio_aead: bool,
}

/// Whether an `x-rl-audio.aead` value asks for AEAD audio and microphone packets.
pub fn audio_aead_requested(value: Option<&str>) -> bool {
	value.is_some_and(|value| value.trim() == "1")
}

/// The launch key and its id, as the derivations take them. `None` for a key that is not 16 bytes.
fn launch_key(keys: &SessionKeyData) -> Option<(&[u8; 16], [u8; 4])> {
	let key = keys.remote_input_key.as_slice().try_into().ok()?;
	Some((key, (keys.remote_input_key_id as u32).to_be_bytes()))
}

/// The ChaCha20-Poly1305 key of video and control.
fn chacha20_key(key: &[u8; 16], key_id: [u8; 4]) -> [u8; 32] {
	let mut out = [0u8; 32];
	Hkdf::<Sha256>::new(Some(&key_id), key)
		.expand(CHACHA20_KEY_INFO, &mut out)
		.expect("32 bytes is a valid HKDF-SHA256 length");
	out
}

/// The key of the audio or microphone stream (`label`), `out.len()` bytes long.
fn stream_key(key: &[u8; 16], key_id: [u8; 4], label: &[u8], out: &mut [u8]) {
	let mut prk = [0u8; 32];
	prk[..16].copy_from_slice(key);
	Hkdf::<Sha256>::from_prk(&prk)
		.expect("32 bytes is a valid HKDF-SHA256 pseudorandom key")
		.expand_multi_info(&[label, &key_id], out)
		.expect("16 or 32 bytes is a valid HKDF-SHA256 length");
}

/// The nonce of the audio or microphone packet with counter `counter`.
pub(crate) fn stream_nonce(key_id: u32, counter: u64) -> [u8; 12] {
	let mut nonce = [0u8; 12];
	nonce[..4].copy_from_slice(&key_id.to_be_bytes());
	nonce[4..].copy_from_slice(&counter.to_be_bytes());
	nonce
}

/// An AEAD with its key, for one stream.
pub(crate) enum Aead {
	Aes128Gcm(Box<Aes128Gcm>),
	ChaCha20Poly1305(Box<ChaCha20Poly1305>),
}

impl Aead {
	/// The AEAD of video and control: AES-128-GCM under the launch key, or ChaCha20-Poly1305 under
	/// the key derived from it. `None` for a launch key that is not 16 bytes.
	pub fn session(cipher: Cipher, keys: &SessionKeyData) -> Option<Self> {
		let (key, key_id) = launch_key(keys)?;
		Some(match cipher {
			Cipher::Aes128Gcm => Self::Aes128Gcm(Box::new(Aes128Gcm::new(key.into()))),
			Cipher::ChaCha20Poly1305 => {
				Self::ChaCha20Poly1305(Box::new(ChaCha20Poly1305::new(&chacha20_key(key, key_id).into())))
			},
		})
	}

	/// The AEAD of AEAD audio packets.
	pub fn audio(cipher: Cipher, keys: &SessionKeyData) -> Option<Self> {
		Self::stream(cipher, keys, AUDIO_LABEL)
	}

	/// The AEAD of AEAD microphone packets.
	pub fn microphone(cipher: Cipher, keys: &SessionKeyData) -> Option<Self> {
		Self::stream(cipher, keys, MICROPHONE_LABEL)
	}

	fn stream(cipher: Cipher, keys: &SessionKeyData, label: &[u8]) -> Option<Self> {
		let (key, key_id) = launch_key(keys)?;
		Some(match cipher {
			Cipher::Aes128Gcm => {
				let mut stream = [0u8; 16];
				stream_key(key, key_id, label, &mut stream);
				Self::Aes128Gcm(Box::new(Aes128Gcm::new(&stream.into())))
			},
			Cipher::ChaCha20Poly1305 => {
				let mut stream = [0u8; 32];
				stream_key(key, key_id, label, &mut stream);
				Self::ChaCha20Poly1305(Box::new(ChaCha20Poly1305::new(&stream.into())))
			},
		})
	}

	/// Encrypts `buffer` in place and returns the tag.
	pub fn seal(&self, nonce: &[u8; 12], associated: &[u8], buffer: &mut [u8]) -> Option<[u8; TAG_SIZE]> {
		let tag = match self {
			Self::Aes128Gcm(aead) => aead.encrypt_in_place_detached(nonce.into(), associated, buffer),
			Self::ChaCha20Poly1305(aead) => aead.encrypt_in_place_detached(nonce.into(), associated, buffer),
		};
		tag.ok().map(Into::into)
	}

	/// Decrypts `buffer` in place, or returns `false` (with `buffer` in an unknown state) when it
	/// does not authenticate.
	#[must_use]
	pub fn open(&self, nonce: &[u8; 12], associated: &[u8], buffer: &mut [u8], tag: &[u8; TAG_SIZE]) -> bool {
		match self {
			Self::Aes128Gcm(aead) => aead.decrypt_in_place_detached(nonce.into(), associated, buffer, tag.into()),
			Self::ChaCha20Poly1305(aead) => {
				aead.decrypt_in_place_detached(nonce.into(), associated, buffer, tag.into())
			},
		}
		.is_ok()
	}
}

/// The AEAD of one stream, made again when the launch key or the cipher changes (a client that
/// resumes, or takes the session over).
pub(crate) struct AeadCache {
	make: fn(Cipher, &SessionKeyData) -> Option<Aead>,
	made_for: Option<(Vec<u8>, i64, Cipher)>,
	aead: Option<Aead>,
}

impl AeadCache {
	/// A cache of the AEADs that `make` makes, such as [`Aead::audio`].
	pub fn new(make: fn(Cipher, &SessionKeyData) -> Option<Aead>) -> Self {
		Self {
			make,
			made_for: None,
			aead: None,
		}
	}

	/// Makes the AEAD again if `keys` changed since the last call, and returns whether it did.
	pub fn update(&mut self, keys: &SessionKeyData) -> bool {
		let unchanged = self.made_for.as_ref().is_some_and(|(key, key_id, cipher)| {
			*key == keys.remote_input_key && *key_id == keys.remote_input_key_id && *cipher == keys.ciphers.cipher
		});
		if unchanged {
			return false;
		}
		self.made_for = Some((
			keys.remote_input_key.clone(),
			keys.remote_input_key_id,
			keys.ciphers.cipher,
		));
		self.aead = (self.make)(keys.ciphers.cipher, keys);
		true
	}

	/// The AEAD for the keys of the last [`Self::update`], `None` for a key of the wrong length.
	pub fn get(&self) -> Option<&Aead> {
		self.aead.as_ref()
	}
}

/// The counters of AEAD packets taken in the last 4096, so a copy of a packet is dropped.
pub(crate) struct ReplayWindow {
	highest: Option<u64>,
	seen: Box<[u64; Self::SIZE as usize / 64]>,
}

impl ReplayWindow {
	/// The number of counters below the highest one that are remembered.
	const SIZE: u64 = 4096;

	pub fn new() -> Self {
		Self {
			highest: None,
			seen: Box::new([0; Self::SIZE as usize / 64]),
		}
	}

	fn bit(counter: u64) -> (usize, u64) {
		let index = counter % Self::SIZE;
		((index / 64) as usize, 1 << (index % 64))
	}

	/// Whether a packet with `counter` is new: higher than any so far, or within the window and not
	/// seen yet. Check before decrypting, and [`Self::accept`] after it authenticated.
	pub fn is_new(&self, counter: u64) -> bool {
		let Some(highest) = self.highest else {
			return true;
		};
		if counter > highest {
			return true;
		}
		let (word, bit) = Self::bit(counter);
		highest - counter < Self::SIZE && self.seen[word] & bit == 0
	}

	/// Remembers `counter`, of a packet that authenticated.
	pub fn accept(&mut self, counter: u64) {
		match self.highest {
			Some(highest) if counter <= highest => {},
			Some(highest) if counter - highest < Self::SIZE => {
				// Forget the counters that drop out of the window.
				for skipped in highest + 1..counter {
					let (word, bit) = Self::bit(skipped);
					self.seen[word] &= !bit;
				}
				self.highest = Some(counter);
			},
			_ => {
				self.seen.fill(0);
				self.highest = Some(counter);
			},
		}
		let (word, bit) = Self::bit(counter);
		self.seen[word] |= bit;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The launch key and id that the end-to-end test client uses.
	fn keys() -> SessionKeyData {
		SessionKeyData {
			remote_input_key: (7..23).collect(),
			remote_input_key_id: 77,
			ids: crate::session::stream::client_ids::ClientIds::generate(),
			ciphers: SessionCiphers::default(),
		}
	}

	fn hex(bytes: &[u8]) -> String {
		bytes.iter().map(|b| format!("{b:02x}")).collect()
	}

	#[test]
	fn choices() {
		assert_eq!(Cipher::from_choice(None), Some(Cipher::Aes128Gcm));
		assert_eq!(Cipher::from_choice(Some("0")), Some(Cipher::Aes128Gcm));
		assert_eq!(Cipher::from_choice(Some("1")), Some(Cipher::Aes128Gcm));
		assert_eq!(Cipher::from_choice(Some(" 2 ")), Some(Cipher::ChaCha20Poly1305));
		for value in ["3", "4", "6", "256", "", "chacha"] {
			assert_eq!(Cipher::from_choice(Some(value)), None, "{value:?}");
		}
		assert!(audio_aead_requested(Some("1")));
		assert!(audio_aead_requested(Some(" 1")));
		for value in [None, Some("0"), Some("2"), Some("true"), Some("")] {
			assert!(!audio_aead_requested(value), "{value:?}");
		}
	}

	// The expected bytes below come from Python's `hmac` and `cryptography` modules, not from
	// this code.

	#[test]
	fn chacha20_key_is_hkdf_of_the_launch_key() {
		let keys = keys();
		let (key, key_id) = launch_key(&keys).unwrap();
		assert_eq!(
			hex(&chacha20_key(key, key_id)),
			"0878e87a5383798761897d063a0cb231f8cb1e5b3d21e595d66b1a72f11015ce"
		);
	}

	#[test]
	fn stream_keys_are_hkdf_expand_of_the_launch_key() {
		let keys = keys();
		let (key, key_id) = launch_key(&keys).unwrap();
		let mut short = [0u8; 16];
		let mut long = [0u8; 32];
		stream_key(key, key_id, AUDIO_LABEL, &mut short);
		stream_key(key, key_id, AUDIO_LABEL, &mut long);
		assert_eq!(hex(&short), "dfbdf125afa047c3a9d7535773842bf3");
		assert_eq!(&long[..16], &short);
		stream_key(key, key_id, MICROPHONE_LABEL, &mut short);
		assert_eq!(hex(&short), "7c6eb07e69e1278dd470f7b1cc00884a");
	}

	#[test]
	fn the_stock_aes_gcm_is_unchanged() {
		// A control packet's sealing, as Moonshine did it before: the launch key itself, the V2
		// nonce, no associated data.
		let aead = Aead::session(Cipher::Aes128Gcm, &keys()).unwrap();
		let mut nonce = [0u8; 12];
		nonce[..4].copy_from_slice(&5u32.to_le_bytes());
		nonce[10] = b'H';
		nonce[11] = b'C';
		let mut buffer = *b"\x00\x01\x04\x00ping";
		let tag = aead.seal(&nonce, b"", &mut buffer).unwrap();
		assert_eq!(hex(&buffer), "0d147cdf9a365d3b");
		assert_eq!(hex(&tag), "d1e983cb090912e5df4a9188be9f0023");
	}

	#[test]
	fn chacha20_round_trip_with_a_known_nonce() {
		let aead = Aead::session(Cipher::ChaCha20Poly1305, &keys()).unwrap();
		let mut nonce = [0u8; 12];
		nonce[..8].copy_from_slice(&3u64.to_le_bytes());
		nonce[11] = b'V';
		let mut buffer = *b"video shard";
		let tag = aead.seal(&nonce, b"", &mut buffer).unwrap();
		assert_eq!(hex(&buffer), "d8ee775a6d9b408bc9eb0b");
		assert_eq!(hex(&tag), "df4e583a54c993bed8a55296a4464db5");
		assert!(aead.open(&nonce, b"", &mut buffer, &tag));
		assert_eq!(&buffer, b"video shard");
	}

	#[test]
	fn stream_aeads_follow_the_choice() {
		let header = [0x80, 97, 0, 1, 0, 0, 0, 5, 0, 0, 0, 0];
		let nonce = stream_nonce(77, 1);
		assert_eq!(hex(&nonce), "0000004d0000000000000001");
		let mut expected = [
			(Cipher::Aes128Gcm, "1dd7dbfc", "e846ee0c94b279a93c7a599e16e61b42"),
			(Cipher::ChaCha20Poly1305, "282cc7fe", "4d9ee439cbcd04f15855c94e96bded83"),
		]
		.into_iter();
		for cipher in [Cipher::Aes128Gcm, Cipher::ChaCha20Poly1305] {
			let aead = Aead::audio(cipher, &keys()).unwrap();
			let mut buffer = *b"opus";
			let tag = aead.seal(&nonce, &header, &mut buffer).unwrap();
			let (_, sealed, sealed_tag) = expected.next().unwrap();
			assert_eq!(hex(&buffer), sealed, "{cipher:?}");
			assert_eq!(hex(&tag), sealed_tag, "{cipher:?}");

			// Another header, nonce, key or tag does not open.
			let mut other_header = header;
			other_header[7] = 6;
			assert!(!aead.open(&nonce, &other_header, &mut buffer.clone(), &tag));
			assert!(!aead.open(&stream_nonce(77, 2), &header, &mut buffer.clone(), &tag));
			let microphone = Aead::microphone(cipher, &keys()).unwrap();
			assert!(!microphone.open(&nonce, &header, &mut buffer.clone(), &tag));
			let mut other_tag = tag;
			other_tag[0] ^= 1;
			assert!(!aead.open(&nonce, &header, &mut buffer.clone(), &other_tag));
			assert!(aead.open(&nonce, &header, &mut buffer, &tag));
			assert_eq!(&buffer, b"opus");
		}
	}

	#[test]
	fn the_cache_follows_the_keys() {
		let mut cache = AeadCache::new(Aead::audio);
		let mut keys = keys();
		assert!(cache.update(&keys));
		assert!(!cache.update(&keys));
		let nonce = stream_nonce(77, 9);
		let mut sealed = *b"opus";
		let tag = cache.get().unwrap().seal(&nonce, b"", &mut sealed).unwrap();
		for change in 0..3 {
			match change {
				0 => keys.ciphers.cipher = Cipher::ChaCha20Poly1305,
				1 => keys.remote_input_key_id = 78,
				_ => keys.remote_input_key[0] ^= 1,
			}
			assert!(cache.update(&keys), "{change}");
			assert!(
				!cache.get().unwrap().open(&nonce, b"", &mut sealed.clone(), &tag),
				"{change}"
			);
		}
	}

	#[test]
	fn a_wrong_key_length_has_no_aead() {
		let keys = SessionKeyData {
			remote_input_key: vec![1; 15],
			remote_input_key_id: 1,
			ids: crate::session::stream::client_ids::ClientIds::generate(),
			ciphers: SessionCiphers::default(),
		};
		assert!(Aead::session(Cipher::Aes128Gcm, &keys).is_none());
		assert!(Aead::audio(Cipher::ChaCha20Poly1305, &keys).is_none());
	}

	#[test]
	fn the_replay_window_takes_each_counter_once() {
		let mut window = ReplayWindow::new();
		for counter in [5, 3, 4, 10, 6] {
			assert!(window.is_new(counter), "{counter}");
			window.accept(counter);
			assert!(!window.is_new(counter), "{counter}");
		}
		assert!(window.is_new(7));
		// Too old to tell.
		window.accept(10 + ReplayWindow::SIZE);
		assert!(!window.is_new(10));
		assert!(window.is_new(11));
		assert!(!window.is_new(10 + ReplayWindow::SIZE));
		// A jump past the window forgets everything below it.
		window.accept(100_000);
		assert!(window.is_new(100_000 - 1));
		assert!(!window.is_new(100_000 - ReplayWindow::SIZE));
	}
}
