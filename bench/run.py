#!/usr/bin/env python3
"""Benchmark driver: Iskra vs an axum/hyper reference vs Python's http.server.

Starts each server on 127.0.0.1, pins it to its own CPUs with taskset, drives it
with `oha` (independent load tool) and with the bundled `loadgen` example, and
prints a Markdown table. Everything it starts is stopped again at the end.

    python3 bench/run.py [--duration 10] [--connections 64] [--server-cpus 0-3] [--client-cpus 4-7]
"""
import argparse, json, os, platform, re, shutil, signal, subprocess, sys, time, socket

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WWW = os.path.join(ROOT, "bench", "www")


def wait_port(port, timeout=10):
    t0 = time.time()
    while time.time() - t0 < timeout:
        try:
            socket.create_connection(("127.0.0.1", port), 0.2).close()
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"port {port} did not open")


def cpu_info():
    model = "unknown"
    try:
        for line in open("/proc/cpuinfo"):
            if line.startswith("model name"):
                model = line.split(":", 1)[1].strip()
                break
    except OSError:
        pass
    mem = ""
    try:
        kb = int(re.search(r"MemTotal:\s+(\d+)", open("/proc/meminfo").read()).group(1))
        mem = f"{kb / 1048576:.0f} GiB RAM"
    except Exception:
        pass
    return f"{model}, {os.cpu_count()} logical CPUs, {mem}, {platform.release()}"


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)


def oha(client_cpus, port, path, conns, dur):
    r = run(["taskset", "-c", client_cpus, "oha", "-z", f"{dur}s", "-c", str(conns), "--no-tui",
             "--output-format", "json", f"http://127.0.0.1:{port}{path}"])
    d = json.loads(r.stdout)
    s = d["summary"]
    lat = d["latencyPercentiles"]
    ok = sum(v for k, v in d["statusCodeDistribution"].items() if k.startswith("2"))
    total = sum(d["statusCodeDistribution"].values())
    return dict(rps=s["requestsPerSec"], p50=lat["p50"] * 1e6, p99=lat["p99"] * 1e6,
                errors=total - ok + sum(v for k, v in d.get("errorDistribution", {}).items()
                                            if "deadline" not in k))


def loadgen(client_cpus, port, path, conns, dur):
    exe = os.path.join(ROOT, "target", "release", "examples", "loadgen")
    r = run(["taskset", "-c", client_cpus, exe, f"127.0.0.1:{port}", path, "-c", str(conns), "-d", str(dur)])
    m = re.search(r"rps=(\d+).*p50=(\d+) p90=(\d+) p99=(\d+).*errors=(\d+) non2xx=(\d+)", r.stdout)
    return dict(rps=float(m.group(1)), p50=float(m.group(2)), p99=float(m.group(4)),
                errors=int(m.group(5)) + int(m.group(6)))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--duration", type=int, default=10)
    ap.add_argument("--connections", type=int, nargs="+", default=[1, 64])
    ap.add_argument("--server-cpus", default="0-3")
    ap.add_argument("--client-cpus", default="4-7")
    a = ap.parse_args()

    have_oha = shutil.which("oha") is not None
    servers = {
        "iskra": (18081, [os.path.join(ROOT, "target", "release", "examples", "bench_server"), "127.0.0.1:18081", WWW]),
        "axum (hyper)": (18082, [os.path.join(ROOT, "bench", "baseline-axum", "target", "release", "baseline-axum"), "127.0.0.1:18082", WWW]),
        "python http.server": (18083, [sys.executable, "-m", "http.server", "18083", "--bind", "127.0.0.1", "--directory", WWW]),
    }
    workloads = [("GET /hello (13 B, plain text)", "/hello"), ("GET /small.html (4 KB file)", "/small.html")]
    rows = []
    procs = []
    try:
        for name, (port, cmd) in servers.items():
            p = subprocess.Popen(["taskset", "-c", a.server_cpus] + cmd, stdout=subprocess.DEVNULL,
                                 stderr=subprocess.DEVNULL)
            procs.append(p)
            wait_port(port)
            for wl, path in workloads:
                if name.startswith("python") and path == "/hello":
                    continue  # http.server has no such route
                for c in a.connections:
                    for tool, fn in (("oha", oha), ("loadgen", loadgen)):
                        if tool == "oha" and not have_oha:
                            continue
                        # warm-up
                        fn(a.client_cpus, port, path, c, 2)
                        res = fn(a.client_cpus, port, path, c, a.duration)
                        rows.append((wl, c, name, tool, res))
                        print(f"{wl:32} c={c:<3} {name:20} {tool:8} {res['rps']:>10.0f} rps  p50={res['p50']:.0f}us  p99={res['p99']:.0f}us  err={res['errors']}", flush=True)
            p.send_signal(signal.SIGTERM)
            p.wait(timeout=15)
            procs.remove(p)
    finally:
        for p in procs:
            p.kill()
            p.wait()

    print("\n### Machine\n" + cpu_info())
    print(f"server pinned to CPUs {a.server_cpus}, load generator to {a.client_cpus}; {a.duration}s per run after a 2s warm-up\n")
    print("| Workload | Conns | Server | Tool | Req/s | p50 (us) | p99 (us) | Errors |")
    print("|---|---:|---|---|---:|---:|---:|---:|")
    for wl, c, name, tool, r in rows:
        print(f"| {wl} | {c} | {name} | {tool} | {r['rps']:,.0f} | {r['p50']:,.0f} | {r['p99']:,.0f} | {r['errors']} |")


if __name__ == "__main__":
    main()
