#!/bin/sh
# Installs the DepthAI firmware for the Opal C1 where the application looks
# for it. Downloads Luxonis's archive (8 MB) unless the file is already present
# with the expected SHA-512, and keeps the download only if it matches.
set -eu

commit=26f3d76548489ac14bc1c8ea9ef5ffc842e8adf7
name="depthai-device-openvino-2021.4-$commit.cmd"
sha512=11698fcf0692e7b34cb85c2c17e8412e6f59c2252ce92ffef880fe32f1585b32ab27656edba338628355672d795c0f5921e6eb933240dd7ae3505cd46a5a28cc
url="https://artifacts.luxonis.com/artifactory/luxonis-myriad-snapshot-local/depthai-device-side/$commit/depthai-device-fwp-$commit.tar.xz"
directory="${XDG_DATA_HOME:-$HOME/.local/share}/c1-controller"

matches() {
    echo "$sha512  $1" | sha512sum --check --status -
}

if [ -f "$directory/$name" ] && matches "$directory/$name"; then
    echo "Firmware already in $directory"
    exit 0
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
echo "Downloading the Opal C1 firmware from Luxonis..."
curl -fsSL --max-time 300 -o "$work/archive.tar.xz" "$url"
tar -xJOf "$work/archive.tar.xz" "$name" > "$work/$name"
if ! matches "$work/$name"; then
    echo "The download is not the firmware this app was written against; not keeping it." >&2
    exit 1
fi
mkdir -p "$directory"
cp "$work/$name" "$directory/$name.part"
mv -f "$directory/$name.part" "$directory/$name"
echo "Firmware saved in $directory"
