//! The program as clients use it.

mod common;

use std::io::Read;
use std::process::Command;
use std::time::Duration;

use base64::prelude::{Engine, BASE64_STANDARD};
use goodshed::name::{Algorithm, Digest};
use goodshed::store::Store;

use common::*;

#[test]
fn an_image_and_its_files_can_be_pulled() {
    let mut made = None;
    let shed = Shed::new("", |store| {
        made = Some(add(store, "shop/resize", b"code", &["v1", "latest"]));
    });
    let (file, image) = made.unwrap();
    let api = shed.get("/v2/");
    assert_eq!((api.status, api.text().as_str()), (200, "{}"));
    assert_eq!(shed.get("/v2").status, 200);

    let by_digest = shed.get(&format!("/v2/shop/resize/manifests/{image}"));
    assert_eq!(by_digest.status, 200);
    assert_eq!(by_digest.header("content-type"), Some(IMAGE));
    assert_eq!(by_digest.header("x-content-type-options"), Some("nosniff"));
    let digest = image.to_string();
    assert_eq!(by_digest.header("docker-content-digest"), Some(&*digest));
    // Byte by byte, or the digest would be another.
    assert_eq!(Digest::of(Algorithm::Sha256, &by_digest.body), image);
    for tag in ["v1", "latest"] {
        let by_tag = shed.get(&format!("/v2/shop/resize/manifests/{tag}"));
        assert_eq!(by_tag.body, by_digest.body);
        assert_eq!(by_tag.header("docker-content-digest"), Some(&*digest));
    }

    let path = format!("/v2/shop/resize/blobs/{file}");
    let got = shed.get(&path);
    assert_eq!((got.status, &*got.body), (200, &b"code"[..]));
    assert_eq!(got.header("content-type"), Some("application/octet-stream"));
    assert_eq!(
        got.header("docker-content-digest"),
        Some(&*file.to_string())
    );
    assert_eq!(shed.get(&path.replace("256:", "256%3A")).status, 200);

    // Without a body, but with its length.
    let image = format!("/v2/shop/resize/manifests/{image}");
    for (path, length) in [(&path, 4), (&image, by_digest.body.len())] {
        let head = shed.send("HEAD", path, "");
        assert_eq!((head.status, head.body.len()), (200, 0));
        assert_eq!(head.header("content-length"), Some(&*length.to_string()));
        assert!(head.header("docker-content-digest").is_some());
    }

    let metrics = shed.get("/metrics").text();
    let sent = 3 * by_digest.body.len() + 2 * 4;
    for line in [
        "goodshed_pulls_total{tenant=\"shop\"} 3\n".to_string(),
        format!("goodshed_sent_bytes_total{{tenant=\"shop\"}} {sent}\n"),
    ] {
        assert!(metrics.contains(&line), "{line} is not in {metrics}");
    }
}

#[test]
fn a_repository_only_gives_what_is_its_own() {
    let mut made = None;
    let shed = Shed::new("", |store| {
        made = Some(add(store, "shop/resize", b"code", &["v1"]));
        add(store, "shop/other", b"else", &["same"]);
        add(store, "shop/third", b"third", &["same"]);
        add(store, "bank/resize", b"money", &[]);
        add(store, "plain", b"mine", &["v1"]);
    });
    let (file, image) = made.unwrap();
    // The first two exist, one of them with the same tenant and one with the same name.
    for other in [
        "shop/other",
        "bank/resize",
        "shop/none",
        "none/resize",
        "resize",
    ] {
        for (what, code) in [
            (format!("blobs/{file}"), "BLOB_UNKNOWN"),
            (format!("manifests/{image}"), "MANIFEST_UNKNOWN"),
            ("manifests/v1".into(), "MANIFEST_UNKNOWN"),
        ] {
            let got = shed.get(&format!("/v2/{other}/{what}"));
            assert_eq!(got.status, 404, "{other} {what}");
            assert!(got.text().contains(code), "{}", got.text());
        }
    }
    // A tag belongs to its repository.
    let same = ["other", "third"].map(|name| {
        let got = shed.get(&format!("/v2/shop/{name}/manifests/same"));
        assert_eq!(got.status, 200, "{name}");
        got.body
    });
    assert_ne!(same[0], same[1]);
    // An image is asked for as one.
    assert_eq!(
        shed.get(&format!("/v2/shop/resize/blobs/{image}")).status,
        404
    );
    assert_eq!(
        shed.get(&format!("/v2/shop/resize/manifests/{file}"))
            .status,
        404
    );
    // Asking makes nothing.
    assert!(!shed.path("data/tenants/none").exists());
    let metrics = shed.get("/metrics").text();
    assert!(!metrics.contains("none"), "{metrics}");
    // The default tenant can be named or not.
    let short = shed.get("/v2/plain/manifests/v1");
    assert_eq!(short.status, 200);
    assert_eq!(shed.get("/v2/default/plain/manifests/v1").body, short.body);
}

#[test]
fn part_of_a_file_can_be_asked_for() {
    let mut file = None;
    let shed = Shed::new("", |store| {
        file = Some(add(store, "a", b"0123456789", &[]).0);
        put_file(store, &repository("a"), b"");
    });
    let path = format!("/v2/a/blobs/{}", file.unwrap());
    let part = |range: &str| shed.send("GET", &path, &format!("Range: {range}\r\n"));
    for (range, body, says) in [
        ("bytes=0-0", "0", "bytes 0-0/10"),
        ("bytes=3-5", "345", "bytes 3-5/10"),
        ("bytes=7-", "789", "bytes 7-9/10"),
        ("bytes=7-99", "789", "bytes 7-9/10"),
        ("bytes=-2", "89", "bytes 8-9/10"),
        ("bytes=-99", "0123456789", "bytes 0-9/10"),
    ] {
        let got = part(range);
        assert_eq!((got.status, &*got.text()), (206, body), "{range}");
        assert_eq!(got.header("content-range"), Some(says));
        assert_eq!(got.header("content-length"), Some(&*body.len().to_string()));
    }
    for outside in ["bytes=10-", "bytes=10-12", "bytes=-0"] {
        let got = part(outside);
        assert_eq!((got.status, got.body.len()), (416, 0), "{outside}");
        assert_eq!(got.header("content-range"), Some("bytes */10"));
    }
    for ignored in [
        "bytes=5-3",
        "bytes=0-1,3-4",
        "bytes=x-",
        "lines=0-1",
        "bytes=-",
    ] {
        let got = part(ignored);
        assert_eq!((got.status, &*got.text()), (200, "0123456789"), "{ignored}");
    }
    let or_all = shed.send("GET", &path, "Range: bytes=0-1\r\nIf-Range: \"x\"\r\n");
    assert_eq!(or_all.status, 200);
    let empty = Digest::of(Algorithm::Sha256, b"");
    let empty = shed.get(&format!("/v2/a/blobs/{empty}"));
    assert_eq!(
        (empty.status, empty.header("content-length")),
        (200, Some("0"))
    );
}

#[test]
fn tags_come_in_order_and_in_pages() {
    let shed = Shed::new("", |store| {
        add(
            store,
            "shop/resize",
            b"code",
            &["v2", "V1", "v10", "latest", "v1"],
        );
        add(store, "shop/untagged", b"code", &[]);
        put_file(store, &repository("shop/files"), b"x");
        let image = add(store, "many", b"code", &["t0000"]).1;
        // At once, as storing each safely takes a while.
        let tags =
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1004) \
                    INSERT INTO tags SELECT 'many', format('t%04d', i), ? FROM n";
        let db = store.tenants().join("default/goodshed.db");
        let db = rusqlite::Connection::open(db).unwrap();
        db.execute(tags, [image.to_string()]).unwrap();
    });
    let list = |path: &str| {
        let got = shed.get(path);
        assert_eq!(got.status, 200, "{path}");
        let next = got.header("link").map(|link| {
            let next = link.strip_prefix('<').unwrap();
            next.strip_suffix(">; rel=\"next\"").unwrap().to_string()
        });
        let list: serde_json::Value = serde_json::from_slice(&got.body).unwrap();
        let tags = list["tags"].as_array().unwrap();
        let tags: Vec<String> = tags.iter().map(|t| t.as_str().unwrap().into()).collect();
        (list["name"].as_str().unwrap().to_string(), tags, next)
    };
    let all = ["V1", "latest", "v1", "v10", "v2"];
    let path = "/v2/shop/resize/tags/list";
    let (name, tags, next) = list(path);
    assert_eq!((&*name, next), ("shop/resize", None));
    assert_eq!(tags, all);
    assert_eq!(list(&format!("{path}?last=v1")).1, all[3..]);
    assert_eq!(list(&format!("{path}?n=0")), (name.clone(), vec![], None));
    assert_eq!(list(&format!("{path}?n=5")), (name, tags, None));
    assert_eq!(shed.get(&format!("{path}?n=x")).status, 400);

    for (path, pages) in [(format!("{path}?n=2"), 3), ("/v2/many/tags/list".into(), 2)] {
        let (mut path, mut seen, mut count) = (Some(path), Vec::new(), 0);
        while let Some(next) = path {
            let (_, tags, next) = list(&next);
            seen.extend(tags);
            (path, count) = (next, count + 1);
        }
        assert_eq!(
            (count, seen.len()),
            (pages, if pages == 3 { 5 } else { 1005 })
        );
        assert!(seen.is_sorted());
    }

    for empty in ["shop/untagged", "shop/files"] {
        assert!(list(&format!("/v2/{empty}/tags/list")).1.is_empty());
    }
    let none = shed.get("/v2/shop/none/tags/list");
    assert!(none.status == 404 && none.text().contains("NAME_UNKNOWN"));
}

#[test]
fn a_stranger_learns_nothing() {
    let mut image = None;
    let shed = Shed::new(", password: 'open: sesame'", |store| {
        image = Some(add(store, "shop/resize", b"code", &["v1"]).1);
    });
    let basic = |text: &str| format!("Authorization: Basic {}\r\n", BASE64_STANDARD.encode(text));
    let good = basic("anyone:open: sesame");
    for headers in [
        String::new(),
        basic("anyone:"),
        basic("anyone"),
        basic("open: sesame"),
        basic("anyone:open: sesam"),
        basic("anyone:open: sesame2"),
        good.replace("Basic", "Bearer"),
        "Authorization: Basic\r\n".into(),
        "Authorization: Basic ???\r\n".into(),
    ] {
        for path in [
            "/v2/".to_string(),
            "/v2/shop/resize/manifests/v1".into(),
            format!("/v2/shop/resize/manifests/{}", image.as_ref().unwrap()),
            "/v2/shop/none/tags/list".into(),
            "/v2/a/b/c/d".into(),
            "/v2/shop/resize/blobs/uploads/".into(),
            "/x".into(),
        ] {
            for method in ["GET", "HEAD", "PUT", "POST", "PATCH", "DELETE"] {
                let got = shed.send(method, &path, &headers);
                assert_eq!(got.status, 401, "{method} {path} {headers}");
                let how = got.header("www-authenticate");
                assert_eq!(how, Some("Basic realm=\"goodshed\""));
            }
        }
    }
    for good in [good.clone(), good.replace("Basic", "basic")] {
        assert_eq!(shed.send("GET", "/v2/", &good).status, 200);
        assert_eq!(
            shed.send("GET", "/v2/shop/resize/manifests/v1", &good)
                .status,
            200
        );
    }
    for path in ["/healthz", "/readyz", "/metrics"] {
        assert_eq!(shed.get(path).status, 200);
    }
    assert!(!shed.log().contains("sesame"));
}

#[test]
fn addresses_that_name_nothing_are_refused() {
    let shed = Shed::new("", |store| {
        add(store, "shop/resize", b"code", &["v1"]);
        add(store, "tags/list", b"code", &["list"]);
    });
    std::fs::write(shed.path("data/secret"), "x").unwrap();
    for (path, status, code) in [
        ("/", 404, "UNSUPPORTED"),
        ("/v1/", 404, "UNSUPPORTED"),
        ("/v2/shop", 404, "UNSUPPORTED"),
        ("/v2/shop/resize", 404, "UNSUPPORTED"),
        ("/v2/manifests/v1", 404, "UNSUPPORTED"),
        ("/v2/shop/resize/files/v1", 404, "UNSUPPORTED"),
        ("/v2/shop/resize/uploads/1", 404, "UNSUPPORTED"),
        ("/v2/shop/resize/referrers/v1", 400, "DIGEST_INVALID"),
        ("/v2/shop/resize/tags/v1", 404, "UNSUPPORTED"),
        ("/v2/a/b/c/manifests/v1", 400, "NAME_INVALID"),
        ("/v2/../resize/manifests/v1", 400, "NAME_INVALID"),
        ("/v2/shop/%2e%2e/manifests/v1", 400, "NAME_INVALID"),
        ("/v2/Shop/resize/tags/list", 400, "NAME_INVALID"),
        ("/v2/shop/resize/manifests/", 400, "MANIFEST_INVALID"),
        ("/v2/shop/resize/manifests/..", 400, "MANIFEST_INVALID"),
        (
            "/v2/shop/resize/manifests/sha256:1",
            400,
            "MANIFEST_INVALID",
        ),
        (
            "/v2/shop/resize/blobs/sha256:../../../secret",
            404,
            "UNSUPPORTED",
        ),
        ("/v2/shop/resize/blobs/v1", 400, "DIGEST_INVALID"),
        ("/v2/shop/resize/blobs/md5:00", 400, "DIGEST_INVALID"),
    ] {
        let got = shed.get(path);
        assert!(
            got.status == status && got.text().contains(code),
            "{path}: {} {}",
            got.status,
            got.text()
        );
    }
    assert_eq!(shed.get("/v2/tags/list/tags/list").status, 200);
    assert_eq!(shed.get("/v2/tags/list/manifests/list").status, 200);
    let upload = format!("/v2/shop/resize/blobs/uploads/{}", "0".repeat(32));
    for (method, path, allow) in [
        ("POST", "/v2/", "GET, HEAD"),
        (
            "POST",
            "/v2/shop/resize/manifests/v1",
            "GET, HEAD, PUT, DELETE",
        ),
        ("DELETE", "/v2/shop/resize/tags/list", "GET, HEAD"),
        ("PUT", "/v2/shop/resize/tags/list", "GET, HEAD"),
        ("GET", "/v2/shop/resize/blobs/uploads/", "POST"),
        ("GET", "/v2/shop/resize/blobs/uploads", "POST"),
        ("POST", &upload, "GET, PATCH, PUT, DELETE"),
    ] {
        let got = shed.send(method, path, "");
        assert_eq!((got.status, got.header("allow")), (405, Some(allow)));
    }
    assert_eq!(shed.log().matches("error").count(), 0, "{}", shed.log());
}

#[test]
fn a_file_that_is_damaged_is_not_sent() {
    let mut files = None;
    let shed = Shed::new("", |store| {
        let short = add(store, "a", b"shortened", &[]).0;
        files = Some((short, add(store, "a", b"lost", &[]).0));
    });
    let (short, lost) = files.unwrap();
    let on_disk = |digest: &Digest| {
        let hex = digest.hex();
        shed.path(&format!(
            "data/tenants/default/files/sha256/{}/{hex}",
            &hex[..2]
        ))
    };
    std::fs::write(on_disk(&short), "short").unwrap();
    std::fs::remove_file(on_disk(&lost)).unwrap();
    for digest in [short, lost] {
        let got = shed.get(&format!("/v2/a/blobs/{digest}"));
        assert_eq!(got.status, 500);
        // Where it is on disk is not for the client.
        assert!(!got.text().contains("tenants"), "{}", got.text());
        assert!(shed.log().contains(digest.hex()), "{}", shed.log());
    }
}

#[test]
fn a_large_file_arrives_whole_even_when_stopping() {
    let content: Vec<u8> = (0..20_000_003_u32).map(|n| (n % 251) as u8).collect();
    let mut file = None;
    let mut shed = Shed::new("", |store| {
        file = Some(add(store, "a", &content, &[]).0);
    });
    let path = format!("/v2/a/blobs/{}", file.unwrap());
    let part = shed.send("GET", &path, "Range: bytes=131071-131073\r\n");
    assert_eq!(part.body, content[131_071..=131_073]);

    let mut stream = shed.open("GET", &path, "");
    let mut start = [0; 1000];
    stream.read_exact(&mut start).unwrap();
    shed.terminate();
    std::thread::sleep(Duration::from_millis(300));
    assert!(shed.child.try_wait().unwrap().is_none(), "it did not wait");
    let got = reply(start.chain(stream));
    assert!(got.body == content, "{} bytes", got.body.len());
    assert_eq!(shed.child.wait().unwrap().code(), Some(0));
}

#[test]
fn only_one_can_use_the_storage() {
    let shed = Shed::new("", |_| {});
    // First without a program, which would run on if it could.
    assert!(Store::open(&shed.path("data")).is_err());
    let second = Command::new(PROGRAM)
        .arg("run")
        .arg(shed.path("config.yaml"))
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(1));
    let said = String::from_utf8_lossy(&second.stderr).into_owned();
    assert!(said.contains("another goodshed is using it"), "{said}");
}

#[test]
fn what_is_stored_twice_is_there_once_and_stays() {
    let folder = tempfile::tempdir().unwrap();
    let count = |store: &Store| {
        let (file, image) = add(store, "shop/a", b"same", &["v1"]);
        let other = add(store, "shop/b", b"same", &[]);
        assert_eq!((file, image), other);
        let files = folder.path().join("tenants/shop/files/sha256");
        let folders = std::fs::read_dir(files).unwrap();
        let files = folders.map(|one| std::fs::read_dir(one.unwrap().path()).unwrap().count());
        files.sum::<usize>()
    };
    assert_eq!(count(&Store::open(folder.path()).unwrap()), 3);
    let again = Store::open(folder.path()).unwrap();
    let (found, media_type) = again
        .image(&repository("shop/a"), &"v1".parse().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(media_type, IMAGE);
    assert_eq!(found.size, found.file.metadata().unwrap().len());
    assert_eq!(count(&again), 3);
    let uploads = std::fs::read_dir(folder.path().join("tenants/shop/uploads"));
    assert_eq!(uploads.unwrap().count(), 0);
    // A tag moves, and the image that it named stays.
    let (_, next) = add(&again, "shop/a", b"new", &["v1"]);
    let at = |reference: &str| {
        let found = again.image(&repository("shop/a"), &reference.parse().unwrap());
        found.unwrap().unwrap().0.digest
    };
    assert_eq!(at("v1"), next);
    assert_eq!(at(&found.digest.to_string()), found.digest);
}

#[test]
fn many_tenants_can_be_used_at_once() {
    let mut digest = None;
    let shed = Shed::new("", |store| {
        for tenant in 0..150 {
            let name = format!("t{tenant}/a");
            digest = Some(put_file(store, &repository(&name), b"x"));
        }
    });
    let digest = digest.unwrap();
    std::thread::scope(|scope| {
        for first in 0..10 {
            let (shed, digest) = (&shed, &digest);
            scope.spawn(move || {
                for tenant in (first..150).step_by(10).chain(first..first + 1) {
                    let got = shed.get(&format!("/v2/t{tenant}/a/blobs/{digest}"));
                    assert_eq!(got.status, 200, "{tenant}: {}", shed.log());
                }
            });
        }
    });
}
