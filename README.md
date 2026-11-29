# C1 Controller

A GTK 4 / libadwaita control panel for the first-generation Opal C1 webcam on
Linux, written in Rust and packaged as a Flatpak.

The C1's factory firmware is a UVC webcam with focus and white balance
locked. C1 Controller loads Luxonis's DepthAI firmware into the camera's RAM,
which is what Opal's own software did, and then exposes focus, white balance
and output size. Nothing is written to the camera's flash. Locking the
camera, quitting the application or power-cycling the camera returns it to
factory behaviour.

Any other UVC webcam is supported through its standard V4L2 controls.

Not affiliated with Opal Camera or Luxonis.

## Controls

For an Opal C1 the application unlocks the camera as soon as it opens it.
The **Unlock Focus and White Balance** switch locks and unlocks it.

| | Factory mode | Unlocked |
|---|---|---|
| Brightness, contrast, saturation, hue, sharpness, anti-flicker, backlight compensation | Listed | Yes |
| Exposure mode; exposure time and gain in manual mode | No | Yes |
| Autofocus, manual focus | No | Yes |
| White balance, automatic or manual | No | Yes |
| Output size | Chosen by each application, 720p to 4K | One size for all applications: 720p, 1080p (default), 1440p or 4K |

Read-only controls, and controls the camera fails to read, are not listed.
In factory mode the camera reports 0 for every control, so those controls
may not work there. Hue, saturation, anti-flicker and backlight compensation
are accepted while unlocked but their effect has not been measured.

Timings and limits:

- Unlocking takes about 3 seconds. The camera re-enumerates on USB, so other
  applications lose its video during that time.
- Locking takes about 17 seconds, most of which is the camera's bootloader
  waiting before it starts the factory firmware.
- Changing **Output Resolution** reloads the firmware, which takes about 4
  seconds.
- Output is 30 fps at every size. The only sensor mode that could go faster
  crashes this firmware on the IMX582 revision of the camera.
- Focus, white balance and output size are saved in
  `~/.config/c1-controller/settings`.
- The preview takes its video from PipeWire, so it can run while another
  PipeWire application uses the camera. It needs PipeWire and its session
  manager running.

## Running in the background

Closing the window hides it and leaves the application running, with the
camera unlocked. Launching the application again shows the window. **Quit**
(Ctrl+Q) in the menu hands the camera back to its factory firmware and exits.
SIGINT and SIGTERM do the same.

On desktops with a StatusNotifierItem host the application shows a status
icon that toggles the window and offers Quit. GNOME Shell needs an extension
for this, such as
[AppIndicator and KStatusNotifierItem Support](https://extensions.gnome.org/extension/615/appindicator-support/).

On GNOME the Flatpak is listed under Background Apps in Quick Settings while
its window is hidden. The close button there sends SIGKILL, so the camera is
not handed back. Use Quit instead. If the application is killed, the next
start takes over the running firmware.

## Firmware

The application uses one specific DepthAI build, identified by SHA-256. The
first time the camera is unlocked it asks before downloading the firmware
archive from Luxonis (8 MB, from `artifacts.luxonis.com`). The archive and
the firmware inside it are both checked against hashes compiled into the
application, and nothing is saved unless both match.

The firmware is stored in `~/.local/share/c1-controller/`, or
`~/.var/app/io.github.natlec.c1-controller/data/c1-controller/` for the
Flatpak. Later unlocks do not use the network.

## Install

Build and install the Flatpak on the host:

```sh
sudo dnf install flatpak-builder
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
flatpak-builder --user --install --force-clean --install-deps-from=flathub \
    build-dir io.github.natlec.c1-controller.yml
flatpak run io.github.natlec.c1-controller
```

The first build downloads the GNOME 51 SDK and the Rust SDK extension. Cargo
then fetches the crates pinned in `Cargo.lock`, which is why the manifest
gives the build network access. The application links to the runtime's
libusb and GStreamer, and uses the runtime's PipeWire and GTK 4 GStreamer
plugins for the preview.

Unlocking needs write access to the camera's USB device node. Install this
udev rule on the host, then replug the camera:

```sh
sudo tee /etc/udev/rules.d/70-opal-c1.rules <<'EOF'
SUBSYSTEM=="usb", ENV{DEVTYPE}=="usb_device", ATTR{idVendor}=="03e7", ATTR{idProduct}=="f63b|f63c|f63d|2485", TAG+="uaccess"
EOF
sudo udevadm control --reload
```

### Flatpak permissions

| Permission | Used for |
|---|---|
| `--device=all` | `/dev/video*`, and the camera's node under `/dev/bus/usb` |
| `--filesystem=xdg-run/pipewire-0` | The preview, which takes its video from PipeWire |
| `--share=network` | The firmware download, after the user accepts the prompt |
| `--talk-name=org.kde.StatusNotifierWatcher` | The status icon |
| Wayland, fallback X11, IPC | The window |

The application has no access to the home directory.

## Troubleshooting

Run with `C1_CONTROLLER_TRACE=1` to print each step of firmware loading with
timings. Errors are printed to stderr as well as shown in the window.

If the camera's factory firmware keeps restarting (the camera appears and
disappears every few seconds), unlock and lock it once in the application.
From the development container, `cargo test -- --ignored mend_the_camera`
does the same. Power-cycling the camera also clears it. This state is caused
by rebooting the DepthAI firmware at a bad moment; see `hand_back` in
`src/opal/hand_back.rs`.

"No permission to use its USB channel" means the udev rule above is missing
or the camera was not replugged after installing it.

## Development

The repository includes a devcontainer (Fedora 45 with Rust, the GTK 4,
libadwaita, libsoup, libusb and GStreamer headers, and the GStreamer plugins
the preview uses). It mounts the host's Wayland and PipeWire sockets and
`/dev/bus/usb`, and creates nodes for the video devices, so `cargo run` opens
the window on the host's desktop. PipeWire has to be running when the
container starts; the camera can be plugged in at any time. The firmware file
and saved settings are kept in volumes; `.devcontainer/fetch-firmware.sh`
downloads the firmware when the container is created.

`flatpak-builder` does not work inside the container, which cannot create
the sandbox it needs. Build the Flatpak on the host.

```sh
cargo build
cargo test
cargo clippy --all-targets
```

Set `C1_CONTROL_DEMO=1` to run the UI against a fake camera.

### Hardware tests

Tests that need a camera are marked `#[ignore]`. They load firmware into the
camera and leave it running its factory firmware. They share the one camera,
so run them one at a time by name:

```sh
cargo test -- --ignored --nocapture through_the_window
```

`src/opal/tests.rs` and `src/camera/c1/tests.rs` list them. Two are
useful as tools:

- `soak` loads the firmware and streams video repeatedly (`C1_SOAK_ROUNDS`
  sets the count), to catch failures that occur once in many runs.
- `mend_the_camera` recovers a camera whose factory firmware keeps
  restarting.

`C1_FIRMWARE_LOG=1` prints the firmware's log during a test.

## Source layout

The crate has four layers. Each depends only on the ones listed before it.

| Path | Contents |
|---|---|
| `src/linux/` | Devices as Linux presents them. |
| `src/linux/usb.rs` | USB device listing from sysfs, and transfers through libusb, for the camera's vendor interface. |
| `src/linux/v4l2.rs` | Video devices: enumeration, controls, and a plain capture stream for the hand-back and the tests. All `unsafe` code is here. |
| `src/opal.rs` | The Opal C1's vendor USB interface. Holds its error type and what the parts below share. |
| `src/opal/stage.rs` | Boot stages: finding the camera and loading firmware into it. |
| `src/opal/session.rs` | The session with running firmware. |
| `src/opal/hand_back.rs` | Returning the camera to its factory firmware, and repairing one that keeps restarting. |
| `src/opal/xlink.rs` | XLink, the protocol the bootloader and firmware speak over USB. |
| `src/opal/image.rs`, `pipeline.rs`, `rpc.rs`, `libnop.rs`, `control.rs` | Encoders for the boot image, pipeline schema, RPC requests and control messages. Each is tested against reference bytes. |
| `src/camera.rs` | The `Camera` trait and `Control` type the window is built from. |
| `src/camera/uvc.rs` | Backend for UVC webcams, over V4L2 controls. |
| `src/camera/c1.rs` | Backend for the Opal C1: UVC controls plus unlocking, with a worker thread that drives `opal`. |
| `src/camera/demo.rs` | Fake camera for UI work. |
| `src/ui/window.rs` | The window. Built from the `Camera` trait and nothing else. |
| `src/ui/tray.rs` | The status icon. |
| `src/ui/preview.rs` | The preview: a GStreamer pipeline from PipeWire to the window. |

Used by more than one layer:

| Path | Contents |
|---|---|
| `src/firmware.rs` | Firmware download and verification. |
| `src/settings.rs` | Saved settings. |
| `src/error.rs` | Formats an error with its causes. |

Tests sit beside the code they test: in a `tests` module at the end of the
file, or in `<module>/tests.rs` where they are long. Reference data for the
encoders is in `src/opal/fixtures/`.

To add a backend, implement `Camera` in a new module under `src/camera/` and
add a `Source` variant in `src/camera.rs` for `discover()` and `open()`.
Work that takes longer than a few milliseconds belongs on the backend's own
thread, with `Camera::poll` reporting state changes; `src/camera/c1.rs` does
this.

## Credits

The C1's USB protocol was worked out by Ryan Kirkman in
[c1-tune](https://github.com/ryankirkman/c1-tune-omarchy) (MIT licence).
The encoders here follow that implementation and are tested against its
reference bytes.
