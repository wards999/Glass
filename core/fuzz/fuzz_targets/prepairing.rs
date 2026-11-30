//! Everything a stranger can send before pairing (M6b): control framing
//! and messages, the UDP datagram path, a pairing message. Must never
//! panic or hang. `cargo +nightly fuzz run prepairing` in `core/`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    glass_core::fuzzsmoke::targets(data);
});
