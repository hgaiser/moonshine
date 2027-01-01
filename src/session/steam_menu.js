// Runs in the page of Steam's interface (see `steam_menu.rs`). In a gamescope session, Steam's power
// menu has "Switch to Desktop". This turns it into "Stop Streaming", which closes Steam.
(() => {
	if (window.moonshineStopStreaming) return;
	window.moonshineStopStreaming = true;

	// Steam's own texts, so they are in the user's language.
	const texts = { "#SwitchToDesktop": "#StopStreaming", "#SwitchingToDesktop": "#ExitSteam" };
	const replaceTexts = () => {
		const manager = window.LocalizationManager;
		if (!manager?.LocalizeString) return setTimeout(replaceTexts, 50);
		const localize = manager.LocalizeString;
		manager.LocalizeString = function (token, ...rest) {
			return localize.call(this, texts[token] ?? token, ...rest);
		};
	};
	replaceTexts();

	// The button's request to the Steam client, a small binary message.
	const isSwitchToDesktop = (data) => {
		const bytes = ArrayBuffer.isView(data)
			? new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
			: data instanceof ArrayBuffer ? new Uint8Array(data) : null;
		return bytes !== null && bytes.length < 1024
			&& new TextDecoder("latin1").decode(bytes).includes("SteamOSManager.SwitchToDesktop#1");
	};
	const send = WebSocket.prototype.send;
	WebSocket.prototype.send = function (data) {
		if (isSwitchToDesktop(data)) {
			SteamClient.User.StartShutdown(true);
			return;
		}
		return send.call(this, data);
	};
})();
