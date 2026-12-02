# 0037 — Game mouse: relative movement while a game holds the pointer

**Status:** accepted (as a trial, off by default) · **Date:** 2026-12-02

## Context
Glass sends the pointer as a position on the picture. That suits the desktop
and games played with a visible pointer (pool), but not games that turn the
view as the mouse moves (first-person and third-person games). They hide the
pointer, keep it in place, and read the movement. Sent positions stop at the
edge of the picture, so the view stops turning there, and some games get
almost no movement.

## Decision
- **Protocol v22.** Input datagrams can carry running totals of the movement
  instead of a position (flags bit 1, the same 4 bytes). The host injects the
  difference from the last total it saw, so a lost datagram loses no
  movement, and no events need repeating. While in this mode, buttons are
  ButtonHere (kind 4) events: they press where the host's pointer is, with no
  jump. Hosts inject the movement as a mouse would: SendInput without
  `ABSOLUTE` on Windows, and a mouse-moved event with deltas on the Mac.
- **When it switches.** A Windows host reports "captured" (CursorVisible
  bit 1) while its pointer is hidden and confined by `ClipCursor`. Games
  that read movement do both. Video players and typing only hide the
  pointer, so they don't trigger it. The viewer switches when the host says
  captured, the setting is on, and its window is in front. It switches back
  when any of these stops being true: the game shows its menu, the user
  switches away, or the user presses the shortcut.
- **Viewers.** On Windows: raw mouse input, with this PC's pointer confined to
  the picture. Injected input is ignored, so a host on the same PC can't loop
  it. On the Mac: the pointer is detached from the mouse
  (`CGAssociateMouseAndMouseCursorPosition`) and hidden, and NSEvent deltas
  are sent.
- **Opt-in.** Settings → Game mouse; off by default as a trial. While viewing,
  Ctrl+Alt+Shift+M (Windows) or ⌃⌥⌘M (Mac) turns it on or off.

## Consequences
- A Mac host never reports captured (macOS has no confinement API that games
  share), so game mouse on a Mac host is manual only. It currently can't
  turn on there, because the viewer waits for captured; that's acceptable
  for now.
- Games that only re-centre a hidden pointer without confining it won't
  switch automatically.
- Movement isn't accelerated on the viewer side on Windows (raw counts). The
  Mac sends macOS's accelerated points; the game applies its own
  sensitivity.
