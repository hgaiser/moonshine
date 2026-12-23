//! The network link of a connection: the MTU and the speed of the adapter that has the
//! connection's local address, from sysfs.

use std::net::IpAddr;
use std::path::Path;

const NET: &str = "/sys/class/net";

/// The largest video packet Nightjar's jumbo packets define.
pub const MAX_VIDEO_PACKET: usize = 8192;
/// What stock clients send at most.
const STOCK_VIDEO_PACKET: usize = 1400;
/// What a datagram has beyond the packet size: the RTP header (16), UDP (8) and IPv6 (40).
const OVERHEAD: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetworkLink {
	/// 0 when unknown.
	pub mtu: usize,
	/// The speed in Mb/s; 0 when unknown, as for Wi-Fi.
	pub mbps: u32,
}

impl NetworkLink {
	/// The link of the adapter with address `local`.
	pub fn of(local: IpAddr) -> Self {
		let local = local.to_canonical();
		if_addrs::get_if_addrs()
			.unwrap_or_default()
			.into_iter()
			.find(|interface| interface.ip() == local)
			.map_or_else(Self::default, |interface| {
				Self::read(&Path::new(NET).join(interface.name))
			})
	}

	fn read(adapter: &Path) -> Self {
		let number = |name: &str| {
			std::fs::read_to_string(adapter.join(name))
				.ok()
				.and_then(|text| text.trim().parse::<i64>().ok())
				.and_then(|value| u32::try_from(value).ok())
				.unwrap_or(0)
		};
		Self {
			mtu: number("mtu") as usize,
			mbps: number("speed"),
		}
	}

	/// The largest video packet this link carries whole, for a client that asks for jumbo
	/// packets; `None` on a link that has no jumbo frames, or with `limit` (0: none) below them.
	pub fn jumbo_packet(self, limit: usize) -> Option<usize> {
		if self.mtu <= 1500 {
			return None;
		}
		let limit = if limit == 0 { MAX_VIDEO_PACKET } else { limit };
		let packet = (self.mtu - OVERHEAD).min(MAX_VIDEO_PACKET).min(limit) / 16 * 16;
		(packet > STOCK_VIDEO_PACKET).then_some(packet)
	}
}

/// Whether a video packet of `size` bytes is larger than stock clients ask for.
pub fn is_jumbo(size: usize) -> bool {
	size > STOCK_VIDEO_PACKET
}

/// Send datagrams of `socket` whole or not at all, so a path that cannot carry them shows as loss
/// and not as fragments.
pub fn refuse_fragments(socket: &impl std::os::fd::AsRawFd) {
	let set = |level: libc::c_int, option: libc::c_int, value: libc::c_int| {
		// SAFETY: the descriptor is an open socket, and both options take a c_int.
		unsafe {
			libc::setsockopt(
				socket.as_raw_fd(),
				level,
				option,
				(&raw const value).cast(),
				std::mem::size_of::<libc::c_int>() as libc::socklen_t,
			)
		}
	};
	// The one of the socket's other family fails, and does not matter.
	let v4 = set(libc::IPPROTO_IP, libc::IP_MTU_DISCOVER, libc::IP_PMTUDISC_DO);
	let v6 = set(libc::IPPROTO_IPV6, libc::IPV6_MTU_DISCOVER, libc::IPV6_PMTUDISC_DO);
	if v4 != 0 && v6 != 0 {
		tracing::debug!("Failed to refuse fragments: {}", std::io::Error::last_os_error());
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn jumbo_packets_need_a_link_with_jumbo_frames() {
		let packet = |mtu, limit| NetworkLink { mtu, mbps: 0 }.jumbo_packet(limit);
		assert_eq!(packet(9000, 0), Some(8192));
		assert_eq!(packet(65536, 0), Some(8192));
		assert_eq!(packet(4000, 0), Some(3936));
		assert_eq!(packet(1500, 0), None);
		assert_eq!(packet(0, 0), None);
		// The configured cap holds.
		assert_eq!(packet(9000, 1200), None);
		assert_eq!(packet(9000, 4100), Some(4096));
	}

	#[test]
	fn an_adapter_without_a_speed_has_none() {
		let folder = tempfile::tempdir().unwrap();
		std::fs::write(folder.path().join("mtu"), "9000\n").unwrap();
		std::fs::write(folder.path().join("speed"), "-1\n").unwrap();
		assert_eq!(NetworkLink::read(folder.path()), NetworkLink { mtu: 9000, mbps: 0 });
		std::fs::write(folder.path().join("speed"), "2500\n").unwrap();
		assert_eq!(NetworkLink::read(folder.path()).mbps, 2500);
	}
}
