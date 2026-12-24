//! What a hostile sandbox can cost this process: a server that answers in place of the API and of envd.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use e2b::proto::process as pb;
use e2b::*;
use prost::Message;

fn event(event: pb::process_event::Event) -> Vec<u8> {
    let message = pb::StartResponse {
        event: Some(pb::ProcessEvent { event: Some(event) }),
    }
    .encode_to_vec();
    let mut frame = vec![0];
    frame.extend_from_slice(&(message.len() as u32).to_be_bytes());
    frame.extend(message);
    frame
}

fn stdout(text: Vec<u8>) -> Vec<u8> {
    event(pb::process_event::Event::Data(pb::process_event::DataEvent {
        output: Some(pb::process_event::data_event::Output::Stdout(text.into())),
    }))
}

fn chunk(stream: &mut TcpStream, data: &[u8]) -> std::io::Result<()> {
    write!(stream, "{:x}\r\n", data.len())?;
    stream.write_all(data)?;
    stream.write_all(b"\r\n")
}

/// Answers `Start` with `piece` again and again; the paths asked for are in the list.
fn serve(piece: Vec<u8>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, piece, log) = (stream.unwrap(), piece.clone(), log.clone());
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut first, mut length) = (String::new(), 0);
                reader.read_line(&mut first).unwrap();
                for line in reader.by_ref().lines().map(Result::unwrap) {
                    if line.is_empty() {
                        break;
                    }
                    if let Some(n) = line.to_lowercase().strip_prefix("content-length: ") {
                        length = n.parse().unwrap();
                    }
                }
                std::io::copy(&mut reader.by_ref().take(length), &mut std::io::sink()).unwrap();
                log.lock().unwrap().push(first.clone());
                if first.contains("/process.Process/Start") {
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: application/connect+proto\r\ntransfer-encoding: chunked\r\n\r\n";
                    stream.write_all(head.as_bytes()).unwrap();
                    let start = pb::process_event::Event::Start(pb::process_event::StartEvent { pid: 7 });
                    let _ = chunk(&mut stream, &event(start));
                    while chunk(&mut stream, &piece).is_ok() {}
                } else if first.contains("/process.Process/") {
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/proto\r\nconnection: close\r\ncontent-length: 0\r\n\r\n");
                } else {
                    let body = r#"{"templateID":"t","sandboxID":"s1","clientID":"c","envdVersion":"0.6.2","envdAccessToken":"x"}"#;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
        }
    });
    (url, asked)
}

async fn run(piece: Vec<u8>) -> (Error, Vec<String>) {
    let (url, asked) = serve(piece);
    let config = ConnectionConfig::from_env()
        .with_api_key("key")
        .with_api_url(&url)
        .with_sandbox_url(&url);
    let sandbox = Sandbox::connect("s1", None, &config).await.unwrap();
    let options = CommandOptions::new().max_output(1 << 20);
    let run = tokio::time::timeout(Duration::from_secs(20), sandbox.commands.run("yes", options));
    let error = run.await.expect("an end").unwrap_err();
    let asked = asked.lock().unwrap().clone();
    (error, asked)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_that_says_too_much_is_killed() {
    let (error, asked) = run(stdout(vec![b'x'; 32 << 10])).await;
    assert!(matches!(error, Error::OutputLimit(1048576)), "{error}");
    assert!(asked.iter().any(|a| a.contains("SendSignal")), "{asked:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn many_small_pieces_count_too() {
    let (error, _) = run(stdout(Vec::new())).await;
    assert!(matches!(error, Error::OutputLimit(_)), "{error}");
}
