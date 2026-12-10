# 0041: A being-viewed notice on the host's own screens

Date: 2026-12-09. Status: accepted (the user's request).

## Context

Someone sitting at a host may not know it's being viewed and controlled:
Glass said so only inside its own window, and with the virtual display
(ADR 0030) the PC's own monitor went dark, with no clue why. The user wants
a safety net for the person at the real computer.

## Decision

- While a viewer is connected (not for the scorecard's test scene), the
  host shows a notice on its own screens, always: no setting.
- The viewer never sees it: Windows marks its windows
  `WDA_EXCLUDEFROMCAPTURE`; the Mac's capture excludes them by title
  (`BeingViewedNotice.title`).
- With the virtual display, this PC's own screens now stay on beside it
  (the virtual display is the main screen at 0,0, with the desktop; the own
  screens keep their arrangement to its right; nothing saved, Windows'
  saved layout comes back at the end). Each own screen is covered by a
  curtain: who is viewing, and a Disconnect button (the in-app host ends
  the session; the service's helper asks the service, which says Bye). If
  Windows refuses the layout, the virtual display is alone as before, and
  the results say so.
- Without it (the viewer sees this screen), and on the Mac: a banner at the
  top of each screen that clicks through, since the viewer's clicks land
  where they can't see it. macOS also keeps its own recording indicator.

## Limits

- Windows draws nothing over the lock screen or a UAC prompt.
- A game in exclusive full screen may cover the banner.
- Screens added mid-session get no notice until the next session.

## Update, 10 Dec 2026: the PC's own screen goes off again

Keeping the PC's own screens on beside the virtual display cost speed: on
QUIETPC (RTX 2060, mostly at idle clocks) the slowest 1 in 100 encodes went
from 14-21 ms to 57 ms (waiting for the GPU 2-8 ms to 32 ms), and pictures
sharpened late or not at all. The user: if an extra screen slows things
down, it's the wrong approach (speed first). So with the virtual display
the PC's own monitor is off while viewed, as before; the curtain has
nothing to cover and isn't shown. The banner (the viewer sees this PC's own
screen) and the Mac's banner stay.
