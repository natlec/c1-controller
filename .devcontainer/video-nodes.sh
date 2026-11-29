#!/bin/sh
# Creates /dev/video2 to /dev/video15 in the container.
#
# The container is started with the camera's two video nodes, video0 and
# video1. If another program on the host still has those open when the
# camera re-enumerates, the kernel gives the camera higher numbers, which
# would otherwise have no node here. Access is granted by the cgroup rule in
# devcontainer.json.
set -eu
for n in 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
    [ -e "/dev/video$n" ] || mknod -m 660 "/dev/video$n" c 81 "$n"
done
