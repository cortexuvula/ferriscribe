# xcap 0.9 migration

FerriScribe pins xcap 0.9.8 for the **Windows and Linux/X11** region-capture
backend. macOS still uses its private `screencapture` path; Wayland still uses
`slurp` + `grim` stdout. This upgrade does not enable xcap's Wayland portal or
video-recording APIs and does not send pixels to clipboard, disk or providers.

The consumed `Monitor::{all,from_point,x,y,width,height,capture_image}` APIs
remain compatible. xcap now shares image 0.25 with the application. Selection,
monitor-local clipping, forced opaque alpha and in-memory PNG encoding stay
unchanged.

## Linux requirements

xcap's unconditional Linux graph now includes pipewire 0.10 and
libwayshot-xcap 0.3.3, even for X11 users. Debian/Ubuntu build hosts need:

```
pkg-config libclang-dev libxcb1-dev libxrandr-dev libdbus-1-dev
libpipewire-0.3-dev libwayland-dev libegl-dev libgbm-dev
```

These augment the existing Tauri/GTK/ALSA dependencies. All Linux CI and release
build steps install them. Debian and RPM metadata explicitly require the
PipeWire runtime (`libpipewire-0.3-0` / `pipewire-libs`); no PipeWire daemon is
needed for our X11 screenshot path. AppImage runtime dependency bundling still
needs its normal release boot smoke check before publishing an installer.

## Acceptance checks

CI's test job runs the actual production `capture_screen_region_png` against an
isolated 640x480 Xvfb root painted `#336699`. It checks decoded PNG dimensions,
every RGB pixel, opaque alpha and partially off-monitor clipping. The test is
ignored in ordinary runs because sampling a real desktop can expose PHI; it
requires an explicit synthetic-display opt-in, no WAYLAND_DISPLAY and exactly
`XDG_SESSION_TYPE=x11` before **any** xcap monitor enumeration. CI sets that
session explicitly: xcap also recognizes `XDG_SESSION_TYPE=wayland` even when
WAYLAND_DISPLAY is absent and DISPLAY points at Xvfb. The pure guard's negative
cases pin Wayland, missing/invalid session and missing opt-in refusal without
capturing anything. Never run
this opt-in against a clinical desktop. No screenshots are saved.

The Windows job compiles the Windows backend and executes only pure capture
geometry/format tests, avoiding the known headless audio-device issue. It is
**not** evidence of native Windows pixel capture or multi-monitor/DPI behavior.
Sidecar staging also exposed two inherited `Refused(String)` ownership errors;
the separately reviewed repair preserves the platform-limit refusal messages.
The Windows job executes the standalone `non_unix_verifier_refusal` test target
and must report its named refusal test as passed, not merely compile it. The
backup crate's unrelated Unix-only lib-test cfg errors remain tracked in
`t_d2bf1d7a`; this selector does not claim to fix or execute that full target.
Local macOS workspace tests alone cannot verify xcap, since it is target-gated
out there. Require the synthetic Linux capture job to pass before merge.

Keep inherited frontend coverage-floor repair and npm lock composition separate
from this migration; a coverage command's exit0 on the old array-form threshold
configuration is not proof that those numeric floors were enforced.
