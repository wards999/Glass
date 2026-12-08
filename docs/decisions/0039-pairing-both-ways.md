# 0039: Pairing works both ways

## Context
ADR 0010 made a pairing grant one direction: typing B's PIN on A let A view
and control B, and nothing else. To view A from B the user paired a second
time, with A's PIN typed on B. With three machines that is six PINs, and a
missing second pairing shows up later as a PIN prompt in the middle of
something else (a test session on QUIETPC waited on one nobody could see,
8 Dec). SPEC §7 already says a pairing "covers both directions".

## Decision
- One pairing grants both roles on both machines: each stores the other as
  *host* (I may view it) and *viewer* (it may view and control me).
- The PIN still proves the same thing: the user has both machines in front
  of them (shown on one, typed on the other), so both are theirs.
- Forget still removes the device, both ways, on the machine where it's
  used. Removing one direction alone isn't offered.
  LATER: a per-device "may view this machine" switch if it's ever wanted.
- No protocol change. A pairing between a new build and an older one is
  still one-way on the older machine's side.

## Consequences
- A machine that was paired one way before keeps that until it is paired
  again (or the other one pairs with it).
- Pairing is now worth more to an attacker who learns a PIN: they could
  view the machine that typed it, as well as the one that showed it. The
  PIN's limits are unchanged: valid 2 minutes, a few tries, then locked.
- On a PC with the Glass service, the service and the signed-in user have
  separate identities (ADR 0017): pairing with one doesn't pair the other.
