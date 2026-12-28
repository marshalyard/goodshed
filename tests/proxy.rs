//! TLS with the example for Caddy. `CADDY` is the path of the program:
//!
//! ```sh
//! CADDY=/usr/bin/caddy cargo test --test proxy -- --ignored --skip docker
//! ```

mod common;

use std::io::Write;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use telegraph::identity::SHORT;
use tempfile::TempDir;

use common::station::*;
use common::*;

const NAME: &str = "goodshed.internal";

struct Proxy {
    child: Child,
    port: u16,
    folder: TempDir,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Proxy {
    fn to(shed: &Shed) -> Self {
        let folder = tempfile::tempdir().unwrap();
        // Free a moment ago, which is good enough.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let example = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/Caddyfile");
        let child = Command::new(std::env::var("CADDY").expect("CADDY is the path of Caddy"))
            .args(["run", "--config", example])
            .env("GOODSHED_ADDRESS", format!("{NAME}:{port}"))
            .env("GOODSHED_UPSTREAM", &shed.address)
            .env("CADDY_ADMIN", "127.0.0.1:0")
            .env("XDG_DATA_HOME", folder.path())
            .env("XDG_CONFIG_HOME", folder.path())
            .stderr(std::fs::File::create(folder.path().join("log")).unwrap())
            .spawn()
            .unwrap();
        let proxy = Self {
            child,
            port,
            folder,
        };
        let start = Instant::now();
        while !(proxy.certificate().exists() && proxy.status("/v2/", &[]) != "000") {
            let log = std::fs::read_to_string(proxy.folder.path().join("log")).unwrap();
            assert!(start.elapsed() < Duration::from_secs(20), "{log}");
            std::thread::sleep(Duration::from_millis(50));
        }
        proxy
    }

    /// What other machines have to trust.
    fn certificate(&self) -> PathBuf {
        let path = "caddy/pki/authorities/local/root.crt";
        self.folder.path().join(path)
    }

    /// `path` can be an address that goodshed gave.
    fn curl(&self, path: &str, more: &[&str]) -> Command {
        assert!(path.starts_with('/'), "{path}");
        let mut command = Command::new("curl");
        command
            .args(["-sS", "--max-time", "120", "--cacert"])
            .arg(self.certificate())
            .arg("--resolve")
            .arg(format!("{NAME}:{}:127.0.0.1", self.port))
            .arg(format!("https://{NAME}:{}{path}", self.port))
            .args(more);
        command
    }

    fn status(&self, path: &str, more: &[&str]) -> String {
        let only = ["-o", "/dev/null", "-w", "%{http_code}"];
        text(&self.curl(path, more).args(only).output().unwrap())
    }
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn location(headers: &str) -> String {
    let mut lines = headers.lines();
    let line = lines.find(|line| line.to_ascii_lowercase().starts_with("location: "));
    let line = line.unwrap_or_else(|| panic!("{headers}"));
    line["location: ".len()..].to_string()
}

/// The largest file that is being uploaded to `shop`.
fn arrived(shed: &Shed) -> u64 {
    let Ok(all) = std::fs::read_dir(shed.path("data/tenants/shop/uploads")) else {
        return 0;
    };
    let sizes = all.map(|one| one.unwrap().metadata().map_or(0, |about| about.len()));
    sizes.max().unwrap_or(0)
}

#[test]
#[ignore = "needs Caddy"]
fn a_large_file_passes_as_it_arrives() {
    let shed = Shed::new(", password: secret", |_| {});
    let proxy = Proxy::to(&shed);
    let user = ["-u", "any:secret"];
    assert_eq!(proxy.status("/v2/", &[]), "401");
    assert_eq!(proxy.status("/v2/", &user), "200");
    for hidden in ["/metrics", "/healthz", "/", "/v2/../metrics"] {
        let raw = ["--path-as-is", "-u", "any:secret"];
        assert_eq!(proxy.status(hidden, &raw), "404", "{hidden}");
    }

    const PIECE: usize = 1 << 20;
    const PIECES: usize = 200;
    let content: Vec<u8> = (0..PIECE).map(|n| (n * 31 % 251) as u8).collect();
    let digest = sha256(&content.repeat(PIECES));
    let mut begin = proxy.curl("/v2/shop/f/blobs/uploads/", &user);
    let begin = begin.args(["-X", "POST", "-i", "--http1.1"]).output();
    let upload = location(&text(&begin.unwrap()));
    let mut sending = proxy.curl(&upload, &user);
    // From a pipe, so without saying how much will come.
    let mut sending = sending
        .args(["-X", "PATCH", "-T", "-", "-i", "--http1.1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut to = sending.stdin.take().unwrap();
    for piece in 0..PIECES {
        to.write_all(&content).unwrap();
        if piece == PIECES / 2 {
            // The second half was not even sent, so what is there has not waited for the end.
            let half = (PIECES / 2 * PIECE) as u64;
            let start = Instant::now();
            while arrived(&shed) < half - (8 << 20) {
                assert!(start.elapsed() < Duration::from_secs(20), "it is held back");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    drop(to);
    let sent = text(&sending.wait_with_output().unwrap());
    assert!(sent.contains(" 202"), "{sent}");
    let end = [&user[..], &["-X", "PUT"]].concat();
    let put = format!("{}?digest={digest}", location(&sent));
    assert_eq!(proxy.status(&put, &end), "201");

    let got = proxy.folder.path().join("got");
    let file = format!("/v2/shop/f/blobs/{digest}");
    let save = ["-u", "any:secret", "-o", got.to_str().unwrap()];
    assert!(proxy.curl(&file, &save).status().unwrap().success());
    assert_eq!(sha256(&std::fs::read(got).unwrap()), digest);
}

#[test]
#[ignore = "needs Caddy"]
fn a_refused_upload_still_says_why() {
    let folder = tempfile::tempdir().unwrap();
    let shed = Shed::with(folder, "", "", "limits: { file: 1MiB }\n");
    let proxy = Proxy::to(&shed);
    let large = proxy.folder.path().join("large");
    std::fs::write(&large, vec![1; 40 << 20]).unwrap();
    let path = format!("/v2/shop/f/blobs/uploads/?digest={}", sha256(b"x"));
    let file = format!("@{}", large.display());
    let post = ["--data-binary", &*file, "-w", " %{http_code}"];
    let answer = text(&proxy.curl(&path, &post).output().unwrap());
    assert!(answer.ends_with(" 413"), "{answer}");
    assert!(answer.contains("SIZE_INVALID"), "{answer}");
}

#[test]
#[ignore = "needs Caddy"]
fn a_token_arrives_whichever_way_it_is_sent() {
    let mut station = Station::new(|_| {});
    station.allow(CI, &[PULL], &["goodshed:shop:*"]);
    let proxy = Proxy::to(&station.shed);
    let token = station.token(CI, SHORT);
    let path = "/v2/shop/resize/manifests/v1";
    assert_eq!(proxy.status(path, &[]), "401");
    for header in ["Marshalyard-Token: ", "Authorization: Bearer "] {
        let header = format!("{header}{token}");
        assert_eq!(proxy.status(path, &["-H", &header]), "200", "{header}");
    }
}

/// As on another machine: Docker trusts the certificate only once it is in its folder. The name has to
/// lead to an address of this machine other than 127.0.0.1, for which Docker checks no certificate.
#[test]
#[ignore = "needs Caddy, Docker and sudo, and changes what Docker trusts"]
fn docker_pushes_over_tls() {
    let shed = Shed::new(", password: secret", |_| {});
    let proxy = Proxy::to(&shed);
    let at = format!("{NAME}:{}", proxy.port);
    let run = |program: &str, args: &[&str]| {
        let mut command = Command::new(program);
        command.args(args).env("DOCKER_CONFIG", shed.path("docker"));
        command.output().unwrap()
    };
    let login = ["login", &*at, "-u", "any", "-p", "secret"];
    let refused = run("docker", &login);
    let why = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success() && why.contains("certificate"),
        "{why}"
    );

    let trusted = format!("/etc/docker/certs.d/{at}");
    let certificate = proxy.certificate();
    let to = format!("{trusted}/ca.crt");
    let install = [
        "install",
        "-D",
        "-m",
        "644",
        certificate.to_str().unwrap(),
        &to,
    ];
    assert!(run("sudo", &install).status.success());
    let good = run("docker", &login);
    assert!(good.status.success(), "{good:?}");

    // What does not compress, as Docker does that before it sends a layer.
    let build = shed.path("build");
    std::fs::create_dir(&build).unwrap();
    std::fs::write(build.join("Dockerfile"), "FROM scratch\nCOPY large /\n").unwrap();
    let large = format!("head -c 300000000 /dev/urandom > {}/large", build.display());
    assert!(run("sh", &["-c", &large]).status.success());
    let image = format!("{at}/shop/large:v1");
    let steps: [&[&str]; 4] = [
        &["build", "-q", "-t", &image, build.to_str().unwrap()],
        &["push", &image],
        &["image", "rm", &image],
        &["pull", &image],
    ];
    for step in steps {
        let done = run("docker", step);
        assert!(done.status.success(), "{done:?}\n{}", shed.log());
    }
    run("docker", &["image", "rm", &image]);
    run("sudo", &["rm", "-r", &trusted]);
}
