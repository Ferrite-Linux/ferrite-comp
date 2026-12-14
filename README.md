# ferrite-comp

The Wayland compositor and desktop shell of [Ferrite](https://github.com/Ferrite-Linux/ferrite),
written in Rust on [Smithay](https://github.com/Smithay/smithay).

- DRM/KMS with GBM/EGL (GLES, llvmpipe works too), libinput, libseat, Xwayland.
- `ferrite-comp --desktop`: the Ferrite desktop. Panel, launcher, workspaces, edge snapping,
  window overview, quick settings, tray (StatusNotifierItem), notifications with history,
  lock screen, night light, zoom, fractional scaling.
- `ferrite-comp -- CMD`: kiosk mode for one fullscreen app (the login screen, the installer).
- `ferrite-comp --screenshot DIR`: render the shell's screens to PNGs without a display.

**This repository is a read-only mirror** of `crates/ferrite-comp` in
[Ferrite-Linux/ferrite](https://github.com/Ferrite-Linux/ferrite), with its history. It builds
inside that workspace (it uses `ferrite-ui`, `ferrite-config` and `ferrite-sys` from there), so
send issues and changes there.

License: MIT OR Apache-2.0.
