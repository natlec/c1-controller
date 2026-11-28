# C1 Controller

A small libadwaita control panel for the first-generation Opal C1 webcam on
Linux. Written in Rust, packaged as a Flatpak.

It talks to the camera through the kernel's standard webcam interface (V4L2),
and works with any other UVC webcam too. For focus and white balance, which
the C1's factory firmware keeps locked, it can load the DepthAI firmware into
the camera's memory, as Opal's own application did. Nothing is written to the
camera's flash: switching the option off, closing the app or unplugging the
camera brings the factory behaviour back.

## Features

The app shows the controls a camera reports and can actually change;
read-only ones and ones the camera will not answer for are left out. For an
Opal C1 it also unlocks focus and white balance as soon as it opens the
camera. The **Unlock Focus and White Balance** switch turns that off and on.

| Area | Factory mode | Unlocked |
|---|---|---|
| Brightness, contrast, saturation, hue, sharpness, anti-flicker, backlight compensation | Listed | Adjustable |
| Exposure mode; exposure time and gain in manual mode | Not offered | Adjustable |
| Autofocus on/off, manual focus | Not offered | Adjustable |
| White balance, automatic or manual | Not offered | Adjustable |
| Output size | Chosen by each app, 720p to 4K | One size for every app: 720p, 1080p (the default), 1440p or 4K, all at 30 fps |
| Preview | Frames above 1080p are shown at half size | The same |

Unlocking takes about three seconds, during which the camera restarts and
other apps lose its picture. Locking again takes about seventeen.

Closing the window keeps the app running in the background, with the camera
as you set it. Opening the app again brings the window back. **Quit** in the
menu (Ctrl+Q), or stopping it with Ctrl+C, hands the camera back to its
factory mode. If the app is killed instead, the camera is left running the
unlocked firmware; the next start takes it over and puts things right.

On desktops with a status area the app also shows an icon there, which
shows and hides the window and offers Quit. GNOME Shell has no status area
of its own: the icon appears only with an extension such as
[AppIndicator and KStatusNotifierItem Support](https://extensions.gnome.org/extension/615/appindicator-support/).
On GNOME the Flatpak is also listed under Background Apps in Quick Settings
while its window is closed. The close button there kills the app without
warning, so prefer Quit.
Changing **Output Resolution** restarts the firmware, which takes about
four seconds. Focus, white balance and output size choices are saved in
`~/.config/c1-controller/settings`.

The first time it is unlocked, the app asks before downloading the firmware
from Luxonis, its maker (8 MB from `artifacts.luxonis.com`). The archive and
the firmware inside it are each checked against a SHA-256 fixed in the app,
and nothing is kept unless both match. The firmware is then saved in
`~/.local/share/c1-controller/` (inside `~/.var/app/io.github.natlec.c1-controller/data/`
for the Flatpak), and later unlocks need no network.

## Build & Install Flatpak

On the Fedora host:

```sh
sudo dnf install flatpak-builder
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
flatpak-builder --user --install --force-clean --install-deps-from=flathub \
    build-dir io.github.natlec.c1-controller.yml
flatpak run io.github.natlec.c1-controller
```

The first build downloads the GNOME 51 SDK and the Rust extension. Cargo then
fetches the crates pinned in `Cargo.lock`, which is why the manifest allows
network access during the build.

## Development

Open the folder in any devcontainer-aware tool. The container is Fedora 45 with Rust, GTK 4 and libadwaita
headers.

```sh
# Compile
cargo build

# Tests
cargo test

# Linting
cargo clippy
```

The container is given the host's Wayland socket, the camera's video nodes
and raw USB access, so `cargo run` opens the app on the desktop. The camera
must be plugged in when the container starts. The firmware file is fetched
into a volume when the container is created
(`.devcontainer/fetch-firmware.sh`), so the tests never wait for the
download prompt. Saved settings are kept in a volume too.

Tests that need a camera are marked `#[ignore]`. They restart the camera and
leave it in its factory mode. Run them one at a time, by name: they share
the one camera.

```sh
cargo test -- --ignored --nocapture through_the_window
```

Two of them are tools as much as tests:

- `soak` loads the firmware and streams video over and over (set
  `C1_SOAK_ROUNDS`), to catch failures that only happen once in many runs.
- `mend_the_camera` repairs a camera whose factory mode keeps restarting,
  which a firmware restart at the wrong moment can cause.

To see what the app is doing to the camera step by step, run it with
`C1_CONTROLLER_TRACE=1`. Failures are also printed to the terminal, or the
journal for the Flatpak.

To look at the UI without a camera, start it with `C1_CONTROL_DEMO=1`. The
demo camera mimics a stock Opal C1.

## Permissions

The Flatpak has display access and `--device=all`, which it needs to open
`/dev/video*` and, for unlocking, the camera's node under `/dev/bus/usb`. It
has network access, which it uses only for the firmware download described
above, and no home directory access. On the session bus it may talk to
`org.kde.StatusNotifierWatcher`, to offer its status icon, and nothing else
beyond what every Flatpak gets.

Outside the devcontainer, unlocking also needs permission to open the
camera's USB node, which a udev rule on the host grants:

```
SUBSYSTEM=="usb", ENV{DEVTYPE}=="usb_device", ATTR{idVendor}=="03e7", ATTR{idProduct}=="f63b|f63c|f63d|2485", TAG+="uaccess"
```

## Source Layout

| File | Purpose |
|---|---|
| `src/v4l2.rs` | Kernel webcam interface. Its `unsafe` code is all here; each ioctl is tied to its struct type, and tests check the layouts against the kernel headers. |
| `src/camera.rs` | The `Camera` trait and the `Control` type the UI is built from. |
| `src/camera/uvc.rs` | Standard webcam controls. |
| `src/camera/c1.rs` | The Opal C1: webcam controls plus the unlock switch, with a worker thread for the camera's private USB channel. |
| `src/camera/opal.rs` | The C1's boot stages, firmware loading and the running session. |
| `src/camera/xlink.rs` | XLink, the link protocol the firmware and bootloader speak. |
| `src/camera/depthai.rs`, `pipeline.rs`, `rpc.rs`, `nop.rs`, `control.rs` | What is sent over the link: boot image, pipeline, calls and control messages, each checked against reference bytes. |
| `src/usbfs.rs` | Raw USB through the kernel's usbfs, with the rest of the `unsafe` code. |
| `src/firmware.rs`, `src/settings.rs` | Downloading and checking the pinned firmware; saved focus and white balance. |
| `src/camera/demo.rs` | Pretend camera for UI work. |
| `src/preview.rs`, `src/convert.rs` | Capture thread and NV12/YUYV to RGB conversion. |
| `src/window.rs` | The window. It knows only the `Camera` trait. |
| `src/tray.rs` | The status icon. |

## Backend

The window builds one row per `Control` returned by a `Camera` and calls
`Camera::set` when a row changes. Another way of talking to a camera fits in
as:

1. a new module under `src/camera/` implementing `Camera`;
2. a new `Source` variant in `src/camera.rs`, listed by `discover()` and
   created by `open()`.

Slow work belongs on the backend's own thread, with `Camera::poll` telling
the window when to look again; `src/camera/c1.rs` is the example.

The C1's protocol follows [c1-tune](https://github.com/ryankirkman/c1-tune-omarchy)
by Ryan Kirkman (MIT licence), whose reference bytes the tests use.
