# hyprhand

Control your [Hyprland](https://hyprland.org) desktop from your phone: one Rust binary that serves
a trackpad, keyboard, gamepad, media controls and more as an installable web app.

> [!TIP]
> **Use the [hyprhand-mobile](https://github.com/rd6260/hyprhand-mobile) app as your client.** It's
> the preferred way to connect. The built-in web app works too, from any phone browser.

## Features

| Feature | What it does | Supported by PWA |
| --- | --- | --- |
| **Trackpad and keyboard** | Relative mouse, clicks, vertical and horizontal scrolling, and text typing through a virtual uinput device. Two-finger gestures go to a virtual multitouch touchpad, so libinput sees real pinch gestures. | Yes |
| **Gamepad** | The phone app's Gamepad page becomes a virtual Xbox 360 controller (sticks, triggers, bumpers, D-pad, A/B/X/Y, Back/Guide/Start, stick clicks) that games, Steam and SDL recognise without setup. It exists only while the page is open, and each phone is its own player. Rumble from games is passed back to the phone's vibration motor. | No, app only |
| **Hyprland control** | Switch workspaces, focus windows, move windows between workspaces and toggle DPMS. Live state comes from Hyprland's event socket. | Yes |
| **Audio and media** | Volume and mute for the default output and mic, switching output and input devices, and MPRIS playback control (play/pause, skip, seek, album art) for every player. | Yes |
| **Brightness** | Laptop backlight through `brightnessctl` and external monitors through DDC/CI (`ddcutil`). | Yes |
| **Commands** | A grid of shell commands you define and run with one tap. You can add, edit, reorder and delete them from the app. | Yes |
| **Modes** | Scenes made of steps that launch apps on chosen workspaces, close or move windows by match, and focus a workspace. | Yes |
| **Context strip** | Per-app shortcut buttons that show up when a given app is open or focused. | Yes |
| **Files and clipboard** | Take a screenshot of any monitor, grab a frame from a webcam, and read or write the desktop clipboard. Android's share sheet can send links, text and files straight to the PC. | Yes |
| **File transfers, both ways** | Files from the phone land in `~/hyprhand-drop`; `hyprhand send` puts files on the phone. There is no size limit, and transfers can be paused, resumed, and pick up where they broke off after a dropped connection or a restart. Watch them with `hyprhand transfers -w`. | Partly |
| **System** | CPU, RAM, GPU (NVIDIA) and process telemetry, kill a process, and lock the screen with `hyprlock`. | Yes |
| **Fleet** | A list of your other hyprhand machines with their online status from Tailscale. The phone app's scan also asks a rig it is logged in to for the Linux machines on your tailnet (`/discover`), so rigs reachable only over Tailscale show up too. | Partly |
| **Themes** | `green`, `amber` and `ice` profiles, or `auto` to follow a [matugen](https://github.com/InioX/matugen) palette. | Yes |
| **Login** | PIN login stored as an argon2 hash, JWT session cookies, and lockout after repeated failed attempts. | Yes |

## Requirements

- Linux running Hyprland (the server talks to Hyprland's IPC sockets directly)
- Access to `/dev/uinput`, needed for the trackpad, keyboard and gamepad ([setup guide](doc/uinput.md))

Optional tools; each one enables the feature next to it:

| Tool | Feature |
| --- | --- |
| `pactl`, `wpctl` (PipeWire / PulseAudio) | Volume, mute, device switching |
| `playerctl` | Media controls |
| `brightnessctl`, `ddcutil` | Brightness |
| `grim` | Screenshots |
| `ffmpeg` | Webcam frames |
| `wl-clipboard` | Clipboard and sharing |
| `hyprlock` | Lock screen |
| `tailscale` | Remote access and fleet status |
| `nvidia-smi` | GPU telemetry |
| `xdg-open` | Opening shared links |

On Arch:

```sh
sudo pacman -S --needed pipewire-pulse wireplumber playerctl brightnessctl ddcutil \
  grim ffmpeg wl-clipboard hyprlock
```

## Setup

### 1. Install

Download the archive for your architecture from the
[latest release](https://github.com/rd6260/hyprhand/releases/latest):

```sh
tar xzf hyprhand-v*-x86_64-unknown-linux-gnu.tar.gz
install -Dm755 hyprhand-*/hyprhand ~/.local/bin/hyprhand
```

Or build it from source:

```sh
git clone https://github.com/rd6260/hyprhand
cd hyprhand
cargo install --path server
```

### 2. Allow uinput access

Follow the [uinput setup guide](doc/uinput.md).

### 3. Set a PIN

```sh
hyprhand set-pin 1234
```

### 4. Run it

```sh
hyprhand start      # in the background
```

### 5. Connect from your phone

#### Mobile app (preferred)

Install [hyprhand-mobile](https://github.com/rd6260/hyprhand-mobile) and add this PC as a rig.

#### Browser

Open `http://<server-ip>:8765` in any browser and log in with your PIN.

#### PWA

Installing the PWA needs HTTPS through Tailscale Serve. Follow the
[PWA over Tailscale guide](doc/pwa-tailscale.md).

## Usage

| Command | What it does |
|---|---|
| `hyprhand` / `hyprhand run` | Run in this terminal |
| `hyprhand start` | Start in the background, logging to `~/.local/state/hyprhand/hyprhand.log` |
| `hyprhand stop` | Stop the server, however it was started |
| `hyprhand restart` | Stop it if it is running, then start it in the background |
| `hyprhand status` | Show the pid, uptime and address; exits 3 when it isn't running |
| `hyprhand log [-n 50] [-f]` | Show the last lines of the log, `-f` to follow it |
| `hyprhand send FILE...` | Queue files for the phone; the app fetches them, in the background too |
| `hyprhand transfers [-w]` | Show transfers in both directions with progress and speed, `-w` to watch live |


## Configuration

Settings live in `~/.config/hyprhand/hyprhand.json`; you can also edit them from the app's
**Config** panel. Missing fields use defaults, and every save keeps the old file as `hyprhand.json.bak`.

| Key | What it sets |
| --- | --- |
| `server` | `bind` address (default `127.0.0.1`), `port` (default `8765`), `web_dir` to serve the UI from disk |
| `auth` | Session length in hours, failed logins before lockout, and the base lockout time in seconds |
| `theme` | `profile`: `green`, `amber`, `ice` or `auto` (follows `matugen_palette`) |
| `commands` | One-tap shell commands: `label` and `cmd` |
| `modes` | Named scenes of `launch`, `close`, `move` and `focus` steps |
| `context` | Per-app shortcut keys, shown while the app is open (`persist`) or focused (`focus`) |
| `fleet` | Your other hyprhand machines: `name`, `label`, `url` |

```jsonc
{
  "server":   { "bind": "127.0.0.1", "port": 8765 },
  "commands": [{ "label": "Suspend", "cmd": "systemctl suspend" }],
  "modes": [{
    "name": "Work",
    "steps": [
      { "type": "launch", "cmd": "firefox", "workspace": 1, "match": "firefox", "once": true },
      { "type": "close", "match": "discord" },
      { "type": "focus", "workspace": 1 }
    ]
  }],
  "context": { "apps": { "mpv": { "label": "mpv", "show": "focus",
    "controls": [{ "label": "Fullscreen", "key": "f" }] } } },
  "fleet": { "hosts": [{ "name": "laptop", "url": "https://laptop.tailnet.ts.net" }] }
}
```

Set the log level with `RUST_LOG`, e.g. `RUST_LOG=hyprhand=debug`.

## Security

The PIN gives full keyboard and mouse control and runs any configured command.

- Keep hyprhand on `127.0.0.1` or a private network like Tailscale. Never expose it to the internet.
- Use a PIN that isn't easy to guess. Repeated failed logins trigger a lockout.
