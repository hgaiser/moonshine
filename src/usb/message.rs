//! The control messages of USB forwarding (0x553A, both ways). Each starts with the version, the
//! kind, two reserved bytes and the client's number for the device, little-endian.

pub const MESSAGE: u16 = 0x553A;

/// Bytes in the token that opens a device's tunnel.
pub const TOKEN_BYTES: usize = 16;

const VERSION: u8 = 1;

/// What the client asks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
	Attach {
		id: u32,
		vendor: u16,
		product: u16,
		/// The device's name in USB/IP.
		busid: String,
		/// The device's name for people.
		name: String,
	},
	Detach {
		id: u32,
	},
}

impl Request {
	pub fn parse(body: &[u8]) -> Option<Self> {
		let id = u32::from_le_bytes(body.get(4..8)?.try_into().ok()?);
		if body[0] == 0 || id == 0 {
			return None;
		}
		match body[1] {
			0 => {
				let [v0, v1, p0, p1, _class, _speed, busid_length, name_length] = *body.get(8..16)?.as_array()?;
				let (busid, rest) = body[16..].split_at_checked(usize::from(busid_length))?;
				let name = rest.get(..usize::from(name_length))?;
				if !(1..=31).contains(&busid.len()) || !busid.iter().all(u8::is_ascii_graphic) || name.len() > 64 {
					return None;
				}
				Some(Self::Attach {
					id,
					vendor: u16::from_le_bytes([v0, v1]),
					product: u16::from_le_bytes([p0, p1]),
					busid: String::from_utf8(busid.to_vec()).ok()?,
					name: String::from_utf8(name.to_vec()).ok()?,
				})
			},
			2 => Some(Self::Detach { id }),
			_ => None,
		}
	}
}

/// What became of a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
	Attached = 0,
	Detached = 1,
	Refused = 2,
	Failed = 3,
}

/// Why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
	None = 0,
	Permission = 1,
	Disabled = 2,
	Limit = 3,
	Driver = 4,
	TunnelTimeout = 5,
	DeviceError = 6,
	SessionEnd = 7,
}

fn message(kind: u8, id: u32, rest: &[u8]) -> Vec<u8> {
	let mut body = vec![VERSION, kind, 0, 0];
	body.extend(id.to_le_bytes());
	body.extend(rest);
	body
}

/// The client opens the device's tunnel with `token`.
pub fn tunnel_ready(id: u32, token: &[u8; TOKEN_BYTES]) -> Vec<u8> {
	message(1, id, token)
}

pub fn status(id: u32, state: State, reason: Reason) -> Vec<u8> {
	message(3, id, &[state as u8, reason as u8, 0, 0])
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn requests() {
		let mut attach = vec![1, 0, 0, 0, 3, 0, 0, 0, 0x4c, 0x05, 0xe6, 0x0c, 0, 3, 5, 3];
		attach.extend(b"1-1.2Pad");
		assert_eq!(
			Request::parse(&attach),
			Some(Request::Attach {
				id: 3,
				vendor: 0x054c,
				product: 0x0ce6,
				busid: "1-1.2".into(),
				name: "Pad".into()
			})
		);
		assert_eq!(Request::parse(&attach[..attach.len() - 1]), None);
		attach[17] = b' ';
		assert_eq!(Request::parse(&attach), None);
		assert_eq!(
			Request::parse(&[1, 2, 0, 0, 7, 0, 0, 0]),
			Some(Request::Detach { id: 7 })
		);
		assert_eq!(Request::parse(&[1, 2, 0, 0, 0, 0, 0, 0]), None);
	}

	#[test]
	fn answers() {
		assert_eq!(
			status(3, State::Failed, Reason::Driver),
			[1, 3, 0, 0, 3, 0, 0, 0, 3, 4, 0, 0]
		);
		assert_eq!(tunnel_ready(1, &[9; 16]).len(), 24);
	}
}
