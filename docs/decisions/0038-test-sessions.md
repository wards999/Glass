# 0038 — Test sessions started from another machine

**Status:** accepted · **Date:** 2026-12-08

## Context
Testing Glass both ways between the user's three machines (QUIETPC22, QUIETPC
and the Mac) needed someone at each one to start a viewer session, then
read its results back. Only the PC running Claude could start its own
sessions; the Mac's viewer and QUIETPC's could only be tested by hand. Wi-Fi
differs from minute to minute, so tests are most useful when run often and
in every direction.

## Decision
- **A test request** (protocol v23): a paired device asks a machine's Glass
  to start a viewer session to a host (a third machine, or back to the one
  asking) with Glass's own settings: seconds, scorecard (the moving test
  scene), colour, Wi-Fi pauses, sound buffer, view. Nothing else can be
  asked: no commands, no files. The request rides the same paired,
  encrypted connection as `glass results` (v16): a `Hello` with `CAP_TEST`,
  then one `TestRequest`, answered with a `TestReply`; no session starts on
  the connection itself.
- **Who may ask:** only a device paired as a viewer of the machine, which
  can already view and control it, so this adds no reach.
- **Off unless allowed** on each machine (Settings → Test sessions: Allow
  from paired devices; the user's choice of default). Off, a request is
  answered "not allowed".
- **Where it runs:** the Windows app (or `glass host`) starts `glass-cli
  connect …` beside itself; the Glass service starts it in the signed-in
  user's session, with that user's identity and paired devices (as their own
  Glass window would view); the Mac app opens its viewer window as if
  Connect was clicked, and stops it after the asked time. The clipboard is
  off in test sessions.
- **Results:** the session's results carry "test ID: started from another
  machine". `glass test VIEWER HOST [options]` on any PC sends the request,
  reads the viewer's results (`glass results`) until that session has
  ended, then the host's, and prints the lines that matter; `--ab` runs give
  up quickly and wait them out by turns, `--repeat N` more of them.

## Consequences
- The Mac viewer doesn't score the scorecard; with `--scorecard` it asks for
  the moving test scene and reports its own numbers (lost frames, stalls,
  pauses) for about 40 s.
- A machine already viewing or hosting can't take a request (it answers
  busy, or the asker times out).
- For QUIETPC (the service) to view another machine, its user's Glass must
  be paired with that machine as a viewer once, as for any session.

## Update, m5-test159 (12 Dec 2026)

- The Mac viewer scores the scorecard as the Windows viewer does: the same
  core code (`glass_score_*`, wrapped by GlassKit's `ScorecardRun`), fed
  from its decode loop, present handler and display link; the session
  ends when the scorecard is done (150 s backstop). Its results carry the
  same "sharpness:", "delay:", "smoothness:", "video:" lines.
- `glass suite HOST` also runs the other way: HOST views this PC with the
  scorecard (`glass test HOST here --scorecard`), as one more column, "HOST
  views this PC" (part `back` of `--only`). HOST must allow test sessions;
  it uses its own saved tuning (`--try` values are this viewer's only).
- m5-test160: the other direction runs by default only when HOST is a Mac
  (QUIETPC runs headless, so it never views); `--only back` asks any.

