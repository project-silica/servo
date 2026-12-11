//! Minimal zero-dependency Rust HTTP/1.1 server for Silica QEMU verification.
//! Serves a packed `silica-browser.pkg` directory plus a live HTML5/CSS/JS test page.

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::thread;

const TEST_HTML: &str = r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>Servo on Silica</title>
<style>
  body { font-family: sans-serif; background: #142038; color: #f4f7fb; padding: 32px; }
  h1 { color: #67e8f9; }
  .card { background: #1e293b; border-radius: 12px; padding: 20px; border: 1px solid #334155; }
</style>
</head>
<body>
  <div class="card">
    <h1>Servo v0.9.0 on Silica OS</h1>
    <p id="status">Loading JS...</p>
  </div>
  <script>document.getElementById('status').textContent = 'SpiderMonkey JS OK: ' + (6 * 7);</script>
</body>
</html>"#;

fn handle(mut stream: TcpStream, pkg_dir: &Path) {
    let mut buf = [0u8; 4096];
    let n = match stream.read(&mut buf) {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let first_line = req.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or("/");

    if method == "POST" && path == "/screenshot.ppm" {
        let sep = match buf[..n].windows(4).position(|w| w == b"\r\n\r\n") {
            Some(p) => p,
            None => return,
        };
        let hdr_str = String::from_utf8_lossy(&buf[..sep]);
        let content_len: usize = hdr_str
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
            })
            .unwrap_or(0);
        let mut body = Vec::with_capacity(content_len);
        body.extend_from_slice(&buf[sep + 4..n]);
        while body.len() < content_len {
            let mut chunk = [0u8; 65536];
            let Ok(r) = stream.read(&mut chunk) else { break };
            if r == 0 { break; }
            body.extend_from_slice(&chunk[..r]);
        }
        let out_path = pkg_dir.parent().unwrap_or(pkg_dir).join("servo-silica-screenshot.ppm");
        let _ = fs::write(&out_path, &body);
        eprintln!("host-server: saved screenshot {} ({} bytes)", out_path.display(), body.len());
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK");
        return;
    }

    if path == "/test.html" || path == "/" {
        let body = TEST_HTML.as_bytes();
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(hdr.as_bytes());
        let _ = stream.write_all(body);
        return;
    }

    let rel = path.trim_start_matches('/');
    if rel.is_empty() || rel.contains("..") {
        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    }
    let full = pkg_dir.join(rel);
    let Ok(mut file) = fs::File::open(&full) else {
        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    let Ok(meta) = file.metadata() else {
        return;
    };
    let hdr = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        meta.len()
    );
    if stream.write_all(hdr.as_bytes()).is_err() {
        return;
    }
    let _ = std::io::copy(&mut file, &mut stream);
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let bind = args.get(1).map(String::as_str).unwrap_or("127.0.0.1:18080");
    let pkg_dir = PathBuf::from(args.get(2).expect("usage: host-server <addr:port> <pkg-dir>"));
    let listener = TcpListener::bind(bind).expect("bind http server");
    eprintln!("host-server listening on http://{bind} serving {}", pkg_dir.display());
    for conn in listener.incoming().flatten() {
        let dir = pkg_dir.clone();
        thread::spawn(move || handle(conn, &dir));
    }
}
