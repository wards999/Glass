# Glass protocol

**Version 10 (M4).** FEC on video and receiver reports (v10); clipboard sharing and adaptive file speed (v8, v9); no connection loops; the host says what it is and can do; view modes and stream changes (v5) on top of v4. Paired devices only: mutual TLS 1.3 on the control
connection, every UDP datagram sealed with AES-128-GCM. LAN, IPv4. This file
is the source of truth for packet formats and control messages;
`core/src/protocol.rs`, `packet.rs`, `input.rs`, `seal.rs`, `tls.rs` and
`pairing.rs` must match it. Bump the version on any change. ADR 0010 has the
security design.

All integers are big-endian.

## Identity, TLS and pairing

Each device has a long-lived ECDSA P-256 key and a self-signed certificate,
made on first run. A device *is* the SHA-256 fingerprint of its certificate
(shown to people as the first 8 bytes, `3f2a 91c0 77de 10ab`). Each side
keeps a list of paired fingerprints with roles: **host** (I view it) and
**viewer** (it may view and control me).

Every connection starts with **TLS 1.3** (only), both sides presenting their
certificate. Verifiers check only that the peer signed the handshake with the
key of the certificate it sent; no CA, no name check, no session resumption
or tickets. Right after the handshake each side looks the peer's fingerprint
up in its list, before acting on any message:

- The **viewer** sends `Hello` only to a host it has paired with (role
  host). Otherwise it sends `Bye` and reports "not paired" (it may then pair).
- The **host** answers `Hello` from a fingerprint without the viewer role
  with `Reject(3 not paired)`. Optionally ("ask") it asks its user first and
  sends `Reject(4 denied)` on no.

**Pairing** (viewer's first message is `PairStart` instead of `Hello`):

1. viewer → `PairStart{name}`. The host shows a 6-digit PIN (OS RNG; valid
   2 min; reused for repeat requests while valid) and replies
   `PairReady{name}`, or `Reject(5 locked)`.
2. The viewer's user types the PIN. viewer → `PairPake{X}`: SPAKE2
   (Ed25519 group) side A, password = the PIN, identities
   `"glass-viewer:" ‖ viewer_fp` and `"glass-host:" ‖ host_fp` (each side
   uses the fingerprints *it saw in TLS*).
3. The host counts the attempt **before** answering, then sends
   `PairPake{Y}` (side B).
4. Both derive K. Confirmation: `mac_v = HMAC-SHA256(K, "viewer" ‖ E)`,
   `mac_h = HMAC-SHA256(K, "host" ‖ E)` with `E` = TLS exporter
   (`"EXPORTER-glass-pairing"`, empty context, 32 bytes). viewer →
   `PairConfirm{mac_v}`; the host checks it (constant time): wrong →
   `Reject(6 wrong PIN)` (or `5` if that locked it); right → stores the viewer
   (role viewer) and sends `PairConfirm{mac_h}`. The viewer checks it and
   stores the host (role host), then `Bye`. The viewer reconnects normally.
5. Limits: 3 wrong tries per PIN (then a new PIN), 10 wrong in total and
   pairing is off until the host restarts. Abandoned attempts count.

A man in the middle has to present its own certificate on each side, so the
two SPAKE2 runs use different identities (and different exporters) and fail
unless it guesses the PIN, once per attempt.

## Connection setup

1. The viewer opens TCP to the host's port (default **47800**), runs TLS and
   the fingerprint check above, and sends `Hello`. The host replies `Welcome`
   (or `Reject`). The viewer waits up to 60 s (the host may be asking).
   Both sides derive the media keys from the TLS exporter
   (`"EXPORTER-glass-media"`, context = `session_id` u32, 64 bytes): bytes
   0–31 host → viewer, 32–63 viewer → host.
2. The viewer binds a UDP socket and sends a **punch** datagram to the host's
   UDP port (from `Welcome`, normally the same number). The host sends video
   to the address the punch came from; it accepts punches only from the
   viewer's TCP source IP and with the right session id. The viewer repeats the
   punch every 1 s until video arrives, then every 5 s. A punch from a new
   address makes the host send a fresh IDR.
3. Video flows host → viewer over UDP; input flows viewer → host over UDP on
   the same sockets. Ping/pong, keyframe requests, pointer shape/visibility
   and Bye use the TCP connection. Either side closing TCP ends the session,
   and the host then releases any keys and buttons the viewer was holding.

The host serves one viewer at a time.

## Control messages (TLS over TCP)

Framing (inside TLS): `u16 length` (type + body) · `u8 type` · body. Max
65537 bytes total; everything except CursorShape, ClipChunk and FileData fits in 96.

| Type | Name | Direction | Body |
|---|---|---|---|
| 1 | Hello | viewer → host | `version u8`, `display_w u16`, `display_h u16`, `refresh_hz u16` (the viewer's screen in pixels, 0 = unknown), `scale_pct u16` (its display scaling in percent, e.g. 200 on a Retina Mac; 0 = unknown), `caps u8` (bit 0: can decode HEVC 4:4:4; bit 1: start in 4:2:0; bit 2: results only, below; bit 3: scorecard, below; bit 4: auto resolution, v20), `mode u8` (view mode wanted, below), `seen_count u8`, then `seen_count` × 8 bytes (≤ 8): the machines that currently see the viewer (first 8 bytes of their fingerprints). A host that is the viewer, or finds itself on that list, answers `Reject(7 loop)`. |
| 2 | Welcome | host → viewer | `version u8`, `codec u8`, `chroma u8`, `mode u8`, `width u16`, `height u16`, `fps u16`, `udp_port u16`, `session_id u32`, `host_os u8` (0 unknown, 1 Windows, 2 Mac), `host_caps u8` (bit 0: view modes, bit 1: 4:4:4 switchable, bit 2: scorecard test scene; bit 3: recovers from loss without a keyframe, v20) |
| 3 | Reject | host → viewer | `reason u8`: 1 version mismatch, 2 busy, 3 not paired, 4 denied by the host's user, 5 pairing locked (too many wrong PINs), 6 wrong or expired PIN, 7 a loop. Busy (2): a paired viewer's Hello while the host is in another session, after up to 3 s in case that session is just ending (then it is served instead). |
| 4 | Ping | viewer → host | `seq u32`, `client_ts u64` |
| 5 | Pong | host → viewer | `seq u32`, `client_ts u64` (echoed), `host_ts u64` (host clock when the Ping was read) |
| 6 | KeyframeRequest | viewer → host | — |
| 7 | Bye | either | — |
| 8 | CursorShape | host → viewer | `serial u32`, `width u16`, `height u16`, `hot_x u16`, `hot_y u16`, then `width × height × 4` bytes RGBA (straight alpha, top row first). 1–96 px per side; the host scales larger pointers down. Sent when the shape changes. |
| 9 | CursorVisible | host → viewer | `state u8`: bit 0 visible, bit 1 captured (v22: hidden and held by an app, e.g. a game confining it with `ClipCursor`; the viewer may switch to relative movement). Sent after every CursorShape and when either changes. |
| 10 | HostNotice | host → viewer | `code u8`: 0 none (clears), 1 input blocked by an administrator window in front (UIPI), 2 input blocked by the secure desktop (UAC prompt, lock screen), 3 Ctrl+Alt+Del was sent but the PC's policy doesn't allow it (a few seconds; v22 addition). The viewer shows it even with stats hidden. |
| 11 | PairStart | viewer → host | `name` UTF-8, ≤ 63 bytes (the rest of the body) |
| 12 | PairReady | host → viewer | `name` UTF-8, ≤ 63 bytes; the host is showing a PIN |
| 13 | PairPake | either | SPAKE2 message, 33 bytes |
| 14 | PairConfirm | either | HMAC-SHA256, 32 bytes |
| 15 | SetMode | viewer → host | `mode u8`, `allow_444 u8` (0 asks for 4:2:0, e.g. after 4:4:4 failed to decode). A host that can't change ignores it. |
| 26 | FrameCap | viewer → host | `hz u16`: at most this many frames a second, 0 none (v19) |
| 31 | TestRequest | requester → host | `id u32, addr [16] (IPv6, IPv4-mapped), port u16, seconds u16, flags u8 (bit 0 scorecard, bit 1 4:4:4, bit 2 sound steadiest), pauses u8 (0 give up quickly, 1 wait them out, 2 compare both), view u8 (MODE_*, 255 the viewer's own)`: start a viewer session from the host to `addr`:`port` (v23, `CAP_TEST` connections only, ADR 0038) |
| 32 | TestReply | host → requester | `code u8`: 0 started, 1 not allowed there, 2 busy, 3 couldn't start (v23) |
| 30 | Sound | viewer → host | `mode u8`: 0 the host's sound to the viewer (the default; the host's speakers silent), 1 off (sent nowhere; the host's speakers stay silent), 2 played on the host's own speakers instead (v21). Sent after Welcome when not 0, and on each change. |
| 29 | LostFrames | viewer → host | `good_capture_us u64`: every frame captured after this one (the viewer's last good frame) is lost to it; recover without a keyframe if possible (v20) |
| 28 | HostWake | host → viewer | `count u8`, then 4 × (`mac [6]`, `kind u8`: 1 wired, 2 Wi-Fi): the host's adapters for Wake-on-LAN, sent after Welcome (v20) |
| 27 | Pace | viewer → host | `period_ns u32, shift_us i32`: the viewer's exact refresh period, and how far to move the host's sending (negative: earlier) (v20) |
| 25 | Tune | viewer → host | `key u8`, `value u32`: a trial value (v18; honoured in a scorecard session or with `Hello` cap 64, the photo test; ignored otherwise) |
| 16 | StreamChange | host → viewer | `codec u8`, `chroma u8`, `mode u8`, `reserved u8`, `width u16`, `height u16`, `fps u16`: frames have these parameters from the next IDR on. |
| 17 | ClipChunk | either | `id u32`, `kind u8`, `total u32` (the item's size, 1 B–16 MB), `offset u32`, then up to 60 000 bytes of data. An item is sent as chunks of one `id`, in order (`offset` 0, 60 000, …), and is whole once `total` bytes have arrived. A chunk that doesn't continue the current item drops it. Kinds: **1** text (UTF-8, `\n` line endings), sent when copied and put on the receiver's clipboard; **4** a picture offer (`size u64`, its PNG's size); **3** a files offer (a file list, below); **2** a PNG, the answer to a `FileRequest` for a picture offer. Sent when the sender's clipboard changes, never echoing back what just arrived; interleaved with other control messages. A newer copy replaces anything not yet sent, and only the latest offer can be fetched. |
| 18 | FileData | either | `id u32` (the offer being fetched), `index u32` (the entry in its file list), `offset u64`, then up to 60 000 bytes. Each file's bytes come in order, files in list order (folders and empty files have none). The receiver drops the whole fetch on a piece that doesn't continue it. |
| 19 | FileCancel | either | `id u32`: that offer can't be fetched (the files changed or couldn't be read, or something newer was copied). The receiver drops what arrived. |
| 20 | FileRequest | either | `id u32`: something was pasted here; send what offer `id` stands for (the PNG as a kind-2 ClipChunk with that id, or the files as `FileData`), or `FileCancel` if it's gone. |
| 22 | ReceiverReport | viewer → host | `expected u32`, `missing u32`: every 0.25 s, the video data packets the viewer expected since the last report, and how many didn't arrive (rebuilt by FEC or not). The host sizes FEC from it (up fast, down slowly). |
| 23 | VideoRate | viewer → host | `bits_per_s u32`: keep video at or below this (0 = no limit, the host's own setting). From the viewer's delay-based rate control (ADR 0027): sent when it changes by 3 % or more, and again every second. The host never goes above its own bitrate. |
| 21 | FileRate | viewer → host | `bytes_per_s u32`: how fast file data to the viewer may go. Sent every 0.25 s. The viewer steers it from its picture: the video frames' average network time over the last 0.25 s 4 ms over its quiet baseline or a round trip 10 ms over its baseline cut it to 70 % (m5-test69; 50 % before), a single frame 30 ms over, a lost frame or late packets halve it; an average 2 ms over holds it; otherwise it rises by 15 % while a copy is moving (1–60 MB/s). It uses the same speed for its own file data. |

**Offers, not copies.** Pictures and files are sent only when pasted, as Remote Desktop does: the receiver puts a promise on its clipboard (Windows: delayed rendering for pictures, virtual files for files; Mac: lazy pasteboard items), and the request goes when an app asks for the data. Copying without pasting costs a few bytes.
**File list** (ClipChunk kind 3): `version u8` (1), `count u32` (≤ 10 000), then per entry `dir u8` (1 folder), `size u64`, `path_len u16`, `path` UTF-8: relative to the copy, `/`-separated, folders before what they contain. No size limit: the paste waits as long as the size needs. When fetched, the receiver writes the files under a folder of its own, made safe (no `..` or absolute paths; characters and names Windows can't store are replaced), and hands them to the paste once every byte has arrived. File data is paced by the sender (about 60 Mbps for now).

View modes (`mode`): **0** the host's own screen (scaled to fit by the viewer); **1** fit: a host display at the viewer's pixel size that looks about as big as the host's own screen (Mac: HiDPI virtual display, "looks like" viewer size ÷ 1.5); **2** fit, more space: the viewer's size at 1×; **3** fit, larger: the viewer's size at 2×. `Welcome` always describes mode 0 at 4:2:0; the host then switches (a `StreamChange` followed by an IDR) if `Hello` asked for another mode or allows 4:4:4.

`codec`: 1 = HEVC. `chroma`: 0 = 4:2:0, 1 = 4:4:4. `fps` is the host
display's refresh rate (capture only sends changed frames, so the real rate varies).

### Clock sync
The viewer pings 8 times at 50 ms after connecting, then every 500 ms. For
each Pong: `rtt = t1 - client_ts`, `offset = host_ts - (client_ts + t1) / 2`
(`host - viewer`). The viewer keeps the last 16 samples and uses the offset of
the lowest-RTT one (error ≤ ±RTT/2). Host timestamps map to the viewer clock
as `host_ts - offset`.

Clocks are each platform's media clock in µs: QPC on Windows,
`mach_absolute_time` (`CACurrentMediaTime`) on macOS.

### Keyframe requests
The viewer sends `KeyframeRequest` when it has to withhold frames until an IDR:
after a lost frame, after skipping frames on joining mid-stream, after a full
receive queue, or after a decode error. At most one every 250 ms while still
waiting. The host forces an IDR on the next captured frame, or re-encodes the
last captured frame as an IDR if the screen is idle.

## UDP datagrams

Every datagram (both directions, all kinds) is **sealed**:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | counter: 1, 2, 3 … per direction per session, never reused |
| 8 | n | AES-128-GCM ciphertext of the datagram below |
| 8 + n | 16 | GCM tag |

- Nonce = `iv XOR (0⁴ ‖ counter)`; AAD = `counter ‖ session_id`.
- Keys roll every 2^23 packets (epoch = `counter >> 23`):
  `secret(e+1) = HKDF-Expand(secret(e), "glass media next", 32)`,
  `key = HKDF-Expand(secret, "glass media key", 16)`,
  `iv = HKDF-Expand(secret, "glass media iv", 12)` (HKDF-SHA256, the secret
  as the PRK). Old secrets are dropped. A receiver follows up to 16 epochs
  ahead and drops packets from epochs it has left.
- Replay window: 1024 counters behind the highest accepted; duplicates and
  older packets are dropped. Failures are counted (`rejected`), never answered.
- Sealed size ≤ **1400** bytes; the plaintext inside is ≤ 1376.

The datagrams inside:

### Punch (viewer → host, 8 bytes)
| Offset | Size | Field |
|---|---|---|
| 0 | 4 | `"GLPN"` |
| 4 | 4 | session_id (from `Welcome`) |

### Input (viewer → host, ≤ 168 bytes)

Header (24 bytes), then `key_count` bytes of held keys, then `event_count`
events of 8 bytes.

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | `"GLIN"` |
| 4 | 4 | session_id |
| 8 | 4 | packet_seq: +1 per datagram |
| 12 | 4 | first_event_seq: sequence number of the first event in this datagram |
| 16 | 1 | event_count (≤ 16) |
| 17 | 1 | key_count (≤ 16) |
| 18 | 1 | buttons held (bit 0 left, 1 right, 2 middle, 3 back, 4 forward) |
| 19 | 1 | flags: bit 0 = pointer position valid; bit 1 = relative totals instead (v22, never with bit 0) |
| 20 | 2 | x: 0..65535 across the video picture; relative: running total of x movement (wrapping u16, from 0 when relative mode starts) |
| 22 | 2 | y (likewise) |

Held key: one HID usage (keyboard page 0x07) per byte.

Event: `kind u8`, `code u8`, `flag u8`, `reserved u8`, `value u32`:

| kind | Event | code | flag | value |
|---|---|---|---|---|
| 1 | Key | HID usage | 1 = down (repeat = another down), 0 = up | 0 |
| 2 | Button | button 0–4 | 1 = down | `x << 16 \| y` where it happened |
| 3 | Scroll | 0 | 0 | `dy << 16 \| dx` as i16; 120 = one wheel notch, `dy > 0` up, `dx > 0` right |
| 4 | ButtonHere | button 0–4 | 1 = down | 0; relative mode: press where the host's pointer is (v22) |

**Relative mode** (v22, "game mouse"). While a game holds the host's pointer the viewer may send running totals of the mouse movement (flags bit 1) instead of a position, and buttons as ButtonHere. The host injects the difference between successive totals (as i16, so a viewer keeps each datagram's movement under 32 768) as relative mouse movement; a lost datagram loses no movement. The host's baseline is 0 when it last saw a position or nothing, so totals restart from 0 each time the mode starts.

**Viewer rules.** Send a datagram on every input change and a heartbeat every
50 ms once input has started. Each datagram repeats every event from the last
300 ms (at most 16), plus the current state. Keys are physical (HID); the
Mac viewer maps ⌘/⌃/⌥ to Ctrl/Win/Alt (default) or Win/Ctrl/Alt before
sending. On losing focus, release everything.

**Host rules.** Apply each event once, in sequence order (skip sequence
numbers already applied). Then, if the datagram is newer than any seen, move to
its position and reconcile held buttons and keys with its state (release
non-modifiers first, then modifiers; press modifiers first). Record the
latest datagram whose events (or repairs) changed anything as `input_seq`;
pure pointer moves don't count (the pointer isn't in the captured picture).

### Video packet (host → viewer, ≤ 1376 bytes before sealing)

Header (24 bytes):

| Offset | Size | Field | Notes |
|---|---|---|---|
| 0 | 1 | version | `PROTOCOL_VERSION` (4). Mismatch → drop. |
| 1 | 1 | stream_id | 0 (video) |
| 2 | 1 | flags | bit 0 `IDR`, bit 1 `REFINEMENT`, bit 2 `RESENT` (an answer to a NACK, data packets only), bit 3 `RECOVERY` (v20: refers only to frames up to the viewer's last good one); others 0 |
| 3 | 1 | reserved | 0 |
| 4 | 4 | frame_id | +1 per sent frame, wraps |
| 8 | 2 | packet_index | must be `< packet_count` |
| 10 | 2 | packet_count | must be `> 0` |
| 12 | 1 | fec_groups | FEC: the frame's data packets are in this many interleaved groups (0 = no FEC) |
| 13 | 1 | fec_parity | parity packets per group |
| 14 | 2 | reserved | 0 |
| 16 | 8 | capture_ts_us | host clock, µs, when the captured frame arrived |

Payload: a chunk of the frame's **logical payload**, which is

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | encode_us: host time from capture to encoded |
| 4 | 4 | frame_len: Annex-B bytes that follow |
| 8 | 4 | input_seq: last input `packet_seq` the host had applied when this frame was captured (0 = none) |
| 12 | frame_len | HEVC access unit, Annex-B (parameter sets in-band on IDRs) |

The viewer measures **input → screen** as the time from sending input datagram
`input_seq` to presenting the first frame that carries it.

The logical payload is cut into chunks of exactly **1352** bytes
(1400 − 24 sealing − 24 header); only the last chunk may be shorter. Chunk `i`
goes in the packet with `packet_index = i`, so a receiver can place packets at
`i × 1352` in any order.

### FEC (M4, v10)
- A frame has `packet_count` data packets, then `fec_groups × fec_parity`
  parity packets: `packet_index` from `packet_count` up, group `g`'s parity
  rows at `packet_count + g × fec_parity + j`.
- Data packet `i` is in group `i mod fec_groups`, so a run of consecutive
  losses is spread over the groups. Groups hold at most 64 data packets.
- Parity is systematic Reed–Solomon over GF(2^8) (polynomial `0x11D`), with
  a Cauchy matrix. Row `j` over the group's `t`-th data packet has the
  coefficient `1 / ((k + j) XOR t)`, for a group of `k` data packets. The
  data payloads count as `MAX_PAYLOAD` (1352) bytes long, the last one
  zero-padded. Parity payloads are exactly 1352 bytes.
- The receiver rebuilds a group as soon as it holds as many of the group's
  packets (data plus parity) as it has data packets. A rebuilt last packet
  takes its length from the frame's `frame_len`.
- The host sizes `fec_parity` from the viewer's `ReceiverReport`s: the
  smallest count such that a group loses more than that about 1 in 10 000
  times at 1.5 × the reported loss + 0.5 %, at least 1.

### NACK (viewer → host, 13 + 2n bytes; M4, v11)

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | `"GLNK"` |
| 4 | 4 | session_id |
| 8 | 4 | frame_id |
| 12 | 1 | n: packet indices that follow (≤ 128; 0 = the whole frame) |
| 13 | 2n | data `packet_index`es, u16 each |

Sealed with the viewer's key, like input. The host resends those data
packets (all of them if n = 0) with the `RESENT` flag, from the frames it
sent in the last 150 ms (it keeps 32); older or unknown frames are ignored.
See ADR 0021.

### Keep-awake (host → viewer, 8 bytes; M4, v12)

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | `"GLKA"` |
| 4 | 4 | session_id |

Sealed with the host's key. Sent whenever the host sent nothing else for
10 ms. The viewer ignores it: it only keeps the viewer's Wi-Fi out of power
save. The viewer sends a punch on the same rule, the other way. See
ADR 0023.

### Audio (host → viewer; M4b, ADR 0025)

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | `"GLAU"` |
| 4 | 4 | seq of the newest frame (+1 per 10 ms) |
| 8 | 8 | its capture time, host clock µs (0 = a resend) |
| 16 | 1 | n frames, newest first: frame k is seq − k (n ≤ 4; older copies left out if the datagram would exceed 1376 bytes) |
| 17 | … | n × (len u16, Opus packet) |

Opus: 48 kHz stereo, 10 ms, restricted low-delay. Each datagram repeats
the 3 frames before its newest (2 in m4b-test1). Sealed with the host's key.

### Audio NACK (viewer → host, 9 bytes)

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | `"GLNA"` |
| 4 | 4 | first missing seq |
| 8 | 1 | count (1–32) |

The host resends each frame it still keeps (640 ms) as a datagram with one
frame and capture time 0.

### Receiver rules
- A frame is complete when all `packet_count` data packets are there, arrived
  or rebuilt. Parity for a frame already delivered is ignored, not counted as
  late; a data packet of a recent frame (reordered, or resent as well) is a
  duplicate, not late.
- An incomplete frame is stalled once a newer frame's packets arrive, or
  none of its own came for 3 ms. The viewer then NACKs as many data packets
  per FEC group as the group still lacks (the whole frame if none of it
  came), again every 1.5 round trips (≥ 4 ms), and gives up 4 round trips
  + 10 ms after the first NACK (20–60 ms).
- Frames are delivered in `frame_id` order: newer complete frames wait while
  an older one is recovered. A frame given up is lost, and so is every
  older one; a newer complete IDR ends the wait at once.
- After any loss (and at start), frames are withheld until an IDR completes.
  No NACKs are sent meanwhile.
- Resent packets don't count as arrived in `ReceiverReport`.

## Not yet defined
- Resolution negotiation (M7)

## Discovery (mDNS / DNS-SD)

Hosts advertise `_glass._tcp` (Windows: the system responder). TXT: `v`
protocol version, `fp` first 8 bytes of the fingerprint (hex), `ip`, `port`.
Advisory only: trust comes from the pinned fingerprint, never from discovery.

Windows' responder announces a new service with the cache-flush bit set on
the shared `_glass._tcp` PTR record (captured 2026-11-30; RFC 6762 section
10.2 forbids it on shared records). macOS honours it and drops every other
Glass PC until it next queries, minutes later. The Mac viewer therefore
keeps a device that drops out listed for 15 s and browses again at once;
the other PCs answer a query correctly.

## Changelog
- v23 — Test sessions (ADR 0038): a `Hello` with caps bit 5 (`CAP_TEST`, 32) is followed by one `TestRequest` (type 31); after the usual checks (version, pairing as a viewer) the host answers `TestReply` (type 32) and `Bye`, and closes: no session. A host whose user hasn't allowed test sessions answers 1. The machine then starts a viewer session to the named host itself; its results carry "test ID: started from another machine", which the requester finds through results-only connections (v16). Sessions themselves unchanged.
- v22 — Game mouse: CursorVisible's byte gains bit 1 (captured); input datagrams gain relative totals (flags bit 1) and the ButtonHere event (kind 4). A Windows host sets captured while its pointer is hidden and confined by `ClipCursor`; a Mac host never sets it, but injects relative movement it is sent.
- v21 — Tune key 12 (`scale`: a PC host without the virtual display sends 75 or 50 % of its screen's size, shrunk on the GPU, from the start of a scorecard session; to measure the cost of auto resolution's shrinking there). Hosts that don't know it ignore it.
- v21 — Tune key 11 (`soundtap`: a Mac host captures its sound with a Core Audio tap, macOS 14.2+, instead of ScreenCaptureKit; 1, the default since m5-test78; 0 ScreenCaptureKit, to compare). Hosts that don't know it ignore it.
- v22 addition (m5-test97, no format change) — Tune key 13 (`soundprio`: a PC host's sound capture thread runs in Windows' "Pro Audio" scheduling class; 1 on, the default since m5-test98; 0 a normal thread, to compare). `TUNE_KEYS` is now 14. Through the service, the broker passes it to the clipboard helper as bit 7 (0x80) of the sound-mode byte it already sends. Hosts that don't know it ignore it.
- v23 addition (m5-test133, no format change; ADR 0042) — in a `CAP_TRIALS` session file messages stay with the session's link (as in a scorecard session); the host keeps files the viewer offers in `%PUBLIC%\Glass\mine`, the photo test's own photos.
- v23 addition (m5-test134, no format change) — `TUNE_RATE_TICKS` (19; `TUNE_KEYS` 20): a trial of the viewer's own rate control, sent like the others so the run is recorded; hosts ignore it.
- v23 addition (m5-test136, no format change) — `TUNE_FILE_RTT` (20; `TUNE_KEYS` 21): a trial of how far the round trip may rise before the viewer slows file data (ms; 0: not at all). The viewer's own; hosts ignore it.
- v23 addition (m5-test137, no format change) — `TUNE_SHARP_BIG_KB` (21; `TUNE_KEYS` 22): a host trial; within 200 ms of the first change after a still spell, the first frame of at least this many KB gets its quality frame right behind it (0: off). The Windows host only.
- v23 addition (m5-test139, no format change) — `TUNE_VIDEO_WAIT_MS` (22; `TUNE_KEYS` 23): a host trial; after steady motion (8+ frames in 500 ms) a still picture's quality frame waits for a pause this long (ms; 0: off). The Windows host only. The scorecard's scene gains a 10 s video part before the delay part (both ends need the same build, as before).
- v23 addition (m5-test140, no format change) — `TUNE_TEST_SOUND` (23; `TUNE_KEYS` 24): 1 makes the host play a quiet tone on its output for the session (the scorecard's sound part). `TUNE_PHOTOS` = 3 also writes the browser test's page. The Windows host now honours every `Tune` value in any session (saved tuning, ADR 0043), not only in test sessions.
- v23 addition (m5-test141, no format change) — `TUNE_GPU_AWAKE` (24; `TUNE_KEYS` 25): a host setting, 0 off (default); N = N 16 MB texture copies every 4 ms on the encoding GPU while a session runs (at most 64), so it stays at working clocks. The Windows host only.
- v23 addition (m5-test142, no format change) — `TUNE_GPU_AWAKE` unset or 1 is now automatic, the default: 64 while the session is in use (input or a screen change in the last 30 s), idle after; 0 off; 2+ that level all the time.
- v23 addition (m5-test143, no format change) — the automatic `TUNE_GPU_AWAKE` level is 16 (was 64), and only input or a frame of 20 KB or more counts as use.
- v23 addition (m5-test144, no format change) — new settings, all off or at their old values when unset: `TUNE_RATE_PEAK` (25, the viewer's; seconds): a back-off from no limit starts from the most that arrived in a tick over that long; `TUNE_RATE_CLIMB` (26, the viewer's; ms): an unused limit climbs 5 % every tick after that long calm; `TUNE_SHARP_SEND_MS` (27, the host's): a sharp copy at QP 16 whenever the last would arrive within that many ms at the limit; `TUNE_AWAKE_LEVEL` (28), `TUNE_AWAKE_IDLE_S` (29), `TUNE_AWAKE_BIG_KB` (30): the automatic keep-awake's level, idle time and frame size that counts as use. `TUNE_KEYS` 31. The automatic keep-awake level is 12 (was 16).
- v23 addition (m5-test145, no format change) — `TUNE_AWAKE_AREA` (31, the host's; thousandths of the screen, default 5, 0 off): with Desktop Duplication's changed rectangles, the automatic keep-awake counts a frame as use when it changes at least that much of the screen, instead of by encoded size. `TUNE_KEYS` 32. The browser test opens the page with the host's default browser (the Run box, then Win+Up), not Edge.
- v23 addition (m5-test149, no format change) — `TUNE_STILL_AREA` (32, the host's; thousandths of the screen, 0 off; default 5 since m5-test150): for sending a new picture sharp at once ("still, then a change"), changes smaller than that or inside the taskbar don't break the stillness and don't spend the rule. `TUNE_KEYS` 33. The browser test no longer presses Win+Up, and its scroll gap counts only until the page is there.
- v23 addition (m5-test150, no format change) — `TUNE_FILE_FIRST` (33, the viewer's; 0 off; on by default since m5-test151): while only a copy to the viewer moves, the picture's signals (frames slower, spikes, losses, the round trip) don't slow it; TCP paces it. `TUNE_KEYS` 34. `TUNE_STILL_AREA` defaults to 5.
- m5-test153 (no format change): `TUNE_FILE_FIRST` covers uploads too (the picture's signals don't slow them; the round trip still does). `ClipProgress` gains `send_blocked_us`, `send_paced_us`, `disk_us`, `in_span_us` at the end (C ABI: appended).
- m5-test155 (no format change): C ABI adds `glass_still_qp_timed`, `glass_tune_edit` and `glass_client_apply_saved_tuning`. The Mac host uses the viewer's `TUNE_*` values in every session (scorecard sessions only before), and gains `TUNE_FIRST_SHARP_MS` (off unless sent), `TUNE_STILL_AREA` (default 5; ScreenCaptureKit's dirty rectangles, the menu bar and the Dock ignored), `TUNE_SHARP_BIG_KB` (off unless sent) and `TUNE_SHARP_SEND_MS`. The Mac viewer sends its saved tuning (`GlassMac tune`) every session.
- m5-test156 (no format change): C ABI adds `glass_update_pick`, `glass_sha256_file` (ADR 0044).
- m5-test159 (no format change): C ABI adds `glass_score_*` (a viewer's scorecard scoring: new, free, started, width, tick, frame, wants_picture, picture, presented, report).
- m5-test161 (no format change): `TUNE_ENCODE_TEST` (34; `TUNE_KEYS` 35): a Mac host runs its encoder test after the session and writes `encodetest-*.txt` to its results.
- m5-test162 (no format change): `TUNE_MAC_QUALITY` (35; `TUNE_KEYS` 36): how a Mac host sends a still picture's quality frame (0 as before, 1 a keyframe at 400 Mbps with quality over speed, 2 three in a row; m5-test163: 3 a second session made at the quality settings sends it as its keyframe, then takes over).
- m5-test164 (no format change): `TUNE_MAC_STILL_MS` (36; `TUNE_KEYS` 37): `macquality=3`'s keyframe waits for a picture still this long (default 200 ms).
- m5-test165 (no format change): `TestRequest::flags` bits 3-4 (`TEST_PRESENT_SHIFT` 3, `TEST_PRESENT_MASK` 0x18): the Mac viewer's present mode for the test (0 as before, 1 without the display's sync, 2 as 1 and presented as soon as decoded); viewers that don't know them ignore them. `macquality` 4 and 5: the spare session at speed over quality (5 with Quality 1.0).
- m5-test166 (no format change): `macquality` 6, as 5 at the session's own rate.
- m5-test168 (no format change): present mode 3 (`TestRequest::flags` bits 3-4): the Mac viewer presents as soon as decoded but in step with the display's sync.
- m5-test171 (no format change): `TUNE_SEND_REFRESH` (37, `send1x`; `TUNE_KEYS` 38): 1 = the host sends at most the viewer's refresh, not twice it. `TestRequest::flags` bit 5 (`TEST_SEND_REFRESH`, 0x20): the requested viewer sends that setting to its host. FFI `glass_client_send_tune`, `GLASS_TestSession::send_refresh`.
- v23 addition (m5-test131, no format change; ADR 0042, the photo test) — `Hello` cap bit 6 (64, `CAP_TRIALS`): `Tune` values count on the host's real screen, as in a scorecard session. Tune keys 15 (`minkb`: a still picture's quality frame waits for this many KB of changes, default 100), 16 (`sharpafter`: a frame after this many ms of stillness is a new picture, sent sharp at once, default 250), 17 (a new value: encode the last picture again at once at QP 8, the photo test's reference) and 18 (1: copy a few of Windows' wallpaper photos to `%PUBLIC%\Glass\photos\p01.jpg` ...); 2, m5-test132: draw 8 detailed 2700x1800 JPEGs into `%PUBLIC%\Glass\photos-detail`, once). `TUNE_KEYS` is now 19. Hosts that don't know them ignore them.
- v22 addition (m5-test106, no format change) — Tune key 14 (`nackwait`: the viewer waits out Wi-Fi pauses before giving up on a frame; 1 on, 0 as before, the default). Viewer-side only, also a Settings switch on both viewers; `TUNE_KEYS` is now 15. Hosts ignore it.
- v21 — Tune key 10 (`soundlow`: the Windows viewer plays sound through Windows' low-latency shared mode at the device's smallest period; 0 off, the default). The viewer applies it itself; hosts ignore it.
- v21 — Sound (type 30, viewer → host, body `mode u8`): the viewer's sound on/off. 0 to the viewer (the default), 1 off (silent on both machines), 2 played on the host instead. A host that captures stops sending for 1 and 2 and puts its speakers back for 2.
- v20 — Tune key 8 (`yield`: a Mac host's encoder lets go of its session queue between frames; 1 on, the default since m5-test64; 0 the old loop). Added within v20: a host that doesn't know a key ignores it.
- v20 — Tune key 9 (`filecut`: the % of file-copy speed kept when the picture's frames come slower or the round trip rises; default 50, 70 since m5-test69). The viewer applies it itself (it steers file speed); hosts ignore it.
- v20 — Tune keys 6 (`pace`: the send-timing lock, 1 on; off unless a trial turns it on) and 7 (`passes`: a Mac host's quality passes per still picture, default 1), for `glass connect --scorecard --try`.
- v20 — Recovery from loss without a keyframe: a host that can sets `host_caps` bit 3. After a loss, the viewer withholds frames as before, but sends LostFrames (type 29) with its last good frame's capture time instead of a KeyframeRequest. The host's encoder stops referring to the frames after it (NVENC reference invalidation) and its next frame carries packet flag bit 3 `RECOVERY`, which ends the withholding. With no recovery frame within max(150 ms, 2 × RTT), or if the host can't, the viewer asks for a keyframe as before.
- v20 — Auto resolution: `Hello` caps bit 4 lets a host send a smaller size in the same shape (¾, ½) when the viewer's bitrate limit can't carry the full one (core `resladder`), announced with StreamChange as any size change.
- v20 — HostWake (type 28, host → viewer, right after Welcome): the host's network adapters' hardware addresses and kinds, for Wake-on-LAN (ADR 0014). The viewer keeps them with the paired device (`wake.txt`) and its Wake button broadcasts the magic packet (UDP 9 and 7, to 255.255.255.255 and the host's last /24).
- v20 — Pace (type 27, viewer → host, body `period_ns u32, shift_us i32`): the viewer measures its screen's refresh period and where frames come ready within it, and asks the host to move its sending so they come ready a safe margin before a refresh (core `phaselock`). A host sending at a lowered rate spaces frames by whole refreshes of that period. Sent at most once a second, only when something changed.
- v19 — FrameCap (type 26, viewer → host, body `hz u16`): send at most `hz` frames a second, 0 for no cap (the host's own choice). The viewers' Rate menu offers the screen's refresh, half or a third.
- v18 — Tune (type 25, viewer → host, body `key u8`, `value u32`): a scorecard session's trial value for `key` (1 the still picture's quality-frame QP, 2 its wait after the last change in ms, 3 its wait after the last input in ms, 4 the frame-rate lever's threshold in % of the frame gap). A host honours it only in a scorecard session (`Hello` caps bit 3) and ignores it otherwise. `glass connect --scorecard --try` uses it to compare values in one run (SPEC §0, "Good enough").
- v17 — Scorecard (ADR 0033): a `Hello` with caps bit 3 asks the host to stream the test scene from `core/src/scorecard.rs` at the viewer's size (`display_w` × `display_h`) and refresh instead of its screen: no virtual display, nothing on the host's screen changes. The scene's first 3.5 s carry a 16-bit barcode of its age in ms (top left), from which the viewer finds the scene's start on its own clock. A host that can show it sets `host_caps` bit 2; one that can't streams its screen, and the viewer reports "not run". Packets unchanged.
- v16 — Results only: a `Hello` with caps bit 2 asks a paired host for its newest session logs. After the usual checks (version, pairing) the host sends them as `Results` frames (kind 24, UTF-8, up to 16000 bytes each; an empty one ends them) and `Bye`, and closes: no `Welcome`, no session, no prompt.
- v15 — M5: `Hello` carries `scale_pct` after `refresh_hz` (the viewer's display scaling), for a Windows host's virtual display at the size the viewer's screen looks like.
- v14 — M5: `VideoRate` (23), viewer → host: keep video at or below this many bits/s (0 = no limit).
- v13 — M4b: sound, `"GLAU"` datagrams (Opus, 2 redundant frames) and `"GLNA"` audio NACKs.
- v12 — M4: keep-awake datagram host → viewer (`"GLKA"`); packet marking (no format change).
- v11 — M4: NACK datagram (`"GLNK"`), `RESENT` flag (bit 2) on resent video packets.
- v10 — M4: FEC on video (`fec_groups`, `fec_parity` in the header, parity packets), `ReceiverReport` (22).
- v9 — M5c: `FileRate` (21): file speed adapts to the picture instead of a fixed 60 Mbps.
- v8 — M5c clipboard: `ClipChunk` (17) carries text, and offers of pictures and files, both ways; a paste sends `FileRequest` (20), answered by the picture or `FileData` (18); `FileCancel` (19).
- v7 — M3d no-loop rule: `Hello` carries who sees the viewer; reject reason 7 = loop. Control messages may now be up to 96 bytes.
- v6 — M3d: `Welcome` ends with `host_os` and `host_caps`, so the viewer picks its key mapping and offers only what the host can do; `Hello` caps bit 1 asks to start in 4:2:0.
- v5 — M3c view modes: `Hello` carries the viewer's refresh rate, decode capabilities and wanted mode; `Welcome`'s reserved byte is the mode; `SetMode` (15) and `StreamChange` (16).
- v4 — M6 security: mutual TLS 1.3 with pinned self-signed certificates,
  PIN pairing (SPAKE2 + exporter-bound confirmation, messages 11–14), reject
  reasons 3–6, every UDP datagram AES-128-GCM sealed (24 bytes: video chunks
  now 1352 bytes), random session ids, mDNS TXT.
- v3 — HostNotice (Windows silently drops injected input into elevated
  windows and the secure desktop; the host detects it and tells the viewer).
  `input_seq` now only advances for events and repairs, not pure pointer moves.
- v2 — M3: input datagrams, CursorShape/CursorVisible, `input_seq` in the
  frame payload prefix (now 12 bytes), control frames up to 64 KB.
- v1 — M2: control messages over TCP, UDP punch, frame payload prefix
  (`encode_us`, `frame_len`), 1400-byte datagrams, keyframe requests, clock sync.
- v0 — draft video packet header (M0).
