# 0044: Updates on request, never by themselves

Date: 2026-12-12. Status: accepted (the user's decision).

## Context

Every build has been installed by hand on each machine (unzip or dmg, then
"Update service" on a PC). The user asked for a way to update, but said a new
build must not install unless they choose it.

## Decision

- A **Check for updates** button (PC: Settings > Updates and the tray menu;
  Mac: Glass > Check for Updates…) makes one request to GitHub's releases
  list. Nothing is downloaded until **Update now**.
- No background checks, no scheduled checks, no automatic installs. A
  measurement can't be disturbed by an update.
- The newest non-draft release newer than the running build
  (`mN-testM`, compared numerically) with this platform's file is offered
  (`core::update::pick`, shared by both apps).
- The download must match the SHA-256 GitHub publishes for the file
  (`digest`), or nothing is installed. Because the user presses the button
  each time, no separate release-signing key is needed for now.
- PC: Windows' own curl.exe and tar.exe fetch and unpack into
  `%LOCALAPPDATA%\Glass\updates`; with the service installed the new
  glass-cli runs `service install` as administrator (Windows asks), which
  copies the build to Program Files (renaming in-use files to `*.old`, removed
  next time) and restarts the service; the new Glass then starts and the old
  one quits. Without the service the new Glass starts from the download
  folder. `glass-cli update` checks only.
- Mac: URLSession fetches; the dmg is mounted read-only, Glass.app copied
  beside the running one, `codesign --verify` must pass, then swapped in and
  relaunched. Same signing identity, so Screen Recording and Accessibility
  carry over. If the folder isn't writable, it says to drag it in by hand.

## Consequences

- Updating is two clicks (plus the Windows administrator prompt with the
  service) instead of unzip/drag/install.
- The first update that can be tried end-to-end is from m5-test157 to the
  next build.
