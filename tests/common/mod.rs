//! A running goodshed, for tests.

#![allow(dead_code)]

pub mod station;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use goodshed::image::Image;
use goodshed::name::{Algorithm, Digest, Repository};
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

pub fn put_file(store: &Store, to: &Repository, content: &[u8]) -> Digest {
    let digest = Digest::of(Algorithm::Sha256, content);
    let mut upload = store.begin(to, Algorithm::Sha256).unwrap().1;
    upload.add(content).unwrap();
    assert!(store.finish(to, upload, &digest).unwrap());
    digest
}

pub fn put_image(store: &Store, to: &Repository, content: &[u8], tags: &[&str]) -> Digest {
    let digest = Digest::of(Algorithm::Sha256, content);
    let image = Image::parse(None, content).unwrap();
    let tags: Vec<_> = tags.iter().map(|tag| tag.parse().unwrap()).collect();
    let missing = store.put_image(to, &digest, &image, content, &tags);
    assert_eq!(missing.unwrap(), []);
    digest
}

pub const CONFIG: &[u8] = b"{\"architecture\":\"wasm\",\"os\":\"wasip2\"}";

/// A function whose code is `content`, as an image.
pub fn function(content: &[u8]) -> serde_json::Value {
    let digest = |content| Digest::of(Algorithm::Sha256, content).to_string();
    serde_json::json!({
        "schemaVersion": 2,
        "mediaType": IMAGE,
        "config": {
            "mediaType": "application/vnd.wasm.config.v0+json",
            "digest": digest(CONFIG),
            "size": CONFIG.len(),
        },
        "layers": [{
            "mediaType": "application/wasm",
            "digest": digest(content),
            "size": content.len(),
        }],
    })
}

/// Adds a function with one file and gives the digests of the file and of the image.
pub fn add(store: &Store, name: &str, content: &[u8], tags: &[&str]) -> (Digest, Digest) {
    let to = repository(name);
    let file = put_file(store, &to, content);
    put_file(store, &to, CONFIG);
    let image = function(content).to_string();
    (file, put_image(store, &to, image.as_bytes(), tags))
}

impl Shed {
    /// Running with what `fill` stores before. `server` is more for that section of the config.
    pub fn new(server: &str, fill: impl FnOnce(&Store)) -> Self {
        let folder = tempfile::tempdir().unwrap();
        fill(&Store::open(&folder.path().join("data")).unwrap());
        Self::start(folder, server, "")
    }

    /// `storage` is more for that section of the config.
    pub fn start(folder: TempDir, server: &str, storage: &str) -> Self {
        Self::with(folder, server, storage, "")
    }

    /// `more` is for the end of the config.
    pub fn with(folder: TempDir, server: &str, storage: &str, more: &str) -> Self {
        let path = |name: &str| folder.path().join(name);
        let config = format!(
            "server: {{ listen: '127.0.0.1:0' {server} }}\nstorage: {{ path: '{}' {storage} }}\n{more}",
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

    /// Its folder, for another one to start with. This one has to be stopped.
    pub fn leave(&mut self) -> TempDir {
        std::mem::replace(&mut self.folder, tempfile::tempdir().unwrap())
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

    /// Sends a request with a body. The answer may come before all of it was taken.
    pub fn push(&self, method: &str, path: &str, headers: &str, body: &[u8]) -> Reply {
        let headers = format!("content-length: {}\r\n{headers}", body.len());
        let mut stream = self.open(method, path, &headers);
        let _ = stream.write_all(body);
        reply(stream)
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

pub fn sha256(content: &[u8]) -> String {
    Digest::of(Algorithm::Sha256, content).to_string()
}

/// Uploads a file at once.
pub fn upload(shed: &Shed, name: &str, content: &[u8]) -> Reply {
    let path = format!("/v2/{name}/blobs/uploads/?digest={}", sha256(content));
    shed.push("POST", &path, "", content)
}

pub fn put(shed: &Shed, path: &str, image: &serde_json::Value) -> Reply {
    shed.push("PUT", path, "", image.to_string().as_bytes())
}

/// Pushes a function to `name`.
pub fn push(shed: &Shed, name: &str, content: &[u8], tag: &str) -> Reply {
    for file in [content, CONFIG] {
        assert_eq!(upload(shed, name, file).status, 201);
    }
    put(
        shed,
        &format!("/v2/{name}/manifests/{tag}"),
        &function(content),
    )
}

pub fn says(got: &Reply, status: u16, code: &str) {
    let text = got.text();
    assert!(
        got.status == status && text.contains(&format!("\"{code}\"")),
        "{} {text}, not {status} {code}",
        got.status
    );
}

pub fn unfinished(shed: &Shed, tenant: &str) -> usize {
    let folder = shed.path(&format!("data/tenants/{tenant}/uploads"));
    std::fs::read_dir(folder).map_or(0, Iterator::count)
}

/// Kills goodshed as a power cut would, or as nearly as a test can, and starts it again.
pub fn kill(mut shed: Shed) -> Shed {
    shed.child.kill().unwrap();
    shed.child.wait().unwrap();
    Shed::start(shed.leave(), "", "")
}
