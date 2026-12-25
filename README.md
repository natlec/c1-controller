<br>
<p align="center">
    <img alt="Controller Logo" src="/data/io.github.natlec.c1-controller.svg" width="96">
</p>
<br>
<p align="center">
  Controls for the Opal C1 webcam on Linux.
</p>
<p align="center">
  <b>
    <a href="#introduction">Introduction</a>&nbsp;&nbsp;/&nbsp;&nbsp;
    <a href="#installation">Installation</a>&nbsp;&nbsp;/&nbsp;&nbsp;
    <a href="#development">Development</a>&nbsp;&nbsp;/&nbsp;&nbsp;
    <a href="#credits">Credits</a>&nbsp;&nbsp;/&nbsp;&nbsp;
    <a href="#license">License</a>
  </b>
</p>
<br>
<p align="center">
    <img alt="Screenshot of Controller with a lemon in the viewport and custom focus controls" src="/static/screenshot.png" width="400">
</p>
<br>

## Introduction

Controller is a small GTK4/libadwaita application for the first-generation Opal C1 webcam to replace the functionality originally only offered by the proprietary Opal Composer software. It currently supports controlling the Opal C1 camera beyond the standard UVC controls, including:
- **Output resolution:** 720p, 1080p, 1440p, or 4K.
- **Exposure:** Mode, time, and gain in manual mode.
- **Focus:** Automatic or manual.
- **White balance:** Automatic or manual.
- **UVC:** Brightness, contrast, saturation, hue, sharpness, anti-flicker, and backlight compensation.

By default, Controller runs in the background when closed, and supports [AppIndicator and KStatusNotifierItem](https://extensions.gnome.org/extension/615/appindicator-support/) for those using the GNOME shell extension.

## Installation

For some functionality, the Opal C1 requires loading the [DepthAI firmware](https://artifacts.luxonis.com/repositories/luxonis-myriad-snapshot-local) into the camera's RAM (similar to what Opal's original Composer software did). This can be enabled when first starting Controller via the optional download prompt. The download is verified by comparing the SHA-512 hashes against the hashes embedded within Controller, and the firmware is cached locally at `~/.local/share/c1-controller/` for all future sessions.

**Before continuing with the install and plugging-in the Opal C1 camera:** Controller requires a custom `udev` rule to access the camera's USB device node when uploading the DepthAI firmware to the Opal C1 memory bus:

```sh
# Within the root directory > Install custom udev rule
make udev
```

Without the rule, Controller prompts with instructions to install the rule when it first tries to unlock the camera.

### Install from Flatpak

Releases for Controller are automatically built via GitHub Actions from main and are available for download as follows:

```sh
# Download the latest release
curl -LO https://github.com/natlec/c1-controller/releases/latest/download/c1-controller.flatpak

# Install Controller
flatpak install --user c1-controller.flatpak
```

### Install from source

To build and install the Flatpak from source:

```sh
# Install Flatpak builder
sudo dnf install flatpak-builder

# Within the root directory > Build and install Controller
make flatpak

# Within the root directory > Run Controller
make flatpak-run
```

## Development

For local development, the included DevContainer supplies all the necessary dependencies needed to build, test, and run Controller with a plugged-in Opal C1 camera or a virtual demo camera .

### Testing

All test fixtures are listed under `src/opal/tests.rs` and `src/camera/c1/tests.rs`.

To run all tests which do not require a plugged-in Opal C1 camera:

```sh
make test
```

To run tests which require a plugged-in Opal C1 camera, you need to run them by name:

```sh
make test-camera TEST=through_the_window
```

### Running

To run the Controller within the developer environment:

```sh
# With a plugged-in Opal C1 camera
make run

# With a virtual demo camera
make demo
```

Run `make` to list all the available commands.

## Credits

The Opal C1 USB protocol was uncovered by Ryan Kirkman in
[c1-tune](https://github.com/ryankirkman/c1-tune-omarchy) (MIT licence).
The encoders follow the same implementation and are tested against the same
reference bytes.

This project is not affiliated with Opal Camera or Luxonis.

## License

Controller is released under the [MIT License](LICENSE). Notices for the work it derives from are in [NOTICE](NOTICE).

The DepthAI firmware is not part of this repository or covered by its license. It is downloaded from Luxonis and remains under their terms.
