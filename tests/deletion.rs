//! A tenant that stationmaster says was deleted.

mod common;

use std::io::Write;
use std::time::{Duration, Instant};

use common::station::*;
use common::*;

const OTHER: &str = "stationmaster:shop2:account/ci";

/// A goodshed with something in `shop` and in `shop2`, and one of each that may do everything there.
fn two_shops() -> Station {
    let mut station = Station::new(|store| {
        add(store, "shop2/resize", b"theirs", &["v1"]);
    });
    station.allow(CI, ALL, &["*:shop:*"]);
    station.allow(OTHER, ALL, &["*:shop2:*"]);
    station
}

fn eventually(what: &str, holds: impl Fn() -> bool) {
    let start = Instant::now();
    while !holds() {
        assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Whether stationmaster has been told that the deletion is done.
fn is_done(station: &Station) -> bool {
    let seen = station.stationmaster.feed.seen();
    seen.working.is_empty() && seen.refused.is_empty()
}

fn has_folder(station: &Station, tenant: &str) -> bool {
    station
        .shed
        .path(&format!("data/tenants/{tenant}"))
        .exists()
}

/// Stops goodshed as a power cut would.
fn kill(station: &mut Station) {
    station.shed.child.kill().unwrap();
    station.shed.child.wait().unwrap();
}

fn start(station: &mut Station) {
    let folder = station.shed.leave();
    station.shed = Shed::with(folder, "", "", &station.more);
}

/// Nothing of `shop` can be seen or made, and `shop2` has what it had.
fn is_gone_and_no_other(station: &Station) {
    let ci = station.signed(CI);
    for (method, path, _) in station.requests("shop/resize") {
        let got = station.shed.push(method, &path, &ci, b"code");
        assert_eq!(got.status, 404, "{method} {path} {}", got.text());
    }
    assert!(!has_folder(station, "shop"));
    let other = station.signed(OTHER);
    let tags = station
        .shed
        .send("GET", "/v2/shop2/resize/tags/list", &other);
    assert!(tags.text().contains("\"tags\":[\"v1\"]"), "{}", tags.text());
}

#[test]
fn all_of_it_goes_and_nothing_of_another() {
    let mut station = two_shops();
    let ci = station.signed(CI);
    // An upload that was left half way is part of what it had.
    let begun = station
        .shed
        .send("POST", "/v2/shop/resize/blobs/uploads/", &ci);
    assert_eq!(begun.status, 202);

    station.stationmaster.delete_tenant("shop");
    station.settled();
    eventually("it is done", || is_done(&station));
    is_gone_and_no_other(&station);

    kill(&mut station);
    start(&mut station);
    station.settled();
    is_gone_and_no_other(&station);
}

#[test]
fn it_waits_for_a_request_that_still_runs() {
    let mut station = two_shops();
    let ci = station.signed(CI);
    let begun = station
        .shed
        .send("POST", "/v2/shop/resize/blobs/uploads/", &ci);
    let upload = begun.header("location").unwrap().to_string();
    let headers = format!("{ci}content-length: 8\r\n");
    let mut sending = station.shed.open("PATCH", &upload, &headers);
    sending.write_all(b"half").unwrap();
    std::thread::sleep(Duration::from_millis(300));

    station.stationmaster.delete_tenant("shop");
    station.settled();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!is_done(&station), "something is still being written");

    sending.write_all(b"rest").unwrap();
    reply(sending);
    eventually("it is done", || is_done(&station));
    is_gone_and_no_other(&station);
}

#[test]
fn a_deletion_made_while_goodshed_was_down_is_done_when_it_starts() {
    let mut station = two_shops();
    kill(&mut station);
    // Nothing is there to say that it has it.
    station.stationmaster.delete_tenant("shop");
    start(&mut station);
    eventually("it is done", || {
        !has_folder(&station, "shop") && is_done(&station)
    });
    is_gone_and_no_other(&station);
}
