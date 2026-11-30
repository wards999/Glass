# 0034 — Network hardening (M6b)

**Status:** accepted · **Date:** 2026-11-30

## Context
Glass listens on TCP and UDP 47800 (IPv4). On Windows the service does this
as SYSTEM. Everything needs pairing (TLS 1.3 with pinned certificates, a
SPAKE2 PIN with lockout), and nothing opens a port on the router (no UPnP or
NAT-PMP). That leaves the code that runs **before** a peer is known, which
anyone who can reach the port can drive. SPEC §9 M6b asked for a review of
that path, limits, fuzzing and a "local network only" setting.

## Review: what a stranger can reach
| Path | Finding | Fixed |
|---|---|---|
| `HostListener::accept` (core; the app and the service) | Connections are taken one at a time. Each read waited up to 5 s, but there was no overall limit, so a stranger sending a byte every few seconds could hold the host for as long as they liked, and nobody else could connect. | A **handshake budget**: 4 s from accept to the first message (TLS and Hello, or a pairing request), checked between reads; each read during it is capped at 2 s. Pairing and "allow this device?" keep their own, longer limits. |
| Same | No limit on how often anyone could connect. Every attempt costs a TLS handshake, and a pairing request shows a PIN on the host. | A **gate** before any TLS work: at most 8 attempts per address and 40 in total in 10 s. This machine itself (loopback) is exempt. |
| Same | Any address was accepted, including the internet when a port is forwarded. | **Local network only**, on by default: private ranges, link-local, loopback, and 100.64/10 (Tailscale). Windows: Settings → Network → Anywhere turns it off (`--anywhere`). The service and the Mac always use local only (a Mac setting is LATER). |
| `ControlReader::read_one` before Hello | Skips cursor, clipboard and file messages without limit, so a stranger could loop it. | Bounded by the handshake budget. |
| Control framing and decoding (`decode_frame`, `Message::decode`, `Control::decode`) | No crash found. | Fuzzed (below). |
| Pairing (`PAIR_START`, SPAKE2 `finish`) | Wrong PINs already lock pairing (`PinState`). A malformed message counts as a wrong PIN. | Fuzzed. The gate also limits how often a PIN prompt can be raised. |
| UDP | Every datagram is checked against the viewer's address, then authenticated (`Opener`, per-session keys, replay window) before anything is decoded. Strangers get no reply. | Nothing to fix. The decoders are fuzzed anyway. |
| The service's pipes to its helpers (ADR 0017) | Protected by an ACL (SYSTEM and the signed-in user only), `PIPE_REJECT_REMOTE_CLIENTS` and `FILE_FLAG_FIRST_PIPE_INSTANCE`. | Nothing to fix. |
| Windows Firewall rule for Glass.exe | Created by Windows' first-run prompt, where "Public networks" may have been ticked. The service's own rule is private-only. | Glass **reads** the rules (`netsh … show rule`) and, if Public is allowed, says where to untick it. It doesn't change the rule itself (no security settings changed without the user). This works only on English-language Windows, because netsh's field names are translated. |

## Fuzzing
- `core::fuzzsmoke::targets` covers every pre-pairing decoder: control framing and messages, video header, frame info, punch, NACK, input, audio, clipboard list, a sealed datagram under the wrong key, and a SPAKE2 message.
- A unit test sends it about 26,000 random and mutated inputs on every build (stable Rust).
- `core/fuzz` (`cargo fuzz run prepairing`, nightly) is the coverage-guided version. CI runs it for a minute on Linux when core changes and on test-build tags.

## Consequences
- Away from home, use a private VPN (Tailscale, WireGuard), never a forwarded port. Settings says so.
- A viewer whose first message takes more than 4 s to arrive is refused. That would take a very bad network; viewers normally need milliseconds.
- A network outside the private ranges, such as some corporate networks with public addressing, needs Anywhere.
