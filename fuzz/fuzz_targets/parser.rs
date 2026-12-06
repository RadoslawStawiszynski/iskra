//! `cargo +nightly fuzz run parser` (requires nightly + cargo-fuzz; not run in the
//! development environment this repo was built in, which only had stable).
#![no_main]
use iskra::parser::{parse_head, BodyDecoder, Limits};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let limits = Limits::default();
    if let Ok(Some((head, n))) = parse_head(data, &limits) {
        let mut dec = BodyDecoder::new(head.framing, limits.max_body);
        let mut out = Vec::new();
        let _ = dec.decode(&data[n..], &mut out);
    }
});
