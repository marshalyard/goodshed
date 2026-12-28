//! A running goodshed, for tests.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use goodshed::name::{Digest, Repository};
use goodshed::store::Store;
use tempfile::TempDir;

pub const PROGRAM: &str = env!("CARGO_BIN_EXE_goodshed");
pub const IMAGE: &str = "application/vnd.oci.image.manifest.v1+json";

pub struct Shed {
    pub folder: TempDir,
    pub child: Child,
    pub address: String,
}

pub struct Reply {
    pub status: u16,
    /// With lowercase names.
    pub head: String,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut lines = self.head.lines();
        lines.find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
    }

    pub fn text(&self) -> String {
        String::from_utf8(self.body.clone()).unwrap()
    }
}

pub fn repository(name: &str) -> Repository {
    name.parse().unwrap()
}

/// Adds a function with one file and gives the digests of the file and of the image.
pub fn add(store: &Store, name: &str, content: &[u8], tags: &[&str]) -> (Digest, Digest) {
    let to = repository(name);
    let file = store.put_file(&to, content).unwrap();
    let config = b"{\"architecture\":\"wasm\",\"os\":\"wasip2\"}";
    let about = store.put_file(&to, config).unwrap();
    let image = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": IMAGE,
        "config": {
            "mediaType": "application/vnd.wasm.config.v0+json",
            "digest": about.to_string(),
            "size": config.len(),
        },
        "layers": [{
            "mediaType": "application/wasm",
            "digest": file.to_string(),
            "size": content.len(),
        }],
    });
    let image = image.to_string();
    let image = image.as_bytes();
    let digest = store.put_image(&to, IMAGE, image, None).unwrap();
    for tag in tags {
        let tag = tag.parse().unwrap();
        store.put_image(&to, IMAGE, image, Some(&tag)).unwrap();
    }
    (file, digest)
}

impl Shed {
    /// Running with what `fill` stores before. `server` is more for that section of the config.
    pub fn new(server: &str, fill: impl FnOnce(&Store)) -> Self {
        let folder = tempfile::tempdir().unwrap();
        fill(&Store::open(&folder.path().join("data")).unwrap());
        Self::start(folder, server)
    }

    pub fn start(folder: TempDir, server: &str) -> Self {
        let path = |name: &str| folder.path().join(name);
        let config = format!(
            "server: {{ listen: '127.0.0.1:0' {server} }}\nstorage: {{ path: '{}' }}\n",
            path("data").display()
        );
        std::fs::write(path("config.yaml"), config).unwrap();
        // Few files may be open, so that a test sees when they are not closed.
        let mut child = Command::new("sh")
            .args(["-c", "ulimit -n 400 && exec \"$0\" run \"$1\"", PROGRAM])
            .arg(path("config.yaml"))
            .stderr(std::fs::File::create(path("log")).unwrap())
            .spawn()
            .unwrap();
        let start = Instant::now();
        let address = loop {
            let text = std::fs::read_to_string(path("log")).unwrap();
            // A line may be there only in part.
            let whole = text.split_inclusive('\n').find_map(|line| {
                let address = line.strip_prefix("listening on ")?;
                address.strip_suffix('\n')
            });
            if let Some(address) = whole {
                break address.into();
            }
            assert!(child.try_wait().unwrap().is_none(), "{text}");
            assert!(start.elapsed() < Duration::from_secs(20), "{text}");
            std::thread::sleep(Duration::from_millis(10));
        };
        Self {
            folder,
            child,
            address,
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.path("log")).unwrap()
    }

    /// Sends the start of a request, and leaves the answer to be read.
    pub fn open(&self, method: &str, path: &str, headers: &str) -> TcpStream {
        let mut stream = TcpStream::connect(&self.address).unwrap();
        let limit = Some(Duration::from_secs(20));
        stream.set_read_timeout(limit).unwrap();
        let request =
            format!("{method} {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n{headers}\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        stream
    }

    pub fn send(&self, method: &str, path: &str, headers: &str) -> Reply {
        reply(self.open(method, path, headers))
    }

    pub fn get(&self, path: &str) -> Reply {
        self.send("GET", path, "")
    }

    pub fn terminate(&self) {
        let id = self.child.id().to_string();
        Command::new("kill").args(["-TERM", &id]).status().unwrap();
    }
}

pub fn reply(mut stream: impl Read) -> Reply {
    let mut all = Vec::new();
    stream.read_to_end(&mut all).unwrap();
    let end = all.windows(4).position(|four| four == b"\r\n\r\n").unwrap();
    let body = all.split_off(end + 4);
    let head = String::from_utf8(all).unwrap();
    let lower = |line: &str| match line.split_once(':') {
        Some((name, value)) => format!("{}:{value}\n", name.to_lowercase()),
        None => format!("{line}\n"),
    };
    Reply {
        status: head[9..12].parse().unwrap(),
        head: head.lines().map(lower).collect(),
        body,
    }
}

impl Drop for Shed {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
