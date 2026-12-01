# 0035 — Sound controls and lip-sync measurement (M4b)

**Status:** accepted · **Date:** 2026-12-01

## Context
The host's sound plays on the viewer and the host's speakers are muted
meanwhile (ADR 0025). There was no way to turn it off or down. Mac → PC
sound ran about 50 ms behind the picture, and nothing said where the time
went.

## Decision
- **Sound menu in the viewer bar** (Windows and Mac): Sound on, Sound off,
  and the volume (100, 75, 50, 25, 10 %). The volume is applied on the
  viewer only (it scales what the player reads from its ring). The choice is
  kept for the next session (`viewer-sound.txt`; Mac: `soundOn`,
  `soundVolume`).
- **Off means silent on both machines** by default (the user's choice).
  Settings → "Sound off in the viewer" → Play on the host sends it to the
  host's own speakers instead.
- **Protocol v21, `Sound` (type 30)**: the viewer says where the sound goes:
  to the viewer, nowhere, or the host's speakers. The host stops sending for
  either of the last two (core `AudioOut::send` drops the frames), and its
  capture puts the speakers back for the third, muting them again if the
  sound comes back on. The service passes it to the clipboard helper, which
  captures the sound (`SOUND_MODE`, every second while not "to the viewer",
  so a helper that starts late follows too).
- **Measured, both sides**: hosts report how long after a frame's last
  sample they hand it on (Windows: WASAPI's own capture time; Mac:
  ScreenCaptureKit's), and both viewers report sound against picture
  averaged over the session ("A/V ... on average"), with the sound queued.
- **Trial `soundlow`** (Tune key 10, viewer only): Windows' low-latency
  shared mode at the device's smallest period. Off by default; the results
  say why it wasn't used when the device has nothing shorter than 10 ms.

## Not done (yet)
- The viewer's playout target (20 ms) is held at its lowest point in each
  10 ms cycle, so about 33 ms sits queued on average. Holding the average
  instead would take about 10 ms off, but leaves little margin before a gap,
  and "never choppy" comes first. LATER: decide from real sessions' numbers.
- Where Mac → PC loses the rest: the new Mac host line (ScreenCaptureKit's
  hand-over) answers it.
