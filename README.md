# Xbox 360 Controller Overlay

A **transparent, borderless, always-on-top desktop overlay for Linux** that draws an
Xbox 360 controller and mirrors what your physical controller is doing — **live**.

Written from scratch in **Rust**. One source file (~1,400 lines), no game engine, no
scripting runtime, no Electron.

![Xbox 360 Controller Overlay](screenshot.png)

> ### ⚠️ This is NOT an OBS script
>
> This is a **standalone native desktop application** — a regular window that floats
> over your desktop. It is **not** a browser source, **not** a Lua / Python / JS script,
> **not** a plugin, theme or overlay pack for OBS, Streamlabs, or any other streaming or
> recording program, and it does **not** read, write, or communicate with any of them in
> any way. If you were looking for an OBS overlay script, this is not that.
>
> ### It is not related to anyone
>
> This is an independent, unofficial fan project. It is **not** affiliated with,
> sponsored by, endorsed by, or connected to **Microsoft**, **Xbox**, **Nintendo**,
> **Sony**, **Valve**, the author of any other overlay/tool project, or any other person
> or organisation. It shares no code with, and is not a fork or rebrand of, any other
> project. "Xbox" and "Xbox 360" are trademarks of Microsoft; this project is not.

---

## What it does

The overlay renders a full Xbox 360 controller and reacts to a real gamepad plugged
into your machine, at 60 frames per second:

| Element | Behaviour |
| --- | --- |
| Analog sticks | Slide smoothly around their sockets (interpolated, not snapped) |
| A / B / X / Y | The matching coloured button lights up only while pressed |
| LB / RB | Shoulder buttons light up while pressed |
| LT / RT | The trigger wells **fill from the bottom up** in proportion to how far you pull them |
| D-pad | The pressed direction lights up |
| Start / Back | Light up while pressed |
| Guide (Xbox) button | Green glow that **pulses** continuously |
| Controller body | Drawn from the original art pack, with the background keyed out to full transparency |

## Features (the extras on top of plain rendering)

- **100% transparent, undecorated window** — no title bar, no borders, no taskbar
  shadow games. Only the controller is visible.
- **Always on top** — stays above your game / stream preview.
- **Drag anywhere** on the controller to move the window around.
- **Double-click** the controller to open a **customization menu** right where you
  clicked:
  - **Size** → *Bigger*, *Smaller*, *Reset size*
  - **View** → *Move button* (show/hide the little drag handle, on by default)
  - **Exit** → quits the program
- **Scroll wheel** over the controller to scale it (0.4× – 2.5×), or use the `+` / `-`
  keys.
- **Mini move button** — a small handle at the top for grabbing the window, toggleable
  from the menu.
- **Hot-plug** — connect or disconnect the controller at any time.
- **Single-instance** — launching it a second time just brings up the running one.
- **Keyboard shortcuts** — `Esc` or `Ctrl+Q` to quit.
- **Desktop launcher** — a trusted `.desktop` file so you can double-click to start it.

## Controls

| Input | Action |
| --- | --- |
| Drag on the controller | Move the window |
| Double-click | Open the customization menu |
| Scroll wheel (or `+` / `-`) | Zoom in / out |
| `Esc` or `Ctrl+Q` | Quit |

## Requirements

- **Linux** — **only Ubuntu has been tested.**
- A desktop session on **X11 or Wayland** (GNOME is what it was developed and tested
  on; on Wayland it runs through XWayland).
- **GTK 4** runtime libraries.
- An Xbox 360 controller (or any gamepad `gilrs` recognises) to see live input — the
  overlay itself draws fine without one.

### Build dependencies (Ubuntu)

```bash
sudo apt install build-essential pkg-config libgtk-4-dev libudev-dev
```

## Build & run

```bash
cargo build --release
./target/release/xbox360_overlay
```

The release profile enables `lto`, `strip` and `opt-level = 3`, so the binary comes out
around 1 MB.

### Double-click launcher

`Xbox360Overlay.desktop` is included. Copy it to your desktop (or
`~/.local/share/applications/`), then mark it trusted:

```bash
chmod +x Xbox360Overlay.desktop
gio set Xbox360Overlay.desktop metadata::trusted true
```

Its `Exec` line points at `target/release/xbox360_overlay`; adjust the path if you move
the project.

## Art & resources

The controller artwork in [`assets/`](assets/) — **23 PNG sprites** (body frame, face
buttons, shoulders, d-pad, sticks, trigger fills, guide-button glow frames) — comes from
the open-source project **[Mrsuss60/GamePad-360-Tester](https://github.com/Mrsuss60/GamePad-360-Tester)**,
a C#/MonoGame gamepad tester. The sprites are full-canvas layers that the original
C# renderer composites, and this project reuses the same layering scheme (background
flood-fill key-out, press-only button overlays, bottom-up trigger reveals, cross-faded
guide glow) so the animation matches the original.

**The artwork is not mine.** It belongs to the original author of that repository, which
currently ships **without a LICENSE file** — so if you fork, publish, or redistribute
this project, check the licensing situation of those assets first.

Everything else — all the Rust code, the windowing, the input handling, the scaling, the
menu, the launcher — was written for this project.

## Tech stack

| Piece | Choice |
| --- | --- |
| Language | **Rust** (edition 2021) |
| UI / rendering | `gtk4` 0.7 + Cairo (transparent, undecorated `ApplicationWindow`) |
| Gamepad input | `gilrs` 0.11 (axis/button/d-pad mapping, hot-plug, 60 FPS polling) |
| Always-on-top | `x11rb` 0.13 — sends a PID-matched `_NET_WM_STATE_ABOVE` client message |
| Images | `png` 0.18 (decode → crop to alpha bounding box → premultiplied ARGB32 surfaces) |

**How the transparency works:** the window background is set to fully transparent via
CSS, and each art layer is drawn with premultiplied alpha. The controller frame's own
background is removed at load time with a tolerance-based flood fill seeded from the
image borders, using the black controller outline as an impassable barrier so the fill
stops at the silhouette instead of eating the body.

**How the always-on-top works:** the window requests the X11 backend explicitly
(`set_allowed_backends("x11,wayland")`) so that `_NET_WM_STATE_ABOVE` is honoured, and
then sends the state change itself, matched against `_NET_CLIENT_LIST` by `_NET_WM_PID`
so it only ever affects its own window.

## Project layout

```
xbox360_overlay/
├── Cargo.toml            # gtk4, gilrs, x11rb, png + release profile
├── src/
│   └── main.rs           # everything: asset loading, renderer, input, window, menu
├── assets/               # 23 controller sprites (see Credits)
├── screenshot.png
└── Xbox360Overlay.desktop
```

## Platform support

| Platform | Status |
| --- | --- |
| **Ubuntu** (GNOME, X11 and Wayland) | ✅ Tested — this is the only safe/target platform |
| Other Debian/Ubuntu derivatives | Untested |
| Other distros (Fedora, Arch, openSUSE, …) | **Untested** — may work if GTK 4 is present, but no guarantees |

The code only depends on GTK 4, libudev and X11/XWayland, so there is a good chance it
runs elsewhere — but **only Ubuntu is verified**, so treat everything else as
"use at your own risk".

## License

No license file has been chosen for the code yet — until one is added, all rights are
reserved by the author. See **Art & resources** above regarding the sprites.
