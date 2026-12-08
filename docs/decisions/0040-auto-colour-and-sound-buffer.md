# 0040: Colour and sound buffer that choose by themselves (trials)

## Context
Settings had grown to fourteen choices that hardly anyone changes (the
user, 8 Dec: "what we really need is a good solution that self adjusts").
Seven went in m5-test119 with the choice that won. Two need judging per
session: colour (4:2:0 is faster, 4:4:4 has the sharpest text) and the
sound buffer (lowest delay, or steadier on a link that pauses).

## Decision
Both get "Auto (trial)", off unless chosen, decided in core on the viewer
so both apps behave the same:
- **Colour** (`colourauto`): starts in 4:4:4 (when both ends can); 4:2:0
  while rate control holds the video below 30 Mbps; back to 4:4:4 after
  15 s with no limit or one of 60 Mbps or more. Each choice holds at least
  10 s (a switch costs a new picture). It uses the existing SetMode (as the
  bar's colour switch), so no protocol change.
- **Sound buffer** (`audio::BUFFER_AUTO`): the lowest delay; the steadier
  buffer from a second gap within 60 s of the last; back to the lowest
  delay after 2 minutes without one.
- Each says what it did in the viewer's results.

LATER: colour by what's on the screen (4:2:0 for motion, 4:4:4 for text),
which needs the host's view of it.

## Consequences
- Once the real sessions show they hold up, Auto becomes the default and
  the two settings go.
- On a good link auto colour is 4:4:4, which adds encode time over 4:2:0
  (loopback: delay p50 about 3.5 ms more); judge that against sharp text.

## Update, 8 Dec 2026 (the user's decision)

- Colour stays the user's choice, always: Fast (4:2:0) or Full colour
  (4:4:4), in Settings and in the viewer's bar. The Auto colour trial is
  gone from both apps. Core's `colourauto` and its FFI stay unused for now;
  LATER: remove them.
- The sound buffer is automatic, with no setting: both apps use Auto.
  `glass connect` defaults to it too (`--sound-steady` / `--sound-lowest`
  fix it for tests).
- Resolution stays the user's choice (the view options); no automatic
  resolution.
