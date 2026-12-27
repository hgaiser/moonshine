# Applications and scanners

The applications that clients see come from two places: the applications you add yourself, and the scanners that find installed games and applications.
Add them on the Applications page of the control panel, or in `config.toml`.
See the [README](README.md#configuration) for the rest of the configuration.

- [Applications](#applications)
- [Scanners](#scanners)
  - [Steam](#steam)
  - [Desktop entries](#desktop-entries)
  - [Lutris](#lutris)
  - [Heroic](#heroic)
  - [Epic Games Launcher](#epic-games-launcher)
  - [Bottles](#bottles)
  - [Faugus](#faugus)
  - [Profiles](#profiles)

Commands are resolved against Moonshine's own `PATH`.
Under the packaged systemd service, this is systemd's default `PATH`, not the `PATH` of your login shell.
A bare command name works for packages that install into `/usr/bin`.
For an AppImage or anything under `~/.local/bin`, use an absolute path.

## Applications

Each application runs in its own isolated streaming session. Add one `[[application]]` table per application:

```toml
[[application]]
title = "Steam"
command = ["/usr/bin/steam", "-steamos3", "steam://open/bigpicture"]
boxart = "/path/to/steam.png"
steam_integration = true
pre_command = [
    ["/usr/bin/systemctl", "stop", "conflicting.service"],
]
post_command = [
    ["/usr/bin/systemctl", "start", "conflicting.service"],
]
```

- `title`: The name shown in Moonlight.
- `command`: The command to run. The first entry is the executable, the rest are arguments.
- `boxart` (optional): Path to a cover image.
- `working_directory` (optional): The directory to start the application (and its `pre_command` and `post_command`) in. `~` and environment variables are expanded. The directory must exist. Defaults to your home directory.
- `steam_integration` (optional): Turn it on for Steam Big Picture, so its overlay and focus work. Leave it off for everything else. Off by default.
- `compositor_scale` (optional): Turn it on for a nested KDE Plasma desktop, so that Nightjar's **PC display scaling** scales the whole desktop. Leave it off for everything else. Off by default.
- `pre_command` (optional): Commands to run before the application starts. They run in order, outside the sandbox, and the session waits until they finish (at most 90 seconds each). If one fails, the application does not start.
- `post_command` (optional): Commands to run after the application stops. They run in order, outside the sandbox (at most 90 seconds each). The session does not wait for them.
- `profile` (optional): Run the application with a home folder of its own, `~/.local/share/moonshine/profiles/<profile>`. For example, Steam in the stream can then use another account than Steam on the desktop.
- `host_gamepads` (optional): Also give the application the controllers that are connected to this computer, not only the stream's gamepads. Off by default.
- `stdout`, `stderr` (optional): Where the application's output goes: `null` (the default), `journal`, `inherit` (Moonshine's own output), `file:<path>`, `append:<path>` or `truncate:<path>`.

See [TIPS.md](TIPS.md) for practical recipes with these fields.

## Scanners

Scanners find installed applications, so you don't have to add them one by one.
Add one `[[application_scanner]]` table per scanner. Each scanned application gets the scanner's `command`, with the fields of the application filled in.

### Steam

Finds all installed Steam games, and the non-Steam games that you added to Steam. The default configuration includes this scanner.

```toml
[[application_scanner]]
type = "steam"
library = "$HOME/.local/share/Steam"
command = ["/usr/bin/steam", "-steamos3", "-bigpicture", "steam://rungameid/{game_id}"]
```

- The box art of a non-Steam game is the artwork that you set in Steam, when available. Set `include_shortcuts = false` to leave these games out.
- Keep `steam://rungameid/{game_id}` in `command`: the id of a non-Steam game is made for it.
- Set [`profile`](#profiles) to read the Steam of a profile.

### Desktop entries

Finds applications from `.desktop` files:

```toml
[[application_scanner]]
type = "desktop"
directories = [
  "$HOME/.local/share/applications",
  "/usr/share/applications",
]
include_terminal = false
resolve_icons = true
```

### Lutris

Finds all installed Lutris games:

```toml
[[application_scanner]]
type = "lutris"
command = ["/usr/bin/lutris", "lutris:rungame/{slug}"]
```

- `{slug}` is the Lutris slug of the game.
- Box art comes from the `coverart/` directory of Lutris, when available.
- The default database is `~/.local/share/lutris/pga.db`. Set `pga_db` to use a different one.

### Heroic

Finds all installed [Heroic Games Launcher](https://github.com/Heroic-Games-Launcher/HeroicGamesLauncher) games (Epic, GOG, Amazon and manually added games):

```toml
[[application_scanner]]
type = "heroic"
command = ["heroic", "--no-gui", "heroic://launch?appName={app_name}&runner={runner}"]
```

If you installed Heroic from Flathub, launch it through Flatpak:

```toml
[[application_scanner]]
type = "heroic"
command = [
  "dbus-run-session", "--",
  "flatpak", "run", "com.heroicgameslauncher.hgl",
  "--no-gui", "heroic://launch?appName={app_name}&runner={runner}",
]
```

The `dbus-run-session` prefix keeps the game inside Moonshine's compositor, not on your desktop.
See [TIPS.md](TIPS.md#run-flatpak-steam-inside-moonshines-compositor) for why Flatpak needs it.

- `{app_name}` is the internal game id of Heroic.
- `{runner}` is the store of the game: `legendary` (Epic), `gog` (GOG), `nile` (Amazon) or `sideload` (manually added).
- Box art comes from the `images-cache/` directory of Heroic, for art that Heroic has already downloaded.
- The default configuration directory is `~/.config/heroic`. If only the Flatpak is installed, it is `~/.var/app/com.heroicgameslauncher.hgl/config/heroic`. Set `config_dir` to use a different one.

### Epic Games Launcher

Finds the games installed by the Linux [Epic Games Launcher](https://store.epicgames.com/) (EGL v2):

```toml
[[application_scanner]]
type = "epic"
command = ["epic-games-launcher", "com.epicgames.launcher://apps/{app_id}?action=launch&silent=true"]
```

- `{app_id}` is the game's namespace, item id and app name, URL-encoded and joined with `%3A`, ready for the launcher's deep link.
- The other fields are `{namespace}`, `{item_id}`, `{artifact_id}`, `{app_name}`, `{name}` and `{install_dir}`. The app name comes from the catalog; it is not the artifact id.
- The deep link starts the game through the launcher, so it handles login, updates and cloud saves. `silent=true` keeps the launcher window from showing over the game.
- Box art comes from the launcher's image cache, for art it has already downloaded.
- Games installed as add-ons (DLC) and Fab content are skipped: the launcher starts add-ons through their base game.
- The default data directory is `~/.local/share/com.epicgames.eglv2`. Set `data_dir` to use a different one.
- The default cache directory, with the image cache, is `~/.cache/com.epicgames.eglv2`. Set `cache_dir` to use a different one.
- A game that the launcher's catalog cache does not know yet gets a deep link with its artifact id, which may not start it, and the scan logs a warning. The next scan after the launcher refreshes its catalog corrects the link.
- This reads the data of the Linux launcher (EGL v2). The older Windows launcher under Wine keeps its installations elsewhere and is not scanned.
- The Linux launcher is distributed as an AppImage. If you use that instead of a package, set `command` to the absolute path of the AppImage.

### Bottles

Finds the games and applications in the Library tab of [Bottles](https://github.com/bottlesdevs/Bottles):

```toml
[[application_scanner]]
type = "bottles"
command = ["bottles-cli", "run", "-b", "{bottle}", "--program-id", "{program_id}"]
umu_command = ["bottles-cli", "umu", "run", "--game", "{umu_game}"]
```

Only the entries that you added to the Bottles Library ("Add to Library" on a program) are shown, not every program that Bottles finds.
UMU entries show when Bottles reports them as ready.
Steam shortcuts in the Library are skipped.
`umu_command` is optional. Without it, UMU entries are skipped.

> [!NOTE]
> Bottles starts executables outside the bottle (for example on a separate game drive) through `wine start`, which exits immediately. Moonshine then ends the session shortly after launch. Games installed inside the bottle prefix are not affected.

- `{bottle}` is the name of the bottle, `{program_id}` the internal id of the program, `{name}` the display name of the entry, and `{umu_game}` the id of a game that the Bottles UMU integration manages.
- A bare `bottles-cli` only works for a native Bottles. For Flatpak Bottles, see [TIPS.md](TIPS.md#run-flatpak-bottles-inside-moonshines-compositor).
- Box art comes from the Bottles grid images, when available. Otherwise the icon of the program is used.
- The default data directory is the first of `~/.local/share/bottles` and `~/.var/app/com.usebottles.bottles/data/bottles` that contains a `library.yml`. So old data from an uninstalled native Bottles does not hide the Flatpak install. Set `data_dir` to use a different one.

### Faugus

Finds the games in your [Faugus Launcher](https://github.com/Faugus/faugus-launcher) library:

```toml
[[application_scanner]]
type = "faugus"
command = ["faugus-launcher", "--game", "{game_id}"]
```

If you installed Faugus from Flathub, launch it through Flatpak, with the same `dbus-run-session` prefix as for Heroic:

```toml
[[application_scanner]]
type = "faugus"
command = [
  "dbus-run-session", "--",
  "flatpak", "run", "--command=/app/bin/faugus-launcher", "io.github.Faugus.faugus-launcher",
  "--game", "{game_id}",
]
```

- `{game_id}` is the Faugus id of the game.
- Each game starts in the folder of its executable (its `working_directory`), as it does from the Faugus window. `faugus-launcher --game` alone keeps the directory of the caller, and some games quit immediately when they start in a different directory.
- Hidden games are skipped, unless you set `include_hidden = true`.
- Games that use the Faugus Steam runner are skipped. That runner gives the game to Steam and exits shortly after. The Steam scanner launches those games.
- Box art comes from the cover of the game in Faugus, when available. Otherwise the banner is used, and then the icon.
- The default data directory is the first that contains a `games.json` of: `~/.local/share/faugus-launcher`, `~/.var/app/io.github.Faugus.faugus-launcher/data/faugus-launcher`, `~/.config/faugus-launcher` and `~/.var/app/io.github.Faugus.faugus-launcher/config/faugus-launcher`. Older Faugus releases kept their library in the `config` directories. Set `data_dir` to use a different one.

### Profiles

Every scanner has an optional `profile`: the name of a [profile](TIPS.md#use-another-steam-account-in-the-stream).
The scanner then reads the launcher's data in the profile's home folder, and the applications that it finds start with that profile.

```toml
[[application_scanner]]
type = "heroic"
command = ["heroic", "--no-gui", "heroic://launch?appName={app_name}&runner={runner}"]
profile = "alice"
```

- A path in your home folder (with `~`, `$HOME`, or written out) then means the same path in the profile's home folder. Other paths do not change.
- Start the launcher once with the same profile (an `[[application]]` with that `profile`), and install games there. A new profile is empty.
- The default paths come from your own home folder. If the profile uses another installation of the launcher (for example the Flatpak), set the path.
