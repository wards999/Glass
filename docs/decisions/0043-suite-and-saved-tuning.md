# 0043: One test suite for every workload, and saved tuning

Status: accepted (m5-test140, 2026-12-11)

## Context

Glass's goal is the smoothest remote desktop for everything at once:
desktop text, browsing, photos, video, games and sound. Through m5-test139
each was tuned on its own. Photos got sharper (m5-test135..138), then a
YouTube video on QUIETPC stuttered, possibly from the same sharp copies.
Each new value also needed a new build: over 139 test builds, and the
CI minutes ran low.

## Decision

1. **`glass-cli suite HOST [--try "name=v1,v2 ..."]`** runs every workload
   for each setting and prints one table, flagging (`!`) any row worse
   than the first setting beyond a noise allowance:
   - the scorecard (ADR 0033), one session a setting (`connect --set`):
     desktop text sharpness, scrolling (the stand-in for games), the
     30 fps video part, typing delay, typing while copying, file speed,
     and sound: the host now plays a quiet test tone (`TUNE_TEST_SOUND`)
     through Windows, so the sound part goes the way a video's does;
     the viewer measures it at zero volume;
   - the photo test (ADR 0042) in JPEGView;
   - the browser test: a long page of text and detailed photos in Edge on
     the host (`TUNE_PHOTOS` = 3), paged with Page Down/Up, scored the
     same way, plus the longest wait for a new picture while it scrolls.

   The photo and browser parts run every setting in one session each.
   The full output of each part is saved as `suite-<time>.txt` in Glass's
   folder.
2. **Saved tuning: `glass-cli tune name=value ...`** (`--reset`, `name=-`)
   writes `tune.txt` in Glass's folder. The viewer sends those values at
   the start of every session, from the CLI and the Glass window alike.
   A `--try` trial's own values win for that trial. The Windows host now
   honours `Tune` in every session, not only test ones. Only a paired
   viewer can send them, and it already controls the host fully.

## Consequences

- Tuning no longer needs a build: find a setting with the suite, keep it
  with `tune`. A release is needed only for new code. A later release
  makes the kept values the built-in defaults.
- Host-side settings travel with the viewer: the Mac viewer doesn't send
  saved tuning yet, so the Mac gets the built-in values.
- Games are covered only by the scorecard's full-rate scroll; a real
  game's frame timing and mouse input aren't automated.
- The browser test needs Edge on the host (it comes with Windows).

## Update (m5-test141/142): the first setting found this way

The suite found QUIETPC's GPU idling (P8, 300 MHz) between changes.
`gpuawake` (texture copies on its own device) at 64 was better on nearly
every row over two runs; 4 and 16 (half awake) made scrolling worse. The
user asked for it to adjust on the fly, so since m5-test142 it is
automatic and the default: awake while the session is in use, idle
after 30 s with no input and no change on screen. A new default in code,
not a saved value: it helps every viewer, the Mac included.

Update (m5-test144). A clean search on fixed levels (StarDesk closed; an
earlier run with it connected was void) found 12 the lowest level that
keeps QUIETPC's 2060 fully awake (P0 99 %, ~41 W); 6-10 half awake, and
scrolling worse. The automatic level is now 12, and its level, idle time
and "big frame" are settings (`awakelevel`, `awakeidle`, `awakebig`).
The same build makes the photo-softness after one Wi-Fi blip searchable
rather than fixed: `ratepeak` (cut from the recent peak, not the last
tick), `rateclimb` (climb back fast while the screen is still) and
`sharpsend` (full-quality sharp copies when they'd arrive in time). All
unset by default: the suite finds their values, and a value becomes a
default only once it is no worse anywhere.

Update (m5-test145). On QUIETPC the automatic keep-awake never idled: the
screen changed ~8 times a second with no input, in frames over the 20 KB
rule, and the results couldn't say where. The host now reads Desktop
Duplication's changed rectangles: its results report how often, how much
and where the screen changes, and "in use" is a frame changing 0.5 % of
the screen or more (`awakearea`), so a caret or tray icon doesn't keep the
card awake but video, scrolling and games do. The browser test uses the
host's default browser (the user's is Brave), not Edge.
