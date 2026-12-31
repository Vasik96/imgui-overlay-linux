# imgui-overlay-linux

**ImGui Overlay**: a Dear ImGui + Vulkan desktop overlay for Wayland, written in Rust.
It is Wayland-only; X11 is not supported.

## Requirements

- A Wayland compositor with `wlr-layer-shell` (`zwlr_layer_shell_v1`). KDE Plasma, Sway,
  Hyprland and other wlroots-based compositors have it. GNOME does not (consider switching, as GNOME doesn't support standard protocols such as xdg-decoration (SSD)).
  Keyboard input to the overlay needs version 4 or newer of the protocol.
- A Vulkan driver with Wayland surface support.
- Rust/Cargo to build; `libxkbcommon`, `libwayland` and polkit (`pkexec`).

Developed on KDE Plasma (KWin 6.8). Other compositors are untested.

## Build and install

    ./install.sh

Run it as your normal user. It builds the program and uses `sudo` to install it to
`/usr/local/bin` together with a polkit policy, then adds the "ImGui Overlay" launcher.
The policy is what makes the password dialog say "Authenticate to run ImGui Overlay."
A binary run from `target/` does not match it and gets the generic command prompt.

## Usage

- The overlay **always runs as root** and asks for your password when started.
- **Insert** shows or hides it, **End** quits (defaults).
- The *Controls* window can be dragged, collapsed and clicked. Ctrl+click the slider to type
  a value.
- While shown, the overlay takes the mouse on the whole screen, so games release the pointer.
  Hidden, everything is click-through.
- It takes keyboard focus only when you click into a text field, so a fullscreen game stays
  focused. Hiding the overlay gives the focus back.
- Clipboard copy/paste inside the overlay is not implemented.

## Hotkeys

Change them under *Hotkeys* in the *Controls* window: click a binding, then press the new key,
with Ctrl/Shift/Alt/Super if you like. Esc cancels. Bindings are saved per user in
`/var/lib/imgui-overlay/`.

Keys are read from `/dev/input` and no device is grabbed, so the focused application receives
them too.

- This is also the reason it has to run as the root user as there is no wayland protocol for global hotkeys that is viable and adopted across major desktops

## Monitors

Pick under *Monitor* in the *Controls* window: the primary monitor (default), one specific
monitor, or all monitors, where windows can be dragged from one screen to another. The choice
is saved. If the chosen monitor is unplugged, the primary one is used until it returns.
Switching monitors puts the windows back at their default positions.

Only KDE reports a primary monitor. Elsewhere the default is shown as "Automatic" and the
compositor picks.

## Focused window

Title, app ID, PID and geometry on Plasma. Title and app ID on compositors with
`wlr-foreign-toplevel-management`.

## Environment variables

- `OVERLAY_SCALE=1.5` extra text scale (display scaling is followed automatically).

## Log

Started without a terminal, messages go to `/tmp/imgui-overlay-<uid>.log`.
