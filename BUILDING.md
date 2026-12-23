# Building from source

These commands are for Arch Linux. Other distributions have the same packages under similar names.

```sh
# Build dependencies
sudo pacman -S clang cmake jq rust

# Runtime dependencies
sudo pacman -S gcc-libs glibc libxkbcommon mesa opus wayland xorg-xwayland bubblewrap pipewire wireplumber
```

Build:

```sh
cargo build --release --workspace
```

Set up the environment:

```sh
# Install the uinput, uhid, cuse and vhci-hcd kernel modules
sudo install -Dm644 dist/moonshine-modules.conf /usr/lib/modules-load.d/moonshine.conf
sudo modprobe -a uinput uhid cuse vhci-hcd

# The moonshine group: it gets the stream's gamepads and /dev/cuse, it may keep
# the computer awake while streaming, and it may suspend, restart or shut it down
# for a paired device
# (run Moonshine with this group, or add your user to it)
sudo groupadd --system moonshine
sudo install -Dm644 dist/50-moonshine-inhibit-sleep.rules /etc/polkit-1/rules.d/50-moonshine-inhibit-sleep.rules
sudo install -Dm644 dist/51-moonshine-power.rules /etc/polkit-1/rules.d/51-moonshine-power.rules

# Install udev rules for input device access and Moonshine's uinput proxy, and the
# rule that keeps the stream's gamepads away from the desktop's user (see TIPS.md).
# A copy in /etc overrides a package's copy in /usr/lib: remove it if you install a
# package later.
sudo install -Dm644 dist/60-moonshine.rules /etc/udev/rules.d/60-moonshine.rules
sudo install -Dm644 dist/72-moonshine-isolation.rules /etc/udev/rules.d/72-moonshine-isolation.rules
sudo udevadm control --reload-rules
sudo udevadm trigger

# Ubuntu only: allow the sandbox to use user namespaces (see TIPS.md)
sed "s|/usr/bin/moonshine|$PWD/target/release/moonshine|" dist/moonshine.apparmor | sudo tee /etc/apparmor.d/moonshine >/dev/null
sudo apparmor_parser -r /etc/apparmor.d/moonshine

# Install ferriscope's Vulkan WSI layer for game rendering
dist/install-wsi.sh   # builds as you, asks for sudo only to install
```

Run:

```sh
cargo run --release -- /path/to/config.toml
```

See the [README](README.md#enable-the-service) to run it as a service, and [TIPS.md](TIPS.md) for the details of the sandbox and the udev rules.
