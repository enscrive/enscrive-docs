//! End-to-end process integration test for zero-key `enscrive-docs serve`
//! with offline BM25 fallback and fail-closed Trust Sphere enforcement.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

struct TempWorkspace {
    path: PathBuf,
}

impl TempWorkspace {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "enscrive-docs-e2e-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp workspace");
        Self { path }
    }

    fn write(&self, rel: &str, content: &str) {
        let file = self.path.join(rel);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("create parent dirs");
        }
        std::fs::write(file, content).expect("write fixture file");
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_local_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().unwrap().port()
}

fn http_get(addr: SocketAddr, path: &str) -> std::io::Result<(u16, String)> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes())?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw)?;
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing separator"))?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "missing status"))?;
    Ok((status, body.to_string()))
}

fn wait_for_healthz(addr: SocketAddr, child: &mut Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(exit) = child.try_wait().expect("poll child status") {
            panic!("enscrive-docs serve exited early with status {exit}");
        }
        if let Ok((200, body)) = http_get(addr, "/healthz")
            && body == "ok"
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for enscrive-docs serve on {addr}/healthz");
}

#[test]
fn zero_key_serve_binary_starts_cleanly_and_serves_fail_closed_bm25_search() {
    let ws = TempWorkspace::new("zero-key-serve");
    ws.write(
        "enscrive-docs.toml",
        r#"
[site]
title = "Offline Local Docs"
description = "Zero-key local developer docs."

[[corpora]]
name = "guides"
voice = "guides-voice"
path = "./docs"
glob = "**/*.md"

[[voices]]
name = "guides-voice"
chunking_strategy = "baseline"
"#,
    );
    ws.write(
        "docs/bm25-title.md",
        "---\ntitle: Retrieval Ranking\nsphere: public\n---\n# Retrieval Ranking\n\nExplains offline retrieval ranking with deterministic scores.\n",
    );
    ws.write(
        "docs/body-mention.md",
        "---\ntitle: General Notes\nsphere: public\n---\n# General Notes\n\nIncludes one mention of retrieval in passing.\n",
    );
    ws.write(
        "docs/internal-secret.md",
        "---\ntitle: Internal Retrieval Design\nsphere: internal-dev\n---\n# Internal Retrieval Design\n\nRestricted internaldevcanary retrieval architecture.\n",
    );
    ws.write(
        "docs/enclave-secret.md",
        "---\ntitle: Enclave Key Rotation\nsphere: operator-enclave\n---\n# Enclave Key Rotation\n\nRestricted enclavecanary retrieval vault.\n",
    );

    let port = free_local_port();
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_enscrive-docs"))
            .arg("--config")
            .arg(ws.path.join("enscrive-docs.toml"))
            .arg("serve")
            .arg("--bind")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .env_remove("ENSCRIVE_API_KEY")
            .env_remove("ENSCRIVE_BASE_URL")
            .env_remove("ENSCRIVE_PROFILE")
            .env_remove("ENSCRIVE_DOCS_SPHERE")
            .env("HOME", &ws.path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn enscrive-docs serve"),
    );

    wait_for_healthz(addr, &mut child.0, Duration::from_secs(10));

    // 1. Public search works with zero API key, labels `offline_bm25`, and ranks title over body.
    let (status, body) = http_get(addr, "/search?q=retrieval").expect("GET /search");
    assert_eq!(status, 200);
    let json: serde_json::Value = serde_json::from_str(&body).expect("parse JSON");
    assert_eq!(json["mode"], "offline_bm25");
    let results = json["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["document_id"], "bm25-title.md");
    assert_eq!(results[1]["document_id"], "body-mention.md");
    assert!(
        results[0]["highlighted_snippet"]
            .as_str()
            .unwrap()
            .contains("<mark>retrieval</mark>")
    );

    // 2. Strict fail-closed Trust Sphere enforcement: private & enclave docs NEVER leak.
    for restricted in ["internaldevcanary", "enclavecanary"] {
        let (st, raw) = http_get(addr, &format!("/search?q={restricted}")).expect("GET restricted");
        assert_eq!(st, 200);
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("parse JSON");
        assert_eq!(parsed["mode"], "offline_bm25");
        assert!(
            parsed["results"].as_array().unwrap().is_empty(),
            "zero-key serve leaked restricted query {restricted}: {parsed}"
        );
    }
}
