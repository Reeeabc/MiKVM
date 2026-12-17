## Summary

This PR adds a seamless liquid-glass hot corner and a complete set of global
remote-control hotkeys on top of MiKVM. Tested on a Redmi G Pro 27U (built-in
Android TV, rooted) connected over HDMI.

### Features

1. **Seamless liquid-glass hot corner (PC)**
   - A glass bloom is anchored exactly at the monitor origin (`0,0`), with no
     gap: its SDF is a single large circle centered *outside* the screen corner,
     so the visible arc sweeps from the top edge to the left edge and reads as
     liquid flowing in from beyond the corner.
   - Optics follow the measured iOS-style model of `shayann07/liquidglass`:
     one-pixel box-ramp coverage `clamp(0.5 - d, 0, 1)`, bright inner rim with a
     soft tail, staggered RGB dispersion peaks, cool translucent body, lens
     highlight and a soft directional shadow.
   - Software-rasterised 32-bpp DIB composited with `UpdateLayeredWindow(ULW_ALPHA)`;
     text uses a 1-bpp monochrome mask to avoid ClearType sub-pixel artifacts.
   - Click-through, always-on-top, non-activating; visible only while the cursor
     is inside the hotspot, hidden during fullscreen apps/games.

2. **Hot corner -> TV / HDMI**
   - Clicking the top-left corner sends `KEYCODE_HOME` (return to TV system) or
     force-switches to HDMI1, configurable via `HotCornerMode`.

3. **TV-side transparent corner overlay**
   - On session start, `MiTVCorner.jar` is deployed and run via `app_process`,
     drawing a transparent clickable overlay at the TV's top-left corner; a tap
     switches back to Windows (HDMI1) directly from the TV side.

4. **Global hotkeys**
   - `Key.SwitchToTv` / `Key.SwitchHdmi1` / `Key.SwitchHdmi2` work in all modes.
   - All remote actions (Back/Home/Menu/Voice/volume/brightness/standby,
     ReturnDp, ToggleFocus) are dispatched by a 40 ms polling watchdog that is
     independent of `WH_KEYBOARD_LL`, which Windows may silently drop.
   - Every hotkey now also works on the PC desktop, not only while the TV is
     capturing input.
   - Recording a key detects conflicts with Windows system shortcuts
     (Ctrl+Alt+Del, Alt+Tab, Alt+F4, Ctrl+Shift+Esc, PrtSc, ...): hard-reserved
     combos are rejected, soft conflicts show a hint.

5. **Reliability**
   - Direct ADB shell transport over TCP 5037 instead of spawning `adb.exe` for
     long-lived processes.
   - scrcpy control channel prewarmed at startup so the TV cursor appears in
     ~2 ms instead of several seconds.
   - Retried `adb push` for the corner JAR; fullscreen hot-corner blocking;
     `Key.ReturnDp` can be cleared.

### Files

See `PATCH_NOTES.md` for the full file-by-file changelog and verification log.

### Test plan

- `cargo build --release` and `cargo test --release` (48 tests) pass.
- Verified on Windows 11 / Redmi G Pro 27U: hot corner shows/hides on cursor
  enter/leave and is flushed to the screen corner; hover bubble is click-through;
  source switching via hotkeys and corner; TV cursor appears immediately; TV
  corner overlay returns to HDMI1.
- Not verified: behavior when the TV system top bar covers the corner overlay
  (increase `TvCornerSize` if needed); candidate-word commit in Fcitx5.
