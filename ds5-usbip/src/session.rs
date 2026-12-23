// SPDX-License-Identifier: MIT
// USB/IP session: runs the URB protocol on one connected socket whose other
// end is the vhci-hcd kernel driver (or a test peer). There is no OP_* handshake
// here: the first bytes on the descriptor are USBIP_CMD_SUBMIT / CMD_UNLINK.
//
// Isochronous answers are paced in real time (1 ms per packet), as in the vds
// Windows export: snd-usb-audio is driven by URB completions and would otherwise
// consume audio at network speed. HID input reports leave every 4 ms, as a real
// DualSense does on USB.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::descriptors as ds;
use crate::device::{DualSenseDevice, Hid, SetupPacket};
use crate::protocol::{
	CMD_SUBMIT, CMD_UNLINK, CmdSubmit, DIR_IN, DIR_OUT, HEADER_LEN, Header, ISO_DESCRIPTOR_LEN, IsoPacketDescriptor,
	decode_iso, encode_ret_submit, encode_ret_unlink,
};

const MAX_TRANSFER: i32 = 1 << 20;
const MAX_ISO_PACKETS: i32 = 1024;
const ISO_PACKET: Duration = Duration::from_micros(ds::ISO_PACKET_US as u64);
const HID_INTERVAL: Duration = Duration::from_micros(ds::HID_INTERVAL_US as u64);
/// An isochronous stream idle for longer than this restarts its timeline.
const ISO_RESTART_GAP: Duration = Duration::from_millis(20);
/// Microphone: silence, 48 stereo frames per 1 ms packet.
const AUDIO_IN_PACKET_BYTES: u32 = ds::SAMPLE_RATE / 1000 * ds::AUDIO_IN_CHANNELS * 2;

/// The device's number for the driver, which names it in every command: bus 1, device 1.
pub const DEVICE_ID: u32 = 1 << 16 | 1;

/// USB/IP's number for the device's speed (high speed).
pub const SPEED: u32 = 3;

/// A reply waiting for its due time (isochronous URBs).
struct Deferred {
	seqnum: u32,
	bytes: Vec<u8>,
}

/// An IN interrupt request waiting for the next HID tick.
struct PendingHidIn {
	seqnum: u32,
	length: i32,
}

/// The replies to send later.
#[derive(Default)]
struct Queue {
	stopping: bool,
	/// By due time, then by a counter: equal due times keep their order.
	deferred: BTreeMap<(Instant, u64), Deferred>,
	next_key: u64,
	hid_pending: VecDeque<PendingHidIn>,
	iso_out_anchor: Option<Instant>,
	iso_in_anchor: Option<Instant>,
}

/// Everything shared between the owner and the two session threads.
struct Shared {
	socket: UnixStream,
	device: DualSenseDevice,
	stop_requested: AtomicBool,
	send_lock: Mutex<()>,
	queue: Mutex<Queue>,
	cv: Condvar,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
	m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Due time of an isochronous reply: the URB completes when its packets have
/// been "played", at 1 ms per packet, after the previous URB of the same direction.
fn schedule(anchor: &mut Option<Instant>, npackets: usize) -> Instant {
	let now = Instant::now();
	let start = match *anchor {
		Some(a) if a + ISO_RESTART_GAP >= now => a,
		_ => now, // start or resume of the stream
	};
	let end = start + ISO_PACKET * npackets as u32;
	*anchor = Some(end);
	end
}

fn defer(q: &mut Queue, due: Instant, seqnum: u32, bytes: Vec<u8>) {
	let key = (due, q.next_key);
	q.next_key += 1;
	q.deferred.insert(key, Deferred { seqnum, bytes });
}

impl Shared {
	fn send_bytes(&self, bytes: &[u8]) -> bool {
		let _guard = locked(&self.send_lock);
		(&self.socket).write_all(bytes).is_ok()
	}

	/// Fills `bytes`; false at the end of the stream.
	fn receive(&self, bytes: &mut [u8]) -> bool {
		(&self.socket).read_exact(bytes).is_ok()
	}

	fn reader_loop(&self) {
		loop {
			let mut buf = [0u8; HEADER_LEN];
			if !self.receive(&mut buf) {
				break;
			}
			let h = Header::from_bytes(&buf);
			let command = h.base.command;
			let ok = if command == CMD_SUBMIT {
				self.handle_submit(&h)
			} else if command == CMD_UNLINK {
				self.handle_unlink(&h)
			} else {
				tracing::warn!("Unknown USB/IP command {command:#x}: the session ends.");
				false
			};
			if !ok {
				break;
			}
		}
		locked(&self.queue).stopping = true;
		self.cv.notify_all();
		if !self.stop_requested.load(Ordering::SeqCst) {
			tracing::debug!("The driver closed the USB/IP session.");
		}
	}

	fn handle_submit(&self, h: &Header) -> bool {
		let seqnum = h.base.seqnum;
		let direction = h.base.direction;
		let ep = h.base.ep;
		let c = h.cmd_submit();
		let length = c.transfer_buffer_length;
		let start_frame = c.start_frame;
		let mut npackets = c.number_of_packets;

		if !(0..=MAX_TRANSFER).contains(&length) || npackets > MAX_ISO_PACKETS {
			tracing::warn!("A USB/IP request has a length of {length} and {npackets} packets: the session ends.");
			return false;
		}
		let iso = npackets > 0;
		if npackets < 0 {
			npackets = 0; // 0xffffffff: not isochronous (Windows client)
		}

		let mut out_data = Vec::new();
		if direction == DIR_OUT && length > 0 {
			out_data = vec![0; length as usize];
			if !self.receive(&mut out_data) {
				return false;
			}
		}
		let mut iso_desc = Vec::new();
		if iso {
			let mut raw = vec![0; npackets as usize * ISO_DESCRIPTOR_LEN];
			if !self.receive(&mut raw) {
				return false;
			}
			iso_desc = decode_iso(&raw);
			for d in &iso_desc {
				if u64::from(d.offset) + u64::from(d.length) > length as u64 {
					tracing::warn!("A USB/IP packet is outside its buffer: the session ends.");
					return false;
				}
			}
		}

		if ep == 0 {
			return self.handle_control(seqnum, direction, &c, &out_data, length);
		}
		if ep == u32::from(ds::HID_IN_ENDPOINT) && direction == DIR_IN && !iso {
			{
				let mut q = locked(&self.queue);
				q.hid_pending.push_back(PendingHidIn { seqnum, length });
			}
			self.cv.notify_all();
			return true;
		}
		if ep == u32::from(ds::HID_OUT_ENDPOINT) && direction == DIR_OUT && !iso {
			self.device.interrupt_out(&out_data);
			return self.send_bytes(&encode_ret_submit(seqnum, 0, length, 0, 0, &[], &[]));
		}
		if ep == u32::from(ds::AUDIO_OUT_ENDPOINT) && direction == DIR_OUT && iso {
			return self.handle_audio_out(seqnum, start_frame, &iso_desc);
		}
		if ep == u32::from(ds::AUDIO_IN_ENDPOINT) && direction == DIR_IN && iso {
			return self.handle_audio_in(seqnum, start_frame, &iso_desc);
		}
		tracing::debug!("Unexpected USB endpoint {ep}, direction {direction}, isochronous: {iso}.");
		self.send_bytes(&encode_ret_submit(seqnum, -libc::EPIPE, 0, 0, npackets, &[], &[]))
	}

	fn handle_control(&self, seqnum: u32, direction: u32, c: &CmdSubmit, out_data: &[u8], length: i32) -> bool {
		let setup = SetupPacket::parse(&c.setup);
		let mut r = self.device.control(&setup, out_data);
		if direction == DIR_IN && r.data.len() > length as usize {
			r.data.truncate(length as usize);
		}
		let transferred = if direction == DIR_IN {
			r.data.len()
		} else {
			out_data.len()
		};
		if r.status != 0 {
			tracing::trace!(?setup, "Unhandled USB control request.");
		}
		let actual = if r.status != 0 { 0 } else { transferred as i32 };
		let data: &[u8] = if direction == DIR_IN { &r.data } else { &[] };
		self.send_bytes(&encode_ret_submit(seqnum, r.status, actual, 0, 0, data, &[]))
	}

	fn handle_audio_out(&self, seqnum: u32, start_frame: i32, iso_desc: &[IsoPacketDescriptor]) -> bool {
		let mut total: i32 = 0;
		let mut answer = Vec::with_capacity(iso_desc.len());
		for d in iso_desc {
			total += d.length as i32;
			answer.push(IsoPacketDescriptor {
				offset: d.offset,
				length: d.length,
				actual_length: d.length,
				status: 0,
			});
		}
		let bytes = encode_ret_submit(seqnum, 0, total, start_frame, answer.len() as i32, &[], &answer);
		{
			let mut q = locked(&self.queue);
			let due = schedule(&mut q.iso_out_anchor, answer.len());
			defer(&mut q, due, seqnum, bytes);
		}
		self.cv.notify_all();
		true
	}

	fn handle_audio_in(&self, seqnum: u32, start_frame: i32, iso_desc: &[IsoPacketDescriptor]) -> bool {
		// IN data is sent packed (usbip_pad_iso on the vhci side puts it back in place).
		let mut total: i32 = 0;
		let mut answer = Vec::with_capacity(iso_desc.len());
		for d in iso_desc {
			let actual = d.length.min(AUDIO_IN_PACKET_BYTES);
			total += actual as i32;
			answer.push(IsoPacketDescriptor {
				offset: d.offset,
				length: d.length,
				actual_length: actual,
				status: 0,
			});
		}
		let silence = vec![0; total as usize];
		let bytes = encode_ret_submit(seqnum, 0, total, start_frame, answer.len() as i32, &silence, &answer);
		{
			let mut q = locked(&self.queue);
			let due = schedule(&mut q.iso_in_anchor, answer.len());
			defer(&mut q, due, seqnum, bytes);
		}
		self.cv.notify_all();
		true
	}

	fn handle_unlink(&self, h: &Header) -> bool {
		let seqnum = h.base.seqnum;
		let victim = h.cmd_unlink().seqnum;
		let found = {
			let mut q = locked(&self.queue);
			if let Some(i) = q.hid_pending.iter().position(|p| p.seqnum == victim) {
				q.hid_pending.remove(i);
				true
			} else if let Some(key) = q.deferred.iter().find(|(_, d)| d.seqnum == victim).map(|(k, _)| *k) {
				q.deferred.remove(&key);
				true
			} else {
				false
			}
		};
		let status = if found { -libc::ECONNRESET } else { 0 };
		self.send_bytes(&encode_ret_unlink(seqnum, status))
	}

	fn timer_loop(&self) {
		let mut next_hid = Instant::now();
		let mut q = locked(&self.queue);
		while !q.stopping {
			let now = Instant::now();
			let deferred_due = q.deferred.first_key_value().map(|(key, _)| key.0);
			if deferred_due.is_some_and(|due| due <= now) {
				let (_, d) = q.deferred.pop_first().expect("first entry checked above");
				drop(q);
				self.send_bytes(&d.bytes);
				q = locked(&self.queue);
				continue;
			}
			if !q.hid_pending.is_empty() && next_hid <= now {
				let p = q.hid_pending.pop_front().expect("checked non-empty");
				drop(q);
				let report = self.device.input_report();
				let n = report.len().min(p.length as usize);
				self.send_bytes(&encode_ret_submit(p.seqnum, 0, n as i32, 0, 0, &report[..n], &[]));
				q = locked(&self.queue);
				// Keeps the phase when the delay is small; after a gap, restarts
				// from now (never two reports back to back).
				next_hid += HID_INTERVAL;
				if next_hid <= now {
					next_hid = now + HID_INTERVAL;
				}
				continue;
			}
			let wake = if q.hid_pending.is_empty() {
				deferred_due
			} else {
				Some(deferred_due.map_or(next_hid, |due| due.min(next_hid)))
			};
			q = match wake {
				None => self.cv.wait(q).unwrap_or_else(PoisonError::into_inner),
				Some(at) => {
					self.cv
						.wait_timeout(q, at.saturating_duration_since(now))
						.unwrap_or_else(PoisonError::into_inner)
						.0
				},
			};
		}
	}
}

/// The device on one socket: a reader thread handles the driver's commands, a timer thread sends the
/// replies that are due later. Dropping it stops both and closes the socket.
pub struct UsbipSession {
	shared: Arc<Shared>,
	threads: Vec<JoinHandle<()>>,
}

impl UsbipSession {
	/// Starts the session on `socket`, whose other end is for the driver. `hid` is the pad.
	pub fn start(socket: UnixStream, hid: Box<dyn Hid>) -> io::Result<Self> {
		let shared = Arc::new(Shared {
			socket,
			device: DualSenseDevice::new(hid),
			stop_requested: AtomicBool::new(false),
			send_lock: Mutex::new(()),
			queue: Mutex::new(Queue::default()),
			cv: Condvar::new(),
		});
		// Dropped, and thus stopped, when a thread does not start.
		let mut session = Self {
			shared: shared.clone(),
			threads: Vec::new(),
		};
		let timer = shared.clone();
		let builder = thread::Builder::new().name("usb-pad-timer".into());
		session.threads.push(builder.spawn(move || timer.timer_loop())?);
		let builder = thread::Builder::new().name("usb-pad".into());
		session.threads.push(builder.spawn(move || shared.reader_loop())?);
		Ok(session)
	}
}

impl Drop for UsbipSession {
	fn drop(&mut self) {
		self.shared.stop_requested.store(true, Ordering::SeqCst);
		// This wakes the reader, and a blocked write.
		let _ = self.shared.socket.shutdown(Shutdown::Both);
		locked(&self.shared.queue).stopping = true;
		self.shared.cv.notify_all();
		for thread in self.threads.drain(..) {
			let _ = thread.join();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::device::Report;
	use crate::protocol::{CmdUnlink, HeaderBasic, RET_SUBMIT, RET_UNLINK, encode_iso};

	type Bytes = Vec<u8>;
	type Recorded<T> = Arc<Mutex<Vec<T>>>;

	/// Setup packet in USB byte order (little-endian fields).
	fn setup_bytes(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> [u8; 8] {
		let [v0, v1] = value.to_le_bytes();
		let [i0, i1] = index.to_le_bytes();
		let [l0, l1] = length.to_le_bytes();
		[request_type, request, v0, v1, i0, i1, l0, l1]
	}

	/// One CMD_SUBMIT: header, OUT payload, then isochronous descriptors.
	fn submit_bytes(
		seqnum: u32,
		ep: u32,
		direction: u32,
		length: i32,
		setup: [u8; 8],
		out: &[u8],
		iso: &[IsoPacketDescriptor],
	) -> Bytes {
		let header = Header {
			base: HeaderBasic {
				command: CMD_SUBMIT,
				seqnum,
				devid: 0x10001,
				direction,
				ep,
			},
			body: CmdSubmit {
				transfer_flags: 0,
				transfer_buffer_length: length,
				start_frame: 0,
				number_of_packets: iso.len() as i32,
				interval: 0,
				setup,
			}
			.to_body(),
		};
		let mut wire = header.to_bytes().to_vec();
		wire.extend_from_slice(out);
		wire.extend_from_slice(&encode_iso(iso));
		wire
	}

	fn unlink_bytes(seqnum: u32, victim: u32) -> Bytes {
		Header {
			base: HeaderBasic {
				command: CMD_UNLINK,
				seqnum,
				devid: 0x10001,
				..HeaderBasic::default()
			},
			body: CmdUnlink { seqnum: victim }.to_body(),
		}
		.to_bytes()
		.to_vec()
	}

	#[derive(Default)]
	struct Reply {
		seqnum: u32,
		status: i32,
		actual: i32,
		npackets: i32,
		data: Bytes,
		iso: Vec<IsoPacketDescriptor>,
	}

	/// Reads one RET_SUBMIT (None on a broken stream or timeout). For IN
	/// requests the data follows the header; the isochronous descriptors follow
	/// when present.
	fn read_reply(peer: &mut UnixStream, inbound: bool) -> Option<Reply> {
		let mut buf = [0u8; HEADER_LEN];
		peer.read_exact(&mut buf).ok()?;
		let h = Header::from_bytes(&buf);
		if h.base.command != RET_SUBMIT {
			return None;
		}
		let r = h.ret_submit();
		let mut reply = Reply {
			seqnum: h.base.seqnum,
			status: r.status,
			actual: r.actual_length,
			npackets: r.number_of_packets,
			..Reply::default()
		};
		if inbound && r.actual_length > 0 {
			reply.data = vec![0; r.actual_length as usize];
			peer.read_exact(&mut reply.data).ok()?;
		}
		if r.number_of_packets > 0 {
			let mut raw = vec![0; r.number_of_packets as usize * ISO_DESCRIPTOR_LEN];
			peer.read_exact(&mut raw).ok()?;
			reply.iso = decode_iso(&raw);
		}
		Some(reply)
	}

	/// A pad that keeps the output reports.
	#[derive(Clone, Default)]
	struct Pad(Recorded<Bytes>);

	impl Hid for Pad {
		fn input_report(&self) -> Report {
			let mut report = [0; ds::HID_REPORT_SIZE];
			(report[0], report[20]) = (ds::INPUT_REPORT_ID, 0xab);
			report
		}

		fn feature_report(&self, _number: u8) -> Option<Vec<u8>> {
			None
		}

		fn output_report(&self, report: &[u8]) {
			locked(&self.0).push(report.to_vec());
		}
	}

	/// Session on one end of a socketpair, the test plays vhci-hcd on the other.
	struct Rig {
		peer: Option<UnixStream>,
		session: UsbipSession,
		outputs: Recorded<Bytes>,
		seq: u32,
	}

	impl Rig {
		fn new() -> Self {
			let (peer, ours) = UnixStream::pair().expect("socketpair");
			// A stuck test must fail, not hang.
			peer.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
			let pad = Pad::default();
			Self {
				peer: Some(peer),
				session: UsbipSession::start(ours, Box::new(pad.clone())).expect("session start"),
				outputs: pad.0,
				seq: 0,
			}
		}

		fn peer(&mut self) -> &mut UnixStream {
			self.peer.as_mut().expect("peer still open")
		}

		fn next_seq(&mut self) -> u32 {
			self.seq += 1;
			self.seq
		}

		fn control(&mut self, request_type: u8, request: u8, value: u16, index: u16, length: u16, out: &[u8]) -> Reply {
			let inbound = request_type & 0x80 != 0;
			let seq = self.next_seq();
			let wire = submit_bytes(
				seq,
				0,
				u32::from(inbound),
				i32::from(length),
				setup_bytes(request_type, request, value, index, length),
				out,
				&[],
			);
			let peer = self.peer();
			peer.write_all(&wire).expect("write CMD_SUBMIT");
			read_reply(peer, inbound).expect("RET_SUBMIT")
		}

		/// Whether the session's threads end within a second.
		fn ends(&self) -> bool {
			let start = Instant::now();
			while start.elapsed() < Duration::from_secs(1) {
				if self.session.threads.iter().all(JoinHandle::is_finished) {
					return true;
				}
				thread::sleep(Duration::from_millis(5));
			}
			false
		}
	}

	fn embedded_hid_length(config: &[u8]) -> Option<u16> {
		config
			.windows(9)
			.find(|w| w[0] == 0x09 && w[1] == 0x21)
			.map(|w| u16::from_le_bytes([w[7], w[8]]))
	}

	#[test]
	fn descriptors_default() {
		let mut rig = Rig::new();
		let cfg = rig.control(0x80, 6, 0x0200, 0, 255, &[]);
		let total = u16::from_le_bytes([cfg.data[2], cfg.data[3]]);
		assert!(
			cfg.status == 0 && cfg.data.len() == 227 && total == 227,
			"config descriptor: wTotalLength 227"
		);
		assert_eq!(
			embedded_hid_length(&cfg.data),
			Some(289),
			"embedded HID length 289 (default)"
		);
		let rep = rig.control(0x81, 6, 0x2200, 3, 0x200, &[]);
		assert_eq!(rep.data.len(), 289, "HID report descriptor: 289 bytes (default)");
		let hid = rig.control(0x81, 6, 0x2100, 3, 0x200, &[]);
		assert_eq!(hid.data.len(), 9, "standalone HID descriptor: 9 bytes");
		assert_eq!(u16::from_le_bytes([hid.data[7], hid.data[8]]), 289);
	}

	#[test]
	fn control_stall_is_reported_with_epipe() {
		let mut rig = Rig::new();
		// Vendor request: not handled by the device.
		let r = rig.control(0x40, 0x99, 0, 0, 0, &[]);
		assert_eq!(r.status, -libc::EPIPE);
		assert_eq!(r.actual, 0);
	}

	#[test]
	fn hid_in_first_report_is_prompt() {
		let mut rig = Rig::new();
		let t0 = Instant::now();
		let seq = rig.next_seq();
		let wire = submit_bytes(seq, 4, 1, 64, [0; 8], &[], &[]);
		rig.peer().write_all(&wire).expect("write");
		let r = read_reply(rig.peer(), true).expect("RET_SUBMIT");
		let dt = t0.elapsed();
		assert!(
			r.status == 0 && r.data.len() == 64 && r.data[0] == 0x01 && r.data[20] == 0xab,
			"HID IN: the pad's report"
		);
		assert!(
			dt < Duration::from_millis(25),
			"HID IN: first report within ~10 ms (measured {dt:?})"
		);
	}

	#[test]
	fn hid_out_reaches_output_report() {
		let mut rig = Rig::new();
		let out: Bytes = std::iter::once(0x02).chain((1..48).map(|i| i as u8)).collect();
		let seq = rig.next_seq();
		let wire = submit_bytes(seq, 3, 0, 48, [0; 8], &out, &[]);
		rig.peer().write_all(&wire).expect("write");
		let r = read_reply(rig.peer(), false).expect("RET_SUBMIT");
		assert!(r.status == 0 && r.actual == 48, "HID OUT: acknowledged with 48 bytes");
		assert_eq!(
			*locked(&rig.outputs),
			vec![out],
			"HID OUT: output_report receives the 48-byte report"
		);
	}

	#[test]
	fn isochronous_out_is_answered_per_packet() {
		let mut rig = Rig::new();
		let data = vec![0u8; 8 * 384];
		let iso: Vec<IsoPacketDescriptor> = (0..8)
			.map(|i| IsoPacketDescriptor {
				offset: i * 384,
				length: 384,
				..IsoPacketDescriptor::default()
			})
			.collect();
		let seq = rig.next_seq();
		let wire = submit_bytes(seq, 1, 0, data.len() as i32, [0; 8], &data, &iso);
		rig.peer().write_all(&wire).expect("write");
		let r = read_reply(rig.peer(), false).expect("RET_SUBMIT");
		assert!(
			r.status == 0 && r.actual == 8 * 384 && r.npackets == 8,
			"isochronous OUT: RET_SUBMIT with 8 packets"
		);
		assert!(
			r.iso
				.iter()
				.all(|d| d.length == 384 && d.actual_length == 384 && d.status == 0)
		);
	}

	#[test]
	fn isochronous_in_answers_silence_packed() {
		let mut rig = Rig::new();
		let iso: Vec<IsoPacketDescriptor> = (0..8)
			.map(|i| IsoPacketDescriptor {
				offset: i * 384,
				length: 384,
				..IsoPacketDescriptor::default()
			})
			.collect();
		let seq = rig.next_seq();
		let wire = submit_bytes(seq, 2, 1, 8 * 384, [0; 8], &[], &iso);
		rig.peer().write_all(&wire).expect("write");
		let r = read_reply(rig.peer(), true).expect("RET_SUBMIT");
		assert!(
			r.status == 0 && r.actual == 8 * 192,
			"isochronous IN: 1 ms of stereo S16 per packet"
		);
		assert!(r.data.iter().all(|&b| b == 0), "isochronous IN: silence");
		assert!(r.iso.iter().all(|d| d.actual_length == 192 && d.length == 384));
	}

	#[test]
	fn unlink_cancels_pending_isochronous_reply() {
		let mut rig = Rig::new();
		// 8 packets are answered 8 ms later: the UNLINK arrives first.
		let iso: Vec<IsoPacketDescriptor> = (0..8)
			.map(|i| IsoPacketDescriptor {
				offset: i * 384,
				length: 384,
				..IsoPacketDescriptor::default()
			})
			.collect();
		let victim = rig.next_seq();
		let data = vec![0u8; 8 * 384];
		let wire = submit_bytes(victim, 1, 0, 8 * 384, [0; 8], &data, &iso);
		rig.peer().write_all(&wire).expect("write");
		let unlink = rig.next_seq();
		rig.peer().write_all(&unlink_bytes(unlink, victim)).expect("write");
		let mut buf = [0u8; HEADER_LEN];
		rig.peer().read_exact(&mut buf).expect("RET_UNLINK");
		let h = Header::from_bytes(&buf);
		assert_eq!(h.base.command, RET_UNLINK);
		assert_eq!(h.base.seqnum, unlink);
		assert_eq!(
			h.ret_unlink().status,
			-libc::ECONNRESET,
			"UNLINK of a pending URB: -ECONNRESET"
		);

		// The cancelled URB is never answered: the next reply is the control one.
		let cfg = rig.control(0x80, 6, 0x0200, 0, 18, &[]);
		assert_eq!(cfg.seqnum, rig.seq, "no reply for the cancelled URB");
		assert_eq!(cfg.data.len(), 18);
	}

	#[test]
	fn unlink_of_finished_urb_reports_zero() {
		let mut rig = Rig::new();
		let unlink = rig.next_seq();
		rig.peer().write_all(&unlink_bytes(unlink, 0xdead)).expect("write");
		let mut buf = [0u8; HEADER_LEN];
		rig.peer().read_exact(&mut buf).expect("RET_UNLINK");
		assert_eq!(Header::from_bytes(&buf).ret_unlink().status, 0);
	}

	#[test]
	fn unknown_command_ends_the_session() {
		let mut rig = Rig::new();
		let mut wire = vec![0u8; HEADER_LEN];
		wire[0..4].copy_from_slice(&0x99u32.to_be_bytes());
		rig.peer().write_all(&wire).expect("write");
		assert!(rig.ends());
	}

	#[test]
	fn the_session_ends_when_the_driver_closes_it() {
		let mut rig = Rig::new();
		rig.peer = None;
		assert!(rig.ends());
	}

	#[test]
	fn dropping_the_session_is_quick() {
		let Rig { session, peer, .. } = Rig::new();
		thread::sleep(Duration::from_millis(20)); // the reader waits for a command
		let start = Instant::now();
		drop(session);
		let elapsed = start.elapsed();
		assert!(elapsed < Duration::from_millis(100), "{elapsed:?}");
		// The other end sees the end of the stream.
		assert_eq!(peer.unwrap().read(&mut [0]).unwrap(), 0);
	}
}
