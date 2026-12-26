[![CI](https://github.com/hgaiser/moonshine/actions/workflows/ci.yaml/badge.svg)](https://github.com/hgaiser/moonshine/actions)

# Moonshine 🌙

**[hgaiser.github.io/moonshine](https://hgaiser.github.io/moonshine/)**

Moonshine lets you stream games from your Linux PC to your phone, tablet, handheld, TV or another computer.
Use it with [Nightjar](https://github.com/RamazanKara/nightjar) (recommended), with [Moonlight](https://moonlight-stream.org/), or [in the browser](#streaming-in-the-browser).
Your keyboard, mouse, and controller inputs are sent back to the host so you can play games remotely as if you were sitting in front of it.

## Features

- **Isolated streaming sessions**: Each stream runs in its own compositor, completely separate from your desktop environment. Your host PC can still be used for other things while you stream.
- **No monitor required**: Works on headless servers — no HDMI dummy plug needed.
- **Hardware video encoding**: H.264, HEVC and AV1 on the GPU, and PyroWave for Nightjar and the browser.
- **HDR**: HDR10 (10 bits, PQ) for games that support HDR.
- **Full input support**: Mouse, keyboard, touchscreen, pen/stylus, and gamepad (including motion, touchpad, and haptics).
- **Audio streaming**: Stereo and surround sound (5.1/7.1) with low-latency Opus encoding.
- **Your game library**: Scanners find the games of Steam, Lutris, Heroic, the Epic Games Launcher, Bottles and Faugus, and your desktop applications.
- **Gamepads per stream**: Each application runs in a sandbox that sees only the gamepads of its own stream.
- **Web control panel**: Pair devices, manage applications, change settings and watch live stream statistics.
- **Stream in the browser**: Play from the control panel in Chrome, Edge or Firefox, with nothing to install. On a fast network, the PyroWave codec gives the least delay.

### More with Nightjar

[Nightjar](https://github.com/RamazanKara/nightjar) is a free and open source client for Android, Windows, Linux, SteamOS, macOS, iOS, Apple TV and LG webOS. We recommend it, because Moonshine offers it functions that Moonlight does not have:

- **Picture**: PyroWave for the least delay on a fast network, HDR10+ and Dolby Vision, and sharp coloured text without 4:4:4 hardware.
- **Sound**: 7.1.4 and lossless audio, 7.1 surround on headphones, and a night mode.
- **Mouse**: Your device draws the PC's cursor itself, so the pointer does not wait for the video.
- **More devices**: Continue a running game on another device, or let guests join it.
- **Clips**: Save the last moments of your game, or record it.
- **Clipboard and files**: Share the clipboard, send files, and open shared folders.
- **Control of the PC**: Pause the game, or put the PC to sleep, restart it or shut it down.
- **Pairing with a QR code**, or with a one-time PIN.

Some of these are off until you turn them on in Moonshine: see [TIPS.md](TIPS.md).

![The Moonshine control panel during a stream](assets/control-panel.png)

<details>
<summary><b>More screenshots</b></summary>

![The Applications page of the control panel](assets/control-panel-applications.png)
![The Clients page of the control panel](assets/control-panel-clients.png)
![The stream page of the control panel](assets/control-panel-play.png)

</details>

## Requirements

1. **Linux only**, x86_64, with glibc 2.39 or newer (for example Ubuntu 24.04+, Debian 13+, Fedora 40+).
1. **bubblewrap and unprivileged user namespaces**, for the [sandbox](#sandbox) that every application runs in. The packages install bubblewrap; `moonshine healthcheck` checks both.
1. **PipeWire and WirePlumber**: each stream runs its own, for the sound. The packages install them.
1. **A GPU with Vulkan video encoding**. NVIDIA RTX, AMD RDNA2+, or Intel Arc.
1. **A client**: [Nightjar](https://github.com/RamazanKara/nightjar#install) (recommended), Moonlight v6.0.0 or higher, or a browser. Older versions of Moonlight and its unofficial ports can have problems.

## Quick start

1. Install Moonshine with the [install script](#installation).
2. Open the [control panel](#control-panel) at http://localhost:47990 .
3. Install [Nightjar](https://github.com/RamazanKara/nightjar#install) on the device you want to play on.
4. In Nightjar or Moonlight, select the host (or add it by its IP address). The client shows a PIN.
5. Type the PIN on the Clients page of the control panel. For other ways to pair, such as a QR code, see [Pairing with a client](#pairing-with-a-client).
6. Select Steam (or a game) in the client to start streaming.

## Installation

Run the install script as your normal user (not with `sudo`). It asks for `sudo` when it needs it:

```sh
curl -fsSL https://github.com/hgaiser/moonshine/releases/latest/download/moonshine-install.sh | bash
```

The script picks the installation method for your system:

| System | Method |
|---|---|
| Arch, CachyOS, EndeavourOS, Manjaro, ... | The `moonshine-bin` AUR package, with `paru`, `yay` or `makepkg` |
| Debian, Ubuntu, Linux Mint, Pop!_OS, ... | The release `.deb`, with `apt` |
| Fedora, Nobara, ... | The release `.rpm`, with `dnf` |
| Bazzite, Silverblue, Kinoite and other Fedora Atomic distros | The release `.rpm`, layered with `rpm-ostree` (reboot after install) |
| SteamOS, and every other distro | The release tarball, unpacked into `/opt/moonshine` |
| NixOS | Nothing: use the [NixOS module](#nixos) |

It checks each download against the release's `SHA256SUMS`. It then offers to do the steps in [Enable the service](#enable-the-service) for you.

- **Upgrade**: run the script again. It keeps the method of the current installation.
- **Uninstall**: `curl -fsSL https://github.com/hgaiser/moonshine/releases/latest/download/moonshine-install.sh | bash -s -- --uninstall`
- **Preview**: add `--dry-run` to see the method and the commands, without changes.
- **Choose the method**: add `--method aur|deb|rpm|ostree|opt`.

Run the script with `--help` for all options.

### Manual installation

Download the package from the [releases page](https://github.com/hgaiser/moonshine/releases), install it, then do the steps in [Enable the service](#enable-the-service).

| System | Command |
|---|---|
| Arch | `yay -S moonshine-bin` |
| Debian / Ubuntu | `sudo apt install ./moonshine_*.deb` |
| Fedora / RHEL | `sudo dnf install ./moonshine-*.rpm` |
| Fedora Atomic (Bazzite, Silverblue, ...) | `sudo rpm-ostree install ./moonshine-*.rpm`, then reboot |

To build from source, see [BUILDING.md](BUILDING.md).

### NixOS

Moonshine and its `services.moonshine` module are in nixpkgs. The module does all the steps in [Enable the service](#enable-the-service), so skip them.

```nix
services.moonshine = {
  enable = true;
  user = "alice"; # must be declared in users.users
  # Required: the default application points at /usr/bin/steam, which doesn't exist on NixOS.
  settings.application = [
    {
      title = "Steam";
      command = [ "/run/current-system/sw/bin/steam" "-steamos3" "steam://open/bigpicture" ];
      steam_integration = true;
    }
  ];
  # Opens the ports on these interfaces only; see Security below.
  # firewallInterfaces = [ "tailscale0" ];
};
```

See all options at [search.nixos.org](https://search.nixos.org/options?channel=unstable&query=services.moonshine).
This repository is also a flake that builds the latest commit. See [nix/README.md](nix/README.md).

### Enable the service

The install script and the NixOS module do these steps for you. Do them yourself after a manual installation.

1. **Enable user lingering**, so Moonshine can run applications when you are not logged in:
   ```sh
   sudo loginctl enable-linger $USER
   ```
   If you are always logged in when you stream, you can skip this step.

2. **Start the service now and on boot**:
   ```sh
   sudo systemctl enable --now moonshine@$USER
   ```

3. **Gamepad support when streaming headless** (no active desktop session): add your user to the `input` group, then log out and back in:
   ```sh
   sudo usermod -aG input $USER
   ```
   The streamed game must be able to read the virtual gamepads that Moonshine creates. With an active desktop session, your user already has this access, so you can skip this step.

### Open the firewall

If your computer has a firewall (CachyOS turns on `ufw` by default), open these ports for your local network only.

> [!WARNING]
> Do not open these ports to the internet, and do not forward them in your router. Moonshine is not made for public networks. To stream from outside your home, use a VPN: see [Security](#security).

| Port | Protocol | Use |
|---|---|---|
| 47984, 47989 | TCP | Pairing and the list of applications |
| 48010 | TCP | Start of the stream |
| 47998 | UDP | Video |
| 47999 | UDP | Control and input |
| 48000 | UDP | Audio |
| 48001 | UDP | Microphone (optional) |
| 5353 | UDP | Automatic discovery (optional: you can also add the computer by its IP address) |
| 47990 | TCP and UDP | [Control panel](#control-panel) and [browser stream](#streaming-in-the-browser) on other devices (optional) |

For example, with `ufw`, for Nightjar and Moonlight. Replace `192.168.1.0/24` with the address range of your network:

```sh
sudo ufw allow proto tcp from 192.168.1.0/24 to any port 47984,47989,48010 comment 'Moonshine'
sudo ufw allow proto udp from 192.168.1.0/24 to any port 5353,47998,47999,48000,48001 comment 'Moonshine'
```

## Configuration

The service reads `~/.config/moonshine/config.toml`. Moonshine creates this file on the first start.
The default configuration streams Steam Big Picture and finds your installed Steam games, so most users do not have to change anything.

### Control panel

Open the web control panel at http://localhost:47990 . With it you can:

- See the stream that runs now, with live graphs of latency, bitrate and frame rate, and stop it.
- See the health checks, and run them again.
- Pair new devices with their PIN, and rename or unpair paired devices.
- Add and edit applications and scanners, and hide scanned applications from clients.
- Change settings. Each setting shows if it applies now, at the next stream, or after a restart.
- Read the logs, and download a report for bug reports.
- Stream an application in this browser (see [Streaming in the browser](#streaming-in-the-browser)).

The control panel writes its changes to `config.toml` and keeps your comments in place.
By default, only this computer can open it. To open it from other devices, add their address range:

```toml
[ui]
allowed_networks = ["127.0.0.1/32", "::1/128", "192.168.1.0/24"]
```

> [!WARNING]
> Anyone who can open the control panel can add applications, which run commands as your user. Only add address ranges that you trust. The control panel has no password.

Set `enabled = false` in the `[ui]` table to turn the control panel off.
To open it through a reverse proxy, see [TIPS.md](TIPS.md#open-the-control-panel-through-a-reverse-proxy).

### Streaming in the browser

Select **Play** at the top of the control panel's menu, or open http://localhost:47990/play .
It works in Chrome, Edge, and Firefox 155 or later.

The advanced options set the resolution, frame rate, bitrate, HDR, video codec, audio channels and the captured mouse (raw for games, or accelerated for desktop work). By default, the stream uses the size of the screen, 60 fps and the bitrate that Moonlight would use. HDR, the codec and the audio are automatic: the stream uses what both this computer and the browser support.
Turn on **Remember these options for this application** to use other options for one application, for example a lower resolution for a demanding game.
**PyroWave** is a wavelet codec that the GPU encodes and the browser decodes with WebGPU, for the least delay. Nightjar supports it too, Moonlight does not. It needs 5 to 10 times the bitrate of the other codecs (about 125 Mb/s at 1080p60), so use it on a wired network. Select it in the advanced options, with full chroma (4:4:4) if you want sharp text.
Only Chrome and Edge show HDR in HDR.
**Show statistics** shows the frame rate, bitrate, decode time, round trip and loss on top of the stream; Ctrl+Alt+Shift+S shows or hides them during the stream.

- The stream uses UDP port 47990: [open it in the firewall](#open-the-firewall).
- From other devices, the page uses HTTPS with a self-signed certificate, so the browser warns the first time. To use your own, set `certificate` and `private_key` in `[ui]`.
- To turn it off, set `streaming = false` in `[ui]`.

### Pairing with a client

With Nightjar, you do not have to type a PIN on the host: select **Make a one-time PIN** on the Clients page of the control panel. Then scan the QR code with Nightjar, or copy the link into it. The code works once, for three minutes.

Besides the Clients page of the control panel (see [Quick start](#quick-start)), you can click the notification on the host, or open http://localhost:47989/pin , and type the PIN there.
To pair without a browser, see [TIPS.md](TIPS.md#pair-a-client-from-the-command-line).

### Adding applications

Each application runs in its own isolated streaming session. Add them in the control panel, or in `config.toml`:

```toml
[[application]]
title = "Steam"
command = ["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"]
steam_integration = true
```

See [SCANNERS.md](SCANNERS.md#applications) for all fields of an application, and [TIPS.md](TIPS.md) for practical recipes.

### Application scanners

Scanners find installed applications, so you don't have to add them one by one:

- **Steam**: installed Steam games (on by default).
- **Desktop**: applications from `.desktop` files.
- **Lutris**, **Heroic**, **Epic Games Launcher**, **Bottles** and **Faugus**: games from these launchers.

```toml
[[application_scanner]]
type = "steam"
library = "$HOME/.local/share/Steam"
command = ["/usr/bin/steam", "-steamos3", "-bigpicture", "steam://rungameid/{game_id}"]
```

See [SCANNERS.md](SCANNERS.md#scanners) for the options of each scanner.

### Sandbox

Moonshine runs each application in a sandbox made with [bubblewrap](https://github.com/containers/bubblewrap):

- A game sees only the gamepads of its own stream, not the computer's own controllers (unless the application has `host_gamepads = true`).
- With the rules `60-moonshine.rules` and `72-moonshine-isolation.rules` installed (the packages do this), the desktop's user does not get the stream's gamepads either. Steam Input's virtual controllers stay in the stream too.
- Stopping a stream stops every process of the application, also processes that run in the background. They get 5 seconds to exit (SIGTERM), then Moonshine kills them. See `stop_timeout_secs` below.
- Applications can have a `profile`.
- When systemd is installed, each sandbox gets its own systemd user manager and session bus, in a private `$XDG_RUNTIME_DIR`. Applications that run `systemctl --user`, such as `start-cosmic`, then work, and they do not change your desktop's session. This needs `Delegate=yes` and `DelegateSubgroup=main` in Moonshine's service (the packaged `moonshine@.service` has them); without them, Moonshine logs a warning and the applications use the desktop's session bus.

The sandbox is not a security boundary: it keeps well-behaved games away from the wrong controllers. Applications still see the rest of the filesystem.

Settings in the `[sandbox]` table:

- `devices`: more device nodes for the applications, if the sandbox hides them.
- `hide`: files and folders that the applications do not see. A folder is empty in the sandbox. A file cannot be opened. Moonshine reads this when it launches an application, and skips paths that do not exist.
- `stop_timeout_secs`: seconds that applications get to exit when a stream stops, before Moonshine kills them (default 5). Raise it for a game that saves when it exits. Clients and the control panel wait for the application to exit before they start the next stream.

```toml
[sandbox]
devices = ["/dev/uhid"]
hide = ["~/.config/some-app"]
stop_timeout_secs = 30
```

Without bubblewrap or unprivileged user namespaces (see [Requirements](#requirements)), Moonshine does not start; `moonshine healthcheck` shows the cause. On Ubuntu, the `.deb` installs an AppArmor profile that allows them.
See [TIPS.md](TIPS.md#keep-the-streams-gamepads-away-from-the-desktop) for the details and [the requirements](TIPS.md#requirements-of-the-sandbox).

## Troubleshooting

- Run `moonshine healthcheck` to check the GPU, codec support, sound, sandbox and ports. It reads `~/.config/moonshine/config.toml`; for another file, run `moonshine <file> healthcheck`.
- Read the logs with `journalctl -u moonshine@$USER`, or on the Logs page of the control panel.
- If an application does not start, see [Debug a failing application](TIPS.md#debug-a-failing-application).
- When you report a bug, attach the report from the Logs page of the control panel.

## FAQ

1. **How does this compare to [Sunshine](https://github.com/LizardByte/Sunshine)?**

   Sunshine supports more platforms and has more features. Moonshine is Linux-only, and runs each stream in its own compositor instead of capturing your desktop.

2. **Which client should I use?**

   We recommend [Nightjar](#more-with-nightjar). Moonlight works too, with the functions that all GameStream hosts have.

3. **Can I use Moonshine to stream to two clients simultaneously?**

   Yes, if they play the same game: another paired device can join the running game, with up to four guests. Two different games at the same time are not supported. If you are interested in adding support for this, feel free to open an issue or discuss on [Discord](https://discord.com/invite/moonlight-stream-352065098472488960).

## Security

Moonshine is **not designed for use on public networks**. **Do not expose Moonshine ports directly to the internet.**
The underlying GameStream protocol has limitations that mean traffic is not fully encrypted at the application level.

If you need to stream over the internet, use a VPN such as [Tailscale](https://tailscale.com/), [WireGuard](https://www.wireguard.com/), or [ZeroTier](https://www.zerotier.com/).

## Contributing

Bug reports and pull requests are welcome on [GitHub](https://github.com/hgaiser/moonshine/issues).
To build Moonshine yourself, see [BUILDING.md](BUILDING.md).
See [CHANGELOG.md](CHANGELOG.md) for the changes in each release.

## Acknowledgement

Moonshine's video codecs and its compositor are two projects of their own: [pixelforge](https://github.com/hgaiser/pixelforge) and [ferriscope](https://github.com/hgaiser/ferriscope).
This wouldn't have been possible without the incredible work by the people behind the following projects:

1. [Moonlight](https://moonlight-stream.org/), without it there would be no client for Moonshine.
2. [Nightjar](https://github.com/RamazanKara/nightjar) and its host Rubylight, for the functions that go beyond GameStream.
3. [Sunshine](https://github.com/LizardByte/Sunshine), which laid a lot of the groundwork for the host part of the API.
4. [Inputtino](https://github.com/games-on-whales/inputtino), for a thorough implementation of input devices.
5. [magic-mirror](https://github.com/colinmarc/magic-mirror), for inspiration of using Vulkan and a Wayland compositor for headless streaming.
6. [gamescope](https://github.com/ValveSoftware/gamescope), which ferriscope, Moonshine's compositor, is a port of.
7. [PyroWave](https://github.com/Themaister/pyrowave), the wavelet codec that pixelforge uses.

## License

Moonshine is licensed under the [BSD 2-Clause License](LICENSE).
