//! The microphone of a Moonlight-protocol client (Nightjar, and Apollo's clients): Opus packets
//! on their own UDP port, offered in the DESCRIBE answer and set up with `SETUP streamid=mic`.
//!
//! Each datagram is a 12-byte header (a zero byte, the packet type 0x61, the sequence number
//! (u16), the client's clock in milliseconds (u32), the magic 0x12345678, all little-endian) and
//! the Opus packet, encrypted with AES-128-CBC under the launch key. The IV is the launch key id
//! plus the sequence number (big-endian) followed by zero bytes. A client that asked for
//! single framing (`x-rl-mic.framing:1`) pads with PKCS#7 alone; older clients first pad the
//! packet to whole blocks with bytes that hold the pad length, then add PKCS#7.

use aes::cipher::{Array, BlockModeDecrypt, KeyIvInit};
use inout::block_padding::Pkcs7;
use tokio::net::UdpSocket;

use super::{MicrophoneHandle, MicrophonePacket};
use crate::session::SessionKeysReceiver;
use crate::session::manager::SessionShutdownReason;
use async_shutdown::ShutdownManager;

/// The packet type of a microphone datagram.
const PACKET_TYPE_OPUS: u8 = 0x61;

/// The magic at the end of the header.
const MAGIC: u32 = 0x1234_5678;

/// The size of the header.
const HEADER_SIZE: usize = 12;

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

/// Takes a client's microphone datagrams on `socket` and gives the Opus packets to `microphone`,
/// until the session stops.
pub(crate) fn spawn(
	socket: UdpSocket,
	microphone: MicrophoneHandle,
	keys_rx: SessionKeysReceiver,
	single_framing: bool,
	stop: ShutdownManager<SessionShutdownReason>,
) {
	tokio::spawn(async move {
		let mut buffer = [0u8; MAX_DATAGRAM_SIZE];
		// The sequence numbers as one counter, past the wrap of the 16 bits on the wire.
		let mut last: Option<u32> = None;
		let mut received = 0u64;
		while let Ok(Ok((length, _address))) = stop.wrap_cancel(socket.recv_from(&mut buffer)).await {
			let Some((sequence, payload)) = parse(&buffer[..length]) else {
				continue;
			};
			let (key, key_id) = {
				let keys = keys_rx.borrow();
				(keys.remote_input_key.clone(), keys.remote_input_key_id as u32)
			};
			let Some(opus) = open(payload, &key, key_id, sequence, single_framing) else {
				tracing::trace!("Dropping a microphone packet that does not decrypt.");
				continue;
			};
			let extended = match last {
				Some(last) => last.wrapping_add(u32::from(sequence.wrapping_sub(last as u16)) as i16 as u32),
				None => u32::from(sequence),
			};
			last = Some(extended);
			received += 1;
			if received == 1 {
				tracing::info!("Receiving the client's microphone.");
			}
			microphone.send(MicrophonePacket {
				sequence: extended,
				data: opus,
			});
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
