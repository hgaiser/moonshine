//! "Stop Streaming" in Steam's power menu.
//!
//! In a gamescope session, Steam's power menu has "Switch to Desktop". It only works when Steam runs
//! as on SteamOS (`-steamos3`), but then Steam looks for the saved games of every library in the main
//! library, and it moves to the Steam Deck's update channel. So Moonshine changes the button instead:
//! it starts Steam with the debug port of its interface (a web page), and runs `steam_menu.js` in that
//! page. Steam's files stay as they are. When Steam changes and the script does not work any more, the
//! button is "Switch to Desktop" again, and does nothing.

use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Empty, Limited};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;

const SCRIPT: &str = include_str!("steam_menu.js");

/// The title of the page that runs the code of Steam's interface.
const PAGE_TITLE: &str = "SharedJSContext";

/// How long to wait before the next look for the page.
const RETRY_DELAY: Duration = Duration::from_millis(250);

/// How long Steam gets to answer on its debug port.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// The most bytes to read of the list of pages.
const MAX_PAGE_LIST: usize = 1024 * 1024;

/// The debug port that Steam uses by default. Decky Loader needs it.
const DEFAULT_PORT: u16 = 8080;

/// The file with which a user turns on the debug port for every start of Steam, as Decky Loader does.
const DEBUG_PORT_FILE: &str = ".local/share/Steam/.cef-enable-remote-debugging";

/// Keeps "Stop Streaming" in Steam's power menu, until it drops.
pub(super) struct SteamMenu {
	task: tokio::task::JoinHandle<()>,
}

impl SteamMenu {
	/// Add the debug port to `command`, and wait for its Steam in the background. `None` when the
	/// command does not start Steam. `home` is the home folder of the application.
	pub fn start(command: &mut Vec<String>, home: &Path) -> Option<Self> {
		let steam = steam_position(command)?;
		let port = choose_port(home)
			.map_err(|e| tracing::warn!("No free port for \"Stop Streaming\" in Steam's power menu: {e}"))
			.ok()?;
		command.splice(
			steam + 1..steam + 1,
			[
				"-cef-enable-debugging".to_string(),
				"-devtools-port".to_string(),
				port.to_string(),
			],
		);
		Some(Self {
			task: tokio::spawn(keep_in_menu(port)),
		})
	}
}

impl Drop for SteamMenu {
	fn drop(&mut self) {
		self.task.abort();
	}
}

/// Where Steam is in a command: its program, or its Flatpak.
fn steam_position(command: &[String]) -> Option<usize> {
	command
		.iter()
		.position(|part| part == "com.valvesoftware.Steam" || Path::new(part).file_name().is_some_and(|n| n == "steam"))
}

/// A free port for Steam. Steam keeps its default port when the user turned it on and it is free.
fn choose_port(home: &Path) -> std::io::Result<u16> {
	let bind = |port| TcpListener::bind((Ipv4Addr::LOCALHOST, port));
	if home.join(DEBUG_PORT_FILE).exists() && bind(DEFAULT_PORT).is_ok() {
		return Ok(DEFAULT_PORT);
	}
	Ok(bind(0)?.local_addr()?.port())
}

/// Run the script in Steam's page, and again after Steam restarts.
async fn keep_in_menu(port: u16) {
	loop {
		if let Err(e) = run_script(port).await {
			// Also while Steam starts.
			tracing::trace!("Steam's interface is not ready: {e}");
		}
		tokio::time::sleep(RETRY_DELAY).await;
	}
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A page in the list of the debug port.
#[derive(Deserialize)]
struct Page {
	#[serde(default)]
	title: String,
	#[serde(rename = "webSocketDebuggerUrl")]
	debugger_url: Option<String>,
}

/// Run the script in Steam's page, now and after each reload, until the page closes.
async fn run_script(port: u16) -> Result<(), BoxError> {
	let url = tokio::time::timeout(ANSWER_TIMEOUT, find_page(port)).await??;
	let connect = async {
		let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
		Ok::<_, BoxError>(tokio_tungstenite::client_async(url, stream).await?.0)
	};
	let mut socket = tokio::time::timeout(ANSWER_TIMEOUT, connect).await??;
	let requests = script_requests();
	let last = requests.len();
	for request in requests {
		socket.send(Message::text(request.to_string())).await?;
	}
	// A reload only runs the script while this connection is open.
	while let Some(message) = socket.next().await {
		let text = match message? {
			Message::Text(text) => text,
			Message::Close(_) => break,
			_ => continue,
		};
		let answer: serde_json::Value = serde_json::from_str(&text)?;
		if answer["id"] != last {
			continue;
		}
		let error = [&answer["error"], &answer["result"]["exceptionDetails"]]
			.into_iter()
			.find(|error| !error.is_null());
		match error {
			Some(error) => tracing::warn!("Failed to add \"Stop Streaming\" to Steam's power menu: {error}"),
			None => tracing::info!("Added \"Stop Streaming\" to Steam's power menu."),
		}
	}
	Ok(())
}

/// The requests for the page, with the ids 1, 2 and so on. The last one runs the script now.
fn script_requests() -> [serde_json::Value; 3] {
	[
		serde_json::json!({ "id": 1, "method": "Page.enable" }),
		serde_json::json!({
			"id": 2,
			"method": "Page.addScriptToEvaluateOnNewDocument",
			"params": { "source": SCRIPT },
		}),
		serde_json::json!({ "id": 3, "method": "Runtime.evaluate", "params": { "expression": SCRIPT } }),
	]
}

/// The WebSocket address of Steam's page.
async fn find_page(port: u16) -> Result<String, BoxError> {
	let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
	let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
	let request = hyper::Request::get("/json")
		.header(hyper::header::HOST, format!("127.0.0.1:{port}"))
		.body(Empty::<bytes::Bytes>::new())?;
	let answer = async {
		let response = sender.send_request(request).await?;
		Limited::new(response.into_body(), MAX_PAGE_LIST).collect().await
	};
	tokio::pin!(connection);
	let body = tokio::select! {
		body = answer => body?.to_bytes(),
		result = &mut connection => {
			result?;
			return Err("the connection closed".into());
		},
	};
	serde_json::from_slice::<Vec<Page>>(&body)?
		.into_iter()
		.find(|page| page.title == PAGE_TITLE)
		.and_then(|page| page.debugger_url)
		.ok_or_else(|| "its page does not exist yet".into())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn command(parts: &[&str]) -> Vec<String> {
		parts.iter().map(|part| part.to_string()).collect()
	}

	#[test]
	fn finds_steam_in_a_command() {
		let position = |parts: &[&str]| steam_position(&command(parts));
		assert_eq!(position(&["/usr/bin/steam", "steam://open/bigpicture"]), Some(0));
		assert_eq!(position(&["mangohud", "steam", "-bigpicture"]), Some(1));
		assert_eq!(position(&["flatpak", "run", "com.valvesoftware.Steam"]), Some(2));
		assert_eq!(position(&["/usr/bin/steamlink"]), None);
		assert_eq!(position(&["xdg-open", "steam://rungameid/70"]), None);
	}

	#[tokio::test]
	async fn adds_the_debug_port_after_steam() {
		let home = tempfile::tempdir().unwrap();
		let mut steam = command(&["mangohud", "steam", "steam://open/bigpicture"]);
		assert!(SteamMenu::start(&mut steam, home.path()).is_some());
		assert_eq!(
			steam[..4],
			command(&["mangohud", "steam", "-cef-enable-debugging", "-devtools-port"])
		);
		assert_ne!(steam[4].parse::<u16>().unwrap(), 0);
		assert_eq!(steam[5..], command(&["steam://open/bigpicture"]));

		let mut other = command(&["/usr/bin/glxgears"]);
		assert!(SteamMenu::start(&mut other, home.path()).is_none());
		assert_eq!(other, command(&["/usr/bin/glxgears"]));
	}

	/// A debug port with Steam's page: it gets the script, for now and for a reload.
	#[tokio::test]
	async fn runs_the_script_in_steams_page() {
		let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
		let port = listener.local_addr().unwrap().port();
		let client = tokio::spawn(run_script(port));

		let (stream, _) = listener.accept().await.unwrap();
		let pages = serde_json::json!([
			{ "title": "Steam Big Picture Mode", "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/other") },
			{ "title": PAGE_TITLE, "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/page") },
		])
		.to_string();
		let service = hyper::service::service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
			assert_eq!(request.uri().path(), "/json");
			let pages = pages.clone();
			async move { Ok::<_, std::convert::Infallible>(hyper::Response::new(pages)) }
		});
		let server =
			tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service));

		let (stream, _) = listener.accept().await.unwrap();
		let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
		for expected in script_requests() {
			let text = socket.next().await.unwrap().unwrap().into_text().unwrap();
			assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap(), expected);
		}
		socket.send(Message::text(r#"{"id":3,"result":{}}"#)).await.unwrap();
		socket.close(None).await.unwrap();
		tokio::time::timeout(ANSWER_TIMEOUT, client)
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		server.abort();
	}
}
