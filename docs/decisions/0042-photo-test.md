# 0042: The photo test

Date: 2026-12-10. Status: accepted (the user: "can you automate it with
sample images?").

## Context

Photos viewed on QUIETPC (in JPEGView, its default viewer) sharpened about
a quarter of a second late, and some never did, while the scorecard
(ADR 0033) passed: 6 of 6 sharp, p50 97 ms. The scorecard swaps still test
cards; real viewers draw a photo in steps (JPEGView shows a quick version,
then redraws it with finer resizing), and one guess is that the redraw
costs less than the 100 KB of changes a quality frame waits for. Each
guess cost a build, and the user found that too slow.

## Decision

- `glass connect HOST --photos [--try "minkb=100,20 sharpafter=250,120"]`
  (Windows viewer, Windows host): one session on the host's real screen.
  The viewer copies nothing and opens nothing itself: it asks the host to
  copy a few of Windows' wallpaper photos into `%PUBLIC%\Glass\photos`
  (`Tune` 18), opens the first with Win+R in the host's default image
  viewer, then flicks with the arrow keys, 6 a trial, each held 2.8 s.
- Scoring: 2 s after each flick the viewer asks for the last picture again
  near-lossless (QP 8, `Tune` 17), and scores the pictures before it
  against that (a centre crop of the luma): time to 45 dB, or never.
- `Hello` cap 64 (`CAP_TRIALS`): `Tune` values count on the real screen,
  as in a scorecard session. New trial keys: 15 `minkb` (the quality
  frame's threshold, default 100 KB), 16 `sharpafter` (the stillness that
  makes a frame a new picture, sent sharp at once, default 250 ms).
- Trials change in the same session as they go (the host reads `Tune`
  values live), so a run of several needs no reconnects and no builds.

## Limits

- Windows hosts only so far; the Mac host ignores the keys (the report
  says no reference came).
- It measures what the viewer decodes, not what reaches its screen (the
  scorecard's present timing covers that).
- Typing assumes a layout where `%`, `/` and letters sit where they do on
  US and UK keyboards.

## Update (m5-test132)

- First runs on QUIETPC (local viewer build, Windows' wallpapers): every
  photo arrived already sharp, 147-280 ms after the flick, whatever
  `minkb` (100/30/10), `sharpafter` (250/100) or `wait` (60/20). The wait
  is before the photo shows at all. But the wallpapers are smooth, easy
  to compress; the user's photos that stay soft are detailed.
- So `--photos` now uses detailed 2700x1800 JPEGs drawn on the host (`Tune`
  18 = 2: fine ridged texture everywhere, hard edges, grain; ~2.3 MB each
  at Windows' JPEG quality 0.9), in `%PUBLIC%\Glass\photos-detail`, made
  once and kept. `--photos-wallpapers` keeps the old set.
- The run ends with Esc, not Alt+F4: when the photo hadn't opened, Alt+F4
  closed Glass's own window on QUIETPC.
- The reference is the last picture more than 20 ms after asking (it was
  the first after 250 ms; on a still screen nothing came after the
  reference itself). The report also gives when the photo was first there
  (30 dB), and how much later it was sharp.
- `GLASS_PHOTO_DUMP=<folder>` saves each reference as a PGM.

## Update (m5-test133): the user's own photos, sent automatically

- `--photos-own FOLDER` (a folder on the viewer, 4-8 pictures: jpg, png,
  webp ...): the viewer copies them as p01.<ext> ... and sends them at the
  start through the session's file copy, as a paste would; the host keeps
  them in `%PUBLIC%\Glass\mine` (emptied at the start of each trials
  session) and the run opens p01 once they're all there. Nothing to copy
  by hand. A host before m5-test133 doesn't take them: the viewer gives up
  after a minute.
- In a trials session (`CAP_TRIALS`) file messages stay with the session's
  link, as in a scorecard session: the host's clipboard isn't involved.

## Update (m5-test134): what the detailed photos found

- Detailed photos stopped at 41 dB because the viewer's rate control backed
  off on each photo's own burst (no loss; the frames after the big one
  queue behind it for a tick or two), and a limit makes the host's still
  picture coarser. Trial `rateticks` (`TUNE_RATE_TICKS`, the viewer's own:
  hosts ignore it) sets how many 100 ms ticks the delay must stay high;
  4 and 6 gave 6/6 sharp, the default 2 gave 3/6. Each rateticks value
  starts from no limit so trials don't inherit each other's limit.
- The photo test keeps the viewer's clipboard out (as the scorecard does).

## Update (m5-test135): defaults from the photo test

- `GLASS_PHOTO_DUMP` also writes timeline.txt: every frame of every flick
  with its time and dB against the reference. It showed three causes, each
  now changed by default: a single frame of 10 KB or more earns a quality
  frame (`REFINE_BIG_FRAME`; the 100 KB total stays); rate control backs
  off after 4 ticks over, not 2; navigation keys (arrows, Page Up/Down,
  Home, End) don't hold the quality frame back, typing still does
  (`InputAction::is_typing`). Detailed photos on QUIETPC: 2/6 -> 6/6
  sharp, p50 458 -> 331 ms.

## Update (m5-test137): the photo's own frame sharp (trial)

- With m5-test136 every detailed photo on QUIETPC ended sharp, but the
  timeline still showed it coarse (~27 dB) for ~120 ms first. A flick's
  first change is JPEGView's title; the first-sharp rule (the frame after
  a still spell goes sharp) spends itself on that, and the photo, 20-40
  ms later, waits for the refine. Trial `sharpbig` (KB): within 200 ms of
  that first change, the first frame at least this big gets its quality
  frame right behind it. Off by default. Here (this PC as its own host,
  whose viewer changes the photo first) it changed nothing, as expected:
  sharp p50 177 -> 171 ms.
- On QUIETPC (m5-test137): the coarse frame on screen 104-134 ms off,
  48-60 ms at 10 KB; scrolling unchanged. Default 10 KB since m5-test138.
  The rest is the quality frame's own encode and ~2 MB on the link;
  not sending the coarse frame at all would break the reference chain.
