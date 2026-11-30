//! Everything a stranger can send before pairing, thrown random and
//! mutated bytes (M6b). The in-tree, stable-Rust half of the fuzzing: it
//! runs with the unit tests on every build; `core/fuzz` has the same
//! targets for `cargo fuzz` (coverage-guided, nightly, in CI).
//!
//! Each target must return (`Ok`/`Err`/`None`), never panic or hang.

use crate::protocol::*;

/// The decoders reachable before a peer is known, plus the UDP path.
pub fn targets(data: &[u8]) {
    // TCP control framing, small messages and the large ones (cursor,
    // clipboard, files, results, pairing).
    let _ = decode_frame(data);
    let _ = Control::decode(data);
    let mut rest = data;
    while let Ok((_, used)) = Message::decode(rest) {
        if used == 0 || used > rest.len() {
            break;
        }
        rest = &rest[used..];
    }
    // UDP: video header, frame info, punch, NACKs, input, audio.
    let _ = VideoPacketHeader::decode(data);
    let _ = FrameInfo::from_bytes(data);
    let _ = decode_punch(data);
    let _ = Nack::decode(data);
    let _ = crate::input::InputPacket::decode(data);
    let _ = crate::audio::AudioPacket::decode(data);
    let _ = crate::audio::decode_nack(data);
    let _ = crate::clipboard::decode_list(data);
    // Sealed datagrams under a key the sender doesn't have.
    let mut o = crate::seal::Opener::new([7; 32], 1);
    let mut wire = data.to_vec();
    let _ = o.open(&mut wire);
    // A pairing message (SPAKE2's is 33 bytes; others fail on length, and
    // starting one is slow, so only those).
    if data.len() == 33 {
        let (pake, _) = crate::pairing::start(true, "123456", &[1; 32], &[2; 32]);
        let _ = pake.finish(data, b"binding");
    }
}

/// xorshift: deterministic, so a failure reproduces.
#[cfg(test)]
struct Rng(u64);
#[cfg(test)]
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Valid encodings to mutate from.
#[cfg(test)]
fn seeds() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; CONTROL_MAX];
    for c in [
        Control::Bye,
        Control::KeyframeRequest,
        Control::Ping {
            seq: 1,
            client_ts: 2,
        },
        Control::FrameCap { hz: 60 },
        Control::Pace {
            period_ns: 6_060_606,
            shift_us: -5,
        },
        Control::Tune { key: 1, value: 16 },
    ] {
        let n = c.encode(&mut buf);
        out.push(buf[..n].to_vec());
    }
    out.push(encode_punch(42).to_vec());
    let mut nack = [0u8; NACK_HEADER + 2 * NACK_MAX];
    let n = Nack::encode(1, 2, &[3, 4, 5], &mut nack);
    out.push(nack[..n].to_vec());
    out
}

#[cfg(test)]
fn mutate(r: &mut Rng, b: &mut Vec<u8>) {
    match r.below(5) {
        0 if !b.is_empty() => {
            let i = r.below(b.len());
            b[i] ^= 1 << r.below(8);
        }
        1 if !b.is_empty() => {
            let i = r.below(b.len());
            b[i] = r.next() as u8;
        }
        2 => b.truncate(r.below(b.len() + 1)),
        3 => b.extend((0..r.below(16)).map(|_| r.next() as u8)),
        // Interesting lengths in the 2-byte frame length.
        _ if b.len() >= 2 => {
            let v = [0u16, 1, 2, 0xffff, 0x7fff, b.len() as u16][r.below(6)];
            b[..2].copy_from_slice(&v.to_be_bytes());
        }
        _ => b.push(r.next() as u8),
    }
}

#[test]
fn nothing_before_pairing_panics() {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let seeds = seeds();
    // Pure noise of every short length.
    for len in 0..300 {
        for _ in 0..20 {
            let b: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
            targets(&b);
        }
    }
    // Mutated valid messages.
    for i in 0..20_000 {
        let mut b = seeds[i % seeds.len()].clone();
        for _ in 0..1 + r.below(4) {
            mutate(&mut r, &mut b);
        }
        targets(&b);
    }
}
