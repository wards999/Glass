# 0033: The scorecard

## Context
Rounds of tuning were judged by feel ("sharper after about half a second",
"some cards didn't animate"), with numbers that mixed motion and idle time.
SPEC §0 has measurable targets; nothing measured them the same way twice.

## Decision
A scorecard session: the viewer sets `CAP_SCORECARD` in `Hello`, and the host
streams a fixed test scene (`core/src/scorecard.rs`) at the viewer's size
and refresh in place of its screen. The scene and the scoring live in core,
so both hosts draw the same pixels and any viewer scores them the same way.

- **Scene (33.5 s):** 3.5 s warm-up (card 0, plus a barcode of the scene's
  age in ms), six changes of a grey text-heavy test card 2 s apart, 10 s of
  the card scrolling 3 rows a frame at the viewer's refresh, 10 s of a still
  card whose 64-pixel marker changes with every input packet.
- **Clock:** the viewer finds scene time 0 as the median of capture time
  minus the barcode's age over the warm-up's frames; a second barcode row
  holds the inverse, and a reading counts only if both agree (m5-test37: in
  QUIETPC's blurry 4:4:4 warm-up a misread, taken as the earliest, put every
  card against the wrong one: 15.6 dB). Input packets can't mark the start: heartbeats send them
  anyway.
- **Sharpness:** the viewer copies each decoded still picture's luma back and
  computes PSNR against the original (the card is grey, so BT.601 and
  BT.709 give the same Y). Time from a change's first frame to the first
  present at ≥ 45 dB; target ≤ 150 ms.
- **Smoothness:** presents while scrolling (after 0.5 s): refreshes without a
  new picture per 1000 (target ≤ 1), interval sd (< 1 ms), p99 (< 1.5
  refreshes).
- **Delay:** the viewer presses or lets go of F24 every 100 ms (an event: a
  host counts a pointer move alone as nothing to show); input ->
  screen of the marker frames (target p50 ≤ 30 ms, p99 ≤ 60 ms).
- **Output:** one PASS/FAIL line per target in the viewer's log (fetched with
  the results), `glass connect HOST --scorecard`.

## Consequences
- The real desktop isn't measured (its content varies); the scene is a fixed
  stand-in: small text, 1-pixel patterns, a grainy gradient.
- Luma only: 4:4:4's chroma isn't scored yet. LATER: a colour card.
- F24 is pressed and let go on the host while scoring (nothing answers it).
- Mac viewer scoring LATER; the Mac host draws the scene.

## First results and what they changed (m5-test37 → m5-test40)
- Mac host 4:2:0 passed sharpness (all changes at 45 dB in 83 ms) and delay
  (25.6 / 29.3 ms); its 4:4:4 was blurrier (40.8 dB at best) and slower
  (18.5 ms a frame against 12.6). Mac hosts now start in 4:2:0; the viewer's
  colour toggle still asks for 4:4:4.
- The PC host's quality frame at QP 18 peaked at 44.2–44.8 dB: now QP 16
  (both hosts, `still_qp`), and 100 ms after the last change (was 200; the
  changes whose first frame wasn't sharp took 219–243 ms). Loopback 4:4:4:
  6 of 6 at 45 dB, worst 148 ms: PASS.
- No host here encodes a full-screen 2560x1440 change 165 times a second
  (RTX 2060 4:4:4 18 ms a frame, the Mac 12.6–18.5 ms). The PC host now
  lowers its frame rate in even steps (the viewer's refresh, half, a third)
  when encoding takes over 80 % of the gap for 0.3 s, and the scorecard
  judges smoothness at the steady rate reached, which its line states.
- The Mac viewer's present margin adapts (3–8 ms) to presents that miss.

## Trial values in one run (m5-test43, protocol v18)
Tuning by one build per guess doesn't end. A scorecard session can carry
trial values (`Tune`: the quality frame's QP, its waits after a change and
after input, the frame-rate lever's threshold), honoured only in scorecard
sessions. `glass connect HOST --scorecard --try "qp=14,16 wait=60,100"`
runs one session per combination (at most 6, about 4 minutes), prints them
side by side and names the one to keep: the first that passes every line,
else the one with the fewest fails. That one becomes the default in one
build; SPEC §0's "Good enough" (three passes in a row) closes the area.
Loopback check: QP 14 put all 6 changes at 45 dB, QP 18 only 2.

## The file part (m5-test44)
After the delay part, 100 MB each way through the session's own clipboard
link: the viewer asks for the host's test file (`Tune` key 5, the MB), the
host writes it to its temp folder and offers it as a copy would, and the
viewer fetches it as a paste would (down); then the viewer offers its own
file and the host takes it the same way (up). Timed from the fetch (down)
and from the offer to the last data sent (up). The apps' own clipboards stay
out of a scorecard session, and the service hands nothing to its clipboard
helper then, so nothing else takes the offers. Temp files are deleted after.
Target (proposed): 30 MB/s each way. Loopback: 21.5 MB/s down (file data
starts at 7.5 MB/s and ramps while the picture stays perfect), 53.3 up.

## LIMIT: when the hardware is why (m5-test45)
Some targets can't be met on some hardware (QUIETPC's RTX 2060 takes 18 ms
for a 4:4:4 frame of this scene; 165 Hz leaves 6). A line that misses now
says which: LIMIT names the piece at its maximum, FAIL leaves it to Glass.
The viewer records each frame's host encode and network time per part:
- smoothness: LIMIT if the encoder's (or the network's) typical time (p50)
  is longer than the gap between frames at the rate reached; occasional slow
  frames are Glass's to absorb, so those stay FAIL (a loopback RTX 4070 at
  p50 3.3 / p99 9.6 ms against a 6.1 ms gap isn't a hardware limit);
- delay: LIMIT if this setup's floor (encode + network + half a frame slot
  + half a refresh typically; all of each at p99) is already over the
  target;
- sharpness: LIMIT only if, on every late change, encoding and sending the
  sharp frame alone took over 150 ms (the wait before it is Glass's);
- file transfer: PASS or FAIL (the link's capacity isn't measured yet).

## m5-test46: the last tuning round
From m5-test45's runs (QUIETPC five times, the Mac once): file data starts
at 20 MB/s and grows 30 % a tick (was 7.5 MB/s and 15 %: most of a 100 MB
copy went on the ramp); frames held by the frame-rate cap count as changes
for the quality frame (they didn't, so a held change could miss it); the
quality frame comes 60 ms after a change (the new per-change timeline showed
them made at +101-118 ms and shown at 128-189 ms at 100); at a lowered rate,
frames go on a grid of exact slots (both hosts; the Mac now has the
encoder's lever too). Loopback after: sharpness PASS (worst 139 ms), delay
PASS, file transfer PASS (34 / 53 MB/s); smoothness at the full 165 fps
still FAIL (80 per 1000 late with 3 ms encodes: Glass's pacing at full
rate). After this round's three runs per host, each line is frozen: PASS,
LIMIT (recorded), or FAIL (a known gap, reopened only if it shows in use).

## m5-test48: the Mac's lever and grid taken out again
m5-test46's Mac scorecard: sharpness, delay and file transfer PASS (40.5 /
41.5 MB/s), but smoothness worse with the lever and grid added there in
m5-test46: 41 fps, 157 late per 1000, sd 18 ms, against m5-test45's 82 fps,
1.3 per 1000, sd 2.8 ms. The Mac's frame timing is back to m5-test45's (the
60 ms quality frame and the keyframe fix stay).

## Update (m5-test136): delay while copying

- The file part now starts halfway through the delay part, so the
  second half's input -> screen answers come while 100 MB is copying
  (down, then up): a new line, "delay while copying" (target p99 <= 60
  ms). The "delay" line is the quiet first half only (about 38 answers,
  not 80). Before, the copy ran after the scene and nothing measured a
  copy and the picture together; a 1.75 GB copy to QUIETPC went at
  4.7 MB/s without the scorecard showing it.

## Update (m5-test139): a video part

- After the scroll, 10 s of the card panning 12 rows a frame at 30 fps,
  every 15th frame held over (a 67 ms gap, as a browser's late frame).
  The line "video": pictures shown of those drawn, how many came more
  than 25 ms off their beat (target <= 10 per 1000, proposed),
  capture -> screen and the host's encode p50/p99/max over the part.
  Why: a YouTube video on QUIETPC stuttered (presents p99 79 ms, encode
  max 205 ms), and nothing in the scorecard was video-like. The delay
  part starts 10 s later.
