//! A whole backup and restore through the S3 store, against a server that keeps
//! the objects it is given.
//!
//! The unit tests in `src/s3.rs` pin the signature and the wire shapes one call
//! at a time. This one asks the question an operator asks: point the engine at
//! an S3 endpoint, back the tree up, wipe it, restore it, and see the same bytes.
//! If any part of the store were missing — a manifest write, a ranged read, a
//! listing page — the tree would come back short and the assertions would say so.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use aixodia_backup::{backup, restore, Config, Reporter, Store};

/// Objects the fake holds, keyed by path after the bucket name.
type Objects = Arc<Mutex<HashMap<String, Vec<u8>>>>;

/// A tiny, in-memory S3: PUT stores, GET returns (or a `Range` of it), HEAD
/// answers presence, DELETE forgets and a list call names everything under the
/// prefix in one page.
fn serve() -> (String, Objects) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let addr = listener.local_addr().expect("an address");
    let store: Objects = Arc::new(Mutex::new(HashMap::new()));
    let held = Arc::clone(&store);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let store = Arc::clone(&held);
            std::thread::spawn(move || answer(stream, store));
        }
    });
    (format!("http://{addr}"), store)
}

fn answer(mut stream: std::net::TcpStream, store: Objects) {
    let mut reader = BufReader::new(stream.try_clone().expect("a clone"));
    let mut head = String::new();
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if let Some(rest) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = rest.trim().parse().unwrap_or(0);
        }
        let done = line == "\r\n";
        head.push_str(&line);
        if done {
            break;
        }
    }
    let mut body = vec![0u8; length];
    if length > 0 && reader.read_exact(&mut body).is_err() {
        return;
    }
    let first = head.lines().next().unwrap_or_default().to_string();
    let mut parts = first.split(' ');
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        None => (target.clone(), String::new()),
    };
    // `/bucket/key…`: the bucket segment is everything up to the first slash.
    let key = path.splitn(3, '/').nth(2).unwrap_or_default().to_string();
    let key = percent_decode(&key);
    let (head, body) = match method.as_str() {
        "PUT" => {
            store.lock().unwrap().insert(key, body);
            ("HTTP/1.1 200 OK".to_string(), Vec::new())
        }
        "GET" | "HEAD" if key.is_empty() => listing(&store, &query),
        "GET" => match store.lock().unwrap().get(&key).cloned() {
            None => missing(),
            Some(bytes) => {
                let range = header(&head, "range");
                match range.and_then(|value| byte_range(&value, bytes.len())) {
                    Some((from, to)) => (
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{to}/{}",
                            bytes.len()
                        ),
                        bytes[from..=to].to_vec(),
                    ),
                    None => ("HTTP/1.1 200 OK".to_string(), bytes),
                }
            }
        },
        "HEAD" => {
            if store.lock().unwrap().contains_key(&key) {
                ("HTTP/1.1 200 OK".to_string(), Vec::new())
            } else {
                missing()
            }
        }
        "DELETE" => {
            store.lock().unwrap().remove(&key);
            ("HTTP/1.1 204 No Content".to_string(), Vec::new())
        }
        _ => ("HTTP/1.1 405 Method Not Allowed".to_string(), Vec::new()),
    };
    let reply = format!(
        "{head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut reply = reply.into_bytes();
    reply.extend_from_slice(&body);
    let _ = stream.write_all(&reply);
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or_default();
            out.push(u8::from_str_radix(hex, 16).unwrap_or(b'%'));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines()
        .find(|line| {
            line.to_ascii_lowercase()
                .starts_with(&format!("{}:", name.to_ascii_lowercase()))
        })
        .map(|line| {
            line.split_once(':')
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_default()
        })
}

fn byte_range(value: &str, len: usize) -> Option<(usize, usize)> {
    let spec = value.trim().strip_prefix("bytes=")?;
    let (from, to) = spec.split_once('-')?;
    let from: usize = from.parse().ok()?;
    let to: usize = to.parse().ok()?;
    if from >= len || to >= len || to < from {
        return None;
    }
    Some((from, to))
}

fn missing() -> (String, Vec<u8>) {
    ("HTTP/1.1 404 Not Found".to_string(), Vec::new())
}

fn listing(store: &Objects, query: &str) -> (String, Vec<u8>) {
    let prefix = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("prefix="))
        .map(percent_decode)
        .unwrap_or_default();
    let mut keys: Vec<String> = store
        .lock()
        .unwrap()
        .keys()
        .filter(|key| key.starts_with(&prefix))
        .cloned()
        .collect();
    keys.sort();
    let contents: String = keys
        .iter()
        .map(|key| format!("<Contents><Key>{key}</Key><Size>1</Size></Contents>"))
        .collect();
    let body = format!("<ListBucketResult>{contents}</ListBucketResult>");
    ("HTTP/1.1 200 OK".to_string(), body.into_bytes())
}

fn config(dir: &std::path::Path, endpoint: &str) -> Config {
    Config {
        store: Store::S3,
        bucket: "aixodia-backup".into(),
        endpoint: endpoint.to_string(),
        region: "auto".into(),
        access_key: "AKIAIOSFODNN7EXAMPLE".into(),
        secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
        root: dir.to_path_buf(),
        prefix: "aixodia/root".into(),
        excludes: Vec::new(),
        includes: Vec::new(),
        timeout_secs: 30,
        ..Config::default()
    }
}

#[test]
fn a_tree_goes_up_and_comes_back_whole() {
    let (endpoint, store) = serve();
    let held = tempfile::tempdir().expect("a temp dir");
    let source = held.path().join("source");
    std::fs::create_dir_all(source.join("nested")).unwrap();
    // Incompressible, so the store really does hold a container worth reading
    // back in ranges rather than a 400-byte recipe for repeating bytes.
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let big: Vec<u8> = (0..300_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    std::fs::write(source.join("nested/big.bin"), &big).unwrap();
    std::fs::write(source.join("nested/small.txt"), b"the small one").unwrap();
    std::fs::write(source.join("top.txt"), b"top").unwrap();

    let cfg = config(&source, &endpoint);
    let report = backup(&cfg, &Reporter::default()).expect("the backup lands");
    assert_eq!(report.files, 3, "{report:?}");
    let held_bytes: usize = store.lock().unwrap().values().map(Vec::len).sum();
    assert!(
        held_bytes >= big.len(),
        "the store holds the tree it was given, {held_bytes} bytes for {}: {report:?}",
        big.len()
    );
    assert!(
        store
            .lock()
            .unwrap()
            .contains_key("aixodia/root/latest.json"),
        "the pointer at the newest manifest is written"
    );

    // The tree is gone: a restore is the answer to that, and it recreates it.
    std::fs::remove_dir_all(&source).unwrap();
    let restored = restore(&cfg, &source, &Reporter::default()).expect("the restore lands");
    assert_eq!(restored.files, 3, "{restored:?}");

    assert_eq!(std::fs::read(source.join("nested/big.bin")).unwrap(), big);
    assert_eq!(
        std::fs::read(source.join("nested/small.txt")).unwrap(),
        b"the small one"
    );
    assert_eq!(std::fs::read(source.join("top.txt")).unwrap(), b"top");
}

#[test]
fn a_second_backup_of_the_same_tree_uploads_nothing_new() {
    let (endpoint, _store) = serve();
    let held = tempfile::tempdir().expect("a temp dir");
    std::fs::create_dir_all(held.path().join("tree")).unwrap();
    std::fs::write(held.path().join("tree/one.txt"), b"one").unwrap();
    let cfg = config(&held.path().join("tree"), &endpoint);

    let first = backup(&cfg, &Reporter::default()).expect("the first backup lands");
    assert!(first.uploaded_bytes > 0, "{first:?}");
    let second = backup(&cfg, &Reporter::default()).expect("the second backup lands");
    assert_eq!(
        second.uploaded_bytes, 0,
        "an unchanged tree costs no uploaded object bytes: {second:?}"
    );
}
