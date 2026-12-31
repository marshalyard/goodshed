//! The lines that logbook receives.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use common::*;
use serde_json::Value;

/// Takes what is sent and hands on every record, as its `about` and its text.
fn logbook() -> (String, Receiver<(String, String)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (records, received) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = BufReader::new(stream.unwrap());
            loop {
                let mut length = 0;
                let mut line = String::new();
                while stream.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                    let lower = line.to_lowercase();
                    if let Some(value) = lower.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    line.clear();
                }
                if line.is_empty() {
                    break;
                }
                let mut body = vec![0; length];
                stream.read_exact(&mut body).unwrap();
                let batch: Value = serde_json::from_slice(&body).unwrap();
                let all = &batch["resourceLogs"][0]["scopeLogs"][0]["logRecords"];
                for record in all.as_array().unwrap() {
                    let attributes = record["attributes"].as_array().unwrap();
                    let about = attributes.iter().find(|a| a["key"] == "logbook.about");
                    let text = |value: &Value| value.as_str().unwrap().to_string();
                    let _ = records.send((
                        text(&about.unwrap()["value"]["stringValue"]),
                        text(&record["body"]["stringValue"]),
                    ));
                }
                let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
                stream.get_mut().write_all(answer).unwrap();
            }
        }
    });
    (address, received)
}

#[test]
fn what_goodshed_says_goes_to_logbook() {
    let (address, received) = logbook();
    let more = format!("logbook: {{ url: 'http://{address}' }}\n");
    let shed = Shed::with(tempfile::tempdir().unwrap(), "", "", &more);
    push(&shed, "resize", b"code", "v1");

    let mut all: Vec<(String, String)> = Vec::new();
    let has = |all: &[(String, String)], about: &str, start: &str| {
        all.iter()
            .any(|(a, text)| a == about && text.starts_with(start))
    };
    while !(has(&all, "stationmaster::component/goodshed", "listening on ")
        && has(&all, "goodshed:default:repository/resize", "pushed resize@"))
    {
        match received.recv_timeout(Duration::from_secs(10)) {
            Ok(record) => all.push(record),
            Err(_) => panic!("only {all:?}"),
        }
    }
}
