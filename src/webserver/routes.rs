//! The HTTP routes, and who may use each.
//!
//! [`find`] gives a route only together with its [`Access`], which the server checks before it
//! calls the handler. So a new route cannot be open by mistake: it has to say that it is.

use hyper::Method;

use super::{bandwidth_probe, clip_content, files, folders, native, network_path, pace_probe};
use crate::clients::Permissions;

/// Who may use a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Access {
	/// Everybody on the network, without a paired device.
	Anyone,
	/// Everybody on the network, while pairing is on.
	Pairing,
	/// Every paired device.
	Paired,
	/// A paired device with one of these [`Permissions`] bits.
	Permitted(u32),
	/// A paired device. The answer to another one, and the check of the permissions, are the
	/// native API's own (see `native.rs`).
	Native,
	/// The handler checks the device itself, because its answer says what the device may do.
	Power,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
	ServerInfo,
	AppList,
	AppAsset,
	Pair,
	PakeStart,
	PakeFinish,
	/// The page where the user types a client's PIN, and its form.
	Pin,
	SubmitPin,
	Unpair,
	Launch,
	Resume,
	Cancel,
	HardwareMetrics,
	Bitrate,
	Clipboard,
	NetworkPath,
	Wake,
	SleepOffer,
	Sleep,
	/// A sleep request with another method than POST.
	SleepMethod,
	BandwidthProbe,
	PyroWaveProbe,
	PaceProbe,
	/// File transfer and clip downloads, which stream files.
	Files,
	/// Every other route of the native API.
	Native,
}

/// What a device needs to stream the running game, or to test the network for it.
const STREAM: Access = Access::Permitted(Permissions::VIEW | Permissions::LAUNCH);

/// The route of a request, over HTTPS or plain HTTP. `None` for a path the server does not have.
pub(super) fn find(https: bool, method: &Method, path: &str) -> Option<(Route, Access)> {
	let get = method == Method::GET;
	let post = method == Method::POST;
	if !https {
		return Some(match path {
			"/serverinfo" if get => (Route::ServerInfo, Access::Anyone),
			"/pair" if get => (Route::Pair, Access::Pairing),
			"/pin" if get => (Route::Pin, Access::Pairing),
			"/submit-pin" if post => (Route::SubmitPin, Access::Pairing),
			"/unpair" if get => (Route::Unpair, Access::Anyone),
			_ => return None,
		});
	}
	if let Some(route) = path.strip_prefix(native::PREFIX) {
		let streams_files = route == files::LIST_PATH
			|| route == files::CONTENT_PATH
			|| route == folders::PATH
			|| route.starts_with("folders/")
			|| (get && clip_content(route).is_some());
		return Some(match route {
			"wake" if get => (Route::Wake, Access::Paired),
			_ if streams_files => (Route::Files, Access::Native),
			_ => (Route::Native, Access::Native),
		});
	}
	Some(match path {
		"/serverinfo" if get => (Route::ServerInfo, Access::Anyone),
		"/applist" if get => (Route::AppList, Access::Permitted(Permissions::LIST)),
		"/appasset" if get => (Route::AppAsset, Access::Permitted(Permissions::LIST)),
		"/pair" if get => (Route::Pair, Access::Pairing),
		crate::pake::START_PATH if post => (Route::PakeStart, Access::Pairing),
		crate::pake::FINISH_PATH if post => (Route::PakeFinish, Access::Pairing),
		// Changes nothing.
		"/unpair" if get => (Route::Unpair, Access::Anyone),
		"/launch" if get => (Route::Launch, Access::Permitted(Permissions::LAUNCH)),
		"/resume" if get => (Route::Resume, STREAM),
		"/cancel" if get => (Route::Cancel, Access::Permitted(Permissions::LAUNCH)),
		"/api/hardware-metrics" if get => (Route::HardwareMetrics, STREAM),
		"/bitrate" if get => (Route::Bitrate, STREAM),
		"/actions/clipboard" if post => (Route::Clipboard, Access::Permitted(Permissions::CLIPBOARD_SET)),
		"/actions/clipboard" => (Route::Clipboard, Access::Permitted(Permissions::CLIPBOARD_READ)),
		network_path::PATH if get => (Route::NetworkPath, Access::Paired),
		crate::power::CAPABILITIES_PATH if get => (Route::SleepOffer, Access::Power),
		crate::power::SLEEP_PATH if post => (Route::Sleep, Access::Power),
		crate::power::SLEEP_PATH => (Route::SleepMethod, Access::Power),
		bandwidth_probe::PATH if get => (Route::BandwidthProbe, STREAM),
		bandwidth_probe::PYROWAVE_PATH if get => (Route::PyroWaveProbe, STREAM),
		pace_probe::PATH if get => (Route::PaceProbe, STREAM),
		_ => return None,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_these_routes_are_open_without_a_paired_device() {
		let paths = [
			"/serverinfo",
			"/applist",
			"/appasset",
			"/pair",
			"/pin",
			"/submit-pin",
			"/unpair",
			"/launch",
			"/resume",
			"/cancel",
			"/api/hardware-metrics",
			"/bitrate",
			"/actions/clipboard",
			crate::pake::START_PATH,
			crate::pake::FINISH_PATH,
			network_path::PATH,
			crate::power::CAPABILITIES_PATH,
			crate::power::SLEEP_PATH,
			bandwidth_probe::PATH,
			bandwidth_probe::PYROWAVE_PATH,
			pace_probe::PATH,
		];
		let open = |https: bool| {
			paths
				.into_iter()
				.filter(|path| {
					[Method::GET, Method::POST].iter().any(|method| {
						find(https, method, path)
							.is_some_and(|(_, access)| matches!(access, Access::Anyone | Access::Pairing))
					})
				})
				.collect::<Vec<_>>()
		};
		let pake = [crate::pake::START_PATH, crate::pake::FINISH_PATH];
		assert_eq!(open(true), [&["/serverinfo", "/pair", "/unpair"][..], &pake].concat());
		assert_eq!(open(false), ["/serverinfo", "/pair", "/pin", "/submit-pin", "/unpair"]);
		// The rest is not there over plain HTTP.
		assert_eq!(find(false, &Method::GET, "/launch"), None);
	}

	#[test]
	fn the_native_api_is_for_paired_devices() {
		for route in [
			"capabilities",
			"session",
			"folders/x",
			"dvr/clips/1/content",
			"no-such-route",
		] {
			let path = format!("{}{route}", native::PREFIX);
			assert_eq!(find(true, &Method::GET, &path).unwrap().1, Access::Native, "{route}");
			assert_eq!(find(false, &Method::GET, &path), None);
		}
	}
}
