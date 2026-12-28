#!/bin/sh
# Post-install script for nfpm-generated packages (.deb/.rpm/.pkg.tar.zst).
# Runs as root at package install time.

# Load the kernel modules now so no reboot is required
# (dist/moonshine-modules.conf takes care of subsequent boots). Load them before the udev
# trigger, so that the rules also apply to their device nodes.
modprobe uinput || true
modprobe uhid || true
modprobe cuse || true
modprobe vhci-hcd || true

# The 'moonshine' group used by the suspend-inhibit polkit rule
# (dist/50-moonshine-inhibit-sleep.rules) is defined by the shipped sysusers.d
# drop-in (dist/moonshine-sysusers.conf -> /usr/lib/sysusers.d/moonshine.conf).
# Running systemd-sysusers applies that drop-in so the group exists immediately
# instead of only after the next boot.
systemd-sysusers 2>/dev/null || true

# Reload udev rules and apply them to already-present devices.
udevadm control --reload || true
udevadm trigger || true

# Load the AppArmor profile (.deb only), which lets the sandbox use user namespaces on Ubuntu.
if [ -f /etc/apparmor.d/moonshine ] && [ -d /sys/kernel/security/apparmor ] && command -v apparmor_parser >/dev/null; then
	apparmor_parser -r -W /etc/apparmor.d/moonshine || true
fi

echo "moonshine: enable for your user with:"
echo "  sudo loginctl enable-linger <user>   # optional, for headless use"
echo "  sudo systemctl enable --now moonshine@<user>"
