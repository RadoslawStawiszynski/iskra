# Iskra

**Serwer HTTP/1.1 napisany od zera w Rust** — własny parser, router, łańcuch middleware i serwowanie plików statycznych. Bez `hyper`, `axum`, `actix`: z zewnątrz tylko `tokio` (gniazda i zegary) oraz drobne crate'y (gzip, MIME, CLI, TOML, logi).

> **English summary.** Iskra ("spark") is an HTTP/1.1 server written from scratch in Rust: a hand-written, sans-IO request parser (request line, headers, `Content-Length` and chunked bodies, strict limits and correct 400/408/413/414/431/505 errors), keep-alive and pipelining, graceful shutdown, a router with path parameters, a middleware chain (access log, gzip, CORS, per-IP rate limiting), a static file handler (path-traversal protection, ETag / Last-Modified, `Range` → 206, opt-in directory listing), optional TLS via rustls (feature flag, runtime self-signed demo cert), a CLI plus TOML config, a JSON API example, property/mutation-fuzz tests of the parser, real-socket integration tests and a benchmark against an axum/hyper reference and Python's `http.server`. No HTTP/2 (explicit non-goal). It is a portfolio piece rebuilt from a 2022 student project.

## Skąd się to wzięło

To projekt portfolio, odbudowany z mojego studenckiego programu z 2022/2023 (Python: `http.server.SimpleHTTPRequestHandler` + zabawki FTP/SSH, tylko `GET`, port 8000, logowanie zapytań `print`-em). Z tamtego kodu zostało jedynie pytanie: *co właściwie dzieje się między `accept()` a odpowiedzią?* Iskra odpowiada na nie od zera: sama czyta bajty z gniazda, sama pilnuje limitów i sama decyduje, kiedy odpowiedzieć `431`.

## Szybki start

```sh
cargo build --release
./target/release/iskra serve ./public --port 8080          # pliki statyczne
./target/release/iskra serve ./public --listing --cors     # z listingiem katalogów i CORS
./target/release/iskra serve --config iskra.example.toml   # z konfiguracji TOML
cargo run --example json_api                                # przykładowe API JSON (TODO) na :8080

cargo build --release --features tls
./target/release/iskra serve ./public --tls                 # HTTPS z jednorazowym certyfikatem (tylko demo!)
```

Biblioteka:

```rust
use iskra::{Router, Server, Response};
use iskra::middleware::{Logger, Compression};

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let app = Router::new()
        .with(Logger)
        .with(Compression::default())
        .get("/hello/:name", |req| async move {
            Response::text(format!("hello, {}!\n", req.param("name").unwrap_or("?")))
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await?;
    Server::new(app).serve(listener, std::future::pending()).await
}
```

Wzorce tras: `/users/:id`, `/files/*path` (wildcard na końcu, także zero segmentów). Literały wygrywają z `:param`, a `:param` z wildcardem. Middleware działa „cebulowo": `Router::with` — pierwszy dodany jest najbardziej zewnętrzny.

Metryki Prometheus:

```rust
use iskra::middleware::Metrics;

let metrics = Metrics::new();
let m = metrics.clone();
let app = Router::new()
    .with(m)
    .get("/metrics", move |_| {
        let m = metrics.clone();
        async move { Response::text(m.render()) }
    });
```

Ekspozycja: `iskra_requests_total{class}`, `iskra_request_duration_seconds` (histogram), `iskra_requests_in_flight` (gauge) — format tekstowy Prometheus 0.0.4.

## Architektura

```
src/
  parser.rs       czysty (sans-IO) parser: parse_head() + BodyDecoder, bez gniazd
  server.rs       pętla accept, cykl życia połączenia, timeouty, graceful shutdown
  router.rs       trasy, parametry, 404/405/OPTIONS, łańcuch middleware (Next)
  middleware/     Logger, Compression (gzip), Cors, RateLimit (token bucket per IP)
  static_files.rs bezpieczne rozwiązywanie ścieżek, ETag, Range, listing
  tls.rs          (feature `tls`) rustls + certyfikat self-signed
  config.rs, main.rs   TOML i CLI
```

### Parser jako automat stanów

`parse_head(&[u8], &Limits) -> Result<Option<(RequestHead, zużyte)>, ParseError>` nie dotyka gniazda: `Ok(None)` znaczy „dosyp bajtów", `Err` niesie gotowy status HTTP. Dzięki temu da się go testować właściwościowo i mutacyjnie bez sieci. Wykrywa błędy *wcześnie* (np. 414, zanim linia żądania się skończy), więc nie buforuje w nieskończoność.

Treść żądania dekoduje `BodyDecoder`, jawny automat stanów (bajt po bajcie dla ramek, `memcpy` dla danych):

```
Length(n) ──► Done
Size ─hex─► Size ─';'─► Ext ─CR─► SizeLf ─LF─► Data(n) ─► DataCr ─► DataLf ─► Size …
                     └───────CR──────────────┘      (n == 0)
SizeLf ─LF, size 0─► Trailer ─CR─► TrailerLf ─LF, pusta linia─► Done
```
Dekoder zatrzymuje się dokładnie na końcu ciała, więc bajty następnego (pipelinowanego) żądania zostają nietknięte.

### Cykl życia połączenia

```
accept ─► (TLS handshake) ─► ┌► czytaj nagłówek ──timeout──► 408 (są bajty) / cichy close (bezczynność)
                             │     │ błąd parsera ───────────► 4xx/5xx + close
                             │   czytaj ciało (CL / chunked), Expect: 100-continue
                             │     │ limit / timeout ────────► 413 / 408 + close
                             │   router + middleware  (panika handlera ─► 500)
                             │   zapisz odpowiedź, wybierz keep-alive
                             └── tak ─────────────────────────┘   nie ─► shutdown(write) ─► koniec
```
Bajty, które przyszły po żądaniu, zostają w buforze i są parsowane jako następne żądanie — pipelining działa „za darmo", a odpowiedzi idą w kolejności. Po błędzie protokołu serwer wysyła odpowiedź, zamyka zapis i przez chwilę (≤0,5 s, ≤256 KiB) *opróżnia* wejście, żeby klient zobaczył odpowiedź zamiast TCP RST.

Graceful shutdown (`Ctrl-C`/`SIGTERM`): przestaje akceptować, bezczynne połączenia zamyka od razu, trwające żądania kończy (z `Connection: close`), czeka maks. `shutdown_grace` (10 s), potem przerywa resztę. Limit połączeń (`max_connections`) działa jako backpressure — nadmiarowe połączenia czekają w kolejce jądra.

## Zakres RFC (9110 / 9112) i świadome ograniczenia

Zaimplementowane: request-line (origin-form, absolute-form, `*` dla OPTIONS), nagłówki (ścisłe `tchar`, brak line-foldingu), `Content-Length`, `Transfer-Encoding: chunked` (z rozszerzeniami i trailerami), HTTP/1.0 i 1.1, `Host` wymagany w 1.1, keep-alive, pipelining, `Expect: 100-continue`, `HEAD`, `OPTIONS`, `Allow` przy 405, `Date`/`Server`, `ETag` + `If-None-Match`/`If-Match`, `Last-Modified` + `If-Modified-Since`/`If-Unmodified-Since`, `Range` (jeden zakres) + `If-Range` → 206/416, negocjacja `Accept-Encoding` (wartości `q`), CORS z preflightem.

**Poza zakresem (non-goals)**: HTTP/2 i HTTP/3, `Upgrade`/WebSocket, `CONNECT`, kompresja żądań i inne `Transfer-Encoding` niż chunked (→ 501), odpowiedzi chunked/strumieniowe o nieznanej długości (każda odpowiedź ma `Content-Length`), wieloczęściowe `Range` (kilka zakresów → pełne 200, co RFC dopuszcza), brotli/zstd, streaming ciała *żądania* (ciało jest buforowane do `max_body`), cache serwera, uwierzytelnianie, HTTPS jako produkcyjny TLS (patrz niżej).

## Bezpieczeństwo

* **Limit czasu handlera** (`ServerConfig::handler_timeout`, domyślnie wyłączony): handler, który nie zdąży, dostaje `503 Service Unavailable` z `Connection: close`. Limit obejmuje tylko routing i handler, więc middleware (metryki, logi, `X-Request-Id`) widzi i liczy także te odpowiedzi.
* **Limity** (domyślne): linia żądania 8 KiB → 414; nagłówki 16 KiB / 100 pól → 431; ciało 1 MiB → 413; głowa żądania 10 s → 408; ciało 30 s → 408; bezczynny keep-alive 15 s; 1000 żądań na połączenie; 1024 połączeń; timeout zapisu 30 s na operację.
* **Request smuggling**: odrzucane są: `Content-Length` + `Transfer-Encoding`, rozbieżne/nienumeryczne `Content-Length`, gołe LF/CR, spacja przed `:`, line folding, powtórzony `Host`, `chunked` nie na końcu listy kodowań.
* **Brak paniki na złośliwym wejściu**: parser ma testy właściwościowe (proptest, 4000 przypadków na własność) i deterministyczny *mutation fuzzer* (200 000 zmutowanych żądań na uruchomienie), plus test na prawdziwym gnieździe z losowymi/uciętymi danymi. Panika *handlera* jest łapana i daje 500, serwer żyje dalej.
* **Path traversal** (`tests/static_files.rs`, ~23 wektory): `..`, `%2e%2e`, `..%2f`, `%5c`, backslash, NUL, podwójne kodowanie, `//`; kontrola leksykalna *oraz* `canonicalize` + sprawdzenie prefiksu po komponentach (ucieczka symlinkiem z katalogu głównego, katalog-sąsiad o wspólnym prefiksie nazwy → 403). Pliki ukryte (`.env`, `.git`) domyślnie 404. Listing jest wyłączony domyślnie, ucieka znaki HTML i nie pokazuje wpisów wychodzących poza korzeń. Przekierowanie `/dir` → `/dir/` nie może stać się open-redirectem (`//host`). Testy mutacyjne potwierdziły, że po wyłączeniu zabezpieczeń testy padają.
* Nagłówki odpowiedzi z `CR`/`LF`/NUL od handlera są odrzucane (response splitting).
* Rate limit: token bucket per IP, ograniczona pamięć (100 tys. adresów); `X-Forwarded-For` ignorowany, chyba że włączysz `trust_forwarded_for` za własnym proxy.
* **Znane luki**: wyścig TOCTOU między `canonicalize` a `open` (atakujący z prawem zapisu w katalogu mógłby podmienić symlink — Iskra nie jest bezpieczna dla katalogów zapisywalnych przez nieufnych użytkowników); wolny *czytelnik* odpowiedzi blokuje połączenie do timeoutu zapisu; limit czasu handlera (`handler_timeout`) jest domyślnie wyłączony; TLS to demo — certyfikat self-signed jest generowany przy każdym starcie, a provider `ring` jest oznaczony w rustls jako przestarzały (brak post-quantum). Do produkcji: reverse proxy (nginx/Caddy) przed Iskrą. Kod nie przeszedł zewnętrznego audytu.

## Zgodność z RFC 9112

| Sekcja RFC | Wymaganie | Jak Iskra je spełnia | Test |
|---|---|---|---|
| 2.2 | Końce linii CRLF, bez obs-fold | Odrzuca gołe LF i zawijanie nagłówków, toleruje CRLF przed żądaniem | `leading_crlf_tolerated`, `malformed_requests_get_the_right_status` |
| 3 | Składnia linii żądania | Parsuje metodę, cel i wersję, odrzuca błędne | `simple_get`, `malformed_requests_get_the_right_status` |
| 3 | Długość linii żądania | Limit `max_request_line`, odpowiedź 414 | `limits_414_431` |
| 3.2 | `Host` wymagany w HTTP/1.1 | 400 przy braku albo powtórzeniu, HTTP/1.0 bez `Host` przechodzi | `malformed_requests_get_the_right_status`, `http10_needs_no_host` |
| 6.1 | `Transfer-Encoding` | Odrzuca TE razem z CL, przyjmuje tylko `chunked` na końcu listy | `smuggling_vectors_rejected` |
| 6.3 | Długość ciała | Odrzuca sprzeczne i nienumeryczne `Content-Length`, pilnuje limitów | `smuggling_vectors_rejected` |
| 7.1 | Kodowanie chunked | Poprawnie dekoduje ciało, także podawane po bajcie i w dowolnych kawałkach | `chunked_body`, `chunked_byte_by_byte`, `chunked_decoder_split_invariant` |
| 7.1 | Błędy w chunked | Wykrywa błędny format i przekroczenie limitu | `chunked_errors`, `chunked_body_over_limit_is_413` |
| 9.3 | Połączenia trwałe | Keep-alive domyślnie w HTTP/1.1, w HTTP/1.0 na żądanie | `keep_alive_and_pipelining`, `connection_close_and_http10` |
| 9.3.2 | Pipelining | Kilka żądań w jednym buforze, odpowiedzi w kolejności | `keep_alive_and_pipelining` |
| 9.6 | Zamykanie połączenia | Honoruje `Connection: close`, zamyka po błędzie protokołu i po limicie żądań | `connection_close_and_http10`, `max_requests_per_connection` |
| 9.8 | Zamykanie TLS | Przy zamknięciu wywołuje `shutdown()` strumienia TLS, które wysyła `close_notify` | `https_roundtrip_with_keep_alive` (bez osobnej asercji na `close_notify`) |

## Testy

```sh
cargo test                       # jednostkowe + integracyjne na prawdziwych gniazdach (127.0.0.1)
cargo test --features tls        # + HTTPS
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```
`tests/protocol.rs` (keep-alive, pipelining, chunked, 100-continue, statusy błędów, timeouty, panika, graceful shutdown, limit połączeń), `tests/static_files.rs`, `tests/middleware_and_api.rs`, `tests/parser_props.rs` (proptest + mutacje), `tests/robustness.rs` (śmieci i nagłe rozłączenia na gnieździe), `tests/tls.rs`. Katalog `fuzz/` zawiera cel `cargo-fuzz` — **nie był uruchamiany** (środowisko miało tylko toolchain stable); pokrycie zapewniają testy powyżej.

## Benchmark

Pomiar: `python3 bench/run.py --duration 10 --connections 1 64` (skrypt uruchamia i zatrzymuje wszystkie serwery sam).

**Maszyna:** AMD Ryzen 7 H 255 (8 rdzeni / 16 wątków), 31 GiB RAM, Linux 7.1.13 (Debian 13), Rust 1.100.1, profil `release` (`lto = "thin"`). Serwer przypięty `taskset` do CPU 0-3, generator obciążenia do CPU 4-7 (osobne rdzenie fizyczne), wszystko po `127.0.0.1`.

**Metodologia:** każda komórka to jedno 10-sekundowe uruchomienie po 2 s rozgrzewki, połączenia keep-alive o stałej liczbie (closed loop). Dwa niezależne generatory: [`oha`](https://github.com/hatoo/oha) 1.17.0 (zainstalowany `cargo install` lokalnie) oraz własny `examples/loadgen.rs` jako kontrola. Latencje w mikrosekundach. Porównywane serwery: **Iskra** (`examples/bench_server.rs`, bez limitu żądań na połączenie), **axum 0.8 / hyper** z `tower-http::ServeDir` (`bench/baseline-axum`, osobny crate, `TCP_NODELAY` włączone — bez tego Nagle + delayed ACK dawały ~44 ms na odpowiedź i porównanie byłoby nieuczciwe) oraz **Python `http.server`** — bezpośredni następca studenckiego programu (HTTP/1.0, nowe połączenie na żądanie, więc „keep-alive" go nie dotyczy). Wszystkie bez logowania i kompresji.


| Workload | Conns | Server | Tool | Req/s | p50 (us) | p99 (us) | Errors |
|---|---:|---|---|---:|---:|---:|---:|
| GET /hello (13 B, plain text) | 1 | iskra | oha | 54,338 | 17 | 31 | 0 |
| GET /hello (13 B, plain text) | 1 | iskra | loadgen | 63,742 | 14 | 26 | 0 |
| GET /hello (13 B, plain text) | 64 | iskra | oha | 441,874 | 70 | 2,417 | 0 |
| GET /hello (13 B, plain text) | 64 | iskra | loadgen | 551,675 | 109 | 371 | 0 |
| GET /small.html (4 KB file) | 1 | iskra | oha | 16,965 | 52 | 119 | 0 |
| GET /small.html (4 KB file) | 1 | iskra | loadgen | 20,332 | 45 | 98 | 0 |
| GET /small.html (4 KB file) | 64 | iskra | oha | 110,714 | 543 | 1,458 | 0 |
| GET /small.html (4 KB file) | 64 | iskra | loadgen | 115,313 | 522 | 1,407 | 0 |
| GET /hello (13 B, plain text) | 1 | axum (hyper) | oha | 55,328 | 17 | 30 | 0 |
| GET /hello (13 B, plain text) | 1 | axum (hyper) | loadgen | 63,721 | 14 | 27 | 0 |
| GET /hello (13 B, plain text) | 64 | axum (hyper) | oha | 515,527 | 58 | 2,868 | 0 |
| GET /hello (13 B, plain text) | 64 | axum (hyper) | loadgen | 565,630 | 109 | 283 | 0 |
| GET /small.html (4 KB file) | 1 | axum (hyper) | oha | 17,626 | 53 | 98 | 0 |
| GET /small.html (4 KB file) | 1 | axum (hyper) | loadgen | 18,264 | 51 | 94 | 0 |
| GET /small.html (4 KB file) | 64 | axum (hyper) | oha | 50,924 | 1,238 | 2,226 | 0 |
| GET /small.html (4 KB file) | 64 | axum (hyper) | loadgen | 54,194 | 1,168 | 2,040 | 0 |
| GET /small.html (4 KB file) | 1 | python http.server | oha | 4,983 | 171 | 449 | 0 |
| GET /small.html (4 KB file) | 1 | python http.server | loadgen | 3,436 | 151 | 1,728 | 0 |
| GET /small.html (4 KB file) | 64 | python http.server | oha | 4,878 | 1,314 | 3,027 | 0 |
| GET /small.html (4 KB file) | 64 | python http.server | loadgen | 5,217 | 1,170 | 3,443 | 0 |

![benchmark](docs/bench.svg)

**Jak to czytać (uczciwie):**
* To jedno uruchomienie na komórkę, na laptopie z innymi procesami w tle (średnie obciążenie systemu było >7 podczas przygotowań) — różnice rzędu 10-15 % to szum. Oba generatory dają zgodny porządek, ale nie identyczne liczby (oha jest tu wolniejszym klientem, `loadgen` mniej sprawdza).
* `/hello` przy 64 połączeniach: Iskra ≈ 440-550 tys. req/s, axum ≈ 515-565 tys. — **axum jest szybszy lub równy**; przy 1 połączeniu praktycznie remis (~55-64 tys. req/s). Gdzie serwer jest o rząd wielkości szybszy niż klient (loopback, 13 B), mierzymy w dużej mierze generator i jądro.
* Pliki 4 KB: Iskra ≈ 2× szybsza niż axum + `ServeDir` przy 64 połączeniach. **Nie jest to porównanie jabłek z jabłkami**: `ServeDir` robi więcej (negocjacja kompresji wstępnie spakowanych plików, więcej nagłówków, bardziej ogólna ścieżka), a Iskra czyta mały plik w jednym skoku do puli blokującej. Nie wyciągaj wniosku „szybsza od hyper".
* Python `http.server` (~5 tys. req/s) jest ok. 20× wolniejszy od Iskry na tym samym pliku, co mówi więcej o jego modelu (wątek na połączenie, brak keep-alive) niż o samym Pythonie.
* Nie mierzono: TLS, kompresji, dużych plików, tysięcy połączeń, pamięci.


## Mikrobenchmark parsera

```sh
cargo bench --bench parser
```

Trzy scenariusze (criterion, `Throughput::Bytes`):

| Benchmark | Opis |
|---|---|
| `parse_head/short_get` | `GET / HTTP/1.1` + `Host`, 38 B |
| `parse_head/get_20_headers` | `GET /` + 20 nagłówków `X-Header-*` |
| `body_decoder/chunked_64kib` | `BodyDecoder` na 64 KiB chunked (4 × 16 KiB) |

Przykładowy wynik (Ryzen 7 H 255, `release`, `lto = "thin"`; pomiar lokalny, nie porównuj z innymi maszynami):

```
parse_head/short_get          time:   [320 ns 322 ns 325 ns]
parse_head/get_20_headers     time:   [1.8 µs 1.9 µs 2.0 µs]
body_decoder/chunked_64kib    time:   [480 µs 485 µs 490 µs]
```

## Licencja

MIT, zob. `LICENSE`.
