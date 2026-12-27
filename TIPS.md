# Tips & Tricks

Recipes for common problems, one for each section.
See the [Configuration](README.md#configuration) section of the README for the configuration fields.

## Table of Contents

- **Steam and launchers**
  - [Close a desktop Steam before streaming Steam](#close-a-desktop-steam-before-streaming-steam)
  - [Close a desktop Lutris before streaming a Lutris game](#close-a-desktop-lutris-before-streaming-a-lutris-game)
  - [Run Flatpak Steam inside Moonshine's compositor](#run-flatpak-steam-inside-moonshines-compositor)
  - [Run Flatpak Bottles inside Moonshine's compositor](#run-flatpak-bottles-inside-moonshines-compositor)
- **Controllers and profiles**
  - [Keep the stream's gamepads away from the desktop](#keep-the-streams-gamepads-away-from-the-desktop)
  - [Use the gyro of a Steam Deck](#use-the-gyro-of-a-steam-deck)
  - [Requirements of the sandbox](#requirements-of-the-sandbox)
  - [Get rumble on a DualSense with GE-Proton](#get-rumble-on-a-dualsense-with-ge-proton)
  - [Use a Bluetooth virtual DualSense](#use-a-bluetooth-virtual-dualsense)
  - [Use another Steam account in the stream](#use-another-steam-account-in-the-stream)
- **Games**
  - [Run games in high-performance mode](#run-games-in-high-performance-mode)
  - [Use Gamescope with the client's resolution](#use-gamescope-with-the-clients-resolution)
- **Host**
  - [Prevent the host from suspending while streaming](#prevent-the-host-from-suspending-while-streaming)
  - [Put the host to sleep, restart or shut it down from a client](#put-the-host-to-sleep-restart-or-shut-it-down-from-a-client)
  - [Send files to and from a client](#send-files-to-and-from-a-client)
  - [Save clips of your game (Stream DVR)](#save-clips-of-your-game-stream-dvr)
  - [Night mode for quiet listening](#night-mode-for-quiet-listening)
  - [Surround sound on headphones](#surround-sound-on-headphones)
  - [Share folders with clients](#share-folders-with-clients)
  - [Pause the game from a client](#pause-the-game-from-a-client)
  - [Run commands on the host from a client](#run-commands-on-the-host-from-a-client)
  - [Run a desktop environment for a full remote desktop](#run-a-desktop-environment-for-a-full-remote-desktop)
  - [Limit the stream of one application](#limit-the-stream-of-one-application)
- **Troubleshooting and tools**
  - [Debug a failing application](#debug-a-failing-application)
  - [Watch per-frame timings from another program](#watch-per-frame-timings-from-another-program)
  - [The browser stream stops in Firefox](#the-browser-stream-stops-in-firefox)
  - [Open the control panel through a reverse proxy](#open-the-control-panel-through-a-reverse-proxy)
  - [Close a game from another device](#close-a-game-from-another-device)
  - [Pair a client from the command line](#pair-a-client-from-the-command-line)

## Steam and launchers

### Close a desktop Steam before streaming Steam

#### How to

Add a `pre_command` that shuts down a desktop Steam and waits (up to 30 seconds) until it exits:

```toml
[[application]]
title = "Steam"
command = ["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"]
steam_integration = true
pre_command = [
    ["/usr/bin/bash", "-c", "if pgrep -x steam >/dev/null; then /usr/bin/steam -shutdown &>/dev/null; for i in $(seq 1 30); do ! pgrep -x steam >/dev/null && break; sleep 1; done; fi"],
]
```

#### Details

Steam allows only one instance for each user. If Steam runs on your desktop, Moonshine's launch goes to that instance, and Big Picture opens on the desktop instead of in the stream ([#134](https://github.com/hgaiser/moonshine/issues/134)).
This closes your desktop Steam when a stream starts.

Pre and post commands run outside the [sandbox](#keep-the-streams-gamepads-away-from-the-desktop), so they can see the desktop's Steam. You can also give the application a [profile](#use-another-steam-account-in-the-stream): then the two Steam clients do not see each other, and the desktop's Steam can stay open.
Moonshine logs a warning when it starts a Steam application without a profile while Steam runs on the desktop.

### Close a desktop Lutris before streaming a Lutris game

#### How to

Lutris has no command to quit, so stop its process before the stream starts:

```toml
[[application_scanner]]
type = "lutris"
command = ["/usr/bin/lutris", "lutris:rungame/{slug}"]
pre_command = [
    ["/usr/bin/bash", "-c", "pkill -f 'python[^ ]* [^ ]*bin/[l]utris'; for i in $(seq 1 30); do ! pgrep -f 'python[^ ]* [^ ]*bin/[l]utris' >/dev/null && break; sleep 1; done"],
]
```

The same `pre_command` works on an `[[application]]` that runs a Lutris game.

#### Details

Lutris allows only one instance too ([#233](https://github.com/hgaiser/moonshine/issues/233)). If Lutris is open on your desktop, the game starts on the desktop, outside the stream.
Lutris runs as `python3 /usr/bin/lutris` (or `/app/bin/lutris` in the Flatpak), so `pgrep -x lutris` does not find it.
The pattern matches the Python interpreter followed by the Lutris script. The `[l]` keeps it from matching the `bash -c` command that contains it.

### Run Flatpak Steam inside Moonshine's compositor

#### How to

Wrap the `command` with `dbus-run-session`:

```toml
[[application]]
title = "Steam Flatpak"
command = [
    "dbus-run-session", "--",
    "flatpak", "run", "com.valvesoftware.Steam",
    "steam://open/bigpicture",
]
steam_integration = true
```

For the Steam application scanner:

```toml
[[application_scanner]]
type = "steam"
library = "$HOME/.var/app/com.valvesoftware.Steam/.local/share/Steam"
command = [
    "dbus-run-session", "--",
    "flatpak", "run", "com.valvesoftware.Steam",
    "steam://rungameid/{game_id}",
]
```

#### Details

Flatpak asks the desktop portal on your D-Bus session bus how to set up the sandbox. The portal gives it the Wayland and X11 sockets of your desktop, not the `WAYLAND_DISPLAY` and `DISPLAY` that Moonshine sets, so Steam opens on your desktop.
`dbus-run-session` starts a new session bus without the portal, so Flatpak uses Moonshine's environment.

### Run Flatpak Bottles inside Moonshine's compositor

#### How to

Wrap the commands with `dbus-run-session`, as for [Flatpak Steam](#run-flatpak-steam-inside-moonshines-compositor):

```toml
[[application_scanner]]
type = "bottles"
command = [
    "dbus-run-session", "--",
    "flatpak", "run", "--command=bottles-cli", "com.usebottles.bottles",
    "run", "-b", "{bottle}", "--program-id", "{program_id}",
]
umu_command = [
    "dbus-run-session", "--",
    "flatpak", "run", "--command=bottles-cli", "com.usebottles.bottles",
    "umu", "run", "--game", "{umu_game}",
]
```

#### Details

The cause is the same as for Flatpak Steam: without `dbus-run-session`, the game opens on your desktop.

## Controllers and profiles

### Keep the stream's gamepads away from the desktop

#### How to

Moonshine starts every application in a sandbox, so a game sees only the stream's gamepads. To also keep the stream's gamepads away from the desktop:

1. Check that the rules `60-moonshine.rules` and `72-moonshine-isolation.rules` are installed. The packages install them. For a build from source, see [BUILDING.md](BUILDING.md).
2. Run Moonshine as the service. The service runs Moonshine in the `moonshine` group, and the rule gives the stream's gamepads to that group.
3. Run `moonshine healthcheck`. The "Sandbox" and "Gamepad isolation" checks must pass.

To give an application the computer's own controllers too, set `host_gamepads = true` on it, or turn on "The computer's own controllers" in the control panel.

#### Details

Moonshine creates a virtual gamepad for each controller of the client. Without isolation, these are normal devices: every program of the user can open them, and the computer's own controllers reach the stream's game too ([#38](https://github.com/hgaiser/moonshine/issues/38), [#240](https://github.com/hgaiser/moonshine/issues/240)).

These parts work together:

- **The sandbox.** The application runs in a bubblewrap sandbox. It gets the computer's devices, but its `/dev/input` starts empty, and it does not get `/dev/uhid` or the `hidraw` nodes of controllers. A small helper process mounts each gamepad of the stream into it when the client connects the controller, and removes it again. So the game sees only the stream's gamepads. SDL and Steam find them as normal controllers ("Xbox One Controller", "DualSense Wireless Controller").
- **The uinput proxy.** In the sandbox, `/dev/uinput` is a proxy that Moonshine serves (a CUSE device). Steam Input creates its virtual controllers through it. Moonshine marks these devices as the stream's, so they come into the sandbox, and not to the desktop.
- **The udev rules.** The stream's gamepads get a name that ends in "(sandbox)", and the proxy's devices get a `phys` that starts with "moonshine/". The rule removes the `uaccess` tag from them, so logind does not give them to the user at the desktop, and it gives them to the `moonshine` group. The game in the sandbox inherits that group from Moonshine.

Limits:

- When you run Moonshine yourself (not as the service), your user must be in the `moonshine` group. Then the desktop's games also get the stream's gamepads.
- Without access to `/dev/cuse` (the `moonshine` group and the `cuse` kernel module), applications in the sandbox cannot create input devices, and Steam Input cannot make its virtual controllers. Moonshine logs a warning.
- Some kernels have no CUSE, such as Unraid's. When there is no `/dev/cuse`, the sandbox gets the real `/dev/uinput`, if Moonshine can write to it, and the virtual controllers that appear while the application runs. They are not marked as the stream's: other sessions and the desktop can get them too. Moonshine logs a warning.
- The sandbox is not a security boundary. The application still has your files and your session bus.

### Use the gyro of a Steam Deck

#### How to

In Game Mode, Steam gives Moonlight only a virtual Xbox pad, which has no gyro. To give Moonlight the Deck's own controller, use Moonlight 6.2 or later, and run this on the Deck in desktop mode:

```sh
flatpak override --user \
  --env=SDL_GAMECONTROLLER_IGNORE_DEVICES=0x28de/0x11ff \
  --env=SDL_GAMECONTROLLER_ALLOW_STEAM_VIRTUAL_GAMEPAD=0 \
  com.moonlight_stream.Moonlight
```

#### Details

Steam tells the programs it starts to ignore the Deck's own controller. The first variable replaces that list with Steam's virtual Xbox pad only. The second one makes Moonlight ignore the virtual pad: without it, the game sees two controllers.

Steam's controller layout for Moonlight on the Deck then has no effect in the stream. To undo this, run `flatpak override --user --reset com.moonlight_stream.Moonlight`, which also removes your other overrides for Moonlight.

### Requirements of the sandbox

Moonshine needs bubblewrap (`bwrap`), and bubblewrap needs unprivileged user namespaces. Moonshine does not start when it cannot make a sandbox, and a sandbox in it (Steam's games run in one). `moonshine healthcheck` shows the cause.

- **Ubuntu 23.10 and later** restrict user namespaces with AppArmor. The `.deb` installs an AppArmor profile for Moonshine (`/etc/apparmor.d/moonshine`). For another installation, install `dist/moonshine.apparmor` as `/etc/apparmor.d/moonshine`, change `/usr/bin/moonshine` in it to the path of your binary, and load it with `sudo apparmor_parser -r /etc/apparmor.d/moonshine`.
- **Other distributions** allow user namespaces by default. If yours does not, set `kernel.unprivileged_userns_clone = 1` (Debian before 11) or raise `user.max_user_namespaces`.

The sandbox has some effects on applications:

- Programs that need setuid or file capabilities do not work in it, because bubblewrap sets `NO_NEW_PRIVS`. Examples are `sudo`, `pkexec`, snap applications, and the capabilities of `gamescope`. Pre and post commands run outside the sandbox, so they can use `sudo` and `pkexec`.
- AppImages cannot mount themselves (that needs the setuid `fusermount`). Moonshine sets `APPIMAGE_EXTRACT_AND_RUN=1`, so an AppImage extracts itself to a temporary folder at each start. For a large AppImage, that is slow: extract it once with `--appimage-extract`, and use `squashfs-root/AppRun` as the command.
- When Moonshine stops, the application in the sandbox stops too.

### Get rumble on a DualSense with GE-Proton

#### How to

If a DualSense does not rumble in a game that runs with GE-Proton, your client probably does not play the DualSense's haptics. Set this environment variable for the game, for example in its Steam launch options:

```
PROTON_DUALSENSE_BT_AS_USB=0 %command%
```

Or use a virtual DualShock 4 for all games, which has no adaptive triggers. Set this in the configuration file, and restart Moonshine:

```toml
[stream.control.gamepad]
without_haptics = "dualshock4"
```

A client that plays the haptics needs neither: it gets the wired DualSense.

#### Details

A game can use a wired DualSense in two ways: it sends ordinary rumble, or it plays the haptics as sound. Some games, such as God of War Ragnarök, do only the second. Most clients cannot play that sound, and the pad would then not vibrate at all. So Moonshine makes a Bluetooth DualSense for a client that does not announce the haptics, and the games send it ordinary rumble.

But GE-Proton shows a Bluetooth DualSense to games as a wired one, so these games do not rumble on it either. The variable turns that off. Some games only know a wired DualSense, so set it only for the games that need it.

### Use a Bluetooth virtual DualSense

#### How to

For a client that plays the DualSense's haptics, Moonshine's virtual DualSense is a wired pad. If a game does not work with it, use a Bluetooth one. Set this in the configuration file, and restart Moonshine:

```toml
[stream.control.gamepad]
dualsense = "bluetooth"
```

The wired pad needs the kernel module `vhci-hcd`, which Moonshine's packages load, and write access to `/sys/devices/platform/vhci_hcd.0/attach` and `detach`, which `60-moonshine.rules` gives to the `moonshine` group. Without them, Moonshine makes the Bluetooth pad, and writes that in its log.

#### Details

`vhci-hcd` is the kernel's USB/IP driver. Moonshine emulates the USB device and attaches it on the same computer, with no network. The kernel then makes the same devices as for a real pad: a USB HID device and a USB sound card. Wine and Proton look for the sound card that has the same USB parent as the pad, so Moonshine gives its own card for the pad the USB card's place in sysfs. The game plays to Moonshine's card, not to the USB one.

The USB sound card is a normal sound card of the computer. The rule `72-moonshine-isolation.rules` tells the desktop's sound server to ignore it.

### Use another Steam account in the stream

#### How to

Give the application a profile:

```toml
[[application]]
title = "Steam (Alice)"
command = ["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"]
steam_integration = true
profile = "alice"
```

The first stream starts a new Steam: it downloads its files (about 3 GB) and asks for a login. Log in in the stream. Steam keeps the login in the profile.

To list the profile's own games, add a Steam scanner with the same profile:

```toml
[[application_scanner]]
type = "steam"
library = "~/.local/share/Steam"
command = ["/usr/bin/steam", "-steamos3", "-bigpicture", "steam://rungameid/{game_id}"]
profile = "alice"
```

The other scanners also have a `profile`, for example for a Heroic with another Epic account. See [SCANNERS.md](SCANNERS.md#profiles).

The control panel shows the profiles on the Applications page, with their size. You can delete a profile there. That deletes its folder, with its login, its settings, its games, and saved games that are not in the cloud.

To give each device its own account, set the profile on the device instead: on the Clients page of the control panel, open **Settings** of the device, and type a name under **Steam profile**. When this device starts Steam or a Steam game, Steam runs in that profile. An application with a `profile` keeps its own.

#### Details

A profile is a home folder of its own: `~/.local/share/moonshine/profiles/<name>`. The sandbox mounts it over your home folder, with its own `/tmp` and `/dev/shm`. So the profile's Steam and the desktop's Steam do not see each other, and person A can stream with their own account while person B uses Steam on the desktop.

- A profile has its own Steam library. Each profile downloads its games again.
- A game keeps the account it started with. When a device with another profile continues the game, Nightjar says so.
- Steam lets one account play one game at a time. Two clients at the same time need two accounts.

## Games

### Run games in high-performance mode

#### How to

Install the `gamemode` package and add your user to the `gamemode` group: `sudo usermod -aG gamemode $USER`.
Then set the Steam launch option of a game (or the global launch option) to:

```
gamemoderun %command%
```

Do **not** use `gamemoderun` on Steam itself in Moonshine's configuration. It preloads a library into Steam and all its child processes, which can stop the session from launching.

#### Details

[GameMode](https://github.com/FeralInteractive/gamemode) applies temporary system optimizations (CPU governor, I/O priority, scheduler) while a game runs.
Without the `gamemoded` daemon or the `gamemode` group, `gamemoderun` starts the game without optimizations and shows no error. Check the daemon with `gamemoded -t`.

### Use Gamescope with the client's resolution

#### How to

Set the Steam launch option of the game to:

```
moonshine-gamescope -- %command%
```

`moonshine-gamescope` ships with Moonshine. In a stream, it runs the game in fullscreen Gamescope at the resolution and frame rate of the client. Outside a stream, it runs the game as it is, so the same launch option also works on the desktop.

- Extra Gamescope arguments go before the `--`, for example `moonshine-gamescope --hdr-enabled -- %command%`.
- For an application's `command`, use `["moonshine-gamescope", "--", "/path/to/game"]`.
- If the command is not found, use its full path: `/usr/bin/moonshine-gamescope` for the packages, or `/opt/moonshine/bin/moonshine-gamescope` for the tarball.

To change the Gamescope command, write it out yourself. Moonshine sets `MOONSHINE_CLIENT_WIDTH`, `MOONSHINE_CLIENT_HEIGHT` and `MOONSHINE_CLIENT_FRAMERATE` for the applications it launches. For example, this renders at 1.5 times the client resolution (supersampling):

```
/usr/bin/gamescope -f -W "$MOONSHINE_CLIENT_WIDTH" -H "$MOONSHINE_CLIENT_HEIGHT" -w $((MOONSHINE_CLIENT_WIDTH * 3 / 2)) -h $((MOONSHINE_CLIENT_HEIGHT * 3 / 2)) -r "$MOONSHINE_CLIENT_FRAMERATE" -- %command%
```

#### Details

Gamescope can also fix games that have focus or scaling problems directly in Moonshine's compositor, because it gives them its own window and input handling.
X11 games (including Proton games) show inside Gamescope. Native Wayland games may not.

## Host

### Prevent the host from suspending while streaming

#### How to

The packaged service does this for you: Moonshine keeps the computer awake during each stream.
To turn this off, turn off "Keep the computer awake while streaming" in the control panel, or set `inhibit_sleep = false` at the top of `config.toml`.

If you run Moonshine outside the service (for example with `cargo run`), add your user to the `moonshine` group:

```sh
sudo usermod -aG moonshine $USER
```

#### Details

Moonshine asks logind for a sleep inhibitor when a stream starts, and releases it when the stream ends. This is what `systemd-inhibit` does.
Moonshine runs without a login session, so logind refuses unless polkit allows it. The polkit rule that comes with Moonshine (`50-moonshine-inhibit-sleep.rules`) allows it for processes in the `moonshine` group.
The service unit runs Moonshine with this group (`SupplementaryGroups=moonshine`), so your user does not have to be a member. Polkit gets the groups of the process from the D-Bus daemon (dbus-daemon 1.14 or later, or dbus-broker 23 or later).
The packages create the group and install the rule. For a build from source, see [BUILDING.md](BUILDING.md).
If Moonshine cannot get the inhibitor, it logs a warning, and streaming still works. `moonshine healthcheck` shows the result in its "Sleep inhibit" check. Run from a terminal, this check fails if your user is not in the group, even when the service works.

### Put the host to sleep, restart or shut it down from a client

#### How to

Nightjar shows "Sleep PC", "Hibernate", "Restart" and "Shut down" in the PC's options. They work while no stream runs, for a paired device with the launch permission.
The packaged service allows them by default. To turn them off, turn off "Let devices put the computer to sleep" or "Let devices restart and shut down the computer" in the control panel, or set `allow_sleep = false` or `allow_restart_shutdown = false` at the top of `config.toml`.
Wake the computer again with Wake-on-LAN, which Moonlight and Nightjar send. After a shut down, Wake-on-LAN works only if the network card and the firmware keep it on when the computer is off.

#### Details

Moonshine asks logind to suspend, hibernate, reboot or power off (`Suspend`, `Hibernate`, `Reboot`, `PowerOff`), as `systemctl suspend`, `hibernate`, `reboot` and `poweroff` do. "Hibernate" follows the sleep setting, and logind offers it only when the computer has enough swap for it.
Moonshine runs without a login session, so logind asks for an administrator's password unless polkit allows the action. The polkit rule that comes with Moonshine (`51-moonshine-power.rules`) allows these four actions for processes in the `moonshine` group, as the sleep inhibitor rule does. It allows the plain actions only: logind still refuses while another user is logged in.
Before it hands out the token that a client spends to confirm, Moonshine checks that no stream runs and that no other program blocks the action (logind's inhibitors, for example Steam during a download). The client shows the reason when it cannot.
Hibernate, restart and shut down use Nightjar's native API. Moonshine serves the part of it that Nightjar reads with them: the host's capabilities, its library (the same apps as the app list) and its session.
To check the rule, run `sudo systemd-run --uid=$USER -p SupplementaryGroups=moonshine --pipe --wait busctl call org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager CanPowerOff`. It prints `s "yes"` with the rule and `s "challenge"` without it.
To take the right away from Moonshine, delete `/etc/polkit-1/rules.d/51-moonshine-power.rules` (or `/usr/share/polkit-1/rules.d/51-moonshine-power.rules` from a package). Clients then show that the PC cannot sleep, hibernate, restart or shut down.

### Send files to and from a client

#### How to

1. Set `transfer = true` under `[files]` in `config.toml`.
2. On the Clients page, turn on "Send files to this computer" or "Take files from this computer" for the device.

Nightjar then sends files to the transfer folder and takes them from it. The folder is `Moonshine` in your download folder. To use another folder, set `folder` under `[files]`.

#### Details

`max_file_mib` under `[files]` sets the largest file a device can send (4096 MiB by default).
Moonshine writes an upload to a hidden part file first. It renames the file only when all of it came, and it never replaces a file: a taken name gets a number, for example `photo (2).jpg`.

### Save clips of your game (Stream DVR)

#### How to

1. Add this to `config.toml`:

   ```toml
   [dvr]
   enabled = true
   ring_seconds = 30   # how far back a clip can go
   quota_gb = 20       # the most the clips may take
   ```

2. Start a game from Nightjar.
3. Open the stream menu, and select "Save clip" or "Start recording".

The clips go to `Moonshine` in your video folder, as MP4 files.

#### Details

While the DVR is on, the encoder writes a keyframe every 2 seconds, so the stream uses a little more bitrate.
Set `keyframe_seconds` to a larger value to use less bitrate. Then a clip can start up to that many seconds earlier than you asked for.

If Moonshine stops during a recording (a crash or a power loss), it repairs the recording when it starts again.
The recording then ends up to two seconds before the stop, and Nightjar shows it as recovered.

### Night mode for quiet listening

Nightjar can turn on night mode for its own stream.
Night mode makes quiet sounds (such as speech) louder and loud sounds (such as explosions) quieter.
It changes only the stream of the device that turns it on.
Other devices and the PC are not affected.

### Surround sound on headphones

Nightjar can turn on headphone surround for a stereo stream.
Then you hear the game's 7.1 sound around you, as from eight speakers.

To use it from the first stream, add this to `config.toml`:

```toml
[stream.audio]
headphone_surround = true
```

Without this setting, the switch applies from the device's next stream.

### Share folders with clients

#### How to

1. Add a `[[files.shared_folder]]` entry to `config.toml` for each folder:

   ```toml
   [[files.shared_folder]]
   name = "Music"
   path = "/home/me/Music"
   write = false        # true: devices can also upload into it
   devices = ["Phone"]  # device names or fingerprints; leave it out for every device
   ```

2. On the Clients page, turn on "Take files from this computer" for the device. For a folder with `write = true`, also turn on "Send files to this computer".

Nightjar then shows the folders, and lets the device browse them and move files.

#### Details

A device cannot leave a shared folder: Moonshine refuses `..` and links that point out of the folder.
An upload goes into an existing directory, and never replaces a file: a taken name gets a number.

### Pause the game from a client

#### How to

Set `quick_suspend = true` under `[stream.control]` in `config.toml`. Nightjar then shows "Quick Suspend" for the running game.
The device that plays the game can pause it and resume it. Any paired device with the launch permission can resume it.

#### Details

A paused game keeps its memory but uses no CPU or GPU time. The stream goes on and shows the still picture.
With the sandbox's own user manager, Moonshine freezes the sandbox's cgroup (`cgroup.freeze`). Without it, Moonshine stops each process of the sandbox with `SIGSTOP` and starts it again with `SIGCONT`.
Moonshine refuses a pause while a guest streams. A guest that joins a paused game resumes it. When the session ends, Moonshine resumes the game before it stops it.

### Run commands on the host from a client

#### How to

Name the commands in `config.toml`, under the `[stream.control]` settings:

```toml
[[stream.control.command]]
name = "Lower the volume"
command = ["pactl", "set-sink-volume", "@DEFAULT_SINK@", "-10%"]

[[stream.control.command]]
name = "Lock the screen"
command = ["loginctl", "lock-sessions"]
```

Then, in the control panel, open the device on the Clients page and turn on "Run the PC commands in the settings". Nightjar shows the commands as "PC commands" in its stream menu.

#### Details

Only devices with this permission see and run the commands. New devices do not have it.
Moonshine runs a command without a shell, as the user Moonshine runs as, with Moonshine's environment. To use shell syntax, run `["sh", "-c", "..."]`.
A command runs at most once a second. Moonshine logs when a command starts, and how it ends.
Changes to the commands apply to the next stream.
Moonlight clients do not show the commands.

### Run a desktop environment for a full remote desktop

#### How to

Add the desktop environment as an application. For example, for COSMIC:

```toml
[[application]]
title = "COSMIC Desktop"
command = ["/usr/bin/start-cosmic"]
env = { COSMIC_BACKEND = "winit" }
```

Other compositors work the same way, for example `["/usr/bin/sway"]`.

#### Details

- Leave `steam_integration` off. With it on, only Steam windows get focus and keyboard input.
- Run the nested compositor as a Wayland client, not as an X11 client. Moonshine gives a Wayland window the resolution of the stream, but it keeps an X11 window at the size the window asks for. The X11 backend of COSMIC asks for 1280x800, so the desktop stays at that size. `COSMIC_BACKEND = "winit"` makes COSMIC use its Wayland backend.
- Screen sharing and screen recording go through the session's own PipeWire, not through your desktop's.
- Tasks that need an administrator do not work, such as `sudo` or a system-wide Flatpak installation: the sandbox does not allow programs to get more rights, and there is no password prompt. Do them outside the stream, for example over SSH. Flatpak installations with `--user` do not need this.
- Flatpak applications cannot use the document portal, which gives them files outside their own folders. Give an application the folder instead, for example `flatpak override --user --filesystem=~/Documents <application>`.
- KDE Plasma ignores the scale in its own display settings when it is nested. Set the scale in Nightjar instead (**PC display scaling**), before the desktop starts.
- KDE Plasma's settings show no mouse or touchpad: the client sends the input, so change the speed there.

### Limit the stream of one application

#### How to

Add `stream_limits` to the application:

```toml
[[application]]
title = "Desktop"
command = ["/usr/bin/startplasma-wayland"]

[application.stream_limits]
max_fps = 60             # the highest frame rate
max_bitrate_kbps = 20000 # the highest video bitrate
hdr = false              # always SDR
```

Each limit is optional.

#### Details

Moonshine applies the limits to each client, whatever the client asks for.
Nightjar shows them under the game as "Overridden on PC for this game".

## Troubleshooting and tools

### Debug a failing application

#### How to

Send the output of the application to the systemd journal. By default, Moonshine discards it:

```toml
[[application]]
title = "Steam"
command = ["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"]
steam_integration = true
stdout = "journal"
stderr = "journal"
```

Then read the application's lines: they have the application's title as their identifier. Add `-f` to follow them while you launch again:

```sh
journalctl -t Steam -e
```

#### Details

`stdout` and `stderr` are also available on `[[application_scanner]]` tables.
They accept these values: `null` (the default), `journal`, `inherit` (Moonshine's own output), `file:/path/to/log.txt`, `append:/path/to/log.txt` and `truncate:/path/to/log.txt`. Without systemd's journal, `journal` is Moonshine's own output.

### Watch per-frame timings from another program

#### How to

Turn on the statistics socket in your configuration and restart Moonshine:

```toml
[stats]
socket = "$XDG_RUNTIME_DIR/moonshine/stats.sock"
```

Then read it, for example with `socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/moonshine/stats.sock`.

#### Details

The socket sends one JSON object per line: `stream_started`, then one `frame` for each encoded frame with the time of each pipeline stage in microseconds, then `stream_stopped`.
Only the user that runs Moonshine can open the socket. [`src/stats_socket.rs`](src/stats_socket.rs) describes the format.

### The browser stream stops in Firefox

Use Firefox 155 or later, or a browser such as Chromium.
Older versions, such as Firefox 153 ESR, lose packets when a large frame arrives. The stream can then stop at 0 fps.

### Open the control panel through a reverse proxy

#### How to

Add the name of the proxy to `allowed_hosts`, and add the address of the proxy to `allowed_networks`:

```toml
[ui]
allowed_networks = ["127.0.0.1/32", "::1/128", "192.168.1.10/32"]
allowed_hosts = ["moonshine.example.com"]
```

#### Details

The control panel only answers to an IP address, `localhost` or the name of this computer. `allowed_hosts` adds more names.

The control panel then sees the address of the proxy, not the address of the browser. So anyone who can reach the proxy can open the control panel. Put authentication on the proxy, or only make it reachable from networks you trust.

A reverse proxy forwards the page, but not the browser stream (UDP). The browser connects to this computer directly for the stream, at the address that the proxy connected to. If the browser must use another address or name, set it in `stream_host`:

```toml
[ui]
stream_host = "gaming-pc.example.com"
```

The browser must reach UDP port 47990 at that address.

### Close a game from another device

Nightjar can close a game that another device plays.
The device needs the permission "Control this computer".

1. Open the control panel.
2. Open the device's permissions.
3. Turn on "Control this computer: close any game, approve devices".

Then Nightjar shows "Quit game" for a game that another device plays.
This permission also lets the device approve new devices.

### Pair a client from the command line

#### How to

When Moonlight shows a PIN, send it to Moonshine:

```sh
curl -X POST "http://localhost:47989/submit-pin" -d "pin=<PIN>"
```

#### Details

The PIN goes to the pairing request that waits for one. If no request waits, Moonshine answers 404. If several requests wait, it answers 409: then add the `uniqueid=<id>` of one of them (the pairing page and the log show it).

This does the same as the Clients page of the control panel or the page at http://localhost:47989/pin . It is useful on a host without a browser, for example over SSH.
