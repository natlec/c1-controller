# C1 Controller

A small libadwaita control panel for the first-generation Opal C1 webcam on
Linux. Written in Rust, packaged as a Flatpak.

It talks to the camera through the kernel's standard webcam interface (V4L2),
so the camera's stock firmware is left untouched. It also works with any other
UVC webcam.

## Features

The app shows whatever controls the camera reports. On an Opal C1 with stock the
firmware that is expected to be:

| Area | Status |
|---|---|
| Exposure mode, exposure time, gain, anti-flicker | Adjustable |
| Brightness, contrast, saturation, hue, sharpness | Adjustable |
| Preview at 720p, 1080p, 1440p or 4K | Works; frames above 1080p are shown at half size |
| Autofocus on/off, manual focus | Shown but locked by the firmware |
| White balance | Shown but locked by the firmware |

The original Opal Composer application would set focus and white balance by
loading firmware into the camera over a private USB channel. That is planned
as a second backend (see [Adding a backend](#adding-a-backend)).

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

The container has no display or camera, so run the app on the host: either
through the Flatpak above, or directly with
`sudo dnf install cargo gtk4-devel libadwaita-devel && cargo run --release`.

To look at the UI without a camera, start it with `C1_CONTROL_DEMO=1`. The
demo camera mimics a stock Opal C1.

## Permissions

The Flatpak has display access and `--device=all`, which it needs to open
`/dev/video*`. It has no network, no home directory access and no D-Bus
services.

## Source Layout

| File | Purpose |
|---|---|
| `src/v4l2.rs` | Kernel interface. All `unsafe` code is here; each ioctl is tied to its struct type, and tests check the layouts against the kernel headers. |
| `src/camera.rs` | The `Camera` trait and the `Control` type the UI is built from. |
| `src/camera/uvc.rs` | Standard webcam controls. |
| `src/camera/demo.rs` | Pretend camera for UI work. |
| `src/preview.rs`, `src/convert.rs` | Capture thread and NV12/YUYV to RGB conversion. |
| `src/window.rs` | The window. It knows only the `Camera` trait. |

## Adding a Backend

The window builds one row per `Control` returned by a `Camera` and calls
`Camera::set` when a row changes. A firmware-loading engine for the C1 (a Rust
port of [c1-tune](https://github.com/ryankirkman/c1-tune-omarchy), for
example) fits in as:

1. a new module `src/camera/xlink.rs` implementing `Camera`, returning
   controls such as focus and white balance in the existing groups;
2. a new `Source` variant in `src/camera.rs`, listed by `discover()` and
   created by `open()`.

That engine still presents the camera as a normal webcam, so
`video_device()` returns its `/dev/video*` node and the preview is unchanged.
Slow work such as the firmware upload belongs on the backend's own thread;
see the note on the `Camera` trait.
