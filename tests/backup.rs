//! The backup of the README, made while goodshed is used.

mod common;

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use tempfile::TempDir;

use common::*;

/// With a slow `sqlite3`, so that more is pushed before and after the database is copied.
fn back_up(from: &Path, to: &Path) -> Output {
    let slow = TempDir::new().unwrap();
    let program = slow.path().join("sqlite3");
    let path = std::env::var("PATH").unwrap();
    let text = format!("#!/bin/sh\nsleep 0.3; PATH='{path}' sqlite3 \"$@\" && sleep 0.3\n");
    std::fs::write(&program, text).unwrap();
    std::fs::set_permissions(&program, Permissions::from_mode(0o700)).unwrap();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/backup.sh");
    let mut command = Command::new(script);
    command.env("PATH", format!("{}:{path}", slow.path().display()));
    command.args([from, to]).output().unwrap()
}

/// Every image of a repository, pulled with all its files, which must be what their digests say.
fn pull_all(shed: &Shed, name: &str) -> usize {
    let tags = shed.get(&format!("/v2/{name}/tags/list")).text();
    let tags: serde_json::Value = serde_json::from_str(&tags).unwrap();
    let tags = tags["tags"].as_array().unwrap();
    for tag in tags {
        let tag = tag.as_str().unwrap();
        let image = shed.get(&format!("/v2/{name}/manifests/{tag}"));
        assert_eq!(image.status, 200, "{tag}: {}", shed.log());
        let digest = image.header("docker-content-digest");
        assert_eq!(digest, Some(&*sha256(&image.body)));
        let image: serde_json::Value = serde_json::from_slice(&image.body).unwrap();
        for file in [&image["config"], &image["layers"][0]] {
            let digest = file["digest"].as_str().unwrap();
            let got = shed.get(&format!("/v2/{name}/blobs/{digest}"));
            assert_eq!(got.status, 200, "{tag}: {}", shed.log());
            assert_eq!(sha256(&got.body), digest);
        }
    }
    tags.len()
}

#[test]
fn a_backup_made_while_it_is_used_can_be_restored() {
    let shed = Shed::new("", |_| {});
    // The key is only there with stationmaster.
    std::fs::write(shed.path("data/identity.key"), "secret").unwrap();
    push(&shed, "bank/pay", b"other code", "v1");
    let code = |number: usize| format!("code {number} ").repeat(10_000).into_bytes();
    let (stop, pushed) = (AtomicBool::new(false), AtomicUsize::new(0));
    let backup = TempDir::new().unwrap();
    let copy = backup.path().join("data");
    let before = std::thread::scope(|scope| {
        for start in 0..3 {
            let (stop, pushed, shed) = (&stop, &pushed, &shed);
            scope.spawn(move || {
                for number in (start..).step_by(3) {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let tag = format!("v{number}");
                    assert_eq!(push(shed, "shop/f", &code(number), &tag).status, 201);
                    pushed.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
        while pushed.load(Ordering::SeqCst) < 30 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let before = pushed.load(Ordering::SeqCst);
        let done = back_up(&shed.path("data"), &copy);
        let after = pushed.load(Ordering::SeqCst);
        stop.store(true, Ordering::SeqCst);
        assert!(done.status.success(), "{done:?}");
        assert!(after > before, "nothing was pushed meanwhile");
        before
    });
    let refused = back_up(&shed.path("data"), &copy);
    assert!(!refused.status.success(), "it wrote over a backup");

    let restored = Shed::start(backup, "", "");
    let key = std::fs::read_to_string(restored.path("data/identity.key"));
    assert_eq!(key.unwrap(), "secret");
    assert!(pull_all(&restored, "shop/f") >= before);
    assert_eq!(pull_all(&restored, "bank/pay"), 1);
    let again = push(&restored, "shop/f", b"new", "new");
    assert_eq!(again.status, 201);
}
