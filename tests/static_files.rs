//! Static file serving over real sockets, with a focus on path traversal.

mod common;
use common::*;
use iskra::{Router, StaticFiles};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

struct Site {
    _tmp: TempDir,
    server: TestServer,
    root: std::path::PathBuf,
}

async fn site(listing: bool, dotfiles: bool) -> Site {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let root = base.join("public");
    fs::create_dir_all(root.join("sub/deeper")).unwrap();
    fs::create_dir_all(root.join("emptydir")).unwrap();
    fs::write(root.join("index.html"), "<h1>home</h1>").unwrap();
    fs::write(root.join("hello.txt"), "0123456789").unwrap();
    fs::write(root.join("style.css"), "body{}").unwrap();
    fs::write(root.join("data.json"), "{\"a\":1}").unwrap();
    fs::write(root.join("pic.png"), [0x89, b'P', b'N', b'G']).unwrap();
    fs::write(root.join("unknown.zzzz"), "?").unwrap();
    fs::write(root.join(".secret"), "dotfile").unwrap();
    fs::write(root.join("sub/page.txt"), "in sub").unwrap();
    fs::write(root.join("sub/deeper/x.txt"), "deep").unwrap();
    fs::write(root.join("<script>alert(1)<.txt"), "xss").unwrap();
    // Secrets outside the root that must never be reachable.
    fs::write(base.join("secret.txt"), "TOP SECRET").unwrap();
    fs::create_dir_all(base.join("public-evil")).unwrap();
    fs::write(base.join("public-evil/loot.txt"), "SIBLING PREFIX LOOT").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(base.join("secret.txt"), root.join("link-out.txt")).unwrap();
        std::os::unix::fs::symlink(&base, root.join("link-dir")).unwrap();
        std::os::unix::fs::symlink(root.join("hello.txt"), root.join("link-in.txt")).unwrap();
        std::os::unix::fs::symlink(base.join("public-evil"), root.join("evil-sibling")).unwrap();
    }
    let files = StaticFiles::new(&root)
        .unwrap()
        .directory_listing(listing)
        .serve_dotfiles(dotfiles);
    let router = Router::new().serve_dir("/", files);
    let server = TestServer::start(router).await;
    Site {
        _tmp: tmp,
        server,
        root,
    }
}

async fn fetch(s: &Site, path: &str) -> Resp {
    once(s.server.addr, &get(path)).await
}

async fn fetch_with(s: &Site, path: &str, extra: &str) -> Resp {
    once(
        s.server.addr,
        format!("GET {path} HTTP/1.1\r\nHost: x\r\n{extra}\r\n").as_bytes(),
    )
    .await
}

#[tokio::test]
async fn serves_files_with_correct_mime_types() {
    let s = site(false, false).await;
    let cases = [
        ("/hello.txt", "text/plain; charset=utf-8"),
        ("/style.css", "text/css; charset=utf-8"),
        ("/data.json", "application/json; charset=utf-8"),
        ("/pic.png", "image/png"),
        ("/unknown.zzzz", "application/octet-stream"),
    ];
    for (p, ct) in cases {
        let r = fetch(&s, p).await;
        assert_eq!(r.status, 200, "{p}");
        assert_eq!(r.header("content-type"), Some(ct), "{p}");
        assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(r.header("accept-ranges"), Some("bytes"));
    }
    assert_eq!(fetch(&s, "/hello.txt").await.text(), "0123456789");
    assert_eq!(fetch(&s, "/").await.text(), "<h1>home</h1>"); // index.html
    assert_eq!(fetch(&s, "/sub/deeper/x.txt").await.text(), "deep");
    assert_eq!(fetch(&s, "/missing.txt").await.status, 404);
    assert_eq!(fetch(&s, "/hello.txt/extra").await.status, 404); // ENOTDIR
    assert_eq!(fetch(&s, "/link-in.txt").await.text(), "0123456789"); // inside-root symlink ok
    let r = once(
        s.server.addr,
        b"POST /hello.txt HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 405);
}

#[tokio::test]
async fn path_traversal_is_blocked() {
    let s = site(false, false).await;
    let attacks = [
        "/../secret.txt",
        "/../../../../../../etc/passwd",
        "/sub/../../secret.txt",
        "/%2e%2e/secret.txt",
        "/%2E%2E/secret.txt",
        "/.%2e/secret.txt",
        "/..%2fsecret.txt",
        "/%2e%2e%2fsecret.txt",
        "/sub/..%2f..%2fsecret.txt",
        "/..%5csecret.txt",
        "/..\\secret.txt",
        "/%2e%2e%5c%2e%2e%5csecret.txt",
        "/hello.txt%00.png",
        "/%00/../secret.txt",
        "//../secret.txt",
        "/./../secret.txt",
        "/sub/%2e%2e/%2e%2e/secret.txt",
        "/%252e%252e/secret.txt", // double-encoded: stays a literal, never decoded twice
        "/....//secret.txt",
        "/..;/secret.txt",
        "/link-out.txt",          // symlink to a file outside the root
        "/link-dir/secret.txt",   // symlinked directory outside the root
        "/evil-sibling/loot.txt", // symlink to a sibling directory sharing the root's name prefix
    ];
    for a in attacks {
        let r = fetch(&s, a).await;
        assert!(
            r.status == 403 || r.status == 404 || r.status == 400,
            "{a} -> {}",
            r.status
        );
        assert!(
            !r.text().contains("TOP SECRET")
                && !r.text().contains("LOOT")
                && !r.text().contains("root:"),
            "{a} leaked content"
        );
    }
    // The explicit traversal forms are 403, not just "missing".
    assert_eq!(fetch(&s, "/../secret.txt").await.status, 403);
    assert_eq!(fetch(&s, "/%2e%2e/secret.txt").await.status, 403);
    assert_eq!(fetch(&s, "/link-out.txt").await.status, 403);
    // The legit file next to it still works.
    assert_eq!(fetch(&s, "/hello.txt").await.status, 200);
}

#[tokio::test]
async fn dotfiles_hidden_unless_enabled() {
    let s = site(false, false).await;
    assert_eq!(fetch(&s, "/.secret").await.status, 404);
    assert_eq!(fetch(&s, "/sub/.hidden/x").await.status, 404);
    let s = site(false, true).await;
    assert_eq!(fetch(&s, "/.secret").await.text(), "dotfile");
}

#[tokio::test]
async fn directory_redirect_cannot_become_open_redirect() {
    let s = site(false, false).await;
    let r = fetch(&s, "/sub").await;
    assert_eq!(r.status, 301);
    assert_eq!(r.header("location"), Some("/sub/"));
    let r = fetch(&s, "/sub?x=1").await;
    assert_eq!(r.header("location"), Some("/sub/?x=1"));
    // "//sub" must not produce "//sub/" (protocol-relative URL => open redirect).
    let r = fetch(&s, "//sub").await;
    assert_eq!(r.status, 301);
    assert_eq!(r.header("location"), Some("/sub/"));
    assert!(!r.header("location").unwrap().starts_with("//"));
    // Same for a crafted authority-looking path.
    let r = fetch(&s, "//evil.example.com/sub").await;
    assert!(
        r.header("location").is_none_or(|l| !l.starts_with("//")),
        "{:?}",
        r.header("location")
    );
}

#[tokio::test]
async fn directory_without_index_is_forbidden_unless_listing_enabled() {
    let s = site(false, false).await;
    assert_eq!(fetch(&s, "/emptydir/").await.status, 403);
    assert_eq!(fetch(&s, "/sub/").await.status, 403);

    let s = site(true, false).await;
    let r = fetch(&s, "/sub/").await;
    assert_eq!(r.status, 200);
    let html = r.text();
    assert!(html.contains("page.txt") && html.contains("deeper/"));
    assert!(html.contains("href=\"../\""));
    // Root has an index.html, which wins over a listing.
    assert_eq!(fetch(&s, "/").await.text(), "<h1>home</h1>");
    // Hostile file names are escaped in HTML and percent-encoded in links.
    fs::remove_file(s.root.join("index.html")).unwrap();
    let html = fetch(&s, "/").await.text();
    assert!(
        !html.contains("<script>alert"),
        "unescaped file name in listing"
    );
    assert!(html.contains("&lt;script&gt;"));
    assert!(html.contains("%3Cscript%3E"));
    assert!(!html.contains(".secret"), "dotfiles must not be listed");
    assert!(
        !html.contains("link-out.txt"),
        "escaping symlinks must not be listed"
    );
    assert!(!html.contains("link-dir") && !html.contains("evil-sibling"));
}

#[tokio::test]
async fn etag_and_conditional_requests() {
    let s = site(false, false).await;
    let r = fetch(&s, "/hello.txt").await;
    let etag = r.header("etag").unwrap().to_string();
    let lm = r.header("last-modified").unwrap().to_string();
    assert!(etag.starts_with('"') && etag.ends_with('"'));

    let r = fetch_with(&s, "/hello.txt", &format!("If-None-Match: {etag}\r\n")).await;
    assert_eq!(r.status, 304);
    assert!(r.body.is_empty());
    assert_eq!(r.header("etag"), Some(etag.as_str()));
    let r = fetch_with(
        &s,
        "/hello.txt",
        &format!("If-None-Match: \"nope\", W/{etag}\r\n"),
    )
    .await;
    assert_eq!(r.status, 304);
    assert_eq!(
        fetch_with(&s, "/hello.txt", "If-None-Match: *\r\n")
            .await
            .status,
        304
    );
    assert_eq!(
        fetch_with(&s, "/hello.txt", "If-None-Match: \"other\"\r\n")
            .await
            .status,
        200
    );

    let r = fetch_with(&s, "/hello.txt", &format!("If-Modified-Since: {lm}\r\n")).await;
    assert_eq!(r.status, 304);
    let r = fetch_with(
        &s,
        "/hello.txt",
        "If-Modified-Since: Thu, 01 Jan 1970 00:00:00 GMT\r\n",
    )
    .await;
    assert_eq!(r.status, 200);
    // If-None-Match takes precedence over If-Modified-Since.
    let r = fetch_with(
        &s,
        "/hello.txt",
        &format!("If-None-Match: \"other\"\r\nIf-Modified-Since: {lm}\r\n"),
    )
    .await;
    assert_eq!(r.status, 200);
    // Garbage date is ignored.
    assert_eq!(
        fetch_with(&s, "/hello.txt", "If-Modified-Since: yesterday-ish\r\n")
            .await
            .status,
        200
    );

    // Preconditions for unsafe-ish use.
    assert_eq!(
        fetch_with(&s, "/hello.txt", "If-Match: \"other\"\r\n")
            .await
            .status,
        412
    );
    assert_eq!(
        fetch_with(&s, "/hello.txt", &format!("If-Match: {etag}\r\n"))
            .await
            .status,
        200
    );
    assert_eq!(
        fetch_with(
            &s,
            "/hello.txt",
            "If-Unmodified-Since: Thu, 01 Jan 1970 00:00:00 GMT\r\n"
        )
        .await
        .status,
        412
    );

    // The ETag changes when the file changes.
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(s.root.join("hello.txt"), "changed!!!!").unwrap();
    let r = fetch_with(&s, "/hello.txt", &format!("If-None-Match: {etag}\r\n")).await;
    assert_eq!(r.status, 200);
    assert_ne!(r.header("etag"), Some(etag.as_str()));
}

#[tokio::test]
async fn range_requests() {
    let s = site(false, false).await;
    let r = fetch_with(&s, "/hello.txt", "Range: bytes=2-5\r\n").await;
    assert_eq!(r.status, 206);
    assert_eq!(r.text(), "2345");
    assert_eq!(r.header("content-range"), Some("bytes 2-5/10"));
    assert_eq!(r.header("content-length"), Some("4"));

    let r = fetch_with(&s, "/hello.txt", "Range: bytes=7-\r\n").await;
    assert_eq!((r.status, r.text().as_str()), (206, "789"));
    let r = fetch_with(&s, "/hello.txt", "Range: bytes=-4\r\n").await;
    assert_eq!((r.status, r.text().as_str()), (206, "6789"));
    assert_eq!(r.header("content-range"), Some("bytes 6-9/10"));
    let r = fetch_with(&s, "/hello.txt", "Range: bytes=0-999\r\n").await;
    assert_eq!((r.status, r.text().as_str()), (206, "0123456789"));
    assert_eq!(r.header("content-range"), Some("bytes 0-9/10"));

    let r = fetch_with(&s, "/hello.txt", "Range: bytes=10-20\r\n").await;
    assert_eq!(r.status, 416);
    assert_eq!(r.header("content-range"), Some("bytes */10"));

    // Ignored (full 200): bad unit, multi-range, garbage, inverted.
    for h in [
        "Range: items=1-2",
        "Range: bytes=0-1,4-5",
        "Range: bytes=x-y",
        "Range: bytes=5-2",
    ] {
        let r = fetch_with(&s, "/hello.txt", &format!("{h}\r\n")).await;
        assert_eq!((r.status, r.text().as_str()), (200, "0123456789"), "{h}");
    }

    // If-Range: matching validator => 206, stale validator => full 200.
    let etag = fetch(&s, "/hello.txt")
        .await
        .header("etag")
        .unwrap()
        .to_string();
    let r = fetch_with(
        &s,
        "/hello.txt",
        &format!("Range: bytes=0-1\r\nIf-Range: {etag}\r\n"),
    )
    .await;
    assert_eq!(r.status, 206);
    let r = fetch_with(
        &s,
        "/hello.txt",
        "Range: bytes=0-1\r\nIf-Range: \"stale\"\r\n",
    )
    .await;
    assert_eq!((r.status, r.body.len()), (200, 10));

    // HEAD with Range reports the partial length without a body.
    let mut c = s.server.client().await;
    c.send(b"HEAD /hello.txt HTTP/1.1\r\nHost: x\r\nRange: bytes=0-3\r\n\r\n")
        .await;
    let r = c.read_head_response().await;
    assert_eq!(r.status, 206);
    assert_eq!(r.header("content-length"), Some("4"));
    // Connection still usable (no stray body bytes were written).
    c.send(&get("/hello.txt")).await;
    assert_eq!(c.read_response().await.text(), "0123456789");
}

#[tokio::test]
async fn large_file_streams_and_ranges_in_the_middle() {
    let s = site(false, false).await;
    let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(s.root.join("big.bin"), &data).unwrap();
    let r = fetch(&s, "/big.bin").await;
    assert_eq!(r.status, 200);
    assert!(r.body == data);
    let r = fetch_with(&s, "/big.bin", "Range: bytes=1000000-1999999\r\n").await;
    assert_eq!(r.status, 206);
    assert!(r.body == data[1_000_000..2_000_000]);
}

#[tokio::test]
async fn static_files_mounted_under_a_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("a.txt"), "A").unwrap();
    let router = Router::new()
        .get("/api/ping", |_| async { iskra::Response::text("pong") })
        .serve_dir("/assets", StaticFiles::new(tmp.path()).unwrap());
    let srv = TestServer::start(router).await;
    assert_eq!(once(srv.addr, &get("/assets/a.txt")).await.text(), "A");
    assert_eq!(once(srv.addr, &get("/api/ping")).await.text(), "pong");
    assert_eq!(once(srv.addr, &get("/a.txt")).await.status, 404);
    assert_eq!(once(srv.addr, &get("/assets/../a.txt")).await.status, 403);
    let _ = Path::new("");
}
