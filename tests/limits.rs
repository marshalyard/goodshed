//! How much a tenant can keep, and how much it can send at once.

mod common;

use std::io::Write;
use std::time::{Duration, Instant};

use goodshed::space::Limits;
use goodshed::store::Store;
use goodshed::upload::Trouble;

use common::*;

const KIB: usize = 1024;
const UPLOADS: &str = "/v2/shop/f/blobs/uploads/";

fn limited(limits: &str) -> Shed {
    let more = format!("limits: {{ {limits} }}\n");
    Shed::with(tempfile::tempdir().unwrap(), "", "", &more)
}

/// Different content for each `n`.
fn file(n: u8, size: usize) -> Vec<u8> {
    vec![n; size]
}

fn begin(shed: &Shed) -> String {
    let got = shed.push("POST", UPLOADS, "", b"");
    assert_eq!(got.status, 202, "{}", got.text());
    got.header("location").unwrap().into()
}

fn used(shed: &Shed, tenant: &str) -> u64 {
    let metrics = shed.get("/metrics").text();
    let name = format!("goodshed_used_bytes{{tenant=\"{tenant}\"}} ");
    let line = metrics.lines().find_map(|line| line.strip_prefix(&name));
    line.map_or(0, |bytes| bytes.parse().unwrap())
}

/// Waits, as a request can still be ending after it was answered or cut off.
fn until(what: &str, holds: impl Fn() -> bool) {
    let start = Instant::now();
    while !holds() {
        assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_tenant_has_only_so_much_space() {
    let shed = limited("tenant: 64KiB");
    assert_eq!(upload(&shed, "shop/f", &file(1, 40 * KIB)).status, 201);
    let got = upload(&shed, "shop/f", &file(2, 30 * KIB));
    says(&got, 403, "DENIED");
    let text = got.text();
    assert!(
        text.contains("shop may use 65536 bytes and has 20480 left"),
        "{text}"
    );
    // Neither in another repository, nor in parts.
    let got = upload(&shed, "shop/g", &file(2, 30 * KIB));
    says(&got, 403, "DENIED");
    let at = begin(&shed);
    assert_eq!(shed.push("PATCH", &at, "", &file(2, 15 * KIB)).status, 202);
    let got = shed.push("PATCH", &at, "", &file(2, 15 * KIB));
    says(&got, 403, "DENIED");
    // That one is over and has given its space back.
    says(&shed.get(&at), 404, "BLOB_UPLOAD_UNKNOWN");
    until("the space is back", || used(&shed, "shop") == 40 * 1024);
    assert_eq!(unfinished(&shed, "shop"), 0);
    // It can use what is left, to the last byte, and then not even an empty file fits.
    assert_eq!(upload(&shed, "shop/f", &file(3, 24 * KIB)).status, 201);
    says(&shed.push("POST", UPLOADS, "", b""), 403, "DENIED");
    let own = serde_json::json!({ "mediaType": "application/x.a" });
    let image = put(&shed, "/v2/shop/f/manifests/v1", &own);
    says(&image, 403, "DENIED");
    assert_eq!(unfinished(&shed, "shop"), 0);
    // Reading goes on, and so do others.
    let path = format!("/v2/shop/f/blobs/{}", sha256(&file(1, 40 * KIB)));
    assert_eq!(shed.get(&path).body.len(), 40 * KIB);
    assert_eq!(upload(&shed, "bank/f", &file(1, 40 * KIB)).status, 201);
    assert_eq!(shed.send("DELETE", &path, "").status, 202);
}

#[test]
fn a_client_that_does_not_say_how_much_it_sends_is_stopped_too() {
    let shed = limited("tenant: 64KiB, file: 32KiB");
    let chunked = |method: &str, path: &str, size: usize| {
        let mut stream = shed.open(method, path, "transfer-encoding: chunked\r\n");
        // It may be stopped in the middle.
        for _ in 0..size / KIB {
            let chunk = [b"400\r\n", &file(7, KIB)[..], b"\r\n"].concat();
            if stream.write_all(&chunk).is_err() {
                break;
            }
        }
        let _ = stream.write_all(b"0\r\n\r\n");
        reply(stream)
    };
    let whole = |size| format!("{UPLOADS}?digest={}", sha256(&file(7, size)));
    assert_eq!(chunked("POST", &whole(32 * KIB), 32 * KIB).status, 201);
    let got = chunked("POST", &whole(33 * KIB), 33 * KIB);
    says(&got, 413, "SIZE_INVALID");
    let got = chunked("PATCH", &begin(&shed), 33 * KIB);
    says(&got, 413, "SIZE_INVALID");
    assert_eq!(upload(&shed, "shop/f", &file(1, 16 * KIB)).status, 201);
    let got = chunked("PATCH", &begin(&shed), 24 * KIB);
    says(&got, 403, "DENIED");
    until("the space is back", || used(&shed, "shop") == 48 * 1024);
    assert_eq!(unfinished(&shed, "shop"), 0);
}

#[test]
fn a_file_can_only_be_so_large() {
    let shed = limited("file: 10KiB");
    assert_eq!(upload(&shed, "shop/f", &file(1, 10 * KIB)).status, 201);
    let got = upload(&shed, "shop/f", &file(1, 10 * KIB + 1));
    says(&got, 413, "SIZE_INVALID");
    assert!(got.text().contains("at most 10240 bytes"));
    // Also in parts, whichever goes over.
    for method in ["PATCH", "PUT"] {
        let at = begin(&shed);
        assert_eq!(shed.push("PATCH", &at, "", &file(1, 8 * KIB)).status, 202);
        let end = format!("{at}?digest={}", sha256(&file(1, 11 * KIB)));
        let got = shed.push(method, &end, "", &file(1, 3 * KIB));
        says(&got, 413, "SIZE_INVALID");
        assert_eq!(shed.get(&at).status, 404);
    }
    // Before the client sends all of it.
    let much = shed.open("PATCH", &begin(&shed), "content-length: 99999999999\r\n");
    says(&reply(much), 413, "SIZE_INVALID");
}

#[test]
fn the_space_is_counted_right() {
    let shed = limited("tenant: 1MiB");
    // In whole blocks, as on a disk: many empty files are not free.
    let at = begin(&shed);
    assert_eq!(used(&shed, "shop"), 4096);
    assert_eq!(shed.push("PATCH", &at, "", &file(1, 4096)).status, 202);
    assert_eq!(used(&shed, "shop"), 4096);
    assert_eq!(shed.push("PATCH", &at, "", b"x").status, 202);
    assert_eq!(used(&shed, "shop"), 2 * 4096);
    // Given back when it is cancelled, or was another file than it said.
    assert_eq!(shed.send("DELETE", &at, "").status, 204);
    until("cancelled", || used(&shed, "shop") == 0);
    let wrong = format!("{UPLOADS}?digest={}", sha256(b"other"));
    assert_eq!(shed.push("POST", &wrong, "", b"code").status, 400);
    until("thrown away", || used(&shed, "shop") == 0);
    // One file counts once, however often and to wherever it is pushed.
    for name in ["shop/f", "shop/f", "shop/g"] {
        assert_eq!(push(&shed, name, b"code", "v1").status, 201);
        until("three files", || used(&shed, "shop") == 3 * 4096);
    }
    assert_eq!(used(&shed, "bank"), 0);
    // A new start finds the same, with an upload that is not finished.
    let at = begin(&shed);
    assert_eq!(shed.push("PATCH", &at, "", &file(1, 5000)).status, 202);
    assert_eq!(used(&shed, "shop"), 5 * 4096);
    let shed = kill(shed);
    until("counted at the start", || used(&shed, "shop") == 5 * 4096);
    // Going on with it counts only what is new.
    assert_eq!(shed.push("PATCH", &at, "", &file(1, 5000)).status, 202);
    assert_eq!(used(&shed, "shop"), 6 * 4096);
    let end = format!("{at}?digest={}", sha256(&file(1, 10000)));
    assert_eq!(shed.push("PUT", &end, "", b"").status, 201);
    assert_eq!(used(&shed, "shop"), 6 * 4096);
}

#[test]
fn cleaning_makes_space() {
    let folder = tempfile::tempdir().unwrap();
    let limits = "limits: { tenant: 32KiB }\n";
    let shed = Shed::with(folder, "", ", keep_unused: 1s", limits);
    assert_eq!(push(&shed, "shop/f", b"code", "v1").status, 201);
    assert_eq!(upload(&shed, "shop/f", &file(1, 12 * KIB)).status, 201);
    let at = begin(&shed);
    assert_eq!(shed.push("PATCH", &at, "", &file(2, 8 * KIB)).status, 202);
    says(&shed.push("POST", UPLOADS, "", b""), 403, "DENIED");
    // The image and its two files stay.
    until("cleaned", || used(&shed, "shop") == 3 * 4096);
    assert_eq!(upload(&shed, "shop/f", &file(1, 20 * KIB)).status, 201);
}

#[test]
fn many_uploads_cannot_pass_the_limit_together() {
    let shed = limited("tenant: 256KiB, uploads: 16");
    // Each fits alone, and they arrive slowly side by side.
    let done = std::thread::scope(|scope| {
        let send = |n: u8| {
            let shed = &shed;
            scope.spawn(move || {
                let content = file(n, 60 * KIB);
                let path = format!("{UPLOADS}?digest={}", sha256(&content));
                let mut stream = shed.open("POST", &path, "transfer-encoding: chunked\r\n");
                for part in content.chunks(4 * KIB) {
                    let chunk = [b"1000\r\n", part, b"\r\n"].concat();
                    if stream.write_all(&chunk).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                let _ = stream.write_all(b"0\r\n\r\n");
                reply(stream).status
            })
        };
        let all: Vec<_> = (0..12).map(send).collect();
        let all = all.into_iter().map(|one| one.join().unwrap());
        all.collect::<Vec<_>>()
    });
    let good = done.iter().filter(|status| **status == 201).count();
    let refused = done.iter().filter(|status| **status == 403).count();
    assert!(good <= 4 && good + refused == 12, "{done:?}");
    until("only what was stored", || {
        used(&shed, "shop") == good as u64 * 60 * 1024
    });
    // Nothing was lost on the way: what fits still does.
    for n in good..4 {
        let n = u8::try_from(n).unwrap() + 100;
        assert_eq!(upload(&shed, "shop/f", &file(n, 60 * KIB)).status, 201);
    }
    let last = upload(&shed, "shop/f", &file(200, 60 * KIB));
    says(&last, 403, "DENIED");
}

#[test]
fn only_so_many_send_at_once() {
    let shed = limited("uploads: 2");
    let image = "/v2/shop/f/manifests/v1";
    let (first, second) = (begin(&shed), begin(&shed));
    let slow = |method: &str, path: &str| {
        let mut stream = shed.open(method, path, "content-length: 10\r\n");
        stream.write_all(b"01").unwrap();
        stream
    };
    let one = slow("PATCH", &first);
    let two = slow("PUT", image);
    let third = format!("{UPLOADS}?digest={}", sha256(b"code"));
    until("both are taken", || {
        shed.push("POST", &third, "", b"code").status == 429
    });
    let end = format!("{second}?digest={}", sha256(b"code"));
    for (method, path) in [("PATCH", &*second), ("PUT", &end), ("PUT", image)] {
        let got = shed.push(method, path, "", b"code");
        says(&got, 429, "TOOMANYREQUESTS");
        assert_eq!(got.header("retry-after"), Some("1"));
    }
    // What sends nothing goes on, and so do others.
    assert_eq!(shed.get(&second).status, 204);
    assert_eq!(upload(&shed, "bank/f", b"code").status, 201);
    drop((one, two));
    until("there is room again", || {
        shed.push("PUT", &end, "", b"code").status == 201
    });
    // Refusals and mistakes hold nothing for longer than they take.
    for _ in 0..5 {
        let wrong = format!("{UPLOADS}?digest={}", sha256(b"other"));
        assert_eq!(shed.push("POST", &wrong, "", b"code").status, 400);
        assert_eq!(shed.push("PUT", image, "", b"code").status, 400);
        until("not yet", || {
            shed.push("PATCH", &first, "", b"").status == 202
        });
    }
}

#[test]
fn a_lower_limit_deletes_nothing() {
    let folder = tempfile::tempdir().unwrap();
    let data = folder.path().join("data");
    let store = Store::open(&data).unwrap();
    add(&store, "shop/f", &file(1, 100 * KIB), &["v1"]);
    drop(store);
    let small = Limits {
        tenant: 8192,
        ..Limits::default()
    };
    let store = Store::open(&data).unwrap().with_limits(small);
    let shop = repository("shop/f");
    let begun = store.begin(&shop, goodshed::name::Algorithm::Sha256);
    assert!(matches!(begun.err(), Some(Trouble::NoSpace(none)) if none.left == 0));
    assert!(store
        .image(&shop, &"v1".parse().unwrap())
        .unwrap()
        .is_some());
}

#[test]
fn a_full_disk_is_told_from_other_trouble() {
    use std::io::{Error, ErrorKind};
    for kind in [ErrorKind::StorageFull, ErrorKind::QuotaExceeded] {
        let trouble = Trouble::with("x", &Error::from(kind));
        assert!(matches!(trouble, Trouble::DiskFull(_)));
    }
    let trouble = Trouble::with("x", &Error::from(ErrorKind::PermissionDenied));
    assert!(matches!(trouble, Trouble::Failed(_)));
}

#[test]
fn a_client_learns_why_it_was_stopped() {
    let shed = limited("file: 1MiB");
    // Much more than fits into the buffers on the way, sent without looking for an answer.
    let content = file(1, 32 * 1024 * KIB);
    let path = format!("{UPLOADS}?digest={}", sha256(&content));
    for _ in 0..5 {
        let length = format!("content-length: {}\r\n", content.len());
        let mut stream = shed.open("POST", &path, &length);
        stream.write_all(&content).unwrap();
        says(&reply(stream), 413, "SIZE_INVALID");
    }
    // One that asks first is not told to send.
    let ask = "content-length: 2000000\r\nexpect: 100-continue\r\n";
    let start = Instant::now();
    let got = reply(shed.open("POST", &path, ask));
    says(&got, 413, "SIZE_INVALID");
    assert!(start.elapsed() < Duration::from_secs(3));
    // One that goes on for ever is cut off.
    let mut stream = shed.open("POST", &path, "transfer-encoding: chunked\r\n");
    let chunk = [b"400\r\n", &file(7, KIB)[..], b"\r\n"].concat();
    while stream.write_all(&chunk).is_ok() {
        assert!(start.elapsed() < Duration::from_secs(20), "never cut off");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn pushes_leave_some_of_the_disk_free() {
    let start = |folder, keep: &str| {
        let more = format!("limits: {{ {keep} }}\n");
        Shed::with(folder, "", "", &more)
    };
    let restart = |mut shed: Shed, keep: &str| {
        shed.child.kill().unwrap();
        shed.child.wait().unwrap();
        start(shed.leave(), keep)
    };
    let shed = start(tempfile::tempdir().unwrap(), "");
    assert_eq!(push(&shed, "shop/f", b"code", "v1").status, 201);
    let at = begin(&shed);
    assert_eq!(shed.push("PATCH", &at, "", b"0123").status, 202);

    // More than any disk has.
    let shed = restart(shed, "keep_free: 1000000000GiB");
    let image = "/v2/shop/f/manifests/v1";
    let whole = format!("{UPLOADS}?digest={}", sha256(b"other"));
    for (method, path) in [
        ("POST", UPLOADS),
        ("POST", &whole),
        ("PATCH", &at),
        ("PUT", image),
    ] {
        let body = function(b"code").to_string();
        let got = shed.push(method, path, "", body.as_bytes());
        says(&got, 503, "UNAVAILABLE");
    }
    // One that does not say its size is stopped too.
    let mut stream = shed.open("PATCH", &at, "transfer-encoding: chunked\r\n");
    stream.write_all(b"1\r\n4\r\n0\r\n\r\n").unwrap();
    says(&reply(stream), 503, "UNAVAILABLE");
    // Pulling and deleting go on.
    assert_eq!(shed.get(image).status, 200);
    assert_eq!(shed.send("DELETE", image, "").status, 202);
    assert_eq!(unfinished(&shed, "shop"), 1);
    assert_eq!(used(&shed, "shop"), 4 * 4096);
    let free = shed.get("/metrics").text();
    let free = free
        .lines()
        .find_map(|line| line.strip_prefix("goodshed_free_bytes "));
    let free: u64 = free.unwrap().parse().unwrap();

    // What a client says it will send counts before it comes, and the upload can go on.
    let keep = format!(
        "keep_free: {}B, file: 999999GiB, tenant: 999999GiB",
        free / 2
    );
    let shed = restart(shed, &keep);
    let much = format!("content-length: {}\r\n", free / 4 * 3);
    says(&reply(shed.open("PATCH", &at, &much)), 503, "UNAVAILABLE");
    let end = format!("{at}?digest={}", sha256(b"01234"));
    assert_eq!(shed.push("PUT", &end, "", b"4").status, 201);
}

#[test]
fn an_upload_stops_when_it_reaches_what_is_kept_free() {
    const MIB: u64 = 1 << 20;
    let folder = tempfile::tempdir().unwrap();
    let shop = repository("shop/f");
    let chunk = file(1, 1 << 20);
    // Others write to this disk too, so it may take more than one try to begin.
    for attempt in 0..10 {
        let free = goodshed::space::free(folder.path()).unwrap();
        let limits = Limits {
            keep_free: free - 32 * MIB,
            ..Limits::default()
        };
        let data = folder.path().join(attempt.to_string());
        let store = Store::open(&data).unwrap().with_limits(limits);
        let Ok((_, mut upload)) = store.begin(&shop, goodshed::name::Algorithm::Sha256) else {
            continue;
        };
        let stopped = (0..1024).find_map(|_| upload.add(&chunk).err());
        assert!(matches!(stopped, Some(Trouble::DiskFull(_))));
        assert_eq!(upload.size() % MIB, 0);
        return;
    }
    panic!("the disk is never quiet");
}
