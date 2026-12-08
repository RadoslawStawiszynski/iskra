//! Fuzz target for `BodyDecoder` in isolation.
//!
//! Input layout:
//! * byte 0 – framing selector: `0` = Content-Length (bytes 1-2 are the u16 BE
//!   length), anything else = Chunked.
//! * remaining bytes – body payload, fed to the decoder in variable-size chunks
//!   where each chunk's size is read from the next byte (capped to what's left).

#![no_main]
use iskra::parser::{BodyDecoder, Framing, Limits};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }
    let limits = Limits::default();
    let (framing, body_start) = match data[0] {
        0 if data.len() >= 3 => (
            Framing::Length(u16::from_be_bytes([data[1], data[2]]) as u64),
            3,
        ),
        _ => (Framing::Chunked, 1),
    };
    let input = &data[body_start..];

    let mut dec = BodyDecoder::new(framing, limits.max_body);
    let mut out = Vec::new();
    let mut i = 0;
    while i < input.len() && !dec.is_done() {
        let remaining = input.len() - i - 1;
        if remaining == 0 {
            break;
        }
        let chunk = (input[i] as usize).min(remaining);
        i += 1;
        let _ = dec.decode(&input[i..i + chunk], &mut out);
        i += chunk;
    }
});
