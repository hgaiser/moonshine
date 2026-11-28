#!/bin/sh
# Post-remove script for nfpm-generated packages (.deb/.rpm/.pkg.tar.zst).

# The udev rule was removed with the package; reload so it stops applying.
udevadm control --reload || true

# Unload the AppArmor profile when the package and its profile are gone.
if [ ! -f /etc/apparmor.d/moonshine ] && [ -w /sys/kernel/security/apparmor/.remove ]; then
	printf moonshine > /sys/kernel/security/apparmor/.remove 2>/dev/null || true
fi
