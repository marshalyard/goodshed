//! Deleting, and cleaning up what nothing uses.

mod common;

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use goodshed::clean::{Cleaned, Deleted};
use goodshed::image::Image;
use goodshed::name::{Algorithm, Digest};
use goodshed::store::Store;
use serde_json::json;

use common::*;

const NONE: Duration = Duration::ZERO;
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

fn image(content: &[u8]) -> String {
    sha256(function(content).to_string().as_bytes())
}

fn delete(shed: &Shed, path: &str) -> Reply {
    shed.send("DELETE", path, "")
}

/// Running with a time after which unused things are deleted.
fn keeping(time: &str) -> Shed {
    let folder = tempfile::tempdir().unwrap();
    Shed::start(folder, "", &format!(", keep_unused: {time}"))
}

/// How many files are on disk.
fn on_disk(shed: &Shed, tenant: &str) -> usize {
    let files = shed.path(&format!("data/tenants/{tenant}/files/sha256"));
    let folders = std::fs::read_dir(files).unwrap();
    folders
        .map(|one| std::fs::read_dir(one.unwrap().path()).unwrap().count())
        .sum()
}

fn wait_for(what: impl Fn() -> bool) {
    let start = Instant::now();
    while !what() {
        assert!(start.elapsed() < Duration::from_secs(15));
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn what_is_deleted_is_gone() {
    let shed = Shed::new("", |_| {});
    push(&shed, "shop/resize", b"code", "v1");
    push(&shed, "shop/resize", b"code", "v2");
    push(&shed, "shop/resize", b"more", "v3");
    push(&shed, "shop/other", b"code", "v1");
    let at = |what: &str| format!("/v2/shop/resize/manifests/{what}");
    let code = image(b"code");

    // A tag alone leaves its image.
    assert_eq!(delete(&shed, &at("v1")).status, 202);
    says(&delete(&shed, &at("v1")), 404, "MANIFEST_UNKNOWN");
    assert_eq!(shed.get(&at("v1")).status, 404);
    assert_eq!(shed.get(&at(&code)).status, 200);
    // An image takes its tags with it, and nothing else.
    assert_eq!(delete(&shed, &at(&code)).status, 202);
    says(&delete(&shed, &at(&code)), 404, "MANIFEST_UNKNOWN");
    for gone in ["v2", &code] {
        assert_eq!(shed.get(&at(gone)).status, 404);
    }
    assert_eq!(shed.get(&at("v3")).status, 200);
    assert_eq!(shed.get("/v2/shop/other/manifests/v1").status, 200);
    let log = shed.log();
    assert!(log.contains("deleted the tag shop/resize:v1\n"), "{log}");
    assert!(
        log.contains(&format!("deleted shop/resize@{code}\n")),
        "{log}"
    );
    let metrics = shed.get("/metrics").text();
    let deletes = "goodshed_deletes_total{tenant=\"shop\"} 1\n";
    assert!(metrics.contains(deletes), "{metrics}");

    // Its files stay for whoever pushes next, and can be deleted now.
    let file = format!("/v2/shop/resize/blobs/{}", sha256(b"code"));
    assert_eq!(shed.get(&file).status, 200);
    assert_eq!(delete(&shed, &file).status, 202);
    assert_eq!(shed.get(&file).status, 404);
    says(&delete(&shed, &file), 404, "BLOB_UNKNOWN");
    let other = file.replace("resize", "other");
    assert_eq!(shed.get(&other).body, b"code");
    for none in [
        "/v2/none/x/manifests/v1".into(),
        file.replace("shop", "none"),
    ] {
        assert_eq!(delete(&shed, &none).status, 404);
    }
    assert!(!shed.path("data/tenants/none").exists());
    // Pushing it again brings it back.
    assert_eq!(push(&shed, "shop/resize", b"code", "v1").status, 201);
    assert_eq!(shed.get(&file).body, b"code");
}

#[test]
fn what_an_image_needs_stays() {
    let shed = Shed::new("", |_| {});
    push(&shed, "shop/resize", b"code", "v1");
    let file = format!("/v2/shop/resize/blobs/{}", sha256(b"code"));
    let got = delete(&shed, &file);
    says(&got, 405, "DENIED");
    assert_eq!(got.header("allow"), Some("GET, HEAD"));
    assert_eq!(shed.get(&file).status, 200);

    // A list needs its images in the same way.
    let one = format!("/v2/shop/resize/manifests/{}", image(b"code"));
    let kind = "application/vnd.oci.image.index.v1+json";
    let list = json!({ "mediaType": kind, "manifests": [{ "digest": image(b"code") }] });
    let list_at = "/v2/shop/resize/manifests/list";
    assert_eq!(put(&shed, list_at, &list).status, 201);
    says(&delete(&shed, &one), 405, "DENIED");
    assert_eq!(shed.get(&one).status, 200);
    let list = format!(
        "/v2/shop/resize/manifests/{}",
        sha256(list.to_string().as_bytes())
    );
    for path in [&list, &one, &file] {
        assert_eq!(delete(&shed, path).status, 202, "{path}");
    }
}

#[test]
fn a_deleted_image_is_no_longer_about_another() {
    let shed = Shed::new("", |_| {});
    push(&shed, "shop/resize", b"code", "v1");
    let code = image(b"code");
    let about = json!({ "mediaType": IMAGE, "subject": { "digest": code } });
    put(&shed, "/v2/shop/resize/manifests/note", &about);
    let list = format!("/v2/shop/resize/referrers/{code}");
    assert!(shed.get(&list).text().contains("\"digest\""));
    // It does not keep the other one from being deleted, and stays itself.
    let code = format!("/v2/shop/resize/manifests/{code}");
    assert_eq!(delete(&shed, &code).status, 202);
    let note = sha256(about.to_string().as_bytes());
    assert_eq!(
        delete(&shed, &format!("/v2/shop/resize/manifests/{note}")).status,
        202
    );
    assert!(!shed.get(&list).text().contains("\"digest\""));
}

#[test]
fn unused_files_go_after_a_while() {
    let shed = keeping("2s");
    push(&shed, "shop/resize", b"code", "v1");
    push(&shed, "shop/other", b"code", "v1");
    upload(&shed, "shop/resize", b"unused");
    upload(&shed, "bank/resize", b"unused");
    assert_eq!(on_disk(&shed, "shop"), 4);
    wait_for(|| on_disk(&shed, "shop") == 3 && on_disk(&shed, "bank") == 0);
    let unused = format!("/v2/shop/resize/blobs/{}", sha256(b"unused"));
    assert_eq!(shed.get(&unused).status, 404);
    // The other repository still uses these.
    let digest = image(b"code");
    delete(&shed, &format!("/v2/shop/resize/manifests/{digest}"));
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(on_disk(&shed, "shop"), 3);
    let code = format!("/v2/shop/other/blobs/{}", sha256(b"code"));
    assert_eq!(shed.get(&code).body, b"code");
    // From here on nobody does, but not at once.
    delete(&shed, &format!("/v2/shop/other/manifests/{digest}"));
    assert_eq!(on_disk(&shed, "shop"), 3);
    assert_eq!(shed.get(&code).status, 200);
    wait_for(|| on_disk(&shed, "shop") == 0);
    assert_eq!(shed.get(&code).status, 404);
    assert_eq!(shed.get("/v2/shop/other/tags/list").status, 404);

    let log = shed.log();
    let said = "cleaned up shop: 1 unused files with 6 bytes, and 0 unfinished uploads\n";
    assert!(log.contains(said), "{log}");
    assert_eq!(log.matches("error").count(), 0, "{log}");
    let metrics = shed.get("/metrics").text();
    let cleaned = "goodshed_cleaned_bytes_total{tenant=\"bank\"} 6\n";
    assert!(metrics.contains(cleaned), "{metrics}");
    // All of it can be pushed again.
    assert_eq!(push(&shed, "shop/other", b"code", "v1").status, 201);
}

#[test]
fn asking_for_a_file_keeps_it() {
    let shed = keeping("3s");
    let path = |content: &[u8]| format!("/v2/shop/resize/blobs/{}", sha256(content));
    for file in ["asked", "taken", "again", "left"] {
        upload(&shed, "shop/resize", file.as_bytes());
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(7) {
        assert_eq!(shed.send("HEAD", &path(b"asked"), "").status, 200);
        let from = format!("?mount={}&from=shop/resize", sha256(b"taken"));
        let mount = format!("/v2/shop/copy/blobs/uploads/{from}");
        assert_eq!(shed.push("POST", &mount, "", b"").status, 201);
        assert_eq!(upload(&shed, "shop/resize", b"again").status, 201);
        std::thread::sleep(Duration::from_millis(500));
    }
    for (file, status) in [
        ("asked", 200),
        ("taken", 200),
        ("again", 200),
        ("left", 404),
    ] {
        assert_eq!(shed.get(&path(file.as_bytes())).status, status, "{file}");
    }
}

#[test]
fn the_time_begins_again() {
    let folder = tempfile::tempdir().unwrap();
    let store = Store::open(folder.path()).unwrap();
    let to = repository("shop/resize");
    let (_, image) = add(&store, "shop/resize", b"code", &["v1"]);
    put_file(&store, &to, b"again");
    put_file(&store, &to, b"left");
    let db = folder.path().join("tenants/shop/goodshed.db");
    let db = rusqlite::Connection::open(db).unwrap();
    // As if all of it had come long ago.
    db.execute_batch("UPDATE files SET seen = 1").unwrap();
    put_file(&store, &to, b"again");
    let deleted = store.delete_image(&to, &image.to_string().parse().unwrap());
    assert_eq!(deleted.unwrap(), Deleted::Done);
    // The image, its two files, and the one that came again stay.
    assert_eq!(store.clean("shop", DAY).unwrap().bytes, 4);
    assert_eq!(store.clean("shop", NONE).unwrap().files, 4);
}

#[test]
fn an_upload_that_nobody_goes_on_with_goes_too() {
    let shed = keeping("2s");
    let begin = || {
        let got = shed.push("POST", "/v2/shop/resize/blobs/uploads/", "", b"");
        got.header("location").unwrap().to_string()
    };
    let (left, slow, waiting) = (begin(), begin(), begin());
    // One gets a byte now and then, and the other is in the middle of a request.
    let mut open = shed.open("PATCH", &waiting, "content-length: 2\r\n");
    open.write_all(b"0").unwrap();
    for _ in 0..10 {
        assert_eq!(shed.push("PATCH", &slow, "", b"1").status, 202);
        std::thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(shed.get(&left).status, 404);
    says(
        &shed.push("PATCH", &left, "", b"1"),
        404,
        "BLOB_UPLOAD_UNKNOWN",
    );
    open.write_all(b"1").unwrap();
    assert_eq!(reply(open).header("range"), Some("0-1"));
    assert_eq!(shed.get(&slow).header("range"), Some("0-9"));
}

#[test]
fn cleaning_finds_what_a_crash_left() {
    let folder = tempfile::tempdir().unwrap();
    let store = Store::open(folder.path()).unwrap();
    add(&store, "shop/resize", b"code", &["v1"]);
    let tenant = folder.path().join("tenants/shop");
    let left = Digest::of(Algorithm::Sha512, b"left");
    let sub = tenant.join("files/sha512").join(&left.hex()[..2]);
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join(left.hex()), b"left").unwrap();
    // Not ours, so it stays.
    std::fs::write(sub.join("README"), b"mine").unwrap();
    let cleaned = store.clean("shop", DAY).unwrap();
    let expected = Cleaned {
        files: 1,
        bytes: 4,
        uploads: 0,
    };
    assert_eq!(cleaned, expected);
    assert!(sub.join("README").exists());
    assert_eq!(store.clean("shop", NONE).unwrap(), Cleaned::default());

    // Without the database, nobody knows what the files are.
    drop(store);
    for name in ["goodshed.db", "goodshed.db-wal", "goodshed.db-shm"] {
        let _ = std::fs::remove_file(tenant.join(name));
    }
    let store = Store::open(folder.path()).unwrap();
    assert_eq!(store.all_tenants().unwrap(), ["shop"]);
    assert_eq!(store.clean("shop", NONE).unwrap(), Cleaned::default());
    assert!(!tenant.join("goodshed.db").exists());
}

#[test]
fn storage_of_the_version_before_can_be_used() {
    let folder = tempfile::tempdir().unwrap();
    let store = Store::open(folder.path()).unwrap();
    let to = repository("shop/resize");
    let (_, image) = add(&store, "shop/resize", b"code", &["v1"]);
    let unused = put_file(&store, &to, b"unused");
    drop(store);
    let db = folder.path().join("tenants/shop/goodshed.db");
    let db = rusqlite::Connection::open(db).unwrap();
    db.execute_batch(
        "DROP INDEX held_by_file; DROP INDEX images_by_file; DROP INDEX uses_by_file;
         DROP INDEX referrers_by_image; DROP INDEX tags_by_image;
         ALTER TABLE files DROP COLUMN seen; PRAGMA user_version = 1;",
    )
    .unwrap();
    drop(db);
    let store = Store::open(folder.path()).unwrap();
    assert!(store.image(&to, &"v1".parse().unwrap()).unwrap().is_some());
    // Its time begins with the new version.
    assert_eq!(store.clean("shop", DAY).unwrap(), Cleaned::default());
    assert!(store.file(&to, &unused).unwrap().is_some());
    assert_eq!(store.clean("shop", NONE).unwrap().files, 1);
    let deleted = store.delete_image(&to, &image.to_string().parse().unwrap());
    assert_eq!(deleted.unwrap(), Deleted::Done);
    assert_eq!(store.clean("shop", NONE).unwrap().files, 3);
}

/// Several push, use and delete the same files, while cleaning never stops and keeps nothing.
#[test]
fn an_image_that_was_accepted_is_complete() {
    let folder = tempfile::tempdir().unwrap();
    let store = Store::open(folder.path()).unwrap();
    let (done, refused, accepted) = (
        AtomicBool::new(false),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    );
    let start = Instant::now();
    std::thread::scope(|scope| {
        let cleaning = scope.spawn(|| {
            let mut files = 0;
            while !done.load(Ordering::Relaxed) {
                files += store.clean("shop", NONE).unwrap().files;
            }
            files
        });
        let workers: Vec<_> = (0..2)
            .map(|n| {
                let (store, refused, accepted) = (&store, &refused, &accepted);
                scope.spawn(move || {
                    let to = repository(&format!("shop/r{n}"));
                    let text = function(b"code").to_string();
                    let image = Image::parse(None, text.as_bytes()).unwrap();
                    let digest = Digest::of(Algorithm::Sha256, text.as_bytes());
                    while start.elapsed() < Duration::from_secs(10) {
                        for file in [&b"code"[..], CONFIG] {
                            put_file(store, &to, file);
                        }
                        let missing = store
                            .put_image(&to, &digest, &image, text.as_bytes(), &[])
                            .unwrap();
                        if !missing.is_empty() {
                            refused.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        accepted.fetch_add(1, Ordering::Relaxed);
                        for need in &image.needs {
                            let found = store.file(&to, need).unwrap();
                            assert_eq!(found.expect("it is needed").digest, *need);
                        }
                        let reference = digest.to_string().parse().unwrap();
                        assert!(store.image(&to, &reference).unwrap().is_some());
                        let deleted = store.delete_image(&to, &reference).unwrap();
                        assert_eq!(deleted, Deleted::Done);
                    }
                })
            })
            .collect();
        let results: Vec<_> = workers.into_iter().map(|one| one.join()).collect();
        done.store(true, Ordering::Relaxed);
        let files = cleaning.join().unwrap();
        assert!(results.iter().all(Result::is_ok));
        // Or this showed nothing.
        let counts = (
            files,
            refused.load(Ordering::Relaxed),
            accepted.load(Ordering::Relaxed),
        );
        println!("{counts:?}");
        assert!(counts.0 > 5 && counts.2 > 5, "{counts:?}");
    });
}
