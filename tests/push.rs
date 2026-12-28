//! Pushing, as clients do it.

mod common;

use std::io::Write;
use std::time::{Duration, Instant};

use goodshed::name::{Algorithm, Digest};
use serde_json::{json, Value};

use common::*;

const UPLOADS: &str = "/v2/shop/resize/blobs/uploads/";

fn sha256(content: &[u8]) -> String {
    Digest::of(Algorithm::Sha256, content).to_string()
}

/// Begins an upload and gives its address.
fn begin(shed: &Shed, uploads: &str) -> String {
    let got = shed.push("POST", uploads, "", b"");
    assert_eq!((got.status, got.header("range")), (202, Some("0-0")));
    let location = got.header("location").unwrap().to_string();
    assert!(location.starts_with(uploads), "{location}");
    location
}

/// Uploads a file at once.
fn upload(shed: &Shed, name: &str, content: &[u8]) -> Reply {
    let path = format!("/v2/{name}/blobs/uploads/?digest={}", sha256(content));
    shed.push("POST", &path, "", content)
}

fn put(shed: &Shed, path: &str, image: &Value) -> Reply {
    shed.push("PUT", path, "", image.to_string().as_bytes())
}

/// Pushes a function to `name`.
fn push(shed: &Shed, name: &str, content: &[u8], tag: &str) -> Reply {
    for file in [content, CONFIG] {
        assert_eq!(upload(shed, name, file).status, 201);
    }
    put(
        shed,
        &format!("/v2/{name}/manifests/{tag}"),
        &function(content),
    )
}

fn says(got: &Reply, status: u16, code: &str) {
    let text = got.text();
    assert!(
        got.status == status && text.contains(&format!("\"{code}\"")),
        "{} {text}, not {status} {code}",
        got.status
    );
}

fn unfinished(shed: &Shed, tenant: &str) -> usize {
    let folder = shed.path(&format!("data/tenants/{tenant}/uploads"));
    std::fs::read_dir(folder).map_or(0, Iterator::count)
}

/// Kills goodshed as a power cut would, or as nearly as a test can, and starts it again.
fn kill(mut shed: Shed) -> Shed {
    shed.child.kill().unwrap();
    shed.child.wait().unwrap();
    let folder = std::mem::replace(&mut shed.folder, tempfile::tempdir().unwrap());
    Shed::start(folder, "")
}

#[test]
fn what_is_pushed_can_be_pulled() {
    let shed = Shed::new("", |_| {});
    let image = function(b"code").to_string();
    let digest = sha256(image.as_bytes());

    // In one request, in two, and in many.
    let whole = upload(&shed, "shop/resize", CONFIG);
    let config = format!("/v2/shop/resize/blobs/{}", sha256(CONFIG));
    assert_eq!(
        (whole.status, whole.header("location")),
        (201, Some(&*config))
    );
    let code = sha256(b"code");
    let at = begin(&shed, UPLOADS);
    let two = shed.push("PUT", &format!("{at}?digest={code}"), "", b"code");
    assert_eq!(two.header("docker-content-digest"), Some(&*code));
    let at = begin(&shed, "/v2/shop/resize/blobs/uploads/");
    for (part, range, end) in [("co", "0-1", "0-1"), ("d", "2-2", "0-2")] {
        let range = format!("Content-Range: {range}\r\n");
        let got = shed.push("PATCH", &at, &range, part.as_bytes());
        assert_eq!((got.status, got.header("range")), (202, Some(end)));
        assert_eq!(got.header("location"), Some(&*at));
    }
    // As Go's clients write it.
    let end = format!("{at}?digest={}", code.replace(':', "%3A"));
    let range = "Content-Range: 3-3\r\n";
    assert_eq!(shed.push("PUT", &end, range, b"e").status, 201);
    says(&shed.push("PUT", &end, "", b""), 404, "BLOB_UPLOAD_UNKNOWN");
    let got = shed.get(&format!("/v2/shop/resize/blobs/{code}"));
    assert_eq!(got.body, b"code");

    let pushed = put(&shed, "/v2/shop/resize/manifests/v1", &function(b"code"));
    assert_eq!(pushed.status, 201);
    let location = format!("/v2/shop/resize/manifests/{digest}");
    assert_eq!(pushed.header("location"), Some(&*location));
    assert_eq!(pushed.header("docker-content-digest"), Some(&*digest));
    // With tags, or none.
    let more = format!("{location}?tag=v1.0&tag=v2");
    let tagged = put(&shed, &more, &function(b"code"));
    assert_eq!(tagged.header("oci-tag"), Some("v1.0, v2"));
    let tags = shed.get("/v2/shop/resize/tags/list").text();
    assert!(tags.contains("[\"v1\",\"v1.0\",\"v2\"]"), "{tags}");
    let got = shed.get("/v2/shop/resize/manifests/v1");
    assert_eq!(
        (got.text(), got.header("content-type")),
        (image, Some(IMAGE))
    );

    assert_eq!(unfinished(&shed, "shop"), 0);
    let pushed = format!("pushed shop/resize@{digest} as [\"v1\"]");
    assert!(shed.log().contains(&pushed), "{}", shed.log());
    let metrics = shed.get("/metrics").text();
    let received = CONFIG.len() + 2 * 4 + 2 * got.body.len();
    for line in [
        "goodshed_pushes_total{tenant=\"shop\"} 2\n".to_string(),
        format!("goodshed_received_bytes_total{{tenant=\"shop\"}} {received}\n"),
    ] {
        assert!(metrics.contains(&line), "{line} is not in {metrics}");
    }
}

#[test]
fn what_has_another_digest_is_thrown_away() {
    let shed = Shed::new("", |_| {});
    let other = sha256(b"other");
    let at = format!("{UPLOADS}?digest={other}");
    says(&shed.push("POST", &at, "", b"code"), 400, "DIGEST_INVALID");
    let at = begin(&shed, UPLOADS);
    let end = format!("{at}?digest={other}");
    says(&shed.push("PUT", &end, "", b"code"), 400, "DIGEST_INVALID");
    says(
        &shed.push("PUT", &end, "", b"other"),
        404,
        "BLOB_UPLOAD_UNKNOWN",
    );
    assert_eq!(
        shed.get(&format!("/v2/shop/resize/blobs/{other}")).status,
        404
    );
    assert_eq!(unfinished(&shed, "shop"), 0);
    // Without a digest, or with one that is not, nothing is lost.
    let at = begin(&shed, UPLOADS);
    assert_eq!(shed.push("PATCH", &at, "", b"other").status, 202);
    for wrong in ["", "?digest=", "?digest=md5:00", "?digest=sha256:../../x"] {
        let got = shed.push("PUT", &format!("{at}{wrong}"), "", b"");
        says(&got, 400, "DIGEST_INVALID");
    }
    let end = format!("{at}?digest={other}");
    assert_eq!(shed.push("PUT", &end, "", b"").status, 201);
    let wrong = format!("{UPLOADS}?digest-algorithm=md5");
    says(&shed.push("POST", &wrong, "", b""), 400, "DIGEST_INVALID");

    for file in [&b"code"[..], CONFIG] {
        assert_eq!(upload(&shed, "shop/resize", file).status, 201);
    }
    let image = format!("/v2/shop/resize/manifests/{other}");
    says(
        &put(&shed, &image, &function(b"code")),
        400,
        "DIGEST_INVALID",
    );
}

#[test]
fn sha512_works_too() {
    let shed = Shed::new("", |_| {});
    let digest = |content: &[u8]| Digest::of(Algorithm::Sha512, content).to_string();
    let code = digest(b"code");
    // Said at the beginning, or only at the end.
    for hint in ["?digest-algorithm=sha512", ""] {
        let got = shed.push("POST", &format!("{UPLOADS}{hint}"), "", b"");
        let at = got.header("location").unwrap();
        assert_eq!(shed.push("PATCH", at, "", b"co").status, 202);
        let end = format!("{at}?digest={code}");
        assert_eq!(shed.push("PUT", &end, "", b"de").status, 201, "{hint}");
    }
    let image = json!({ "mediaType": IMAGE, "layers": [{ "digest": code }] });
    let path = format!(
        "/v2/shop/resize/manifests/{}",
        digest(image.to_string().as_bytes())
    );
    assert_eq!(put(&shed, &path, &image).status, 201);
    assert_eq!(shed.get(&path).text(), image.to_string());
}

#[test]
fn an_upload_goes_on_where_it_broke_off() {
    let shed = Shed::new("", |_| {});
    let at = begin(&shed, UPLOADS);
    // Says more than it sends.
    let mut cut = shed.open("PATCH", &at, "content-length: 100\r\n");
    cut.write_all(b"0123").unwrap();
    let start = Instant::now();
    while shed.get(&at).header("range") != Some("0-3") {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
    }
    // Meanwhile nobody else can add to it, or end it.
    let end = format!("{at}?digest={}", sha256(b"0123456789"));
    for method in ["PATCH", "PUT", "DELETE"] {
        let got = shed.push(method, &end, "", b"456789");
        says(&got, 409, "BLOB_UPLOAD_INVALID");
    }
    drop(cut);
    // Until goodshed knows that the client left.
    let patch = |shed: &Shed, range: &str, body: &str| {
        let range = format!("Content-Range: {range}\r\n");
        shed.push("PATCH", &at, &range, body.as_bytes())
    };
    let mut got = patch(&shed, "4-5", "45");
    while got.status == 409 {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(20));
        got = patch(&shed, "4-5", "45");
    }
    assert_eq!((got.status, got.header("range")), (202, Some("0-5")));

    // After a crash it goes on too. Anything out of order is refused, and says where to go on.
    let shed = kill(shed);
    for (range, body) in [("0-1", "01"), ("7-7", "7"), ("5-6", "56")] {
        let got = patch(&shed, range, body);
        says(&got, 416, "BLOB_UPLOAD_INVALID");
        assert_eq!(got.header("range"), Some("0-5"), "{range}");
        assert_eq!(got.header("location"), Some(&*at));
    }
    for range in [
        "6-7",
        "6-5",
        "6",
        "-6",
        "bytes 6-8/9",
        "6-18446744073709551615",
    ] {
        says(&patch(&shed, range, "678"), 400, "SIZE_INVALID");
    }
    assert_eq!(patch(&shed, "6-9", "6789").status, 202);
    let got = shed.get(&at);
    assert_eq!((got.status, got.header("range")), (204, Some("0-9")));
    assert_eq!(got.header("location"), Some(&*at));
    assert_eq!(shed.push("PUT", &end, "", b"").status, 201);

    // A write that failed can leave more than goodshed knows of. Then the file counts.
    let at = begin(&shed, UPLOADS);
    let id = at.strip_prefix(UPLOADS).unwrap();
    let file = shed.path(&format!("data/tenants/shop/uploads/{id}.resize"));
    std::fs::write(file, b"012").unwrap();
    let end = format!("{at}?digest={}", sha256(b"0123"));
    assert_eq!(shed.push("PUT", &end, "", b"3").status, 201);

    // One in a single request cannot go on, so nothing of it stays.
    let whole = format!("{UPLOADS}?digest={}", sha256(b"0123"));
    let mut cut = shed.open("POST", &whole, "content-length: 4\r\n");
    cut.write_all(b"01").unwrap();
    let wait_for = |count| {
        let start = Instant::now();
        while unfinished(&shed, "shop") != count {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_for(1);
    drop(cut);
    wait_for(0);

    let at = begin(&shed, UPLOADS);
    assert_eq!(shed.send("DELETE", &at, "").status, 204);
    for method in ["GET", "PATCH", "DELETE"] {
        says(&shed.send(method, &at, ""), 404, "BLOB_UPLOAD_UNKNOWN");
    }
    assert_eq!(unfinished(&shed, "shop"), 0);
}

#[test]
fn an_upload_belongs_to_its_repository() {
    let shed = Shed::new("", |_| {});
    let at = begin(&shed, UPLOADS);
    let id = at.strip_prefix(UPLOADS).unwrap();
    assert_eq!(id.len(), 32);
    for uploads in [
        "/v2/shop/other/blobs/uploads/",
        "/v2/bank/resize/blobs/uploads/",
        "/v2/resize/blobs/uploads/",
    ] {
        for method in ["GET", "PATCH", "DELETE"] {
            let got = shed.send(method, &format!("{uploads}{id}"), "");
            says(&got, 404, "BLOB_UPLOAD_UNKNOWN");
        }
    }
    std::fs::write(shed.path("data/tenants/shop/uploads/x.resize"), "x").unwrap();
    for id in [
        "x",
        "..",
        "%2e%2e",
        "..%2f..%2fgoodshed",
        &id[1..],
        &id.to_uppercase(),
    ] {
        let got = shed.get(&format!("{UPLOADS}{id}"));
        says(&got, 404, "BLOB_UPLOAD_UNKNOWN");
    }
    assert_eq!(shed.get(&at).status, 204);
}

#[test]
fn a_file_is_taken_over_only_within_a_tenant() {
    let shed = Shed::new("", |_| {});
    assert_eq!(push(&shed, "shop/resize", b"code", "v1").status, 201);
    let code = sha256(b"code");
    let mount = |to: &str, digest: &str, from: &str| {
        let path = format!("/v2/{to}/blobs/uploads/?mount={digest}&from={from}");
        shed.push("POST", &path, "", b"")
    };
    let got = mount("shop/copy", &code.replace(':', "%3A"), "shop%2Fresize");
    let location = format!("/v2/shop/copy/blobs/{code}");
    assert_eq!(
        (got.status, got.header("location")),
        (201, Some(&*location))
    );
    assert_eq!(shed.get(&location).body, b"code");
    // From elsewhere, it is as if it did not exist, and the client uploads it.
    for (to, digest, from) in [
        ("bank/copy", &*code, "shop/resize"),
        ("shop/new", &code, "shop/none"),
        ("shop/new", &code, "bank/copy"),
        ("shop/new", &sha256(b"none"), "shop/resize"),
        ("shop/new", &code, "../resize"),
        ("shop/new", "x", "shop/resize"),
    ] {
        let got = mount(to, digest, from);
        assert_eq!(got.status, 202, "{to} {digest} {from}");
        assert!(got.header("location").unwrap().contains("/uploads/"));
        assert_eq!(shed.get(&format!("/v2/{to}/blobs/{code}")).status, 404);
    }
    let anywhere = format!("/v2/shop/new/blobs/uploads/?mount={code}");
    assert_eq!(shed.push("POST", &anywhere, "", b"").status, 202);
}

#[test]
fn an_image_has_to_be_complete() {
    let shed = Shed::new("", |_| {});
    // Its files are there, but in other repositories.
    assert_eq!(push(&shed, "shop/other", b"code", "v1").status, 201);
    assert_eq!(push(&shed, "bank/resize", b"code", "v1").status, 201);
    assert_eq!(upload(&shed, "shop/resize", CONFIG).status, 201);
    let path = "/v2/shop/resize/manifests/v1";
    let got = put(&shed, path, &function(b"code"));
    says(&got, 400, "MANIFEST_BLOB_UNKNOWN");
    assert!(got.text().contains(&sha256(b"code")), "{}", got.text());
    assert_eq!(shed.get(path).status, 404);
    assert_eq!(upload(&shed, "shop/resize", b"code").status, 201);
    assert_eq!(put(&shed, path, &function(b"code")).status, 201);

    // A list needs its images, from the same repository.
    let image = |content: &[u8]| {
        let text = function(content).to_string();
        json!({ "mediaType": IMAGE, "digest": sha256(text.as_bytes()), "size": text.len() })
    };
    let list = |images: &[Value]| {
        let kind = "application/vnd.oci.image.index.v1+json";
        json!({ "schemaVersion": 2, "mediaType": kind, "manifests": images })
    };
    assert_eq!(push(&shed, "shop/other", b"more", "v2").status, 201);
    let both = list(&[image(b"code"), image(b"more")]);
    says(&put(&shed, path, &both), 400, "MANIFEST_BLOB_UNKNOWN");
    assert_eq!(push(&shed, "shop/resize", b"more", "v2").status, 201);
    assert_eq!(put(&shed, path, &both).status, 201);
    assert_eq!(shed.get(path).text(), both.to_string());

    // Some layers are never pushed, and do not have to be.
    let away = |kind: &str| {
        let mut image = function(b"code");
        image["layers"][0] = json!({ "mediaType": kind, "digest": sha256(b"away"), "size": 1 });
        image
    };
    let oci = "application/vnd.oci.image.layer.nondistributable.v1.tar+gzip";
    let docker = "application/vnd.docker.image.rootfs.foreign.diff.tar.gzip";
    for kind in [oci, docker] {
        assert_eq!(put(&shed, path, &away(kind)).status, 201);
    }
    let got = put(&shed, path, &away("application/wasm"));
    says(&got, 400, "MANIFEST_BLOB_UNKNOWN");
}

#[test]
fn what_is_not_an_image_is_refused() {
    let shed = Shed::new("", |_| {});
    let path = "/v2/shop/resize/manifests/v1";
    let own = json!({ "mediaType": "application/x.unknown", "anything": [1] });
    for (headers, body) in [
        ("", ""),
        ("", "code"),
        ("", "[]"),
        ("", "{}"),
        ("", "{\"mediaType\":\"image\"}"),
        ("", "{\"mediaType\":\"a/b\\n\"}"),
        ("", "{\"mediaType\":\"a/b\",\"mediaType\":\"a/c\"}"),
        (
            "",
            "{\"mediaType\":\"a/b\",\"layers\":[{\"digest\":\"x\"}]}",
        ),
        (
            "",
            "{\"mediaType\":\"a/b\",\"subject\":{\"digest\":\"sha256:../x\"}}",
        ),
        ("", "{\"mediaType\":\"a/b\",\"schemaVersion\":1}"),
        ("Content-Type: application/x.other\r\n", &own.to_string()),
    ] {
        let got = shed.push("PUT", path, headers, body.as_bytes());
        says(&got, 400, "MANIFEST_INVALID");
    }
    let bad = format!("{path}?tag=-");
    says(&put(&shed, &bad, &own), 400, "MANIFEST_INVALID");
    // A type that is not known is fine, wherever it is said.
    assert_eq!(put(&shed, path, &own).status, 201);
    for body in [own.to_string(), "{}".into()] {
        let header = "Content-Type: application/x.unknown; charset=utf-8\r\n";
        let got = shed.push("PUT", path, header, body.as_bytes());
        assert_eq!(got.status, 201);
        let got = shed.get(path);
        assert_eq!(got.header("content-type"), Some("application/x.unknown"));
    }

    // Up to 4 MiB.
    let mut large = "{\"mediaType\":\"a/b\"}".to_string();
    large += &" ".repeat(4 * 1024 * 1024 - large.len());
    assert_eq!(shed.push("PUT", path, "", large.as_bytes()).status, 201);
    assert!(shed.get(path).body == large.as_bytes());
    large.push(' ');
    let got = shed.push("PUT", path, "", large.as_bytes());
    says(&got, 413, "SIZE_INVALID");
}

#[test]
fn images_about_an_image_can_be_found() {
    let shed = Shed::new("", |_| {});
    assert_eq!(push(&shed, "shop/resize", b"code", "v1").status, 201);
    let subject = sha256(function(b"code").to_string().as_bytes());
    let about = format!("/v2/shop/resize/referrers/{subject}");
    let list = |path: &str| {
        let got = shed.get(path);
        assert_eq!(got.status, 200);
        let list = "application/vnd.oci.image.index.v1+json";
        assert_eq!(got.header("content-type"), Some(list));
        let all: Value = serde_json::from_slice(&got.body).unwrap();
        assert_eq!(
            (&all["schemaVersion"], &all["mediaType"]),
            (&json!(2), &json!(list))
        );
        (all["manifests"].as_array().unwrap().clone(), got)
    };
    assert!(list(&about).0.is_empty());
    assert!(list(&about.replace("shop", "none")).0.is_empty());

    let make = |kind: Value, config: Value, note: &str| {
        json!({
            "mediaType": IMAGE,
            "artifactType": kind,
            "config": config,
            "subject": { "digest": subject },
            "annotations": { "note": note },
        })
    };
    let config = json!({ "mediaType": "application/x.config", "digest": sha256(CONFIG) });
    let add = |image: &Value| {
        let digest = sha256(image.to_string().as_bytes());
        let got = put(&shed, &format!("/v2/shop/resize/manifests/{digest}"), image);
        assert_eq!(
            (got.status, got.header("oci-subject")),
            (201, Some(&*subject))
        );
        digest
    };
    let signature = add(&make(json!("a/x+sig"), config.clone(), "one"));
    add(&make(json!(""), config, "two"));
    let plain = add(&make(Value::Null, Value::Null, "three"));
    let (all, got) = list(&about);
    assert!(got.header("oci-filters-applied").is_none() && got.header("link").is_none());
    let kinds = |note: &str| {
        let one = all.iter().find(|one| one["annotations"]["note"] == note);
        one.unwrap().get("artifactType").cloned()
    };
    assert_eq!(all.len(), 3);
    assert_eq!(kinds("one"), Some(json!("a/x+sig")));
    assert_eq!(kinds("two"), Some(json!("application/x.config")));
    assert_eq!(kinds("three"), None);
    let one = all.iter().find(|one| one["digest"] == *plain).unwrap();
    let size = shed
        .get(&format!("/v2/shop/resize/manifests/{plain}"))
        .body
        .len();
    assert_eq!(
        (&one["size"], &one["mediaType"]),
        (&json!(size), &json!(IMAGE))
    );
    for kind in ["a/x+sig", "a%2Fx%2Bsig"] {
        let (some, got) = list(&format!("{about}?artifactType={kind}"));
        assert_eq!(got.header("oci-filters-applied"), Some("artifactType"));
        assert!(some.len() == 1 && some[0]["digest"] == *signature);
    }
    // Only in its own repository.
    assert!(list(&about.replace("resize", "other")).0.is_empty());

    // So many that they come in parts.
    let note = "n".repeat(1_500_000);
    let mut large: Vec<String> = (0..5)
        .map(|n| add(&make(json!("a/large+"), Value::Null, &format!("{n}{note}"))))
        .collect();
    large.sort();
    let (mut found, mut next) = (Vec::new(), format!("{about}?artifactType=a/large%2B"));
    for expected in [3, 2] {
        let (some, got) = list(&next);
        assert_eq!(some.len(), expected);
        found.extend(
            some.iter()
                .map(|one| one["digest"].as_str().unwrap().to_string()),
        );
        let link = got.header("link").map(|link| {
            let link = link.strip_prefix('<').unwrap();
            link.strip_suffix(">; rel=\"next\"").unwrap().to_string()
        });
        // Other clients read a `+` as a space.
        let kind = "&artifactType=a%2Flarge%2B";
        assert_eq!(
            link.as_ref().is_some_and(|link| link.ends_with(kind)),
            expected == 3
        );
        next = link.unwrap_or_default();
    }
    assert_eq!(found, large);
}

#[test]
fn a_client_that_goes_silent_is_given_up() {
    let shed = Shed::new("", |_| {});
    let at = begin(&shed, UPLOADS);
    let mut silent = shed.open("PATCH", &at, "content-length: 100\r\n");
    silent.write_all(b"0123").unwrap();
    let limit = Some(Duration::from_secs(45));
    silent.set_read_timeout(limit).unwrap();
    let start = Instant::now();
    let got = reply(silent);
    says(&got, 408, "BLOB_UPLOAD_INVALID");
    let waited = start.elapsed();
    assert!(waited > Duration::from_secs(29), "{waited:?}");
    // What came is kept.
    let got = shed.push("PATCH", &at, "Content-Range: 4-4\r\n", b"4");
    assert_eq!((got.status, got.header("range")), (202, Some("0-4")));
}

#[test]
fn stopping_lets_an_upload_end() {
    let mut shed = Shed::new("", |_| {});
    let at = begin(&shed, UPLOADS);
    let end = format!("{at}?digest={}", sha256(b"0123"));
    let mut stream = shed.open("PUT", &end, "content-length: 4\r\n");
    stream.write_all(b"01").unwrap();
    std::thread::sleep(Duration::from_millis(200));
    shed.terminate();
    std::thread::sleep(Duration::from_millis(300));
    assert!(shed.child.try_wait().unwrap().is_none(), "it did not wait");
    stream.write_all(b"23").unwrap();
    assert_eq!(reply(stream).status, 201);
    assert_eq!(shed.child.wait().unwrap().code(), Some(0));
    // One that does not end is cut off, and goes on after a start.
    let shed = kill(shed);
    let at = begin(&shed, UPLOADS);
    let mut stream = shed.open("PATCH", &at, "content-length: 4\r\n");
    stream.write_all(b"01").unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let mut shed = shed;
    let start = Instant::now();
    shed.terminate();
    shed.child.wait().unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(29),
        "{:?}",
        start.elapsed()
    );
    let shed = kill(shed);
    assert_eq!(shed.get(&at).header("range"), Some("0-1"));
}

#[test]
fn many_can_push_the_same_at_once() {
    let shed = Shed::new("", |_| {});
    let large: Vec<u8> = (0..3_000_003_u32).map(|n| (n % 251) as u8).collect();
    std::thread::scope(|scope| {
        for n in 0..12 {
            let (shed, large) = (&shed, &large);
            scope.spawn(move || {
                let name = ["shop/resize", "shop/other", "bank/resize"][n % 3];
                assert_eq!(push(shed, name, large, &format!("v{n}")).status, 201);
                let path = format!("/v2/{name}/blobs/{}", sha256(large));
                assert!(shed.get(&path).body == *large);
            });
        }
    });
    assert_eq!(unfinished(&shed, "shop") + unfinished(&shed, "bank"), 0);
    assert_eq!(shed.log().matches("error").count(), 0, "{}", shed.log());
}

#[test]
fn what_was_answered_survives_a_crash() {
    let mut shed = Shed::new("", |_| {});
    for round in 0..5 {
        let content = format!("code {round}");
        let tag = format!("v{round}");
        assert_eq!(
            push(&shed, "shop/resize", content.as_bytes(), &tag).status,
            201
        );
        // In the middle of another one.
        let at = begin(&shed, UPLOADS);
        let mut cut = shed.open("PATCH", &at, "content-length: 9\r\n");
        cut.write_all(b"0123").unwrap();
        shed = kill(shed);
        for earlier in 0..=round {
            let content = format!("code {earlier}");
            let image = shed.get(&format!("/v2/shop/resize/manifests/v{earlier}"));
            assert_eq!(image.text(), function(content.as_bytes()).to_string());
            let file = sha256(content.as_bytes());
            let file = shed.get(&format!("/v2/shop/resize/blobs/{file}"));
            assert_eq!(file.text(), content);
        }
    }
}
