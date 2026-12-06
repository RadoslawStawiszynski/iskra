//! Minimal closed-loop HTTP/1.1 load generator (keep-alive, fixed connection count).
//!
//! `cargo run --release --example loadgen -- 127.0.0.1:8080 /hello --connections 64 --duration 10`
//!
//! Each connection sends one request, waits for the complete response (parsed
//! via `Content-Length`), records the latency, and repeats. It exists as an
//! independent cross-check for `oha`, not as a replacement.

use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct Args {
    addr: String,
    path: String,
    connections: usize,
    duration: Duration,
    warmup: Duration,
}

fn parse_args() -> Args {
    let mut positional = Vec::new();
    let mut connections = 64;
    let mut duration = 10.0;
    let mut warmup = 1.0;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--connections" | "-c" => {
                connections = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .expect("--connections N")
            }
            "--duration" | "-d" => {
                duration = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .expect("--duration SECS")
            }
            "--warmup" => {
                warmup = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .expect("--warmup SECS")
            }
            _ => positional.push(a),
        }
    }
    if positional.len() != 2 {
        eprintln!(
            "usage: loadgen HOST:PORT /path [--connections N] [--duration SECS] [--warmup SECS]"
        );
        std::process::exit(2);
    }
    Args {
        addr: positional[0].clone(),
        path: positional[1].clone(),
        connections,
        duration: Duration::from_secs_f64(duration),
        warmup: Duration::from_secs_f64(warmup),
    }
}

#[derive(Default)]
struct Stats {
    lat_us: Vec<u32>,
    errors: u64,
    non_2xx: u64,
    bytes: u64,
}

async fn worker(addr: String, path: String, start_measuring: Instant, stop: Instant) -> Stats {
    let mut st = Stats::default();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n\r\n").into_bytes();
    let mut buf = vec![0u8; 64 * 1024];
    'outer: while Instant::now() < stop {
        let Ok(mut s) = TcpStream::connect(&addr).await else {
            st.errors += 1;
            continue;
        };
        let _ = s.set_nodelay(true);
        let mut filled = 0usize;
        loop {
            let t0 = Instant::now();
            if t0 >= stop {
                break 'outer;
            }
            if s.write_all(&req).await.is_err() {
                st.errors += 1;
                continue 'outer;
            }
            // Read until the head is complete, then the Content-Length body.
            let (status, total, close) = loop {
                if let Some(p) = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..p]);
                    let status: u16 = head
                        .split(' ')
                        .nth(1)
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let cl = head
                        .lines()
                        .find_map(|l| {
                            let (n, v) = l.split_once(':')?;
                            n.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    let close = head.starts_with("HTTP/1.0")
                        || head.lines().any(|l| {
                            l.split_once(':').is_some_and(|(n, v)| {
                                n.eq_ignore_ascii_case("connection")
                                    && v.trim().eq_ignore_ascii_case("close")
                            })
                        });
                    break (status, p + 4 + cl, close);
                }
                if filled == buf.len() {
                    st.errors += 1;
                    continue 'outer;
                }
                match s.read(&mut buf[filled..]).await {
                    Ok(0) | Err(_) => {
                        st.errors += 1;
                        continue 'outer;
                    }
                    Ok(n) => filled += n,
                }
            };
            while filled < total {
                if total > buf.len() {
                    // Large body: drain without storing.
                    let mut left = total - filled;
                    filled = 0;
                    while left > 0 {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => {
                                st.errors += 1;
                                continue 'outer;
                            }
                            Ok(n) => left = left.saturating_sub(n),
                        }
                    }
                    break;
                }
                match s.read(&mut buf[filled..]).await {
                    Ok(0) | Err(_) => {
                        st.errors += 1;
                        continue 'outer;
                    }
                    Ok(n) => filled += n,
                }
            }
            if filled >= total {
                buf.copy_within(total..filled, 0);
                filled -= total;
            }
            let now = Instant::now();
            if t0 >= start_measuring {
                st.lat_us
                    .push(now.duration_since(t0).as_micros().min(u32::MAX as u128) as u32);
                st.bytes += total as u64;
                if !(200..300).contains(&status) {
                    st.non_2xx += 1;
                }
            }
            if close {
                // The server asked to end the connection (not an error): reconnect.
                continue 'outer;
            }
        }
    }
    st
}

#[tokio::main]
async fn main() {
    let a = parse_args();
    let t_start = Instant::now();
    let start_measuring = t_start + a.warmup;
    let stop = start_measuring + a.duration;
    let tasks: Vec<_> = (0..a.connections)
        .map(|_| {
            tokio::spawn(worker(
                a.addr.clone(),
                a.path.clone(),
                start_measuring,
                stop,
            ))
        })
        .collect();
    let mut all = Stats::default();
    for t in tasks {
        let s = t.await.expect("worker panicked");
        all.lat_us.extend(s.lat_us);
        all.errors += s.errors;
        all.non_2xx += s.non_2xx;
        all.bytes += s.bytes;
    }
    all.lat_us.sort_unstable();
    let n = all.lat_us.len();
    let pct = |p: f64| {
        all.lat_us
            .get(((n as f64 * p) as usize).min(n.saturating_sub(1)))
            .copied()
            .unwrap_or(0)
    };
    println!(
        "loadgen: {} conns, {:.0}s measured | requests={} rps={:.0} | latency us p50={} p90={} p99={} max={} | errors={} non2xx={} | {:.1} MB/s",
        a.connections,
        a.duration.as_secs_f64(),
        n,
        n as f64 / a.duration.as_secs_f64(),
        pct(0.50),
        pct(0.90),
        pct(0.99),
        all.lat_us.last().copied().unwrap_or(0),
        all.errors,
        all.non_2xx,
        all.bytes as f64 / a.duration.as_secs_f64() / 1e6
    );
}
