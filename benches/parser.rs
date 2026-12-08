//! Micro-benchmarks for the sans-IO request parser and body decoder.

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use iskra::parser::{parse_head, BodyDecoder, Framing, Limits};

fn bench_parse_head_short(c: &mut Criterion) {
    let req = b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n";
    let limits = Limits::default();
    let mut group = c.benchmark_group("parse_head");
    group.throughput(Throughput::Bytes(req.len() as u64));
    group.bench_function("short_get", |b| {
        b.iter(|| parse_head(req, &limits).unwrap().unwrap())
    });
    group.finish();
}

fn bench_parse_head_20_headers(c: &mut Criterion) {
    let mut req = String::from("GET / HTTP/1.1\r\nHost: example.com\r\n");
    for i in 0..20 {
        req.push_str(&format!("X-Header-{i}: value{i}\r\n"));
    }
    req.push_str("\r\n");
    let req_bytes = req.into_bytes();
    let limits = Limits::default();
    let mut group = c.benchmark_group("parse_head");
    group.throughput(Throughput::Bytes(req_bytes.len() as u64));
    group.bench_function("get_20_headers", |b| {
        b.iter(|| parse_head(&req_bytes, &limits).unwrap().unwrap())
    });
    group.finish();
}

fn bench_body_decoder_chunked_64kib(c: &mut Criterion) {
    // Build a chunked wire body whose total payload is 64 KiB.
    let total: usize = 64 * 1024;
    let chunk_size: usize = 0x4000; // 16 KiB per chunk
    let mut wire = Vec::with_capacity(total + total / chunk_size * 20 + 8);
    let mut remaining = total;
    while remaining > 0 {
        let n = remaining.min(chunk_size);
        wire.extend_from_slice(format!("{n:x}\r\n").as_bytes());
        wire.resize(wire.len() + n, b'A');
        wire.extend_from_slice(b"\r\n");
        remaining -= n;
    }
    wire.extend_from_slice(b"0\r\n\r\n");

    let max_body = total;
    let mut group = c.benchmark_group("body_decoder");
    group.throughput(Throughput::Bytes(wire.len() as u64));
    group.bench_function("chunked_64kib", |b| {
        b.iter(|| {
            let mut decoder = BodyDecoder::new(Framing::Chunked, max_body);
            let mut out = Vec::new();
            decoder.decode(&wire, &mut out).unwrap();
            out
        })
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_parse_head_short,
    bench_parse_head_20_headers,
    bench_body_decoder_chunked_64kib
);
criterion_main!(benches);
