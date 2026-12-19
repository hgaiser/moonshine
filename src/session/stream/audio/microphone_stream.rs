//! The microphone of a Moonlight-protocol client (Nightjar, and Apollo's clients): Opus packets
//! on their own UDP port, offered in the DESCRIBE answer and set up with `SETUP streamid=mic`.
//!
//! Each datagram is a 12-byte header (a zero byte, the packet type 0x61, the sequence number
//! (u16), the client's clock in milliseconds (u32), the magic 0x12345678, all little-endian) and
//! the Opus packet, encrypted with AES-128-CBC under the launch key. The IV is the launch key id
//! plus the sequence number (big-endian) followed by zero bytes. A client that asked for
//! single framing (`x-rl-mic.framing:1`) pads with PKCS#7 alone; older clients first pad the
//! packet to whole blocks with bytes that hold the pad length, then add PKCS#7.
//!
//! A client that asked for AEAD packets (`x-rl-audio.aead:1`, see `stream::cipher`) sets bit 0 of
//! the first byte and adds the rollover count of the sequence number (u32, little-endian) to the
//! header. The 16-byte header is the associated data, and the tag follows the ciphertext.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aes::cipher::{Array, BlockModeDecrypt, KeyIvInit};
use inout::block_padding::Pkcs7;
use tokio::net::UdpSocket;

use super::{MicrophoneHandle, MicrophonePacket};
use crate::session::SessionKeysReceiver;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::cipher::{Aead, AeadCache, ReplayWindow, TAG_SIZE, stream_nonce};
use async_shutdown::ShutdownManager;

/// The packet type of a microphone datagram.
const PACKET_TYPE_OPUS: u8 = 0x61;

/// The magic at the end of the header.
const MAGIC: u32 = 0x1234_5678;

/// The size of the header.
const HEADER_SIZE: usize = 12;

/// The size of the header of an AEAD datagram: the header, then the rollover count.
const AEAD_HEADER_SIZE: usize = 16;

/// The flag in the first byte of an AEAD datagram.
const FLAG_AEAD: u8 = 0x01;

/// The largest datagram a client sends.
const MAX_DATAGRAM_SIZE: usize = 1400;

/// The DESCRIBE lines that offer the microphone on `port`: clients look for the `rtpmap`.
pub(crate) fn describe_lines(port: u16) -> String {
	format!("m=audio {port} RTP/AVP 96\na=rtpmap:96 opus/48000/1\na=fmtp:96 minptime=10;useinbandfec=1\n")
}

/// The RTSP header with which the `SETUP streamid=mic` answer offers single framing.
pub(crate) const FRAMING_HEADER: &str = "X-RL-Mic-Framing";

/// The ANNOUNCE attribute with which a client picks single framing.
pub(crate) const FRAMING_ATTRIBUTE: &str = "x-rl-mic.framing";

/// The sequence number and the encrypted Opus packet of a datagram, or `None` when it is not a
/// microphone datagram.
fn parse(datagram: &[u8]) -> Option<(u16, &[u8])> {
	if datagram.len() <= HEADER_SIZE
		|| datagram[1] != PACKET_TYPE_OPUS
		|| u32::from_le_bytes(datagram[8..12].try_into().ok()?) != MAGIC
	{
		return None;
	}
	Some((u16::from_le_bytes([datagram[2], datagram[3]]), &datagram[HEADER_SIZE..]))
}

/// The sequence number and the 64-bit counter of an AEAD datagram, or `None` when it is not one.
fn parse_sealed(datagram: &[u8]) -> Option<(u16, u64)> {
	if datagram.len() <= AEAD_HEADER_SIZE + TAG_SIZE || datagram[0] & FLAG_AEAD == 0 {
		return None;
	}
	let (sequence, _) = parse(datagram)?;
	let rollover = u32::from_le_bytes(datagram[12..16].try_into().ok()?);
	Some((sequence, (u64::from(rollover) << 16) | u64::from(sequence)))
}

/// The Opus packet of the AEAD datagram with `counter`, or `None` when it does not authenticate.
fn open_sealed(datagram: &[u8], aead: &Aead, key_id: u32, counter: u64) -> Option<Vec<u8>> {
	let (header, sealed) = datagram.split_at(AEAD_HEADER_SIZE);
	let (body, tag) = sealed.split_at(sealed.len() - TAG_SIZE);
	let mut opus = body.to_vec();
	let opened = aead.open(&stream_nonce(key_id, counter), header, &mut opus, tag.try_into().ok()?);
	(opened && !opus.is_empty()).then_some(opus)
}

/// The Opus packet in an encrypted payload.
fn open(payload: &[u8], key: &[u8], key_id: u32, sequence: u16, single_framing: bool) -> Option<Vec<u8>> {
	let key: &Array<u8, _> = key.try_into().ok()?;
	let mut iv = [0u8; 16];
	iv[..4].copy_from_slice(&key_id.wrapping_add(u32::from(sequence)).to_be_bytes());
	let mut buffer = payload.to_vec();
	let opus = cbc::Decryptor::<aes::Aes128>::new(key, &iv.into())
		.decrypt_padded::<Pkcs7>(&mut buffer)
		.ok()?;
	let mut length = opus.len();
	if !single_framing {
		// The inner padding: `pad` bytes that hold `pad`, when the packet was not whole blocks.
		let pad = usize::from(*opus.last()?);
		if (1..16).contains(&pad) && pad < length && opus[length - pad..].iter().all(|&b| usize::from(b) == pad) {
			length -= pad;
		}
	}
	(length > 0).then(|| opus[..length].to_vec())
}

/// How long a client holds the microphone after its last packet: another client's packets are
/// dropped meanwhile, as one microphone plays at a time.
const HOLD: Duration = Duration::from_secs(1);

/// A client that may send its microphone.
struct Sender {
	id: u64,
	keys_rx: SessionKeysReceiver,
	single_framing: bool,
	/// Its name, for the log.
	name: String,
}

#[derive(Default)]
struct Senders {
	next: u64,
	senders: Vec<Sender>,
	/// The client whose microphone plays, and when its last packet came.
	holder: Option<(u64, Instant)>,
	/// When each client's packets were dropped last, while another's played.
	dropped: HashMap<u64, Instant>,
}

/// The clients whose microphones the session takes, on the one microphone port: the owner's and
/// the guests'. Each opens its datagrams with its own keys; the port finds the client of a
/// datagram by its address, or else by the keys that open it.
#[derive(Clone, Default)]
pub(crate) struct MicrophoneSenders(Arc<Mutex<Senders>>);

impl MicrophoneSenders {
	fn lock(&self) -> std::sync::MutexGuard<'_, Senders> {
		self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	/// Take the microphone of a client: returns its number, for [`Self::remove`] and
	/// [`Self::busy`].
	pub fn add(&self, keys_rx: SessionKeysReceiver, single_framing: bool, name: String) -> u64 {
		let mut senders = self.lock();
		let id = senders.next;
		senders.next += 1;
		senders.senders.push(Sender {
			id,
			keys_rx,
			single_framing,
			name,
		});
		id
	}

	/// Stop taking a client's microphone.
	pub fn remove(&self, id: u64) {
		let mut senders = self.lock();
		senders.senders.retain(|sender| sender.id != id);
		senders.dropped.remove(&id);
		if senders.holder.is_some_and(|(holder, _)| holder == id) {
			senders.holder = None;
		}
	}

	/// Whether client `id`'s microphone reaches the host while another's plays.
	pub fn busy(&self, id: u64) -> bool {
		let senders = self.lock();
		let now = Instant::now();
		senders
			.dropped
			.get(&id)
			.is_some_and(|dropped| now.duration_since(*dropped) < HOLD * 2)
			&& senders
				.holder
				.is_some_and(|(holder, at)| holder != id && now.duration_since(at) < HOLD)
	}

	/// Whether client `id` may play now, and if so it holds the microphone.
	fn hold(&self, id: u64, now: Instant) -> bool {
		let mut senders = self.lock();
		match senders.holder {
			Some((holder, at)) if holder != id && now.duration_since(at) < HOLD => {
				senders.dropped.insert(id, now);
				false
			},
			_ => {
				senders.holder = Some((id, now));
				senders.dropped.remove(&id);
				true
			},
		}
	}
}

/// What the port keeps of a client between its datagrams.
struct SenderState {
	address: Option<SocketAddr>,
	/// The sequence numbers as one counter, past the wrap of the 16 bits on the wire.
	last: Option<u32>,
	aead: AeadCache,
	window: ReplayWindow,
	received: u64,
}

impl SenderState {
	fn new() -> Self {
		Self {
			address: None,
			last: None,
			aead: AeadCache::new(Aead::microphone),
			window: ReplayWindow::new(),
			received: 0,
		}
	}

	/// The sequence number and the Opus packet of a datagram, when it is this client's.
	fn open(
		&mut self,
		datagram: &[u8],
		keys: &crate::session::SessionKeyData,
		single_framing: bool,
	) -> Option<(u32, Vec<u8>)> {
		let key_id = keys.remote_input_key_id as u32;
		let (sequence, opus) = if keys.ciphers.audio_aead {
			// A new key starts the client's counter again.
			if self.aead.update(keys) {
				self.window = ReplayWindow::new();
			}
			let (sequence, counter) = parse_sealed(datagram)?;
			if !self.window.is_new(counter) {
				tracing::trace!("Dropping a microphone packet that came before.");
				return None;
			}
			let opus = self
				.aead
				.get()
				.and_then(|aead| open_sealed(datagram, aead, key_id, counter))?;
			self.window.accept(counter);
			(sequence, opus)
		} else {
			let (sequence, payload) = parse(datagram)?;
			(
				sequence,
				open(payload, &keys.remote_input_key, key_id, sequence, single_framing)?,
			)
		};
		let extended = match self.last {
			Some(last) => last.wrapping_add(u32::from(sequence.wrapping_sub(last as u16)) as i16 as u32),
			None => u32::from(sequence),
		};
		self.last = Some(extended);
		Some((extended, opus))
	}
}

/// Opens the datagrams of the port's clients, and numbers the packets that play as one stream.
struct Receiver {
	senders: MicrophoneSenders,
	/// The party, which hears every microphone.
	party: Option<super::party::Party>,
	states: HashMap<u64, SenderState>,
	/// The client that played last, and what its sequence numbers add to make the stream's.
	playing: Option<(u64, u32)>,
	/// The stream's last sequence number.
	out_last: Option<u32>,
}

impl Receiver {
	fn new(senders: MicrophoneSenders, party: Option<super::party::Party>) -> Self {
		Self {
			senders,
			party,
			states: HashMap::new(),
			playing: None,
			out_last: None,
		}
	}

	/// The packet a datagram from `address` plays, if any.
	fn receive(&mut self, datagram: &[u8], address: SocketAddr, now: Instant) -> Option<MicrophonePacket> {
		// The clients, the one at this address first.
		let candidates: Vec<(u64, crate::session::SessionKeyData, bool, String)> = {
			let senders = self.senders.lock();
			self.states
				.retain(|id, _| senders.senders.iter().any(|sender| sender.id == *id));
			let mut candidates: Vec<_> = senders
				.senders
				.iter()
				.map(|sender| {
					(
						sender.id,
						sender.keys_rx.borrow().clone(),
						sender.single_framing,
						sender.name.clone(),
					)
				})
				.collect();
			candidates.sort_by_key(|(id, ..)| self.states.get(id).and_then(|state| state.address) != Some(address));
			candidates
		};
		let (id, name, (extended, opus)) = candidates.into_iter().find_map(|(id, keys, single_framing, name)| {
			let state = self.states.entry(id).or_insert_with(SenderState::new);
			let opened = state.open(datagram, &keys, single_framing)?;
			state.address = Some(address);
			Some((id, name, opened))
		})?;
		let state = self.states.get_mut(&id)?;
		state.received += 1;
		if state.received == 1 {
			tracing::info!("Receiving the microphone of {name}.");
		}
		if let Some(party) = &self.party {
			party.voice(id, extended, &opus);
		}
		if !self.senders.hold(id, now) {
			tracing::trace!("Dropping the microphone of {name}: another one plays.");
			return None;
		}
		// Another client's microphone continues the stream's numbers.
		let offset = match self.playing {
			Some((playing, offset)) if playing == id => offset,
			_ => {
				let next = self.out_last.map_or(extended, |last| last.wrapping_add(1));
				let offset = next.wrapping_sub(extended);
				if self.playing.is_some() {
					tracing::info!("The microphone of {name} plays now.");
				}
				self.playing = Some((id, offset));
				offset
			},
		};
		let sequence = extended.wrapping_add(offset);
		self.out_last = Some(match self.out_last {
			Some(last) if (sequence.wrapping_sub(last) as i32) < 0 => last,
			_ => sequence,
		});
		Some(MicrophonePacket { sequence, data: opus })
	}
}

/// Takes the microphone datagrams of the clients in `senders` on `socket` and gives the Opus
/// packets to `microphone`, until the session stops.
pub(crate) fn spawn(
	socket: UdpSocket,
	microphone: MicrophoneHandle,
	senders: MicrophoneSenders,
	party: Option<super::party::Party>,
	stop: ShutdownManager<SessionShutdownReason>,
) {
	tokio::spawn(async move {
		let mut buffer = [0u8; MAX_DATAGRAM_SIZE];
		let mut receiver = Receiver::new(senders, party);
		let mut received = 0u64;
		while let Ok(Ok((length, address))) = stop.wrap_cancel(socket.recv_from(&mut buffer)).await {
			let Some(packet) = receiver.receive(&buffer[..length], address, Instant::now()) else {
				continue;
			};
			received += 1;
			microphone.send(packet);
		}
		tracing::debug!("Microphone stream stopped after {received} packets.");
	});
}

#[cfg(test)]
mod tests {
	use super::*;
	use aes::cipher::BlockModeEncrypt;

	const KEY: [u8; 16] = [7; 16];

	fn datagram(sequence: u16, opus: &[u8], single_framing: bool) -> Vec<u8> {
		let mut body = opus.to_vec();
		if !single_framing {
			let pad = (16 - opus.len() % 16) % 16;
			body.extend(std::iter::repeat_n(pad as u8, pad));
		}
		let mut iv = [0u8; 16];
		iv[..4].copy_from_slice(&(42u32 + u32::from(sequence)).to_be_bytes());
		let length = body.len();
		body.resize(length + 16, 0);
		let sealed = cbc::Encryptor::<aes::Aes128>::new(&KEY.into(), &iv.into())
			.encrypt_padded::<Pkcs7>(&mut body, length)
			.unwrap()
			.to_vec();
		let mut out = vec![0, PACKET_TYPE_OPUS];
		out.extend_from_slice(&sequence.to_le_bytes());
		out.extend_from_slice(&1234u32.to_le_bytes());
		out.extend_from_slice(&MAGIC.to_le_bytes());
		out.extend_from_slice(&sealed);
		out
	}

	#[test]
	fn both_framings_open() {
		for single in [true, false] {
			for opus in [vec![0xAB; 20], vec![0xCD; 32], vec![0x01; 17]] {
				let datagram = datagram(300, &opus, single);
				let (sequence, payload) = parse(&datagram).unwrap();
				assert_eq!(sequence, 300);
				assert_eq!(open(payload, &KEY, 42, sequence, single), Some(opus));
			}
		}
	}

	/// An AEAD datagram as a client seals it.
	fn sealed(keys: &crate::session::SessionKeyData, counter: u64, opus: &[u8]) -> Vec<u8> {
		let mut out = vec![FLAG_AEAD, PACKET_TYPE_OPUS];
		out.extend_from_slice(&(counter as u16).to_le_bytes());
		out.extend_from_slice(&1234u32.to_le_bytes());
		out.extend_from_slice(&MAGIC.to_le_bytes());
		out.extend_from_slice(&((counter >> 16) as u32).to_le_bytes());
		let mut body = opus.to_vec();
		let aead = Aead::microphone(keys.ciphers.cipher, keys).unwrap();
		let tag = aead
			.seal(&stream_nonce(keys.remote_input_key_id as u32, counter), &out, &mut body)
			.unwrap();
		out.extend_from_slice(&body);
		out.extend_from_slice(&tag);
		out
	}

	#[test]
	fn aead_datagrams_open_and_tampered_ones_do_not() {
		use crate::session::stream::cipher::{Cipher, SessionCiphers};
		for cipher in [Cipher::Aes128Gcm, Cipher::ChaCha20Poly1305] {
			let keys = crate::session::SessionKeyData {
				remote_input_key: KEY.to_vec(),
				remote_input_key_id: 42,
				ids: crate::session::stream::client_ids::ClientIds::generate(),
				ciphers: SessionCiphers {
					cipher,
					audio_aead: true,
				},
			};
			let aead = Aead::microphone(cipher, &keys).unwrap();
			let counter = (3 << 16) | 7;
			let datagram = sealed(&keys, counter, &[9; 40]);
			assert_eq!(parse_sealed(&datagram), Some((7, counter)));
			assert_eq!(open_sealed(&datagram, &aead, 42, counter), Some(vec![9; 40]));

			// Any changed byte, in the header, the ciphertext or the tag, fails.
			for index in 0..datagram.len() {
				let mut tampered = datagram.clone();
				tampered[index] ^= 0x10;
				let opened =
					parse_sealed(&tampered).and_then(|(_, counter)| open_sealed(&tampered, &aead, 42, counter));
				assert_eq!(opened, None, "{cipher:?} byte {index}");
			}
			// Another key id, or the audio key, fails.
			assert_eq!(open_sealed(&datagram, &aead, 43, counter), None);
			let audio = Aead::audio(cipher, &keys).unwrap();
			assert_eq!(open_sealed(&datagram, &audio, 42, counter), None);
			// A stock datagram is not an AEAD one.
			assert_eq!(parse_sealed(&datagram_cbc(1, &[1, 2, 3])), None);
		}
	}

	fn datagram_cbc(sequence: u16, opus: &[u8]) -> Vec<u8> {
		datagram(sequence, opus, true)
	}

	/// A single-framing CBC datagram under `key` and key id `key_id`.
	fn datagram_for(key: [u8; 16], key_id: u32, sequence: u16, opus: &[u8]) -> Vec<u8> {
		let mut iv = [0u8; 16];
		iv[..4].copy_from_slice(&key_id.wrapping_add(u32::from(sequence)).to_be_bytes());
		let mut body = opus.to_vec();
		let length = body.len();
		body.resize(length + 16, 0);
		let sealed = cbc::Encryptor::<aes::Aes128>::new(&key.into(), &iv.into())
			.encrypt_padded::<Pkcs7>(&mut body, length)
			.unwrap()
			.to_vec();
		let mut out = vec![0, PACKET_TYPE_OPUS];
		out.extend_from_slice(&sequence.to_le_bytes());
		out.extend_from_slice(&1234u32.to_le_bytes());
		out.extend_from_slice(&MAGIC.to_le_bytes());
		out.extend_from_slice(&sealed);
		out
	}

	fn keys(key: [u8; 16], key_id: i64) -> SessionKeysReceiver {
		tokio::sync::watch::channel(crate::session::SessionKeyData::new(key.to_vec(), key_id)).1
	}

	#[test]
	fn each_client_opens_its_own_and_one_plays_at_a_time() {
		let senders = MicrophoneSenders::default();
		let owner = senders.add(keys([1; 16], 10), true, "owner".to_string());
		let guest = senders.add(keys([2; 16], 20), true, "guest".to_string());
		let mut receiver = Receiver::new(senders.clone(), None);
		let (owner_address, guest_address) = ("10.0.0.1:5000".parse().unwrap(), "10.0.0.2:6000".parse().unwrap());
		let now = Instant::now();

		// The owner plays: its numbers are the stream's.
		for sequence in 100..103u16 {
			let packet = receiver.receive(
				&datagram_for([1; 16], 10, sequence, &[sequence as u8; 30]),
				owner_address,
				now,
			);
			assert_eq!(
				packet.map(|p| (p.sequence, p.data[0])),
				Some((u32::from(sequence), sequence as u8))
			);
		}
		// The guest's microphone reaches the host, but the owner's plays.
		let dropped = receiver.receive(&datagram_for([2; 16], 20, 7, &[0xEE; 30]), guest_address, now);
		assert!(dropped.is_none());
		assert!(senders.busy(guest));
		assert!(!senders.busy(owner));
		// A datagram under another key, at the owner's address, is not the owner's.
		assert!(
			receiver
				.receive(&datagram_for([3; 16], 10, 103, &[1; 30]), owner_address, now)
				.is_none()
		);

		// Once the owner is quiet, the guest plays, and the stream's numbers go on.
		let later = now + HOLD;
		let packet = receiver
			.receive(&datagram_for([2; 16], 20, 8, &[0xEF; 30]), guest_address, later)
			.unwrap();
		assert_eq!((packet.sequence, packet.data[0]), (103, 0xEF));
		let packet = receiver
			.receive(&datagram_for([2; 16], 20, 9, &[0xF0; 30]), guest_address, later)
			.unwrap();
		assert_eq!(packet.sequence, 104);
		assert!(!senders.busy(guest));

		// A guest that left is not heard.
		senders.remove(guest);
		assert!(
			receiver
				.receive(&datagram_for([2; 16], 20, 10, &[1; 30]), guest_address, later + HOLD)
				.is_none()
		);
	}

	#[test]
	fn other_datagrams_are_ignored() {
		let mut datagram = datagram(1, &[1, 2, 3], true);
		assert!(parse(&datagram[..HEADER_SIZE]).is_none());
		datagram[8] ^= 1;
		assert!(parse(&datagram).is_none());
		// The wrong key id gives the wrong IV: the padding does not check out, or the data is
		// garbage. Either way it is not the packet.
		let datagram = super::tests::datagram(1, &[1, 2, 3], true);
		let (sequence, payload) = parse(&datagram).unwrap();
		assert_ne!(open(payload, &KEY, 43, sequence, true), Some(vec![1, 2, 3]));
	}
}
