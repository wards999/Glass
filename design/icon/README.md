# Glass icon

The design (2026-12-06, replacing the 2026-12-02 green monitor outline, which
the user found boring): two glass screens on a violet (#6D28D9) to cyan (#06B6D4)
pane, one machine seeing another (a pointer, tried first, was confusing).
Each is a white frame round a frosted, see-through pane; the one behind shows
through the front one, which has two shines.
`scripts/make-icons.py` draws it and exports `.icns` (Mac), `.ico` (Windows)
and the window/tray `.rgba` files; at 32 px and below it draws just the front
screen with a thicker frame. glass-cli.exe's icon adds a ">_" badge.
`glass-icon-256.png` is the preview. `glass-icon.svg` and the drafts are
earlier designs, kept for reference.
