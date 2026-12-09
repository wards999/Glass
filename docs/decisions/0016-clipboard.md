# 0016 — Clipboard sharing: text, pictures and files (M5c)

**Status:** accepted · **Date:** 2026-11-22

## Context
M5c covers clipboard and files. The user asked to start it ahead of the
M3f close-out. Step 1 is the clipboard: text and pictures, both ways,
between any pair (PC↔Mac, PC↔PC).

## Decision
- Items go over the session's TLS control connection as `ClipChunk`
  messages (protocol v8), not over UDP. They need to arrive whole, they are
  rare, and the connection is already encrypted and paired.
- Two kinds only: UTF-8 text (`\n` line endings) and PNG. Each side
  converts to and from its own formats: Windows CF_UNICODETEXT,
  "PNG" and CF_DIB; Mac public.utf8-plain-text, public.png and TIFF. Rich
  text (RTF/HTML) waits: plain text covers most pastes, and rich text needs
  per-app testing.
- Chunks of 60 KB are written one frame at a time from a helper thread, so
  pings, pointer shapes and the rest keep flowing while a large screenshot
  goes. Items over 16 MB aren't sent.
- The hot paths only swap an item through a slot. On Windows a clipboard
  thread per session watches the sequence number and reads, encodes and
  writes. On the Mac, main-thread pasteboard polling runs every 150 ms, with
  TIFF→PNG done off the main thread.
- No echo: each side remembers a hash of the last item it sent or put on
  the clipboard and doesn't send that again. This also stops loops when
  both ends share one clipboard (a loopback test on one PC).
- The viewer sends what is on its clipboard when the session starts, so
  copying and then connecting works. The host doesn't, so connecting doesn't
  overwrite the viewer's clipboard.
- A Clipboard switch (Shared/Off) in Settings on both apps, on by default.
  The Windows service learns it from `C:\ProgramData\Glass\control\no-clipboard`.

## Pictures and files go only when pasted (m5c-test3 feedback)
- The first file build sent everything when copied, which wastes the
  network on every copy. Now text still goes at once (small), but a picture
  or files are only **offered**: a few bytes (a size; names and sizes). The
  other side puts a promise on its clipboard and asks (`FileRequest`) only
  when an app pastes; the data comes then. This is how Remote Desktop
  works.
- Windows: pictures by delayed rendering (`WM_RENDERFORMAT`). Files as
  **virtual files** (`FileGroupDescriptorW` + `FileContents`, a COM data
  object), because Explorer reads a plain file list (CF_HDROP) the moment
  it's on the clipboard, to dim cut files: a promised CF_HDROP was fetched
  at once. With virtual files Explorer asks for contents only when
  pasting, and shows its own copy progress.
- Mac: lazy `NSPasteboardItem`s (a data provider). While a paste waits, the
  main run loop keeps turning, so the viewer keeps drawing.
- Promises are marked: a Glass marker so no Glass reads one back (that
  would fetch it), plus the standard "don't monitor" flags for clipboard
  history and clipboard managers (`ExcludeClipboardContentFromMonitorProcessing`,
  `org.nspasteboard.TransientType`).
- No size limit any more: copying is free. The paste waits for the data
  (about 2 minutes per GB at the current pacing), with progress in the
  viewer. LATER(M5c): stream each file's contents as it arrives instead of
  fetching the whole copy first.

## Files
- Pasted files land under a Glass folder first:
  - the viewer: `%TEMP%\Glass\clipboard-viewer` or the Mac's temp folder
  - the host: `clipboard-host`
  - the Windows service: `C:\ProgramData\Glass-clipboard`, which the
    signed-in user can read
  Once every byte is there, the clipboard holds them as files, so a normal
  paste copies them out. Windows marks them as a copy, so a paste never
  moves them.
- The file list goes first as a clipboard item (kind 3), then each file's
  bytes as `FileData`. TLS already guarantees integrity, so there's no
  separate hash. Sizes are checked and a broken transfer is dropped whole.
- One sender thread per session. A newer copy replaces anything not yet
  sent; a request for an older offer gets `FileCancel`.
- **Speed adapts to the picture (v9, m5c-test8 feedback).** The fixed 60 Mbps
  made a 1 GB paste take 2 min 20 s, against 2 min 7 s for Remote Desktop.
  Now the viewer steers it every 0.25 s (`RateControl`). The main signal is
  the video frames' own network time (from the host's send time, through
  clock sync, to their last packet). Each tick it takes the frames' average:
  4 ms over the quiet baseline (the lowest tick average of the last 10 s)
  halves the speed, 2 ms over holds it. A single frame halves it only when
  30 ms over. A lost frame, late packets or a round trip 10 ms over its
  baseline also halve it. Otherwise it rises by 15 % while a copy is moving,
  1–60 MB/s. With nothing moving it drifts back to the start (7.5 MB/s), so
  a copy never starts at full blast. The viewer sends the speed to the host
  (`FileRate`) for files going its way.
  - m5c-test9 steered by the round trip alone, twice a second: much faster
    than before, but frames queued to 26 ms p99 behind the copy.
  - m5c-test10 halved on any single frame 5 ms over the baseline. Lone Wi-Fi
    blips that size are routine, so a 1.3 GB copy (m4-test3) sat near the
    1 MB/s floor and took 17 min. Since m4-test4 it watches the average.
- In the service, the clipboard helper's messages go to the viewer's
  connection from the clipboard pipe's own thread, never through the loop
  that forwards video frames. In m5c-test9 a frame waited 58 ms there behind
  a file chunk.
- **Pastes stream (Windows).** Each file's contents go to Explorer as a
  stream that hands over bytes as they arrive, so Explorer's copy window
  moves with the transfer.
- **The Mac can't stream a paste.** Finder's Cmd+V reads the files
  synchronously and shows a beachball until they're all here (m4-test6:
  1.37 GB, 44 s). File promises would avoid that, but developers report
  that Finder doesn't honour them on paste, only on drops. So while a paste
  waits, Glass shows a small floating panel at the top of the screen: from
  whom, MB so far, %, speed, time left, and "Finder waits until it's all
  here". It appears after 0.3 s, on host and viewer alike, and the viewer
  sees it in the picture too. LATER: dragging from the viewer onto the
  Mac's desktop, with file promises, for a real Finder progress window.
- At most 10 000 files and folders a copy. A copy that can't be listed
  (too many, or a file that can't be read, e.g. a cloud-only file) isn't
  offered; the results say why.
- Received paths are made safe: no `..` or absolute paths, and Windows'
  reserved names and characters are replaced. Older received copies are
  deleted when a new one arrives; the latest stays so it can still be pasted.
- Files that are already inside a Glass clipboard folder are never sent
  back. This avoids ping-pong, including in same-PC tests.
- The viewer shows progress ("Sending files to … 45%") in its notice box,
  even with the stats off.
- LATER: drag and drop onto the viewer.

## Consequences
- Both ends must update together (v8), as usual.
- Text is preferred when an app offers both text and a picture
  (spreadsheet cells).
- A receiver with the clipboard switched off still gets sent files it then
  ignores. LATER: tell the other side.

## Update, 9 Dec 2026: copied files announce themselves on the Mac

Copied files on the other computer now bring up a popup on the Mac ("“NAME”
copied on QUIETPC22. Save it on this Mac?" with Save… and Not Now); Save…
asks for a folder and brings them over. Edit > Save Copied Files… stays as
a backup. With "Only when pasted", Finder offers no Paste (every way of
answering its right-click tried, m5-test104-126), so the popup is how files
come over. Core now keeps a files offer that arrives before the receiving
side accepts files (the other side offers its clipboard as the session
starts) and offers it once it does: m5-test126 lost those, and Save then
reached an ended session's copy ("couldn't be saved").
