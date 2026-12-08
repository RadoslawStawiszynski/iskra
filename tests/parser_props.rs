//! Property-based and mutation-fuzz tests for the sans-IO parser.
//!
//! The central claim: whatever bytes arrive, the parser returns a value (never
//! panics, never loops, never over-reads) and anything it accepts obeys the
//! protocol invariants that keep request smuggling out.

use iskra::parser::{parse_head, BodyDecoder, Framing, Limits};
use iskra::{Method, Version};
use proptest::prelude::*;

fn small_limits() -> Limits {
    Limits {
        max_request_line: 64,
        max_head: 256,
        max_headers: 8,
        max_body: 128,
    }
}

/// Invariants every successfully parsed head must satisfy.
fn check_head_invariants(buf: &[u8], limits: &Limits) {
    if let Ok(Some((head, n))) = parse_head(buf, limits) {
        assert!(n <= buf.len());
        assert!(buf[..n].ends_with(b"\r\n\r\n"));
        assert!(head.path.starts_with('/') || head.path == "*");
        assert!(head.target.is_ascii());
        let te = head.headers.contains("transfer-encoding");
        let cl = head.headers.contains("content-length");
        assert!(!(te && cl), "TE+CL must be rejected");
        if head.version == Version::Http11 {
            assert_eq!(head.headers.get_all("host").count(), 1);
        }
        assert!(head.headers.len() <= limits.max_headers);
        match head.framing {
            Framing::Length(l) => assert!(l > 0 && l <= limits.max_body as u64),
            Framing::Chunked => assert!(te),
            Framing::None => {}
        }
        for (name, value) in head.headers.iter() {
            assert!(!name.is_empty() && !name.contains([' ', '\t', ':', '\r', '\n']));
            assert!(!value.contains(['\r', '\n', '\0']));
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4000))]

    #[test]
    fn arbitrary_bytes_never_panic(data in proptest::collection::vec(any::<u8>(), 0..600)) {
        check_head_invariants(&data, &small_limits());
        check_head_invariants(&data, &Limits::default());
        // And every prefix, as a streaming reader would see them.
        for i in 0..data.len().min(64) {
            let _ = parse_head(&data[..i], &small_limits());
        }
    }

    #[test]
    fn arbitrary_bytes_with_http_flavour_never_panic(
        method in "[A-Z]{0,8}",
        target in "[ -~]{0,80}",
        version in "HTTP/[0-9]\\.[0-9]|[ -~]{0,10}",
        headers in proptest::collection::vec(("[!-~]{0,12}", "[ -~\t]{0,40}"), 0..12),
    ) {
        let mut raw = format!("{method} {target} {version}\r\n");
        for (n, v) in &headers { raw.push_str(&format!("{n}:{v}\r\n")); }
        raw.push_str("\r\n");
        check_head_invariants(raw.as_bytes(), &small_limits());
    }

    #[test]
    fn valid_requests_roundtrip(
        method in prop::sample::select(vec!["GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "HEAD"]),
        segs in proptest::collection::vec("[a-zA-Z0-9._~%-]{1,10}", 0..5),
        query in proptest::option::of("[a-zA-Z0-9=&%+._~-]{0,20}"),
        headers in proptest::collection::vec(("[A-Za-z][A-Za-z0-9-]{0,10}", "[a-zA-Z0-9 ,;=./_-]{0,30}"), 0..8),
        body in proptest::collection::vec(any::<u8>(), 0..100),
    ) {
        // Avoid names that change framing semantics; they are covered by dedicated tests.
        let headers: Vec<_> = headers.into_iter().filter(|(n, _)| {
            !["host", "content-length", "transfer-encoding", "expect", "connection"].contains(&n.to_ascii_lowercase().as_str())
        }).collect();
        let path = format!("/{}", segs.join("/"));
        let target = match &query { Some(q) => format!("{path}?{q}"), None => path.clone() };
        let mut raw = format!("{method} {target} HTTP/1.1\r\nHost: example.test\r\n");
        for (n, v) in &headers { raw.push_str(&format!("{n}: {v}\r\n")); }
        if !body.is_empty() { raw.push_str(&format!("Content-Length: {}\r\n", body.len())); }
        raw.push_str("\r\n");
        let head_len = raw.len();
        let mut wire = raw.into_bytes();
        wire.extend_from_slice(&body);
        wire.extend_from_slice(b"GET /next HTTP/1.1\r\nHost: h\r\n\r\n"); // pipelined follower

        let (head, n) = parse_head(&wire, &Limits::default()).unwrap().unwrap();
        prop_assert_eq!(n, head_len);
        prop_assert_eq!(head.method, Method::from_bytes(method.as_bytes()).unwrap());
        prop_assert_eq!(&head.path, &path);
        prop_assert_eq!(&head.query, &query);
        for (name, value) in &headers {
            prop_assert!(head.headers.get_all(name).any(|v| v == value.trim_matches([' ', '\t'])));
        }
        let mut dec = BodyDecoder::new(head.framing, 1 << 20);
        let mut out = Vec::new();
        let used = dec.decode(&wire[n..], &mut out).unwrap();
        prop_assert!(dec.is_done());
        prop_assert_eq!(&out, &body);
        // The pipelined follower is untouched.
        prop_assert!(wire[n + used..].starts_with(b"GET /next"));
    }

    #[test]
    fn every_proper_prefix_of_a_valid_head_needs_more_bytes(
        segs in proptest::collection::vec("[a-z0-9]{1,8}", 0..4),
        headers in proptest::collection::vec(("[A-Za-z]{1,8}", "[a-z0-9]{0,10}"), 0..5),
    ) {
        let headers: Vec<_> = headers.into_iter().filter(|(n, _)| !n.eq_ignore_ascii_case("host") && !n.eq_ignore_ascii_case("content-length")).collect();
        let mut raw = format!("GET /{} HTTP/1.1\r\nHost: h\r\n", segs.join("/"));
        for (n, v) in &headers { raw.push_str(&format!("{n}: {v}\r\n")); }
        raw.push_str("\r\n");
        let bytes = raw.as_bytes();
        for i in 0..bytes.len() {
            prop_assert!(matches!(parse_head(&bytes[..i], &Limits::default()), Ok(None)), "prefix {} of {} was not Ok(None)", i, bytes.len());
        }
        prop_assert!(matches!(parse_head(bytes, &Limits::default()), Ok(Some(_))));
    }

    #[test]
    fn chunked_roundtrip_with_arbitrary_splits(
        chunks in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 1..40), 0..8),
        ext in proptest::option::of("[a-z]{1,5}=[a-z0-9]{1,5}"),
        trailer in any::<bool>(),
        split_seed in any::<u64>(),
    ) {
        let mut wire = Vec::new();
        let mut expected: Vec<u8> = Vec::new();
        for c in &chunks {
            wire.extend(format!("{:x}", c.len()).bytes());
            if let Some(e) = &ext { wire.extend(format!(";{e}").bytes()); }
            wire.extend(b"\r\n");
            wire.extend_from_slice(c);
            wire.extend(b"\r\n");
            expected.extend_from_slice(c);
        }
        wire.extend(b"0\r\n");
        if trailer { wire.extend(b"X-Checksum: abc\r\n"); }
        wire.extend(b"\r\n");
        let tail = b"NEXT-REQUEST";
        wire.extend(tail);

        // Feed in pseudo-random slices.
        let mut dec = BodyDecoder::new(Framing::Chunked, 1 << 20);
        let mut out = Vec::new();
        let mut pos = 0usize;
        let mut s = split_seed | 1;
        while !dec.is_done() {
            s ^= s << 13; s ^= s >> 7; s ^= s << 17;
            let take = 1 + (s % 17) as usize;
            let end = (pos + take).min(wire.len());
            let used = dec.decode(&wire[pos..end], &mut out).unwrap();
            pos += used;
            prop_assert!(pos <= wire.len());
            if used == 0 { break; }
        }
        prop_assert!(dec.is_done());
        prop_assert_eq!(out, expected);
        prop_assert_eq!(&wire[pos..], &tail[..]);
    }

    #[test]
    fn chunked_decoder_split_invariant(
        body in proptest::collection::vec(any::<u8>(), 0..4096),
        chunk_sizes in proptest::collection::vec(1usize..512, 1..20),
        use_ext in any::<bool>(),
        split_seed in any::<u64>(),
    ) {
        // Encode the body as a chunked transfer with the given chunk sizes.
        let mut wire = Vec::new();
        let mut remaining = body.as_slice();
        for &size in &chunk_sizes {
            if remaining.is_empty() { break; }
            let take = size.min(remaining.len());
            wire.extend(format!("{:x}", take).bytes());
            if use_ext { wire.extend(b";ext=1"); }
            wire.extend(b"\r\n");
            wire.extend_from_slice(&remaining[..take]);
            wire.extend(b"\r\n");
            remaining = &remaining[take..];
        }
        // If chunk_sizes didn't cover the whole body, emit a final chunk.
        if !remaining.is_empty() {
            wire.extend(format!("{:x}", remaining.len()).bytes());
            if use_ext { wire.extend(b";ext=1"); }
            wire.extend(b"\r\n");
            wire.extend_from_slice(remaining);
            wire.extend(b"\r\n");
        }
        // Terminator: zero-length chunk + empty trailer line.
        wire.extend(b"0\r\n\r\n");
        // Sentinel tail to verify the decoder stops exactly at the terminator.
        wire.extend(b"TAIL");

        // Feed the wire in pseudo-random fragments of 1..64 bytes.
        let mut dec = BodyDecoder::new(Framing::Chunked, 1 << 20);
        let mut out = Vec::new();
        let mut pos = 0usize;
        let mut s = split_seed | 1;
        while !dec.is_done() {
            s ^= s << 13; s ^= s >> 7; s ^= s << 17;
            let take = 1 + (s % 64) as usize;
            let end = (pos + take).min(wire.len());
            if end == pos { break; }
            let used = dec.decode(&wire[pos..end], &mut out).unwrap();
            pos += used;
            prop_assert!(pos <= wire.len());
            if used == 0 { break; }
        }
        prop_assert!(dec.is_done());
        prop_assert_eq!(out, body);
        // The decoder consumed exactly up to (and including) "0\r\n\r\n".
        prop_assert_eq!(&wire[pos..], b"TAIL");
    }

    #[test]
    fn body_decoder_survives_garbage_in_any_framing(
        data in proptest::collection::vec(any::<u8>(), 0..400),
        split in 1usize..64,
        len in 0u64..300,
        chunked in any::<bool>(),
    ) {
        let framing = if chunked { Framing::Chunked } else { Framing::Length(len) };
        let max = 100;
        let mut dec = BodyDecoder::new(framing, max);
        let mut out = Vec::new();
        for piece in data.chunks(split) {
            match dec.decode(piece, &mut out) {
                Ok(used) => prop_assert!(used <= piece.len()),
                Err(_) => break,
            }
            prop_assert!(out.len() <= max, "body limit must hold");
        }
    }
}

/// Deterministic mutation fuzzer: corrupt valid requests in many ways and make
/// sure nothing panics and accepted heads keep their invariants.
#[test]
fn mutation_fuzz_does_not_panic() {
    let seeds: Vec<&[u8]> = vec![
        b"GET /index.html?a=b HTTP/1.1\r\nHost: localhost\r\nAccept: */*\r\nConnection: keep-alive\r\n\r\n",
        b"POST /api HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nContent-Type: application/json\r\n\r\nhello",
        b"POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        b"GET http://example.com/abs?x=1 HTTP/1.0\r\n\r\n",
        b"OPTIONS * HTTP/1.1\r\nHost: x\r\n\r\n",
    ];
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut rnd = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let interesting: [&[u8]; 10] = [
        b"\r\n",
        b"\n",
        b"\r",
        b"\0",
        b" ",
        b":",
        b"\xff",
        b"%",
        b"\t",
        b"HTTP/1.1",
    ];
    let mut accepted = 0u32;
    let mut rejected = 0u32;
    for iter in 0..200_000u32 {
        let mut buf = seeds[(rnd() % seeds.len() as u64) as usize].to_vec();
        for _ in 0..1 + rnd() % 4 {
            if buf.is_empty() {
                break;
            }
            let i = (rnd() % buf.len() as u64) as usize;
            match rnd() % 6 {
                0 => buf[i] = rnd() as u8,
                1 => {
                    buf.remove(i);
                }
                2 => {
                    let ins = interesting[(rnd() % interesting.len() as u64) as usize];
                    buf.splice(i..i, ins.iter().copied());
                }
                3 => buf.truncate(i),
                4 => {
                    let dup = buf[i..(i + 8).min(buf.len())].to_vec();
                    buf.splice(i..i, dup);
                }
                _ => buf[i] ^= 1 << (rnd() % 8),
            }
        }
        let limits = if iter % 2 == 0 {
            Limits::default()
        } else {
            small_limits()
        };
        check_head_invariants(&buf, &limits);
        match parse_head(&buf, &limits) {
            Ok(Some((head, n))) => {
                accepted += 1;
                let mut dec = BodyDecoder::new(head.framing, limits.max_body);
                let mut out = Vec::new();
                if let Ok(used) = dec.decode(&buf[n..], &mut out) {
                    assert!(n + used <= buf.len());
                }
            }
            Ok(None) | Err(_) => rejected += 1,
        }
    }
    // Sanity: the corpus really exercised both outcomes.
    assert!(
        accepted > 1000 && rejected > 1000,
        "accepted={accepted} rejected={rejected}"
    );
}
