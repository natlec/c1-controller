#!/bin/sh
# Installs the udev rule for the Opal C1 and applies it to a camera that is
# already plugged in. Asks for sudo if not run as root.
set -eu

rule=70-opal-c1.rules
source=$(dirname "$0")/$rule
target=/etc/udev/rules.d/$rule

if [ "$(id -u)" -ne 0 ]; then
    exec sudo sh "$0" "$@"
fi

install -D -m 644 "$source" "$target"
udevadm control --reload
udevadm trigger --subsystem-match=usb --attr-match=idVendor=03e7
echo "Installed $target."
echo "If Controller still cannot unlock the camera, unplug it and plug it back in."
