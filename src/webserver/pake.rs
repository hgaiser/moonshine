//! The HTTPS routes of PAKE pairing (see `crate::pake`).
//!
//! Status codes, as Nightjar reads them:
//!
//! - start: 200 with the answer; 403 when pairing is off or a one-time PIN answer does not match
//!   (both "declined"); 408 when no PIN came ("declined"); 409 when a request with the
//!   same unique id waits for its PIN ("in progress"); 429 when PAKE pairing is locked ("wrong
//!   PIN"); 400 for a malformed request.
//! - finish: 200 with `{"paired":true}`; 403 for an unknown, finished or expired exchange, another
//!   client certificate, or a wrong tag (all "wrong PIN"); 400 for a malformed request.

use std::net::SocketAddr;

use async_shutdown::ShutdownManager;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
	Request, Response, StatusCode,
	body::Bytes,
	header::{self, HeaderValue},
};
use serde::Deserialize;

use crate::ShutdownReason;
use crate::clients::{ClientManager, PAIRING_REQUEST_TIMEOUT, PakeRequestError};
use crate::pake::{self, CONFIRM_LEN, FinishError, MESSAGE_LEN, StartError};

use super::pairing::announce_pin_request;

/// The largest request body the routes read.
const MAX_BODY: usize = 4096;

/// The longest unique id a start may carry.
const MAX_UNIQUE_ID_LEN: usize = 64;

#[derive(Deserialize)]
struct StartRequest {
	unique_id: String,
	/// The name the device chose for itself.
	#[serde(default)]
	name: String,
	client_msg_hex: String,
	/// With a one-time PIN: the client's salt (hex) and its answer (see `crate::one_time_pin`).
	#[serde(default)]
	salt_hex: Option<String>,
	#[serde(default)]
	otp_auth: Option<String>,
}

#[derive(Deserialize)]
struct FinishRequest {
	session_id: String,
	client_confirm_hex: String,
}

fn status(code: StatusCode, message: &'static str) -> Response<Full<Bytes>> {
	let mut response = Response::new(Full::new(Bytes::from(message)));
	*response.status_mut() = code;
	response
}

fn json(value: serde_json::Value) -> Response<Full<Bytes>> {
	let mut response = Response::new(Full::new(Bytes::from(value.to_string())));
	response
		.headers_mut()
		.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
	response
}

/// The client certificate of the TLS connection, which the exchange is bound to.
fn client_fingerprint(peer_cert_fingerprint: &Option<String>) -> Option<pake::Fingerprint> {
	peer_cert_fingerprint.as_deref().and_then(pake::fingerprint_from_hex)
}

async fn read_json<T: for<'de> Deserialize<'de>>(request: Request<hyper::body::Incoming>) -> Option<T> {
	let body = Limited::new(request.into_body(), MAX_BODY)
		.collect()
		.await
		.ok()?
		.to_bytes();
	serde_json::from_slice(&body).ok()
}

/// A PAKE request that waits for its PIN. The request ends when the guard is dropped.
struct RequestGuard<'a> {
	client_manager: &'a ClientManager,
	unique_id: &'a str,
	notify: &'a std::sync::Arc<tokio::sync::Notify>,
}

impl RequestGuard<'_> {
	/// The PIN, if it came. This ends the request.
	fn take_pin(&self) -> Option<zeroize::Zeroizing<String>> {
		self.client_manager.take_pake_pin(self.unique_id, self.notify)
	}
}

impl Drop for RequestGuard<'_> {
	fn drop(&mut self) {
		// Only ends the request when it is still this one's.
		let _ = self.take_pin();
	}
}

fn valid_unique_id(id: &str) -> bool {
	!id.is_empty()
		&& id.len() <= MAX_UNIQUE_ID_LEN
		&& id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `POST /access/v1/pake/start`: wait for the PIN, then answer the client's SPAKE2 message.
pub(super) async fn start(
	request: Request<hyper::body::Incoming>,
	peer_cert_fingerprint: &Option<String>,
	local_address: Option<SocketAddr>,
	http_port: u16,
	client_manager: &ClientManager,
	shutdown: &ShutdownManager<ShutdownReason>,
) -> Response<Full<Bytes>> {
	let Some(client) = client_fingerprint(peer_cert_fingerprint) else {
		tracing::warn!("PAKE pairing: the client sent no certificate.");
		return status(StatusCode::BAD_REQUEST, "A client certificate is needed.");
	};
	let address = request.extensions().get::<super::PeerAddress>().map(|peer| peer.0.ip());
	let Some(body) = read_json::<StartRequest>(request).await else {
		tracing::warn!("PAKE pairing: malformed start request.");
		return status(StatusCode::BAD_REQUEST, "Malformed request.");
	};
	if !valid_unique_id(&body.unique_id) {
		tracing::warn!("PAKE pairing: the start has an invalid unique id.");
		return status(StatusCode::BAD_REQUEST, "Invalid unique id.");
	}
	let client_message = match hex::decode(&body.client_msg_hex) {
		Ok(message) if message.len() == MESSAGE_LEN => message,
		_ => {
			tracing::warn!("PAKE pairing: the start has no valid SPAKE2 message.");
			return status(StatusCode::BAD_REQUEST, "Invalid SPAKE2 message.");
		},
	};
	// Refuse before the user is asked for a PIN that could not be used.
	if client_manager.pake_locked() {
		tracing::warn!(
			"PAKE pairing is locked after {} attempts without a correct PIN. Turn pairing off and on to unlock it.",
			pake::MAX_ATTEMPTS
		);
		return status(StatusCode::TOO_MANY_REQUESTS, "Too many attempts.");
	}

	// With a one-time PIN, the client proves it knows the PIN and passphrase: the PIN is then
	// taken as if the user typed it.
	let one_time = match &body.otp_auth {
		Some(auth) => {
			let Some(salt) = body.salt_hex.as_deref().and_then(|salt| hex::decode(salt).ok()) else {
				tracing::warn!("PAKE pairing: a one-time PIN answer without a salt.");
				return status(StatusCode::BAD_REQUEST, "A one-time PIN answer needs its salt.");
			};
			match client_manager.redeem_one_time_pin(&salt, auth) {
				Ok(pin) => Some(pin),
				Err(refusal) => {
					tracing::warn!("PAKE pairing with a one-time PIN refused: {refusal:?}.");
					return status(StatusCode::FORBIDDEN, "The one-time PIN does not match.");
				},
			}
		},
		None => None,
	};

	let unique_id = body.unique_id;
	let name: String = body.name.chars().filter(|c| !c.is_control()).take(64).collect();
	let notify = match client_manager.start_pake_request(&unique_id, &client, name, address) {
		Ok(notify) => notify,
		Err(PakeRequestError::InProgress) => {
			tracing::warn!("PAKE pairing: a pairing request from {unique_id} already waits for its PIN.");
			return status(StatusCode::CONFLICT, "A pairing request waits for its PIN.");
		},
		Err(PakeRequestError::Internal) => {
			return status(StatusCode::INTERNAL_SERVER_ERROR, "Failed to start pairing.");
		},
	};

	// Ends the request when this future is dropped, for example when the client goes away.
	let request = RequestGuard {
		client_manager,
		unique_id: &unique_id,
		notify: &notify,
	};
	match &one_time {
		Some(pin) => {
			if client_manager.register_pin(&unique_id, pin).is_err() {
				return status(StatusCode::INTERNAL_SERVER_ERROR, "Failed to start pairing.");
			}
			tracing::info!("PAKE pairing {unique_id} with the one-time PIN.");
		},
		None => announce_pin_request(local_address, http_port, &unique_id),
	}

	tokio::select! {
		_ = notify.notified() => {},
		_ = tokio::time::sleep(PAIRING_REQUEST_TIMEOUT) => {},
		_ = shutdown.wait_shutdown_triggered() => {
			tracing::info!("Shutdown triggered, aborting pairing.");
			return status(StatusCode::SERVICE_UNAVAILABLE, "Server is shutting down.");
		},
	};
	// This ends the request, also when no PIN came.
	let Some(pin) = request.take_pin() else {
		tracing::info!("PAKE pairing: no PIN came for {unique_id}.");
		return status(StatusCode::REQUEST_TIMEOUT, "No PIN was entered.");
	};

	match client_manager.pake_answer(&pin, &client, &unique_id, &client_message) {
		Ok((answer, attempts_left)) => {
			tracing::info!("PAKE pairing: answered {unique_id} ({attempts_left} attempts left).");
			json(serde_json::json!({
				"session_id": answer.session_id,
				"host_msg_hex": hex::encode(&answer.host_message),
				"host_confirm_hex": hex::encode(answer.host_confirm),
			}))
		},
		Err(StartError::Locked) => {
			tracing::warn!(
				"PAKE pairing is locked after {} attempts without a correct PIN.",
				pake::MAX_ATTEMPTS
			);
			status(StatusCode::TOO_MANY_REQUESTS, "Too many attempts.")
		},
		Err(StartError::BadMessage) => {
			tracing::warn!("PAKE pairing: the SPAKE2 message of {unique_id} is invalid.");
			status(StatusCode::BAD_REQUEST, "Invalid SPAKE2 message.")
		},
		Err(StartError::Busy) => {
			tracing::warn!("PAKE pairing: too many exchanges wait for their finish.");
			status(StatusCode::SERVICE_UNAVAILABLE, "Too many open exchanges.")
		},
		Err(StartError::Random) => {
			tracing::error!("PAKE pairing: the random source failed.");
			status(StatusCode::INTERNAL_SERVER_ERROR, "Failed to start pairing.")
		},
	}
}

/// `POST /access/v1/pake/finish`: check the client's tag, and pair its certificate.
pub(super) async fn finish(
	request: Request<hyper::body::Incoming>,
	peer_cert_fingerprint: &Option<String>,
	client_manager: &ClientManager,
) -> Response<Full<Bytes>> {
	let Some(client) = client_fingerprint(peer_cert_fingerprint) else {
		tracing::warn!("PAKE pairing: the client sent no certificate.");
		return status(StatusCode::BAD_REQUEST, "A client certificate is needed.");
	};
	let Some(body) = read_json::<FinishRequest>(request).await else {
		tracing::warn!("PAKE pairing: malformed finish request.");
		return status(StatusCode::BAD_REQUEST, "Malformed request.");
	};
	let Some(confirm) = hex::decode(&body.client_confirm_hex)
		.ok()
		.filter(|confirm| confirm.len() == CONFIRM_LEN)
	else {
		tracing::warn!("PAKE pairing: the finish has no valid confirmation.");
		return status(StatusCode::BAD_REQUEST, "Invalid confirmation.");
	};

	match client_manager.pake_finish(&body.session_id, &client, &confirm) {
		Ok(Ok(())) => json(serde_json::json!({ "paired": true })),
		Ok(Err(error)) => {
			let reason = match error {
				FinishError::UnknownSession => "the exchange is unknown, finished or expired",
				FinishError::WrongClient => "the client certificate is not the one of the start",
				FinishError::WrongConfirmation => "the confirmation is wrong (wrong PIN or certificates)",
			};
			tracing::warn!("PAKE pairing failed: {reason}.");
			status(StatusCode::FORBIDDEN, "Pairing failed.")
		},
		Err(()) => status(StatusCode::INTERNAL_SERVER_ERROR, "Failed to store the pairing."),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_plain_unique_ids_are_taken() {
		assert!(valid_unique_id("0123456789ABCDEF"));
		assert!(valid_unique_id("a-b_c"));
		assert!(!valid_unique_id(""));
		assert!(!valid_unique_id("a b"));
		assert!(!valid_unique_id("a&uniqueid=b"));
		assert!(!valid_unique_id(&"a".repeat(MAX_UNIQUE_ID_LEN + 1)));
	}

	#[test]
	fn the_requests_parse_as_nightjar_sends_them() {
		let start: StartRequest =
			serde_json::from_str(r#"{"unique_id":"0123456789ABCDEF","name":"Deck","client_msg_hex":"41aa"}"#).unwrap();
		assert_eq!(start.unique_id, "0123456789ABCDEF");
		assert_eq!(start.client_msg_hex, "41aa");
		assert!(start.otp_auth.is_none());
		let otp: StartRequest =
			serde_json::from_str(r#"{"unique_id":"a","name":"b","client_msg_hex":"","salt_hex":"00","otp_auth":"x"}"#)
				.unwrap();
		assert!(otp.otp_auth.is_some());
		assert!(serde_json::from_str::<StartRequest>(r#"{"unique_id":"a"}"#).is_err());

		let finish: FinishRequest = serde_json::from_str(r#"{"session_id":"00ff","client_confirm_hex":"aa"}"#).unwrap();
		assert_eq!(finish.session_id, "00ff");
		assert_eq!(finish.client_confirm_hex, "aa");
		assert!(serde_json::from_str::<FinishRequest>(r#"{"session_id":"00ff"}"#).is_err());
	}
}
