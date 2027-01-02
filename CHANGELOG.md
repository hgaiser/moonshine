# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- The virtual DualSense is now a wired pad, not a Bluetooth one, so that Proton links the pad's sound card (its haptics) to it. It needs the kernel module `vhci-hcd`, which the packages now load, and the new `60-moonshine.rules` and `72-moonshine-isolation.rules`; without the module, Moonshine still makes the Bluetooth pad. If a game does not work with the wired pad, set `dualsense = "bluetooth"` in `[stream.control.gamepad]`. See [TIPS.md](TIPS.md#use-a-bluetooth-virtual-dualsense), @Gunnm92 (#324)
- Only a client that plays the DualSense's haptics gets the wired pad. The others get the Bluetooth one, as some games send only haptics to a wired DualSense, and the pad did not vibrate. With GE-Proton, these games also need `PROTON_DUALSENSE_BT_AS_USB=0`. See [TIPS.md](TIPS.md#get-rumble-on-a-dualsense-with-ge-proton), @Gunnm92 (#347)
- Nightjar's **PC display scaling** now scales a whole KDE Plasma desktop, and all Wayland apps with their menus and dialogs, at the full resolution of the stream. X11 apps other than Steam are no longer scaled. (#362, @Arecsu)

### Fixed

- Let a client resume its session with another video packet size, such as after a change between Wi-Fi and a VPN or mobile network. A change from or to jumbo packets is still refused.
- Show the title bar, with its menu and search, of GTK 3 applications such as Lutris.
- Fix the bitrate of Nightjar streams that fell to the lowest one and stayed there after a few lost frames, on a network with jitter such as a VPN or Wi-Fi.

## [v0.24.0] - 26-12-2026

### Added

- The Steam scanner also finds the non-Steam games that you added to Steam. A game that another scanner finds too is then listed twice, one of them as `Title (2)`: hide one, or set `include_shortcuts = false` in the Steam scanner. (#356, @freender)

### Changed

- Send rumble, haptics and other feedback to the client at once, instead of up to 10 ms later.

### Fixed

- Fix streams that do not start with WirePlumber 0.5.0 to 0.5.13, such as on Debian 13 and Ubuntu 26.04. (#358, @mozvip)
- Fix dropped frames in Moonlight after about three minutes, on networks that reorder packets, such as Wi-Fi. (#355, @costrita)
- Fix pauses of 5 seconds in rumble and other feedback after packet loss, and a control connection that could stop working.
- Fix the bitrate of Nightjar streams, which no longer followed the network after about a minute.
- Set the size of the packet buffer again in current browsers, and drop old frames while the browser stream waits for a key frame. (#351, @hypertxtc)
- Load the `vhci-hcd` kernel module in the NixOS flake module when `[usb]` is enabled. (#352, @keenanweaver)

## [v0.23.0] - 24-12-2026

### Added

Support for [Nightjar](https://github.com/RamazanKara/nightjar), now the recommended client (#327):

- Stream PyroWave to Nightjar, for the least delay on a fast network.
- Add HLG, HDR10+ and Dolby Vision. HDR10+ and Dolby Vision need `dynamic_hdr = true` in `[stream.video]`.
- Show sharp coloured text on devices without a 4:4:4 decoder, by packing 4:4:4 into a normal stream.
- Change the bitrate, resolution and frame rate during a stream, and adapt the bitrate to the network.
- Add 7.1.4 and lossless audio, 7.1 surround on stereo headphones, and a night mode.
- Let the client draw the cursor itself, so the pointer does not wait for the video.
- Continue a running game on another device, or let up to four guests join it with their own size, bitrate and controllers. Set `guest_join` in `[stream.control]` to choose how guests get in.
- Save clips and recordings of the stream: set `enabled = true` in `[dvr]`.
- Share the clipboard, send files (`transfer = true` in `[files]`) and open shared folders (`[[files.shared_folder]]`).
- Pause the game with `quick_suspend = true` in `[stream.control]`, put the PC to sleep, restart it or shut it down, and run your own commands on it.
- Forward the client's USB devices to the PC: set `enabled = true` in `[usb]`. This needs the `vhci-hcd` kernel module.
- Pair with a one-time PIN or a QR code from the control panel.
- Give each device its own Steam account, stream settings and limits per application. See [TIPS.md](TIPS.md).

For all clients:

- Set what each paired device may do, on the Clients page of the control panel.
- Receive the microphone of clients that send it.
- Add virtual DualShock 4 and Steam Controller (2026) gamepads, motion sensors on Switch Pro Controllers, and trigger rumble on Xbox pads.
- Support clients with two touchpads and a gyroscope, such as a [Steam Deck](TIPS.md#use-the-gyro-of-a-steam-deck). `motion_profile` selects the virtual gamepad for a pad of unknown type with a gyroscope. (#300)
- Spread the packets of each frame when a client loses several frames in a short time, for slow network adapters. (#284)
- Encode SDR in Rec.601 for clients that ask for it, such as Moonlight on Apple TV. (#346, @freender)
- Add `hide` to `[sandbox]`: files and folders that the applications must not see. (#318, @skewballfox)
- Add `stop_timeout_secs` to `[sandbox]`: how long applications get to exit when a stream stops. (#317, @skewballfox)

### Changed

- Run a PipeWire and WirePlumber (0.4 or later) of its own for each session, instead of Moonshine's PulseAudio server. The packages install them.
- Start a stream about two seconds sooner. If the application exits right away, the stream ends with an error.
- Start the systemd service with `multi-user.target`. Existing installations keep the old target; to change it, run `sudo systemctl reenable moonshine@$USER`. (#304)
- Use the packaged `moonshine@<user>.service` in the NixOS flake module. [Update any overrides or scripts](nix/README.md#running-as-a-service) that refer to `moonshine.service`. (#343, @repparw)
- Show a Steam pad as a Steam Controller, and a pad of unknown type with a gyroscope as a DualSense. Set `motion_profile = "off"` to keep the Xbox pad for the second.
- Use less memory copying to send video. (#335, @repparw)

### Fixed

- Fix black frames about every two seconds in some applications, on AMD cards with Mesa 26.3 or later. (#314)
- Fix the EA app closing when it shows a notification, on NVIDIA cards.
- Start the application when the client's gamepads are ready, for games that only look for them at their start. (#311)
- Keep the desktop from using the stream's gamepads, such as a DualSense's touchpad as a mouse, with the updated `72-moonshine-isolation.rules`.
- Let Wine and Proton open a gamepad that connects while a game runs. (#329, @porkloin)
- Keep the gamepads working in containers without udev events, and apart between several Moonshine instances. (#319, @skewballfox)
- Pass gamepads into Steam's runtime, and let Steam Input make its controllers, on kernels such as Unraid's. (#325, #340, @Gunnm92)
- Start the sandbox when it may not look up some entries in `/dev`. (#320, @skewballfox)
- Send a DualSense's haptics and speaker sound in blocks that fit Moonlight's packets. (#342, @Gunnm92)
- Send the DualSense's accelerometer in the right units, and follow light touches on its touchpad.
- Show windows with their own shadow, such as Lutris, in the right place and complete.
- Scroll at a normal speed in a nested desktop, such as KDE Plasma. (#307)
- Share the clipboard between X11 and Wayland applications.
- Show games under Wine's Wayland driver with correct colours and HDR. (@Gunnm92)
- Free the video memory of a fullscreen game's old buffers. (@dylandhall)
- Start applications that send a notification, such as Heroic, without a long wait when KDE Plasma is installed. (#305)
- Show AV1 above 720p in the browser on Chrome. (#349, @hypertxtc)
- Fix H.264 streams on NVIDIA that broke after many lost frames.
- Use the surround layout that the client asks for. (#322, @repparw)
- Keep a running stream when another client fails to take it over. (#312, @brongan)
- Refuse control messages that are malformed or not encrypted, without ending the session.
- Wait five seconds before systemd restarts Moonshine, for a GPU driver that is slow at boot. (#341, @repparw)
- Use the session bus of `DBUS_SESSION_BUS_ADDRESS` in the sandbox. (#338, @Gunnm92)
- Do not check the sleep inhibitor when `inhibit_sleep` is off. (#339, @Gunnm92)
- Stop and restart while a browser has the control panel open. (#337, @Gunnm92)
- Fix a crash that sometimes occurred when Moonshine stops, and exit with code 0 on a normal stop.
- Open all ports with the Nix module's `openFirewall`. (#303, @SuperSandro2000)

### Removed

- Remove the dependencies on inputtino, libevdev and libc++: Moonshine creates the virtual gamepads itself.

## [v0.22.0] - 07-12-2026

### Added

- Add a new play page for the browser stream, with a settings drawer.
- Show Steam's performance overlay in Steam integration sessions.

### Fixed

- Use BBR congestion control for the browser stream.
- Use `hardware.uinput` in the Nix module, @scottjab (#297)
- Limit the depth of the Heroic source fingerprint walk.
- Update ferriscope to v0.5.1.

## [v0.21.0] - 03-12-2026

### Added

- Add an application scanner for the Linux Epic Games Launcher (EGL v2), which lists the games it has installed and launches them through its deep links, @antomanc (#292)
- Stream PyroWave to the browser: a wavelet codec for low delay at a high bitrate, decoded with WebGPU. Select it in the advanced options of the browser stream, with 4:4:4 if wanted. It works in SDR and HDR; Moonlight cannot use it.
- Give each sandbox its own systemd user manager and session bus, so applications that run `systemctl --user`, such as `start-cosmic`, work in the stream and no longer change the desktop's session. This needs `Delegate=yes` and `DelegateSubgroup=main` in Moonshine's service, which the packages now set.
- Draw layer-shell surfaces, such as desktop notifications and the quick menu and in-game overlay of launchers like Heronite, over the game without taking its focus, by updating ferriscope to v0.4.0.
- Ask before the stream page of the control panel stops a stream.

### Fixed

- Show HDR in `moonshine-gamescope` and other nested compositors, and fix black HDR frames on NVIDIA in games made for DXGI, such as Indiana Jones and the Great Circle, by updating ferriscope to v0.3.0.
- Bring a game that a Wayland launcher such as Heronite starts to the front, instead of keeping it behind the launcher, by updating ferriscope to v0.4.0. (#291)
- Fix blue and green colours in SDR 4:4:4 streams, by updating pixelforge to v0.15.0.
- Let gamescope start in the sandbox, which now has its own `/tmp/.X11-unix`.
- Let applications that use gilrs find the stream's gamepads in the sandbox.
- Send the audio of SDL applications to the stream: they now use PulseAudio instead of PipeWire.
- Start the audio of applications that write whole blocks, such as games on SDL 2.0.14.
- Answer PulseAudio's `SendObjectMessage` with "no such entity", as PulseAudio does.

## [v0.20.0] - 29-11-2026

### Added

- Stream in the browser from the control panel, in Chrome, Edge and Firefox. It uses UDP port 47990. (#281)
- Add an on-screen controller to the browser stream.
- Give applications the browser's microphone. The browser asks for access only when an application records.
- Run every application in a bubblewrap sandbox that sees only its own stream's gamepads. Moonshine now needs bubblewrap and unprivileged user namespaces. (#288)
- Keep the stream's gamepads away from the desktop's user with `72-moonshine-isolation.rules`. (#288)
- Add `profile`, to give an application its own home folder. (#288)
- Add a guide to the control panel for new users. (#283)

### Changed

- Use `-steamos3` in the Steam examples, so Steam runs its SteamOS helpers on the host. (#287, @maugsburger)

### Fixed

- Let "Switch to Desktop" in Steam's power menu end the session. (#287, @maugsburger)
- Start without waiting for the D-Bus session bus.
- Do not probe the ports in `moonshine healthcheck` while the server runs.

## [v0.19.2] - 26-11-2026

### Changed

- `/submit-pin` no longer needs a `uniqueid`: without one, the PIN goes to the pairing request that waits for it, so pairing from the command line is `curl -X POST http://localhost:47989/submit-pin -d pin=<PIN>`. It answers 404 if no request waits and 409 if several do, @porkloin (#280)

### Fixed

- Fix HEVC streams that freeze on the first frames on iOS (Moonlight and VoidLink) when the client lets the host choose the reference frames. The encoder now holds only the references that the stream's level allows (5 at 4K), and 4K at 120 fps gets level 5.2 instead of 5.1. H.264 keeps its DPB within its level too.
- Keep the stream within the bitrate the client asks for: video is encoded below it, so FEC, audio and packet overhead fit inside it, as Sunshine does, @porkloin (#278)
- Refuse a PIN for a pairing request that already has one, or that asked more than 5 minutes ago, instead of answering that it was accepted while nothing paired, @porkloin (#280)
- Finish pairing when the PIN arrives right after the pairing request, instead of waiting forever (#280)
- Refuse a PIN on `/submit-pin` that is not 4 digits, as the control panel does (#280)
- Run the Nix service in the `moonshine` group and enable polkit, so it can keep the computer awake.

## [v0.19.1] - 23-11-2026

### Added

- Pick the installation method in `moonshine-install.sh`: the AUR on Arch, the `.deb` on Debian and Ubuntu, the `.rpm` on Fedora, a layered `.rpm` on Fedora Atomic (Bazzite, Silverblue), and `/opt` on SteamOS and other distros. Run it again to upgrade, or with `--uninstall` to remove moonshine.
- Publish `SHA256SUMS` with each release. The install script checks each download against it.
- Animate the moonbeam in the control panel's banner while a client streams.

## [v0.19.0] - 21-11-2026

### Added

- Add `moonshine-gamescope`, to run a game in gamescope at the client's resolution. (@BigDiaB)
- Use the host's keyboard layout when none is configured.

### Changed

- Update pixelforge to 0.13.0. (#276, @porkloin)

### Fixed

- Answer each frame loss once, not again each time the client reports it before the answer reaches it.
- Send the frame that recovers from a reference frame invalidation as frame type 5. The client drops every frame until it gets one, so each invalidation ended in an IDR.
- Re-send the last frame when the screen doesn't change and the client waits for a recovery frame, as for an IDR, or for the IDR sent when the encoder can't recover from an invalidation.
- Hold 150 ms of reference frames (4 to 16) when the client leaves the count to the host, as Moonlight does when its decoder can recover from an invalidation, and predict from one of them. With the single reference held before, every invalidation fell back to an IDR.
- Hide the small tray window that Wine shows at the top-left in some games, such as Ubisoft games, which could also take the mouse focus from the game, by updating ferriscope to v0.2.1. (#277)
- Show a game that a Steam launch option wraps, such as `moonshine-gamescope %command%`, instead of Steam's loading screen, by updating ferriscope to v0.2.2.
- Report the pair status from the client certificate.
- Keep one Vulkan instance per process for all sessions.
- Give `moonshine-bench` its own unit, PulseAudio socket and video port.

## [v0.18.0] - 17-11-2026

### Added

- Add a web control panel at http://localhost:47990, in the new `moonshine-ui` crate. It shows the stream with live graphs, the health checks and the logs, pairs and manages devices, edits applications, scanners and settings in `config.toml`, and restarts Moonshine. Configure it in the new `[ui]` table; by default only this computer can open it. To open it through a reverse proxy, list its name in `allowed_hosts`.
- Add `hidden_applications` to hide scanned applications from clients.
- Add a `working_directory` option to applications, the directory the application starts in. (#264)
- Add a Faugus Launcher application scanner. Games start in the folder holding their executable, as they do from Faugus' own window. (#264, @istvnurbn)
- Add `--output json` to `moonshine-bench`: one machine-readable result on stdout, with a format `version`, for single runs and the matrix, also for runs that fail. (#260, @repparw)

### Changed

- Log `moonshine-bench` to stderr, so stdout holds only the result. (#260)

### Fixed

- Give the default Steam application Steam integration, so its overlay and focus work.
- Hide the gamescope session from Steam when Steam integration is off, so Steam acts as on a desktop: its power menu has "Exit Big Picture Mode", not "Switch to Desktop".
- Fix the stream freezing at the first pen or stylus contact from a client, by updating ferriscope-smithay to v0.7.3.
- Fix cursors of Wayland applications, such as a nested COSMIC, being drawn in pieces, by updating ferriscope-smithay to v0.7.3.

## [v0.17.2] - 15-11-2026

### Fixed

- Restore the HEVC encode latency by updating pixelforge to v0.12.1. v0.17.1 encoded HEVC about ten times slower on NVIDIA (about 11 ms instead of 1 ms per 1080p frame), which raised the host processing latency.

## [v0.17.1] - 15-11-2026

### Added

- Add a Bottles application scanner. (#219, @evertonstz)
- Add `env` to applications and scanners.
- Add `stream.video.rate_control`; `"vbr"` stops RADV padding frames with filler data. (#271, @porkloin)
- Add `stream.video.send_buffer_size`. (#243, @skewballfox)
- Stream per-frame video statistics on a local socket. (#257, @porkloin)

### Changed

- Replace the built-in compositor with ferriscope and its Vulkan compute renderer. (#236)
- Encode through pixelforge's `Encoder::submit` API, lowering capture-to-send latency by 0.2 to 0.9 ms. (#258)
- Rescan applications on every app list request, only when their source changed. (#222, @scottjab)
- Replace dasp with rubato for audio resampling. (#221, @karimElmougi)

### Fixed

- Match FEC parity to the advertised percentage and split frames evenly across FEC blocks. (#241, @lutyjj)
- Stamp frames with their capture time. (#230, @lutyjj)
- Fall back to inode comparison when `kcmp(2)` is blocked. (#238, @skewballfox)
- Reset a resumed stream once the client's new address is known, and drop stale frames. (#216, @urwrstkn8mare)
- Only advertise codec modes the GPU can encode.
- Validate the client's bitrate, frame rate and video packet size, and bound incomplete RTSP requests. (#252, #255, #256, @repparw)
- Align audio RTP timestamps with the negotiated packet duration. (#261, @repparw)
- Do the TLS handshake per connection, with a timeout. (#266, @leierx)
- Ignore unit removal notifications during a systemd reload. (#231, @repparw)
- Re-encode the last frame, not the one before it, for an IDR request while no new frame arrives.
- Fix the Nix build and module. (#224, #242, #249, #262, #272, @scottjab, @keenanweaver, @hazel-ocean)
- Build the WSI layer from ferriscope's git tag, since the crates.io package does not include it.

## [v0.16.1] - 13-09-2026

### Added

- Add `stream.video.max_packet_size` to clamp the client's video packet size, avoiding fragmentation over VPNs and tunnels.
- Support Windows BT.2100 image descriptions. (#214, @urwrstkn8mare)

### Fixed

- Port gamescope's focus selection and output scaling, fixing focus handling and Steam overlay input for native Wayland windows, X11 clients and override windows, flushing gamescope focus properties and refreshing overlay state on property changes. (#212, #214, @urwrstkn8mare, @baberabb)
- Correct window stacking order. (#214, @urwrstkn8mare)
- Stop marking xdg toplevels as maximized. (#214, @urwrstkn8mare)
- Send presentation feedback to composited Wayland clients. (#214, @urwrstkn8mare)
- Fall back to an XCB surface when the Vulkan WSI bypass is unsafe.
- Fix a crash related to color converter caching.

## [v0.16.0] - 11-09-2026

### Added

- Implement clipboard paste from Moonlight clients, including Unicode text.
- Add native touch and pen input. (#175, @antomanc)
- Use low-latency mode for Vulkan video encoding. (#180, @KarlVogel)
- Expose the external port in the server info response. (#196, @BigDiaB)

### Changed

- Index icon directories once when resolving box art, removing a full recursive filesystem scan per application that froze startup. (#205, @mozvip)

### Fixed

- Cache color converters per input format, so switching render paths no longer rebuilds them every frame.
- Treat a client-hidden cursor as hidden when choosing direct scanout, so hiding the cursor no longer forces the GLES compositing path.
- Impersonate gamescope when launching Steam games so Steam uses its external-overlay mode, fixing the Steam overlay.
- Honor `xdg-activation` focus requests so Wayland-native games (e.g. Proton with `PROTON_ENABLE_WAYLAND=1`) get keyboard focus instead of the Steam UI keeping it.
- Hold the focused game window at the output size regardless of its fullscreen hint, so games running below the stream resolution are scaled up to fill the output; dialogs and overlay windows keep their own size.
- Request an IDR frame when an encoded frame overflows its bitstream buffer, so the next frame is a keyframe and the client's reference chain stays decodable.
- Wait for the render fence before handing a frame to the encoder, so the encoder no longer reads a stale buffer from the round-robin pool and frames arrive out of order.
- Bump pixelforge to v0.9.1, fixing AV1 encoding.
- Give the systemd start job a fixed 90-second timeout decoupled from `launch_timeout_secs`, so a configured `pre_command` isn't cut off.
- Reject resume requests for stale sessions so Moonlight no longer waits for a reconnect that cannot produce frames. (#185, @brongan)
- Tolerate audio clock timerfd wakeups with no expirations instead of tearing down the session. (#167, @lutyjj)
- Drop a PulseAudio client that stops reading instead of letting its outgoing buffer grow without bound and crashing the session. (#184)
- Don't advertise a default PulseAudio source name, which crashed some native Linux games. (#173, @KarlVogel)
- Return an empty string instead of null for the PulseAudio source, fixing a crash in Factorio. (#198, @KarlVogel)
- Make application IDs positive so they are accepted by the Moonlight web client. (#197, @BigDiaB)
- Ignore the null and unmapped keyboard packets some clients send for touch input, which previously flooded the logs. (#175, @antomanc)
- Disable nixpkgs' bundled `services/networking/moonshine.nix` from the NixOS module so it can be enabled without conflicting with the upstream module. (#187, #190, @amateurattentionseeker)
- Read GOG install state from Heroic's `gog_store/installed.json`, which Heroic strips out of the library cache, so the Heroic scanner no longer skips every installed GOG game. (#169, @scottjab)
- Prefer Heroic's cached cover art over its shortcut icons, so GOG games no longer show a small square store logo as their box art. (#169, @scottjab)
- Warn when the Heroic store cache cannot be read. (#169, @scottjab)


## [v0.15.0] - 05-08-2026

### Added

- Heroic Games Launcher application scanner, discovering installed Epic, GOG, Amazon and sideloaded games with box art. (#152, @scottjab)
- Pipeline video encoding with pixelforge, honoring reference frame invalidation requests instead of forcing IDR frames and dropping frames to catch up under load. (#116, @urwrstkn8mare)
- Use Generic Segmentation Offload (GSO) for video stream sends.
- Expose `wl_compositor` v6.
- Healthcheck now verifies the host user is in the input group and recommends Arch Linux packages when checks fail.

### Fixed

- Honor the client's requested color range in the color converter and encoder VUI, so full-range sessions no longer stream limited-range data, and detect HDR status from the transfer function rather than the whole color description. (#146, @lutyjj)
- Inject AV1 mastering-display metadata for full-range clients now that the metadata OBUs are spec-valid. (#166, @lutyjj)
- Terminate AV1 metadata OBUs with trailing bits and convert MDCV values to AV1's units, so decoders no longer reject the HDR metadata. (#154, @lutyjj)
- Keep mastering-display metadata from promoting SDR surfaces to BT.2020+PQ. (#148, @lutyjj)
- Split oversized GSO video sends to fit the kernel's UDP limits, fixing streams that froze at high bitrates. (#157, @lutyjj)
- Implement X11 fullscreen requests and acknowledge XDG shell fullscreen requests, fixing fullscreen games that stalled at partial size. (#147, @lutyjj; #158, @rosslovas)
- Raise the ENet channel limit to match moonlight-common-c, enabling a reliable gyro data stream for the PS5 DualSense controller. (#151, @maugsburger)
- Send a configure on every commit whose size mismatches.
- Write app stdout and stderr to files instead of losing them.
- Reduce info log noise and silence benign TLS warnings.
- Warn when the Lutris database or Heroic config directory is missing. (#152, @scottjab)
- Preserve SteamOS configuration across updates. (#153, @tdejager)
- NixOS module installs the moonshine-wsi Vulkan layer into the driver path (`/run/opengl-driver`) instead of leaving it in a store path the Vulkan loader never scans. Games were falling back to XWayland rendering and the healthcheck reported the layer as missing. (#162, @scottjab)

## [v0.14.5] - 30-07-2026

### Changed

- Dropped systemd-sysext extension in favor of deploying to `/opt/moonshine/` and `/etc/` drop-in directories. Avoids SELinux boot failures on Fedora Atomic / Bazzite caused by unlabeled overlayfs files.

### Fixed

- WSI layer detection in healthcheck now queries the Vulkan loader directly instead of checking hardcoded file paths, making it work regardless of where the layer files are installed.

## [v0.14.4] - 30-07-2026

### Fixed

- Improve installation steps in install script.

### Changed

- Assume default config path in all moonshine commands (`$HOME/.config/moonshine/config.toml`).

## [v0.14.3] - 30-07-2026

### Fixed

- Add missing install script.

## [v0.14.2] - 30-07-2026

### Added

- Build and release systemd-sysext extension for distributing Moonshine as a portable system extension.

## [v0.14.1] - 28-07-2026

### Added

- Wait for D-Bus to become available on startup, preventing session launch failures when D-Bus starts asynchronously.

### Changed

- Use Rust edition 2024.

### Fixed

- Drop nonexistent `security.polkit.extraPolicies` from NixOS module that caused evaluation failures (#141, @scottjab).
- Include polkit and sysusers rule files in the binary release package.

## [v0.14.0] - 27-07-2026

### Added

- Startup health checks for GPU, EGL, Vulkan, codecs, HDR, DMA-BUF, ports, and external dependencies (#136).
- Automatic system sleep inhibition during active streaming sessions.
- Lutris game scanner for automatically detecting installed Lutris games (#133, @stgreenb).
- Nix flake with package and NixOS module (#129, @scottjab).

### Fixed

- Log errors when failing to open the pairing PIN URL.

## [v0.13.5] - 23-07-2026

### Changed

- Remove unnecessary linking to libunwind.so.1.

## [v0.13.4] - 23-07-2026

### Fixed

- Fix duplication in nfpm.yaml.

## [v0.13.3] - 23-07-2026

### Fixed

- Fix export of VERSION environment variable.

## [v0.13.2] - 23-07-2026

### Added

- Add missing nfpm.yaml file.

## [v0.13.1] - 23-07-2026

### Added

- Manual trigger for release action workflow.

## [v0.13.0] - 23-07-2026

### Added

- Pass client display information (`MOONSHINE_CLIENT_WIDTH`, `MOONSHINE_CLIENT_HEIGHT`, `MOONSHINE_CLIENT_FRAMERATE`) as environment variables to launched applications (#109, @BigDiaB).
- Package releases as `.deb`, `.rpm`, and `.pkg.tar.zst` via nfpm (#130).

### Changed

- Make `WAYLAND_DEBUG` opt-in behind `MOONSHINE_WAYLAND_DEBUG` environment variable.
- Update CI to Ubuntu 24.04.
- Bump pixelforge dependency.

### Fixed

- Use limited (TV) range instead of full range in SDR mode for correct color output (#126).
- Subscribe to systemd signals before waiting on job/unit events to prevent launch/stop timeouts on headless, linger-only hosts (#124, @scottjab).
- Fall back to PulseAudio when PipeWire is available to fix audio compatibility.

## [v0.12.0] - 20-07-2026

### Added

- scRGB HDR streaming by converting `EXTENDED_SRGB_LINEAR` to BT.2020+PQ (#102, @urwrstkn8mare).
- XWayland bypass safety checks and runtime toggle.
- Configurable hold-to-Home gamepad button remapping with `suppress_home` and rumble feedback (#98, @urwrstkn8mare).
- Simple benchmark tool (`moonshine-bench`) (#107).
- mDNS advertise mode selection (#111, @urwrstkn8mare).
- Reply to `/unpair` with HTTP 200 status code.
- Improved DMA-BUF import time.
- Limit info logging to moonshine logs in `moonshine@.service`.
- Option to force stream to IPv4 (@urwrstkn8mare).
- Auto-release GitHub workflow (@urwrstkn8mare).
- `modules-load.d` configuration for virtual input devices (#101, @urwrstkn8mare).
- Color-space mapping and DRM fourcc unit tests (#102, @urwrstkn8mare).

### Changed

- Replace Avahi/zeroconf with embedded `mdns-sd` responder (#111, @urwrstkn8mare).
- Replace custom Steam library parsing with `steamlocate` crate.
- Move certificate functions to `webserver::tls`.
- Rename config `hdr_support` to `hdr`.
- Simplify `ClientManager`.
- Add custom `ShutdownReason`.
- Move core components to `moonshine-core` crate.
- Nest gamepad configuration under `stream.control` (@urwrstkn8mare).
- Prefer BT.2020+PQ over scRGB-linear when both are declared (#102, @urwrstkn8mare).
- Rename `Bt709Linear`/`LinearExtended` to `ScrgbLinear` (#102, @urwrstkn8mare).
- Simplify network config to allow either IPv4 or dual-stack.
- Update pixelforge to 0.4.0.
- Update dependencies.
- Codebase cleanup and refactoring (#95).

### Fixed

- Stream would hang when changing HDR formats (#102, @urwrstkn8mare).
- Preserve scRGB colorspace when `vkSetHdrMetadataEXT` arrives after swapchain feedback (#102, @urwrstkn8mare).
- Map `create_windows_scrgb` to scRGB-linear (#102, @urwrstkn8mare).
- Reduce log spam from FH6 HDR (#102, @urwrstkn8mare).
- Return `localip` in `/serverinfo` (#111, @urwrstkn8mare).
- mDNS interface filtering (#111, @urwrstkn8mare).
- Stop session when launched app exits (#104, @urwrstkn8mare).
- Bind webserver dual-stack so IPv4 and IPv6 clients can both reach it (#100, @urwrstkn8mare).
- Reset video frame counter when a client resumes (#103, @urwrstkn8mare).
- Resume active session on RTSP reconnect instead of erroring (#103, @urwrstkn8mare).
- Correct scrolling units conversion.
- Replace `requested_bytes` with missing/requested split to prevent PulseAudio request deadlock.
- Propagate pairing failure to client.
- Use dedicated thread for zeroconf discovery.
- Set Enet `peer_count=128` to allow quick reconnects.
- Use timers and events to handle hold-to-home properly (#98, @urwrstkn8mare).
- Use upstream smithay to fix Witcher 3 input issue (#108).
- Only write ANSI color escapes when stdout is a terminal (#105, @jrfernandez).
- Benchmark hanging forever when no frames arrive before the duration deadline (#112, @urwrstkn8mare).
- Use platform-agnostic `c_char` type instead of `i8` for ARM compatibility (#117, @neobrain).
- Pass stdout and stderr options to systemd unchanged.
- Improve DEBUG logging legibility (#102, @urwrstkn8mare).

## [v0.11.0] - 2026-05-16

### Added

- Pre/post command hooks for application launches (`pre_command`/`post_command`).
- Keyboard configuration support.
- Direct DMA-BUF scanout for override surfaces.
- HDR detection via swapchain colorspace for games that don't use `vkSetHdrMetadataEXT`.
- Virtual display dimensions inferred from requested resolution.
- Steam library scanner handles multiple Steam libraries.

### Changed

- Replace `ring` with `aws-lc-rs` for RSA/TLS cryptography.
- Completely rewrite compositor focus handling.
- Hide cursor by default.
- Switch from user service to system service.

### Fixed

- Handle XBGR16161616F fourcc format.
- VRAM leak from DMA-BUF import cache by TTL-evicting cached imports on long sessions.
- No audio in Waydroid by enlarging pulseaudio playback buffer target fill level.
- Parse HDR from `/launch` request.

## [v0.10.0] - 2026-04-09

### Added

- Custom Vulkan swapchain layer (`moonshine-wsi`) replacing the gamescope WSI layer dependency.
- Native Wayland client support via `WAYLAND_DISPLAY`.
- Auto-create default gamepad when `GamepadUpdate` arrives before `GamepadInfo`.
- Set `PULSE_RUNTIME_PATH` for launched applications.
- Support for headless operation (start service without a graphical session).
- Expose host processing latency.
- Relax certificate validation to allow Moonlight TV clients to pair.
- Support pairing with non-default `uniqueid` values.

### Changed

- Recreate color converter on input format change (HDR <-> SDR changes).
- Add `log_frame_spikes` configuration option.

### Fixed

- Fix reflected XSS by restricting `uniqueid` to hex format.

## [v0.9.0] - 2026-03-30

### Added

- Dynamic HDR/SDR color space switching and metadata injection.
- Forward HDR metadata from video pipeline to clients.
- Add `enable_pairing` configuration value.
- Add statement about security in README.md.
- Return `sessionUrl0` in `/launch` and `/resume` endpoints.
- Improved security: mTLS, encryption, RTSP gating, pairing.

### Changed

- Bump dependencies.

### Fixed

- Fix box art aspect ratio to match Moonlight display dimensions.
- Scale icons to correct aspect ratio.

## [v0.8.1] - 2026-03-24

### Added

- Bundled gamescope WSI Vulkan layer, removing the dependency on gamescope for HDR.

### Fixed

- Fixed missing boxart for Steam games using the new library cache format.
- Fixed boxart resolution for manually configured applications by searching XDG icon directories.
- Fixed surround sound (5.1/7.1) not being detected by Wine/Proton in the PulseAudio virtual sink.
- Fixed compatibility with older gamescope WSI layers (e.g. Bazzite) that do not send `vk_engine_name` in swapchain feedback.

## [v0.8.0] - 2026-03-20

### Added

- Desktop application scanner to automatically find installed applications.
- HDR support for Steam and Proton games.
- Support for 5.1 and 7.1 surround sound audio.
- Option to select specific GPU for encoding.
- Profiling tools for performance analysis.
- Systemd service file and udev rules for easier deployment.
- Added `-bigpicture` flag when launching Steam games.

### Changed

- Replaced `gamescope` with `smithay` for the Wayland compositor implementation.
- Reimplemented PulseAudio integration as a separate server for better stability.
- Replaced `reed-solomon-erasure` with `fec-rs` for forward error correction.
- Replaced `enet` with `tokio-enet` for improved networking performance.
- Replaced OpenSSL with `rustls` for TLS connections.
- Migrated application lifecycle management to use `systemd` scopes.
- Switched to `reis` for input emulation (keyboard/mouse).
- Switched to `pixelforge` for video encoding.

### Fixed

- Improved handling of application exit to correctly terminate the session.
- Fixed audio packet framing issues that caused problems on Android clients.
- Fixed `uniqueid` validation in server info endpoint.
- Mouse cursor is now hidden after 3 seconds of inactivity.
- Fixed cleanup of resources when a session is forcefully stopped.

## [v0.7.0] - 2025-11-23

### Added

- Support for AV1 encoding.
- Support for 10 bit SDR (HDR untested).
- Support for YUV444.

### Changed

- Switched to `xdg-desktop-portal` for screen capturing.
- Switched to `gstreamer` for video encoding.

## [v0.6.0] - 2025-11-18

### Added

- Steam library scanner now recursively searches Steam `librarycache` directories for box art, improving compatibility with different Steam layouts.
- RTSP server now advertises server capabilities and supported encryption flags in the SDP, aligning better with Moonlight’s expectations.
- Structured session shutdown reasons (`SessionShutdownReason`) added and wired through video, audio, control, and input components for clearer diagnostics.
- Audio pipeline coordinated shutdown via `ShutdownManager`, and a dedicated audio packet handler task.
- Control feedback commands (rumble, RGB LED, motion enable, trigger effects) and a feedback channel added to send encrypted feedback to clients.
- Full support for gamepad motion (gyro/accel), touchpad input (PS5), battery status, and haptics using [`inputtino`](https://github.com/games-on-whales/inputtino) (thanks @ABeltramo!).
- New `VideoFrameCapturer` and `VideoEncoder` components added to separate CUDA frame capture and encoding, coordinated via shared buffers and condition variables.

### Changed

- Input handling for keyboard, mouse, and gamepads migrated from `evdev` to `inputtino` virtual devices, simplifying mapping and improving cross-device behavior.
- Session lifecycle refactored: `SessionManager` and `Session` now use explicit start/stop flows, `oneshot` channels for stop completion, and centralized shutdown management instead of ad-hoc flags.
- Audio and video streams now use dedicated UDP packet handler tasks for send/receive (with QoS, PING discovery, and graceful shutdown) rather than ad-hoc loops inside stream logic.
- Control stream rebuilt on `rusty_enet` with AES‑128‑GCM encrypted control messages (sequence-number–based IVs and explicit tags) and extended handling of Moonlight control message types (HDR mode (HDR not implemented yet), haptics, motion/LED/trigger control).
- Video pipeline restructured to build CUDA device/frame contexts explicitly, validate capture resolution vs requested resolution, and coordinate frame flow via atomics and condition variables.
- Logging levels and messages tuned across components (e.g. service registration, shutdown logs, command logs) to reduce noise and make lifecycle events clearer.

### Fixed

- Gamepad ID / kind now follow the client-provided controller type, improving correct button layouts and feature support for Xbox/PS5/Switch controllers.
- More robust handling of closed channels and unexpected terminations in audio, video, control, and input threads, preventing silent failures and dangling sessions.
- Session stop requests now wait (with timeout) for underlying streams to fully terminate, reducing the chance of partially torn-down sessions.
- Escape XML characters in Steam game titles to prevent XML parsing issues in Moonlight client.

## [v0.5.0] - 2024-12-19

### Removed

- Removed verbosity commandline flags in favor of `RUST_LOG` environment flag.

### Changed

- Improved frame pacing by using the latest captured frame, instead of waiting for a new frame.

### Fixed

- Fix sending the remaining packets when there are more than 4 video blocks.

## [v0.4.1] - 2024-12-09

### Changed

- CI fix.

## [v0.4.0] - 2024-12-09

### Changed

- Update dependencies.
- Send audio as f32.
- Set audio bitrate to 512k.

## [v0.3.1] - 2024-05-20

### Added

- Add support for Turing and older NVIDIA cards.

### Changed

- Released tar file includes version number.
- Optimizations to audio buffer management.
- Run audio encode & capture in a dedicated thread.
- Use `tracing` instead of `env_logger`.

## [v0.3.0] - 2024-04-24

### Added

- Add notification when PIN is expected.
- Add interface for submitting a PIN from Moonlight.

## [v0.2.3] - 2024-04-21

### Added

- Add workflow for releasing binary file.

### Changed

- Update dependencies.

## [v0.2.2] - 2024-03-05

### Added

- Allow to set certificate path with expansion (environment variables and `~`).

### Changed

- Create certificate directory if it does not exist.

## [v0.2.1] - 2024-03-05

### Added

- Generate a config.toml file if it did not exist yet.

### Removed

- config.toml file in the repository.

## [v0.2.0] - 2024-03-05

### Added

- Certificate creation through code. This creates a certificate if none exists yet.
- Github workflow.
- VSCode launch.json file.

### Removed

- Unused dependencies.
- Removed many unwrap calls.
- Removed xml crate (replaced by simple String formatting).
- Removed `make-cert` script (as this is now handled in code).

### Changed

- Replaced custom ffmpeg binding with [ffmpeg-next](https://github.com/zmwangx/rust-ffmpeg).
- Replaced CUDA from ffmpeg binding with [cudarc](https://github.com/coreylowman/cudarc).
- Replaced [cpal](https://github.com/RustAudio/cpal/) with [libpulse_binding](https://github.com/jnqnfe/pulse-binding-rust). Because of this change, Moonshine will automatically pick up the right pulseaudio monitor for capturing desktop audio.
- Replaced custom Reed Solomon encoding with [reed-solomon-erasure](https://github.com/rust-rse/reed-solomon-erasure).


## [v0.1.0] - 2024-01-25

### Added

- Initial release.
