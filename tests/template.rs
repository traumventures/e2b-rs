//! The template builder against a server that records the requests. The file hashes are those `e2b` 2.68.0 computes
//! (`Template.toJSON`) for the same files.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use e2b::*;
use serde_json::{json, Value};

const ONE: &str = "ca588aaf4365e25ef5f57b631ef6a0247731a4b30ae53dc19d7714da719144cc";
const DIR: &str = "c01daca040098eb2fa83f5a66a762ca4a67cd313cd6a6bb7d76c1556d45b2b2c";
const GLOB: &str = "817d7fa39f5f78e2e5c29d80e251fab291c4d240398be7a0cefc7a795686bf43";

struct Request {
    line: String,
    api_key: bool,
    body: Vec<u8>,
}

/// Answers each request with what `answer` makes of its first line, one connection each.
fn serve(answer: impl Fn(&str) -> (u16, Value) + Send + 'static) -> (String, Arc<Mutex<Vec<Request>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut data = Vec::new();
            let mut chunk = [0; 65536];
            let head = loop {
                if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at;
                }
                let n = stream.read(&mut chunk).unwrap();
                data.extend_from_slice(&chunk[..n]);
            };
            let text = String::from_utf8_lossy(&data[..head]).to_lowercase();
            let length = text
                .lines()
                .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
                .unwrap_or(0);
            while data.len() < head + 4 + length {
                let n = stream.read(&mut chunk).unwrap();
                data.extend_from_slice(&chunk[..n]);
            }
            let line = String::from_utf8_lossy(&data[..head])
                .lines()
                .next()
                .unwrap()
                .replace(" HTTP/1.1", "");
            let (status, body) = answer(&line);
            log.lock().unwrap().push(Request {
                line,
                api_key: text.contains("x-api-key"),
                body: data[head + 4..].to_vec(),
            });
            let body = body.to_string();
            let answer = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(answer.as_bytes()).unwrap();
        }
    });
    (url, seen)
}

fn context(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("d/sub")).unwrap();
    for (path, text, mode) in [
        ("one", "hello\n", 0o755),
        ("d/a.txt", "a", 0o644),
        ("d/sub/.hidden", "h", 0o644),
        ("d/sub-x", "x", 0o644),
    ] {
        std::fs::write(dir.join(path), text).unwrap();
        std::fs::set_permissions(dir.join(path), std::fs::Permissions::from_mode(mode)).unwrap();
    }
    for path in ["d", "d/sub"] {
        std::fs::set_permissions(dir.join(path), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::os::unix::fs::symlink("a.txt", dir.join("d/link")).unwrap();
    dir
}

fn config(url: &str) -> ConnectionConfig {
    ConnectionConfig::from_env().with_api_key("key").with_api_url(url)
}

#[tokio::test]
async fn a_build_sends_what_the_official_sdk_sends() {
    let base = Arc::new(Mutex::new(String::new()));
    let own = base.clone();
    let polls = Mutex::new(0);
    let (url, seen) = serve(move |line| {
        let upload = json!({ "present": false, "url": format!("{}/upload?sig=1", own.lock().unwrap()) });
        let entry = json!({ "timestamp": "2026-12-24T10:00:00Z", "level": "info", "message": "step" });
        match line {
            "POST /v3/templates" => (202, json!({ "templateID": "tpl", "buildID": "b1" })),
            l if l.ends_with(DIR) => (201, json!({ "present": true })),
            l if l.starts_with("GET /templates/tpl/files/") => (201, upload),
            l if l.starts_with("GET /templates/tpl/builds/b1/status") => {
                *polls.lock().unwrap() += 1;
                match *polls.lock().unwrap() {
                    1 => (200, json!({ "status": "building", "logEntries": [entry] })),
                    2 => (200, json!({ "status": "ready", "logEntries": [entry] })),
                    _ => (200, json!({ "status": "ready", "logEntries": [] })),
                }
            }
            _ => (200, json!({})),
        }
    });
    *base.lock().unwrap() = url.clone();

    let lines = Arc::new(Mutex::new(0));
    let counted = lines.clone();
    let options = BuildOptions {
        memory_mb: Some(2048),
        on_log: Some(Arc::new(move |_| *counted.lock().unwrap() += 1)),
        ..BuildOptions::default()
    };
    let template = Template::from_image("debian:stable-slim").context(context("build"));
    let template = template
        .copy("one", "/one")
        .unwrap()
        .copy("d", "/d")
        .unwrap()
        .copy("d/*", "/e")
        .unwrap();
    let info = template.build("zap-editor", options, &config(&url)).await.unwrap();
    assert_eq!((info.template_id.as_str(), info.build_id.as_str()), ("tpl", "b1"));
    assert_eq!(*lines.lock().unwrap(), 2, "every log entry once");

    let seen = seen.lock().unwrap();
    let requests: Vec<&str> = seen.iter().map(|r| r.line.as_str()).collect();
    assert_eq!(
        requests,
        [
            "POST /v3/templates".to_owned(),
            format!("GET /templates/tpl/files/{ONE}"),
            "PUT /upload?sig=1".to_owned(),
            format!("GET /templates/tpl/files/{DIR}"),
            format!("GET /templates/tpl/files/{GLOB}"),
            "PUT /upload?sig=1".to_owned(),
            "POST /v2/templates/tpl/builds/b1".to_owned(),
            "GET /templates/tpl/builds/b1/status?logsOffset=0".to_owned(),
            "GET /templates/tpl/builds/b1/status?logsOffset=1".to_owned(),
            "GET /templates/tpl/builds/b1/status?logsOffset=2".to_owned(),
        ]
    );
    let json = |i: usize| serde_json::from_slice::<Value>(&seen[i].body).unwrap();
    assert_eq!(json(0), json!({ "name": "zap-editor", "memoryMB": 2048 }));
    assert!(!seen[2].api_key, "the upload link is no place for the API key");
    let step =
        |src: &str, dest: &str, hash: &str| json!({ "type": "COPY", "args": [src, dest, "", ""], "force": false, "filesHash": hash });
    assert_eq!(
        json(6),
        json!({
            "fromImage": "debian:stable-slim",
            "force": false,
            "steps": [step("one", "/one", ONE), step("d", "/d", DIR), step("d/*", "/e", GLOB)],
        })
    );

    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&seen[5].body[..]));
    let packed: Vec<String> = archive
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().display().to_string())
        .collect();
    assert_eq!(packed, ["d/a.txt", "d/link", "d/sub", "d/sub-x", "d/sub/.hidden"].map(String::from));
}

#[tokio::test]
async fn a_failed_build_says_why() {
    let (url, _) = serve(|line| match line {
        "POST /v3/templates" => (202, json!({ "templateID": "tpl", "buildID": "b1" })),
        l if l.contains("/status") => (
            200,
            json!({ "status": "error", "logEntries": [], "reason": { "message": "exit 1", "step": "2" } }),
        ),
        _ => (200, json!({})),
    });
    let (template, config) = (Template::from_template("base").run_cmd("false"), config(&url));
    let error = template.build("x", BuildOptions::default(), &config).await.unwrap_err();
    assert_eq!(
        (error.kind(), error.to_string().as_str()),
        ("BuildError", "template build failed: step 2: exit 1")
    );
}

#[tokio::test]
async fn files_nobody_would_expect_are_not_uploaded() {
    let dir = context("ignored");
    std::fs::write(dir.join(".dockerignore"), "d\n").unwrap();
    let template = Template::from_image("a").context(&dir).copy("d", "/d").unwrap();
    // Refused before anything is sent: nobody listens there.
    let error = template
        .build("x", BuildOptions::default(), &config("http://127.0.0.1:9"))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "InvalidArgumentError");
    std::fs::remove_file(dir.join(".dockerignore")).unwrap();
    let template = Template::from_image("a").context(&dir).copy("missing", "/d").unwrap();
    let error = template
        .build("x", BuildOptions::default(), &config("http://127.0.0.1:9"))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), "FileUploadError");
}
