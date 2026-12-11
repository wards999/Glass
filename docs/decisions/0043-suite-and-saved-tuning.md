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
