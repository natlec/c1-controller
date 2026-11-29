#!/bin/sh
# Creates /dev/video0 to /dev/video15 in the container.
#
# The camera's video device changes number: it normally takes video0 and
# video1, but if a program on the host still has those open when the camera
# re-enumerates, the kernel gives it higher ones. A node made here works
# whenever the kernel has a device with that number. Access is granted by
# the cgroup rule in devcontainer.json.
set -eu
for n in 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
    [ -e "/dev/video$n" ] || mknod -m 660 "/dev/video$n" c 81 "$n"
done
