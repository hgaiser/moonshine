//! Which client a PING on a shared media port belongs to.
//!
//! Every client of a session sends its video PINGs to the one video port, and its audio PINGs to
//! the one audio port. The port's reader gives each PING to the route of the client whose payload
//! it carries, and that client's sender sends to the address the PING came from. A plain PING,
//! from a client without IDs, goes to the owner: only the owner can be such a client. While a
//! guest streams, it goes to the owner only from the owner's address, so a guest without IDs
//! cannot take the owner's stream.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::watch;

use crate::session::SessionKeysReceiver;
use crate::session::stream::client_ids::{ClientIds, Ping};

/// The media port a route is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Port {
	Video,
	Audio,
}

/// The clients' routes on one media port.
#[derive(Clone)]
pub(crate) struct PingRoutes {
	port: Port,
	routes: Arc<Mutex<Vec<Route>>>,
}

struct Route {
	/// The client's keys, with its current IDs: a resume gives the owner new ones.
	keys_rx: SessionKeysReceiver,
	address: Weak<watch::Sender<Option<SocketAddr>>>,
	owner: bool,
}

/// A client's end of its route: the address of its newest PING. Every PING marks it changed, also
/// one from the same address. The route ends when this is dropped.
pub(crate) struct ClientAddress {
	/// Keeps the route.
	_sender: Arc<watch::Sender<Option<SocketAddr>>>,
	receiver: watch::Receiver<Option<SocketAddr>>,
}

/// Where a PING went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Routed {
	/// To a client.
	Client,
	/// It carries a payload that no client has: a client from an earlier connection.
	Stale,
	/// It is no PING.
	Unknown,
}

impl PingRoutes {
	pub(crate) fn new(port: Port) -> Self {
		Self {
			port,
			routes: Arc::default(),
		}
	}

	/// A route for a client, which has `keys_rx`'s IDs.
	pub(crate) fn add(&self, keys_rx: SessionKeysReceiver, owner: bool) -> ClientAddress {
		let (sender, receiver) = watch::channel(None);
		let sender = Arc::new(sender);
		let mut routes = self.routes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		routes.retain(|route| route.address.strong_count() > 0);
		routes.push(Route {
			keys_rx,
			address: Arc::downgrade(&sender),
			owner,
		});
		ClientAddress {
			_sender: sender,
			receiver,
		}
	}

	/// Give a datagram from `from` to the client it is for.
	pub(crate) fn route(&self, datagram: &[u8], from: SocketAddr) -> Routed {
		let routes = self.routes.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
		let guests = routes
			.iter()
			.any(|route| !route.owner && route.address.strong_count() > 0);
		let mut stale = false;
		for route in routes.iter() {
			let ids: ClientIds = route.keys_rx.borrow().ids;
			let ping = match self.port {
				Port::Video => ids.video_ping(datagram),
				Port::Audio => ids.audio_ping(datagram),
			};
			let ours = match ping {
				Ping::Ours => true,
				Ping::Legacy => {
					route.owner
						&& (!guests
							|| route
								.address
								.upgrade()
								.is_some_and(|address| *address.borrow() == Some(from)))
				},
				Ping::Other => {
					stale = true;
					false
				},
				Ping::Unknown => return Routed::Unknown,
			};
			if ours && let Some(address) = route.address.upgrade() {
				address.send_replace(Some(from));
				return Routed::Client;
			}
		}
		if stale { Routed::Stale } else { Routed::Unknown }
	}
}

impl ClientAddress {
	/// The address of the client's newest PING, for others to look at.
	pub(crate) fn watch(&self) -> watch::Receiver<Option<SocketAddr>> {
		self.receiver.clone()
	}

	/// The address of the client's newest PING, if one came.
	pub(crate) fn current(&self) -> Option<SocketAddr> {
		*self.receiver.borrow()
	}

	/// Wait for the client's next PING, and give its address. `None`: the route was dropped.
	pub(crate) async fn next_ping(&mut self) -> Option<SocketAddr> {
		self.receiver.changed().await.ok()?;
		*self.receiver.borrow_and_update()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::SessionKeyData;

	fn keys() -> (watch::Sender<SessionKeyData>, SessionKeysReceiver) {
		watch::channel(SessionKeyData::new(vec![0; 16], 1))
	}

	fn ping(payload: &[u8; 16]) -> Vec<u8> {
		let mut datagram = payload.to_vec();
		datagram.extend_from_slice(&1u32.to_be_bytes());
		datagram
	}

	fn address(port: u16) -> SocketAddr {
		SocketAddr::from(([127, 0, 0, 1], port))
	}

	#[test]
	fn each_ping_reaches_its_client() {
		let routes = PingRoutes::new(Port::Video);
		let (owner_keys, owner_rx) = keys();
		let (guest_keys, guest_rx) = keys();
		let owner = routes.add(owner_rx, true);
		let guest = routes.add(guest_rx, false);
		let owner_ping = ping(&owner_keys.borrow().ids.video_ping);
		let guest_ping = ping(&guest_keys.borrow().ids.video_ping);
		assert_eq!(routes.route(&guest_ping, address(2)), Routed::Client);
		assert_eq!(routes.route(&owner_ping, address(1)), Routed::Client);
		assert_eq!(owner.current(), Some(address(1)));
		assert_eq!(guest.current(), Some(address(2)));
	}

	#[test]
	fn a_plain_ping_reaches_only_the_owner() {
		let routes = PingRoutes::new(Port::Audio);
		let guest = routes.add(keys().1, false);
		assert_eq!(routes.route(b"PING", address(2)), Routed::Unknown);
		assert_eq!(guest.current(), None);
		drop(guest);
		let owner = routes.add(keys().1, true);
		assert_eq!(routes.route(b"PING", address(1)), Routed::Client);
		assert_eq!(owner.current(), Some(address(1)));
	}

	#[test]
	fn a_plain_ping_beside_a_guest_reaches_the_owner_only_from_its_address() {
		let routes = PingRoutes::new(Port::Video);
		let owner = routes.add(keys().1, true);
		assert_eq!(routes.route(b"PING", address(1)), Routed::Client);
		let _guest = routes.add(keys().1, false);
		assert_eq!(routes.route(b"PING", address(2)), Routed::Unknown);
		assert_eq!(owner.current(), Some(address(1)));
		assert_eq!(routes.route(b"PING", address(1)), Routed::Client);
	}

	#[test]
	fn a_ping_of_a_gone_client_is_stale() {
		let routes = PingRoutes::new(Port::Video);
		let (guest_keys, guest_rx) = keys();
		let _owner = routes.add(keys().1, true);
		let guest = routes.add(guest_rx, false);
		let guest_ping = ping(&guest_keys.borrow().ids.video_ping);
		drop(guest);
		assert_eq!(routes.route(&guest_ping, address(2)), Routed::Stale);
	}

	#[test]
	fn the_owner_s_new_ids_take_effect_at_once() {
		let routes = PingRoutes::new(Port::Video);
		let (owner_keys, owner_rx) = keys();
		let owner = routes.add(owner_rx, true);
		let old = ping(&owner_keys.borrow().ids.video_ping);
		owner_keys.send_replace(SessionKeyData::new(vec![1; 16], 2));
		let new = ping(&owner_keys.borrow().ids.video_ping);
		assert_eq!(routes.route(&old, address(1)), Routed::Stale);
		assert_eq!(routes.route(&new, address(3)), Routed::Client);
		assert_eq!(owner.current(), Some(address(3)));
	}

	#[tokio::test]
	async fn every_ping_wakes_the_client() {
		let routes = PingRoutes::new(Port::Video);
		let (owner_keys, owner_rx) = keys();
		let mut owner = routes.add(owner_rx, true);
		let owner_ping = ping(&owner_keys.borrow().ids.video_ping);
		routes.route(&owner_ping, address(1));
		assert_eq!(owner.next_ping().await, Some(address(1)));
		// The same address again is still a PING.
		routes.route(&owner_ping, address(1));
		assert_eq!(owner.next_ping().await, Some(address(1)));
	}
}
