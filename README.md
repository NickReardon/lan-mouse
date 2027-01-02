# Lan Mouse

[![CI](https://github.com/feschber/lan-mouse/actions/workflows/rust.yml/badge.svg)](https://github.com/feschber/lan-mouse/actions/workflows/rust.yml) [![Cachix](https://github.com/feschber/lan-mouse/actions/workflows/cachix.yml/badge.svg)](https://github.com/feschber/lan-mouse/actions/workflows/cachix.yml) [![Release](https://github.com/feschber/lan-mouse/actions/workflows/release.yml/badge.svg)](https://github.com/feschber/lan-mouse/actions/workflows/release.yml)

[![crates.io](https://img.shields.io/crates/v/lan-mouse.svg)](https://crates.io/crates/lan-mouse)  [![license](https://img.shields.io/crates/l/lan-mouse.svg)](https://github.com/feschber/lan-mouse/blob/main/Cargo.toml)

Lan Mouse is a *cross-platform* mouse and keyboard sharing software similar to universal-control on Apple devices.
It allows for using multiple PCs via a single set of mouse and keyboard.
This is also known as a Software KVM switch.

Goal of this project is to be an open-source alternative to proprietary tools like [Synergy 2/3](https://symless.com/synergy), [Share Mouse](https://www.sharemouse.com/de/)
and other open source tools like [Deskflow](https://github.com/deskflow/deskflow) or [Input Leap](https://github.com/input-leap) (Synergy fork).

Focus lies on performance, ease of use and a maintainable implementation that can be expanded to support additional backends for e.g. Android, iOS, ... in the future.

***blazingly fast™*** because it's written in rust.

- _Now with a gtk frontend_

<picture>
    <source media="(prefers-color-scheme: dark)" srcset="/screenshots/dark.png?raw=true">
    <source media="(prefers-color-scheme: light)" srcset="/screenshots/light.png?raw=true">
    <img alt="Screenshot of Lan-Mouse" srcset="/screenshots/dark.png">
</picture>


## Encryption

Lan Mouse encrypts all network traffic using the DTLS implementation provided by [WebRTC.rs](https://github.com/webrtc-rs/webrtc).
There are currently no mitigations in place for timing side-channel attacks.

Both ends of a connection are authenticated by the sha256 fingerprint of their
self-signed certificate:

- **Incoming:** a device may only send input to this computer if its fingerprint
  has been authorized (see [Usage](#usage)).
- **Outgoing:** each configured client remembers the fingerprint of the
  certificate it expects. A client without one pins the certificate it sees on
  its first successful connection (trust on first use). After that, a device
  presenting any other certificate is refused, and the GUI shows a warning.

A device gets a new certificate if its `lan-mouse.pem` is deleted. Clients that
connect to it then refuse the connection until their pin is replaced: use the
forget button in the client's "certificate" row, or
`lan-mouse cli set-fingerprint <id> [sha256]`. Compare the new fingerprint with
the one shown in the device's General section before trusting it.

## OS Support

Most current desktop environments and operating systems are fully supported, this includes
- GNOME >= 45
- KDE Plasma >= 6.1
- Most wlroots based compositors, including Sway (>= 1.8), Hyprland and Wayfire
- Windows
- MacOS


### Caveats / Known Issues

> [!Important]
> - **X11** currently only has support for input emulation, i.e. can only be used on the receiving end.
>
> - **Sway / wlroots**: Wlroots based compositors without libei support on the receiving end currently do not handle modifier events on the client side.
> This results in CTRL / SHIFT / ALT / SUPER keys not working with a sending device that is NOT using the `layer-shell` backend
>
> - **Wayfire**: If you are using [Wayfire](https://github.com/WayfireWM/wayfire), make sure to use a recent version (must be newer than October 23rd) and **add `shortcuts-inhibit` to the list of plugins in your wayfire config!**
> Otherwise input capture will not work.
>
> - **Windows**: The mouse cursor will be invisible when sending input to a Windows system if
> there is no real mouse connected to the machine.

For more detailed information about os support see [Detailed OS Support](#detailed-os-support)

### Android & IOS

A proof of concept for an Android / IOS Application by [rohitsangwan01](https://github.com/rohitsangwan01) can be found [here](https://github.com/rohitsangwan01/lan-mouse-mobile).
It can be used as a remote control for any device supported by Lan Mouse.

## Installation

### Downloading builds of this fork

You do not need Rust or GTK development tools to run a packaged build.
Download builds of this fork from
[NickReardon/lan-mouse releases](https://github.com/NickReardon/lan-mouse/releases).
Choose `lan-mouse-windows-x86_64.zip` for Windows,
`lan-mouse-macos-arm64.zip` for Apple silicon, or
`lan-mouse-macos-intel.zip` for Intel Macs.

On Windows, extract the entire ZIP and run `lan-mouse.exe` from the extracted
folder so it can find the included DLLs. On macOS, extract `Lan Mouse.app` and
follow the macOS launch and Accessibility permission instructions below.

Version tags matching `v*` (for example, `v0.11.1`) run the GitHub build
workflows. Ordinary branch pushes and pull requests do not start builds.
The Release workflow also accepts manual requests for branch test packages;
manual runs upload artifacts without publishing a release, and skip Intel Macs.

When ready to publish, tag the intended release commit and push that tag. The
**Release** workflow builds the apps and publishes the downloads for that tag.
Each platform also uploads its package independently to the run under
[Actions](https://github.com/NickReardon/lan-mouse/actions/workflows/release.yml),
so successful packages remain available even if another platform fails. Artifact
downloads require signing in to GitHub; extract the artifact download first,
then extract the app ZIP inside it.

### Testing a branch locally

With Rust and the platform's GTK development dependencies installed (see
[Dependencies & Compiling from Source](#dependencies--compiling-from-source)), switch to the branch and run it:

```sh
git fetch origin
git switch codex/edge-position
cargo run
```

All branches share the repository's `target/` directory, so switching branches
only rebuilds what changed. On Windows, `C:\gtk-build\gtk\x64\release\bin` must
be on `PATH` for both building and running.

<details>
    <summary>Arch Linux</summary>

Lan Mouse can be installed from the [official repositories](https://archlinux.org/packages/extra/x86_64/lan-mouse/):

```sh
pacman -S lan-mouse
```

The prerelease version (following `main`) is available on the AUR:

```sh
paru -S lan-mouse-git
```
</details>


<details>
    <summary>Nix (OS)</summary>

- nixpkgs: [search.nixos.org](https://search.nixos.org/packages?channel=unstable&show=lan-mouse&from=0&size=50&sort=relevance&type=packages&query=lan-mouse)
- flake: [README.md](./nix/README.md)
</details>

<details>
    <summary>Fedora</summary>
You can install Lan Mouse from the [Terra Repository](https://terra.fyralabs.com).


After enabling Terra:

```sh
dnf install lan-mouse
```
</details>

<details>
    <summary>MacOS</summary>

- Download the package for your Mac (Intel or ARM) from the releases page
- Unzip it
- Remove the quarantine with `xattr -rd com.apple.quarantine "Lan Mouse.app"`.
  The app is not notarized by Apple, so macOS otherwise refuses to open it, saying that it could not be checked for malware.
  Alternatively, try to open it once and then click "Open Anyway" in System Settings → Privacy & Security.
- Launch the app
- Use the menu bar item to open the settings window or quit Lan Mouse. Lan Mouse shows a Dock icon while its window is open; closing the window hides it and keeps sharing active from the menu bar.
- Grant accessibility permissions in System Preferences

</details>

<details>
    <summary>Windows</summary>

Lan Mouse can be installed from the [winget community repositories](https://github.com/microsoft/winget-pkgs/tree/master/manifests/f/feschber/LanMouse):

```sh
winget install lan-mouse
```

Closing the window hides Lan Mouse to the notification area (system tray) and
keeps sharing active. Click the tray icon, or choose **Open Lan Mouse** from its
menu, to reopen the window. Choose **Quit Lan Mouse** from the tray menu or the
window menu to exit and stop the sharing daemon the app started. If the tray
icon cannot be created, closing the window quits Lan Mouse.

</details>

<details>
    <summary>Manual Installation</summary>

First make sure to [install the necessary dependencies](#installing-dependencies-for-development--compiling-from-source).

Precompiled release binaries for Windows, MacOS and Linux are available in the [releases section](https://github.com/feschber/lan-mouse/releases).
For Windows, use the installer `lan-mouse-setup-x86_64.exe`, or the .zip file, which also includes the dependencies. For other operating systems see [Installing Dependencies](#installing-dependencies-for-development--compiling-from-source).

Alternatively, the `lan-mouse` binary can be compiled from source (see below).

### Installing desktop file, app icon and firewall rules (optional)
```sh
# install lan-mouse (replace path/to/ with the correct path)
sudo cp path/to/lan-mouse /usr/local/bin/

# install app icon
sudo mkdir -p /usr/local/share/icons/hicolor/scalable/apps
sudo cp lan-mouse-gtk/resources/de.feschber.LanMouse.svg /usr/local/share/icons/hicolor/scalable/apps

# update icon cache
gtk-update-icon-cache /usr/local/share/icons/hicolor/

# install desktop entry
sudo mkdir -p /usr/local/share/applications
sudo cp de.feschber.LanMouse.desktop /usr/local/share/applications

# when using firewalld: install firewall rule
sudo cp firewall/lan-mouse.xml /etc/firewalld/services
# -> enable the service in firewalld settings
```

Instead of downloading from the releases, the `lan-mouse` binary
can be easily compiled via cargo or nix:

### Compiling and installing manually:
```sh
# compile in release mode
cargo build --release

# install lan-mouse
sudo cp target/release/lan-mouse /usr/local/bin/
```

### Compiling and installing via cargo:
```sh
# will end up in ~/.cargo/bin
cargo install lan-mouse
```

### Compiling and installing via nix:
```sh
# you can find the executable in result/bin/lan-mouse
nix-build
```
### Conditional compilation
Support for other platforms is omitted automatically based on the active
rust toolchain.

Additionally, available backends and frontends can be configured manually via
[cargo features](https://doc.rust-lang.org/cargo/reference/features.html).

E.g. if only support for sway is needed, the following command produces
an executable with support for only the `layer-shell` capture backend
and `wlroots` emulation backend:
```sh
cargo build --no-default-features --features layer_shell_capture,wlroots_emulation
```
For a detailed list of available features, checkout the [Cargo.toml](./Cargo.toml)
</details>



## Development

Work happens on ordinary branches in a single checkout: switch branches, then
`cargo build` or `cargo run` to test. Agent instructions live in
[AGENTS.md](AGENTS.md); Claude Code reads them through [CLAUDE.md](CLAUDE.md).

### Git pre-commit hook

This repository includes a local git hooks directory `.githooks/` with a `pre-commit` script that enforces formatting, lints, and tests before allowing a commit.  It is optional to enable it, but it will prevent you from committing code with failing unit tests or that needs clippy/fmt fixes. To enable the hook locally:

1. Make the hook executable:

```sh
chmod +x .githooks/pre-commit
```

2. Point git to the hooks directory (one-time per clone):

```sh
git config core.hooksPath .githooks
```

The `pre-commit` script runs `cargo fmt --all` (and fails if files were modified), `cargo clippy --workspace --all-targets --all-features -- -D warnings`, and `cargo test --workspace --all-features`.

### App icons

The Windows icon (`build-aux/lan-mouse.ico`, embedded in `lan-mouse.exe` and
used by the tray) and the macOS Dock and menu bar images
(`lan-mouse-gtk/resources/macos/`) are generated from
`lan-mouse-gtk/resources/de.feschber.LanMouse.svg` and committed.
`cargo xtask bundle-windows` regenerates the Windows icon. After changing the
SVG, regenerate the macOS images with `rsvg-convert` and Pillow installed:

```sh
python scripts/make-app-icons.py
```

### Dependencies & Compiling from Source
<details>
    <summary>MacOS</summary>

```sh
# Install dependencies
brew install libadwaita pkg-config
cargo install --locked cargo-bundle
# Create the .app bundle: generates the icon, runs `cargo bundle`, then copies
# all dynamic libraries into the bundle and updates it to find them there.
# Pass --release for a release build.
cargo xtask bundle-macos
```
</details>

<details>
    <summary>Ubuntu and derivatives</summary>

```sh
sudo apt install libadwaita-1-dev libgtk-4-dev libx11-dev libxtst-dev
```
</details>

<details>
    <summary>Arch and derivatives</summary>

```sh
sudo pacman -S libadwaita gtk libx11 libxtst
```
</details>

<details>
    <summary>Fedora and derivatives</summary>

```sh
sudo dnf install libadwaita-devel libXtst-devel libX11-devel
```
</details>
<details>
    <summary>Nix</summary>

```sh
nix-shell .
```
</details>
<details>
    <summary>Nix (flake)</summary>

```sh
nix develop
```
</details>

<details>
    <summary>Windows</summary>

- First install [Rust](https://www.rust-lang.org/tools/install).

- Then follow the instructions at [gtk-rs.org](https://gtk-rs.org/gtk4-rs/stable/latest/book/installation_windows.html)

*TLDR:*

Build gtk from source

- The following commands should be run in an **admin power shell** instance:
```sh
# install chocolatey
Set-ExecutionPolicy Bypass -Scope Process -Force; iex ((New-Object System.Net.WebClient).DownloadString('https://community.chocolatey.org/install.ps1'))

# install gvsbuild dependencies
choco install python git msys2 visualstudio2022-workload-vctools
```

- The following commands should be run in a **regular power shell** instance:

```sh
# install gvsbuild with python
python -m pip install --user pipx
python -m pipx ensurepath
```

- Relaunch your powershell instance so the changes in the environment are reflected.
```sh
pipx install gvsbuild

# build gtk + libadwaita
gvsbuild build gtk4 libadwaita librsvg adwaita-icon-theme
```

- **Make sure to add the directory** `C:\gtk-build\gtk\x64\release\bin`
[**to the `PATH` environment variable**]((https://learn.microsoft.com/en-us/previous-versions/office/developer/sharepoint-2010/ee537574(v=office.14))). Otherwise the project will fail to build.

To avoid building GTK from source, it is possible to disable
the gtk frontend (see conditional compilation).

To build the installers, install the [.NET SDK](https://dot.net/download) and run
```sh
# Builds Lan Mouse, the .msi and a setup .exe that also installs the Visual C++
# runtime. Pass --gtk-dir if GTK is not in C:\gtk-build\gtk\x64\release.
cargo xtask bundle-windows --release
```
The installers are written to `target\release\bundle\windows`.
</details>

## Usage
<details>
    <summary>Gtk Frontend</summary>

By default the gtk frontend will open when running `lan-mouse`.

To connect a device you want to control, simply click the `Add` button and enter the hostname
of the device.

On the *remote* device, authorize your *local* device for incoming traffic using the `Authorize` button
under the "Incoming Connections" section.
The fingerprint for authorization can be found under the general section of your *local* device.
It is of the form "aa:bb:cc:..."

The "Arrangement" section shows where your devices are. Drag a device to the
left, right, top or bottom of this device, or select it with <kbd>Tab</kbd> and
press an arrow key. Moving it to an edge that is taken swaps the two devices.

On Windows, each of your monitors is shown and a device is attached to an edge
of a single monitor. Only that edge leads to the device, and its full length
corresponds to the full edge of the other device. Edges between two of your own
monitors can not be used. Pressing the same arrow key again moves the device to
the next monitor. To cross at the outer edge of all monitors together, turn on
"use all monitors" for the device. While its monitor is unplugged, a device uses
the primary monitor, or the outermost one if that edge is not free, unless
another device is there already. On Linux and macOS, all monitors are treated as
one.

If the other device has this one in its connections too, it places this one on
the opposite side, as soon as both are connected. If both were changed in the
meantime, the later change wins. A device that has to make room there is swapped,
but does not learn about it. This needs a version that supports it on both
devices. Which monitor is used is up to each device.

Authorized devices can be persisted using the configuration file (see [Configuration](#configuration)).

The other direction is pinned automatically: the first time you connect to a
device, its certificate fingerprint is saved to the client's "certificate" row
(see [Encryption](#encryption)). The forget button clears the pin. If the client
is connected, the pin is replaced on its next connection.

On Windows, the edge of the screen glows softly while the cursor is near it and
can cross to another device there. The glow grows with the push. On crossing, the
whole edge flashes on both devices. To turn this off, turn off "Animation effects"
in the accessibility settings of Windows. The push needed to cross is set with
`edge_resistance` (see [Configuration](#configuration)).

On Windows and macOS, closing the window keeps Lan Mouse running in the
notification area or menu bar. Use **Quit Lan Mouse** in the window menu or the
tray/menu bar menu to exit.

If the device still can not be entered, make sure you have UDP port `4242` (or the one selected) opened up in your firewall.
</details>

<details>
    <summary>Command Line Interface</summary>

The cli interface can be accessed by passing `cli` as a commandline argument.
Use
```sh
lan-mouse cli help
```
 to list the available commands and
```sh
lan-mouse cli <cmd> help
```
for information on how to use a specific command.

</details>

<details>
    <summary>Daemon Mode</summary>

Lan Mouse can be launched in daemon mode to keep it running in the background (e.g. for use in a systemd-service).

When launching another copy on Windows, macOS, or Linux, Lan Mouse checks for
existing apps and daemons owned by your user. Choose **Close existing and start
this version** to replace them with the executable you just launched, including
its command-line configuration. Input sharing stops briefly during replacement.
**Cancel** exits the new launch and leaves the existing session running.

New builds shut down cooperatively and release held input. Older builds may need
a second **Force close and start** confirmation, especially on Windows. Force
closing can skip input cleanup. Lan Mouse verifies executable markers, process
owner, path, PID, and start time before targeting a process; it never closes a
process based only on its name or an occupied port. Processes that cannot be
verified or accessed cause an error instead of being terminated. Keep the normal
`lan-mouse` executable name so installed and test builds can be identified.

Interactive `lan-mouse daemon` launches offer terminal confirmation. Unattended
daemon launches report a conflict and exit with an error instead of waiting for
input or replacing a running instance. `lan-mouse cli` continues controlling the
running daemon, and capture/emulation test subcommands do not replace it.
Concurrent launches are serialized during startup; retry if another launch is
already in progress. On Linux the startup lock follows the per-user IPC runtime
directory. If systemd or another supervisor restarts a daemon during replacement,
Lan Mouse reports the conflict; stop or pause that service before retrying. It
does not modify service-manager configuration or request elevated privileges.

This check runs when an executable is actually launched. OS actions that only
reactivate an existing application (for example, macOS Launch Services reopening
an already running app) retain that OS behavior; launch the desired test build's
executable to request replacement. Local IPC lifecycle support requires matching
0.4 frontends/daemons; older builds use the process-based replacement fallback.

To do so, use the `daemon` subcommand:

```sh
lan-mouse daemon
```
</details>

<details>
    <summary>Logs</summary>

Lan Mouse logs to the terminal it is started from. On Windows, the start menu entry runs `lan-mousew.exe`,
which is Lan Mouse without a console window. If that is not started from a terminal, the logs are written to `%LOCALAPPDATA%\lan-mouse\logs` instead:
`gui.log` and `daemon.log`, and `gui.old.log` and `daemon.old.log` for the previous run.

The log level is set with the environment variable `LAN_MOUSE_LOG_LEVEL`
(`error`, `warn`, `info`, `debug` or `trace`).
</details>

## Systemd Service

In order to start lan-mouse with a graphical session automatically,
the [systemd-service](service/lan-mouse.service) can be used:

Copy the file to `~/.config/systemd/user/` and enable the service:

```sh
cp service/lan-mouse.service ~/.config/systemd/user
systemctl --user daemon-reload
systemctl --user enable --now lan-mouse.service
```
> [!Important]
> Make sure to point `ExecStart=/usr/bin/lan-mouse daemon` to the actual `lan-mouse` binary (in case it is not under `/usr/bin`, e.g. when installed manually.


## Configuration
To automatically load clients on startup, the file `$XDG_CONFIG_HOME/lan-mouse/config.toml` is parsed.
`$XDG_CONFIG_HOME` defaults to `~/.config/`.

To create this file you can copy the following example config:

### Example config
> [!TIP]
> key symbols in the release bind are named according
> to their names in [input-event/src/scancode.rs#L172](input-event/src/scancode.rs#L176).
> This is bound to change

```toml
# example configuration

# configure release bind
release_bind = [ "KeyA", "KeyS", "KeyD", "KeyF" ]

# optional distance in pixels that the cursor has to be pushed past the edge of
# the screen to cross to another device (Windows only, defaults to 50). It starts
# over after 250 ms without pushing. 0 crosses immediately.
# edge_resistance = 50

# optional port (defaults to 4242)
port = 4242

# list of authorized tls certificate fingerprints that
# are accepted for incoming traffic
[authorized_fingerprints]
"bc:05:ab:7a:a4:de:88:8c:2f:92:ac:bc:b8:49:b8:24:0d:44:b3:e6:a4:ef:d7:0b:6c:69:6d:77:53:0b:14:80" = "iridium"

# define a client on the right side with host name "iridium"
[[clients]]
# position (left | right | top | bottom)
position = "right"
# optional monitor whose edge leads to the client (Windows only): "all" for the
# outer edge of all monitors, or the id of a monitor, which is saved here when
# the client is moved in the "Arrangement" section. If omitted, the primary
# monitor is used, or the outermost one if that edge of it is not free.
# monitor = "all"
# hostname
hostname = "iridium"
# activate this client immediately when lan-mouse is started
activate_on_startup = true
# optional list of (known) ip addresses
ips = ["192.168.178.156"]
# optional sha256 fingerprint of the client's certificate. Connections to a
# device presenting a different certificate are refused. If omitted, the
# certificate seen on the first connection is pinned and saved here.
fingerprint = "bc:05:ab:7a:a4:de:88:8c:2f:92:ac:bc:b8:49:b8:24:0d:44:b3:e6:a4:ef:d7:0b:6c:69:6d:77:53:0b:14:80"

# define a client on the left side with IP address 192.168.178.189
[[clients]]
position = "left"
# The hostname is optional: When no hostname is specified,
# at least one ip address needs to be specified.
hostname = "thorium"
# ips for ethernet and wifi
ips = ["192.168.178.189", "192.168.178.172"]
# optional port
port = 4242
```

Where `left` can be either `left`, `right`, `top` or `bottom`.

## Roadmap
- [x] Graphical frontend (gtk + libadwaita)
- [x] respect xdg-config-home for config file location.
- [x] IP Address switching
- [x] Liveness tracking Automatically ungrab mouse when client unreachable
- [x] Liveness tracking: Automatically release keys, when server offline
- [x] MacOS KeyCode Translation
- [x] Libei Input Capture
- [x] MacOS Input Capture
- [x] Windows Input Capture
- [x] Encryption
- [ ] X11 Input Capture
- [ ] Latency measurement and visualization
- [ ] Bandwidth usage measurement and visualization
- [ ] Clipboard support


## Detailed OS Support

In order to use a device for sending events, an **input-capture** backend is required, while receiving events requires
a supported **input-emulation** *and* **input-capture** backend.

A suitable backend is chosen automatically based on the active desktop environment / compositor.

The following sections detail the emulation and capture backends provided by lan-mouse and their support in desktop environments / operating systems.

### Input Emulation Support

| Desktop / Backend         | wlroots                  | libei                    | remote-desktop portal    | windows                  |   macos                                | x11                | uinput (opt-in)    |
|---------------------------|--------------------------|--------------------------|--------------------------|--------------------------|----------------------------------------|--------------------|--------------------|
| Wayland (wlroots)         | :heavy_check_mark:       |                          |                          |                          |                                        |                    | :heavy_check_mark: |
| Wayland (KDE)             |                          | :heavy_check_mark:       | :heavy_check_mark:       |                          |                                        |                    |                    |
| Wayland (Gnome)           |                          | :heavy_check_mark:       | :heavy_check_mark:       |                          |                                        |                    |                    |
| Windows                   |                          |                          |                          | :heavy_check_mark:       |                                        |                    |                    |
| MacOS                     |                          |                          |                          |                          |   :heavy_check_mark:                   |                    |                    |
| X11                       |                          |                          |                          |                          |                                        | :heavy_check_mark: |                    |

- `wlroots`: This backend makes use of the [wlr-virtual-pointer-unstable-v1](https://wayland.app/protocols/wlr-virtual-pointer-unstable-v1) and [virtual-keyboard-unstable-v1](https://wayland.app/protocols/virtual-keyboard-unstable-v1) protocols and is supported by most wlroots based compositors.
- `libei`: This backend uses [libei](https://gitlab.freedesktop.org/libinput/libei) and is supported by GNOME >= 45 or KDE Plasma >= 6.1.
- `xdp`: This backend uses the [freedesktop remote-desktop-portal](https://flatpak.github.io/xdg-desktop-portal/#gdbus-org.freedesktop.portal.RemoteDesktop) and is supported on GNOME and Plasma.
- `x11`: Backend for X11 sessions.
- `windows`: Backend for Windows.
- `macos`: Backend for MacOS.
- `uinput`: Creates a virtual keyboard and pointer through the kernel's `/dev/uinput`, which the compositor treats like real hardware, so its own key bindings (e.g. `Super+1` on niri, which does not run bindings for virtual-keyboard protocol input) work for remote input too. Never chosen automatically: enable it with `--emulation-backend uinput` (or `emulation_backend = "uinput"`); built by default (cargo feature `uinput_emulation`). Every client gets its own devices, `lan-mouse keyboard <id>` and `lan-mouse pointer <id>`, where `<id>` is the first 16 hex digits of the client's certificate fingerprint (without colons), so they can be configured separately in the compositor. Needs write access to `/dev/uinput` (see [below](#uinput-permissions)). Tested on niri and Hyprland; any Linux session should work, since the devices sit below the compositor.

#### uinput permissions

On many distributions only root can open `/dev/uinput`. To give the user of the active local session access, install a udev rule:

```sh
echo 'KERNEL=="uinput", SUBSYSTEM=="misc", OPTIONS+="static_node=uinput", TAG+="uaccess"' \
    | sudo tee /etc/udev/rules.d/60-lan-mouse-uinput.rules

# load the module now and on every boot, then apply the rule
echo uinput | sudo tee /etc/modules-load.d/lan-mouse-uinput.conf
sudo modprobe uinput
sudo udevadm control --reload
sudo udevadm trigger --action=add /dev/uinput
```

The file name has to sort before `73-seat-late.rules`, otherwise `uaccess` has no effect.

> [!WARNING]
> This allows every program running as that user to emulate keyboard and mouse input, not just Lan Mouse.



### Input Capture Support

| Desktop / Backend         | layer-shell              | libei                    | windows                  |   macos                                | x11 |
|---------------------------|--------------------------|--------------------------|--------------------------|----------------------------------------|-----|
| Wayland (wlroots)         | :heavy_check_mark:       |                          |                          |                                        |     |
| Wayland (KDE)             | :heavy_check_mark:       | :heavy_check_mark:       |                          |                                        |     |
| Wayland (Gnome)           |                          | :heavy_check_mark:       |                          |                                        |     |
| Windows                   |                          |                          | :heavy_check_mark:       |                                        |     |
| MacOS                     |                          |                          |                          |   :heavy_check_mark:                   |     |
| X11                       |                          |                          |                          |                                        | WIP |

- `layer-shell`: This backend creates a single pixel wide window on the edges of Displays to capture the cursor using the [layer-shell protocol](https://wayland.app/protocols/wlr-layer-shell-unstable-v1).
- `libei`: This backend uses [libei](https://gitlab.freedesktop.org/libinput/libei) and is supported by GNOME >= 45 or KDE Plasma >= 6.1.
- `windows`: Backend for input capture on Windows.
- `macos`: Backend for input capture on MacOS.
- `x11`: TODO (not yet supported)

## Client hooks

`enter_hook` runs once a client acknowledges that it was entered, `leave_hook`
when it is left again. Neither runs for a client that can not be reached.

Hooks run one after the other, in the order in which clients are entered and
left, so a `leave_hook` does not overtake a slow `enter_hook`. A hook that fails
does not prevent later hooks from running. Input is never held up by hooks.

A hook that is still running after one second is not stopped, but later hooks no
longer wait for it. To keep a program running while a client is entered, start it
in the background, so that later hooks do not have to wait at all:

```toml
enter_hook = "my-program &"
leave_hook = "pkill my-program"
```

Hooks that are still waiting when the daemon exits are not run.
