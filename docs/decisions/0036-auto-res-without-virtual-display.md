# 0036 — Auto resolution without the virtual display (§5e)

**Status:** accepted (opt-in) · **Date:** 2026-12-01

## Context
Auto resolution (the viewer's Settings → Resolution → Auto; off by
default) sends a smaller size in the same shape (¾, ½: core `resladder`)
when the viewer's bitrate limit can't carry the full one. A PC host did it
only with the virtual display, by resizing that display, so text is drawn
at the smaller size. Without the virtual display it couldn't.

## Decision
Without the virtual display the screen is still captured at its own size,
and each frame is shrunk on the GPU with the D3D11 video processor (as the
viewer draws) before NVENC (`app-win/src/win/scale.rs`). The ladder and
the session restart at each step are the virtual display's. The viewer is
told the new size (StreamChange) and scales it back up. Input positions are
fractions of the picture, so they need nothing.

- Only when the viewer asked for auto resolution and the host has no
  virtual display; the results say "sent at WxH, shrunk on the GPU from
  ...". If the video processor can't start, the full size goes.
- Text is shrunk rather than drawn small, so it's softer than with the
  virtual display: the virtual display stays the better way.
- Trial `scale` (Tune key 12, 75 or 50) forces a size from the start of a
  scorecard session, to measure the cost. The scorecard can't score
  sharpness for a shrunk picture (it compares at the full size).

## Measured (m5-test74, loopback on QUIETPC22 with its GPU also showing a
viewer session): see docs/results/M5.md. More frames at 75 % (41–55 fps
against 33), delay p50 a few ms higher on few samples.
