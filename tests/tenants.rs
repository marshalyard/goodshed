//! Who may do what when stationmaster is asked.

mod common;

use std::time::{Duration, Instant};

use base64::prelude::{Engine, BASE64_STANDARD};
use telegraph::guard::component;
use telegraph::identity::{SHORT, SIGN_IN};
use telegraph::testing::signs;

use common::station::*;
use common::*;

#[test]
fn strangers_get_nothing() {
    let mut station = Station::new(|_| ());
    station.allow(CI, ALL, &["*:shop:*"]);
    let day = Duration::from_secs(24 * 60 * 60);
    let stranger = station.signed("stationmaster:shop:account/unknown");
    let too_long = format!("Marshalyard-Token: {}\r\n", station.token(CI, day));
    let ci = station.stationmaster.identity(CI);
    let for_another = ci.token(&ci.name, &[&component("roundhouse").unwrap()], SHORT);
    let for_another = format!("Marshalyard-Token: {for_another}\r\n");
    let basic = format!(
        "Authorization: Basic {}\r\n",
        BASE64_STANDARD.encode("ci:x")
    );
    for headers in ["", &*stranger, &too_long, &for_another, &basic] {
        let mut requests = station.requests("shop/resize");
        requests.push(("GET", "/v2/".into(), PULL));
        requests.push(("GET", "/v2/none".into(), PULL));
        for (method, path, _) in requests {
            let got = station.shed.push(method, &path, headers, b"code");
            assert_eq!(got.status, 401, "{method} {path} {headers}");
            let how = got.header("www-authenticate");
            assert_eq!(how, Some("Basic realm=\"goodshed\""));
            if method != "HEAD" {
                says(&got, 401, "UNAUTHORIZED");
            }
        }
    }
    station.untouched();
}

#[test]
fn another_tenant_learns_and_changes_nothing() {
    let mut station = Station::new(|_| ());
    let other = "stationmaster:billing:account/ci";
    // Its own policy may name what is another's: the tenant `shop` has to agree.
    let everywhere = [
        "goodshed:billing:*",
        "goodshed:shop:*",
        "goodshed:none:*",
        "goodshed:default:*",
    ];
    station.allow(other, ALL, &everywhere);
    let other = station.signed(other);
    assert_eq!(station.shed.send("GET", "/v2/", &other).status, 200);
    let mut answers = Vec::new();
    // It cannot tell what is there from what is not.
    for name in ["shop/resize", "shop/none", "none/resize", "resize"] {
        for (method, path, _) in station.requests(name) {
            let got = station.shed.push(method, &path, &other, b"code");
            assert_eq!(got.status, 403, "{method} {path}");
            if method != "HEAD" {
                says(&got, 403, "DENIED");
            }
            answers.push(got.text().replace(name.trim_start_matches("shop/"), ""));
        }
    }
    // In its own tenant it may look, also for a name that `shop` has, and `shop` may not look there.
    station.allow(CI, ALL, &everywhere);
    let ci = station.signed(CI);
    let own = "/v2/billing/resize/tags/list";
    let status = |path: &str, headers: &str| station.shed.send("GET", path, headers).status;
    assert_eq!((status(own, &other), status(own, &ci)), (404, 403));
    let shop = "/v2/shop/resize/tags/list";
    assert_eq!((status(shop, &other), status(shop, &ci)), (403, 200));
    let half = answers.len() / 4;
    assert_eq!(answers[..half], answers[half..2 * half]);
    station.untouched();
}

#[test]
fn each_action_allows_only_its_requests() {
    let mut station = Station::new(|_| ());
    for allowed in [PULL, PUSH, DELETE] {
        station.allow(CI, &[allowed], &["goodshed:shop:repository/resize"]);
        let ci = station.signed(CI);
        for (method, path, needs) in station.requests("shop/resize") {
            let got = station.shed.push(method, &path, &ci, b"code");
            let refused = matches!(got.status, 401 | 403 | 500..);
            assert_eq!(refused, needs != allowed, "{allowed}: {method} {path}");
        }
        for (method, path, _) in station.requests("shop/other") {
            let got = station.shed.push(method, &path, &ci, b"code");
            assert_eq!(got.status, 403, "{allowed}: {method} {path}");
        }
    }
    // The last of the requests was allowed.
    let log = station.shed.log();
    assert!(
        log.contains(&format!("deleted the tag shop/resize:v1 by {CI}\n")),
        "{log}"
    );
    let refused = format!("refused: {CI} may not {PUSH} on goodshed:shop:repository/other");
    assert!(log.contains(&refused), "{log}");
    let metrics = station.shed.get("/metrics").text();
    assert!(metrics.contains("goodshed_stationmaster_connected 1\n"));
    assert!(metrics.contains("goodshed_access_checks_total{result=\"denied\"}"));
}

#[test]
fn a_token_is_taken_as_each_tool_sends_it() {
    let mut station = Station::new(|_| ());
    station.allow(CI, &[PULL, PUSH, DELETE], &["goodshed:shop:*"]);
    let token = station.token(CI, SIGN_IN);
    let basic = |user: &str| BASE64_STANDARD.encode(format!("{user}:{token}"));
    let ways = [
        format!("Marshalyard-Token: {token}\r\n"),
        format!("Authorization: Bearer {token}\r\n"),
        format!("Authorization: Basic {}\r\n", basic("token")),
        format!("Authorization: basic {}\r\n", basic("")),
    ];
    for way in &ways {
        for path in ["/v2/", "/v2/shop/resize/manifests/v1"] {
            assert_eq!(station.shed.send("GET", path, way).status, 200, "{way}");
        }
    }
    let content = function(b"code").to_string();
    let to = "/v2/shop/resize/manifests/v2";
    let pushed = station.shed.push("PUT", to, &ways[2], content.as_bytes());
    assert_eq!(pushed.status, 201, "{}", pushed.text());
    let line = format!("pushed shop/resize@{} as [\"v2\"] by {CI}\n", station.image);
    assert!(station.shed.log().contains(&line), "{}", station.shed.log());
    assert!(!station.shed.log().contains(&token));

    // The hour is over at once when the account is gone.
    station.stationmaster.remove(CI);
    station.settled();
    assert_eq!(station.shed.send("GET", "/v2/", &ways[2]).status, 401);
}

#[test]
fn a_function_has_the_code_of_its_tenant() {
    let mut station = Station::new(|_| ());
    let roundhouse = "stationmaster::component/roundhouse";
    let roundhouse = station.stationmaster.identity(roundhouse);
    let entry = signs(&roundhouse, &[("roundhouse", "function")]);
    station.stationmaster.set(roundhouse.name.as_str(), &entry);
    station.settled();
    let to = component("goodshed").unwrap();
    let as_one_of = |tenant: &str| {
        let function = format!("roundhouse:{tenant}:function/f").parse().unwrap();
        let token = roundhouse.token(&function, &[&to], SHORT);
        format!("Marshalyard-Token: {token}\r\n")
    };
    let (own, other) = (as_one_of("shop"), as_one_of("billing"));
    for (method, path, needs) in station.requests("shop/resize") {
        let status = |headers: &str| station.shed.push(method, &path, headers, b"code").status;
        let expected = if needs == PULL { 200 } else { 403 };
        assert_eq!(status(&own), expected, "{method} {path}");
        assert_eq!(status(&other), 403, "{method} {path}");
    }
    station.untouched();
}

#[test]
fn a_file_is_only_taken_from_where_the_caller_may_read() {
    let mut station = Station::new(|_| ());
    let mount = format!(
        "/v2/shop/new/blobs/uploads/?mount={}&from=shop/resize",
        station.code
    );
    let new = "goodshed:shop:repository/new";
    station.allow(CI, &[PULL, PUSH], &[new]);
    let ci = station.signed(CI);
    // As if the other repository did not have it: the client uploads it instead.
    let got = station.shed.push("POST", &mount, &ci, b"");
    assert_eq!(got.status, 202, "{}", got.text());
    let file = format!("/v2/shop/new/blobs/{}", station.code);
    assert_eq!(station.shed.send("GET", &file, &ci).status, 404);
    station.allow(CI, &[PULL, PUSH], &[new, "goodshed:shop:repository/resize"]);
    assert_eq!(station.shed.push("POST", &mount, &ci, b"").status, 201);
    assert_eq!(station.shed.send("GET", &file, &ci).status, 200);
}

#[test]
fn it_goes_on_without_stationmaster() {
    let mut station = Station::new(|_| ());
    let me = "stationmaster::component/goodshed has the public key";
    assert!(station.shed.log().contains(me));

    station.allow(CI, &[PULL], &["goodshed:shop:repository/resize"]);
    let ci = station.signed(CI);
    let Station {
        mut shed,
        stationmaster,
        more,
        ..
    } = station;
    drop(stationmaster);
    let status = |shed: &Shed, name: &str| {
        let path = format!("/v2/shop/{name}/tags/list");
        shed.send("GET", &path, &ci).status
    };
    let start = Instant::now();
    assert_eq!((status(&shed, "resize"), status(&shed, "x")), (200, 403));
    // From its copy, after a restart.
    shed.child.kill().unwrap();
    shed.child.wait().unwrap();
    let shed = Shed::with(shed.leave(), "", "", &more);
    assert_eq!((status(&shed, "resize"), status(&shed, "x")), (200, 403));
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn before_it_has_heard_of_anyone_callers_should_try_again() {
    let key = "ab".repeat(32);
    let more = format!("stationmaster: {{ url: 'http://127.0.0.1:1', public_key: '{key}' }}\n");
    let shed = Shed::with(tempfile::tempdir().unwrap(), "", "", &more);
    says(&shed.get("/v2/"), 503, "UNAVAILABLE");
    assert_eq!(shed.get("/readyz").status, 200);
    let metrics = shed.get("/metrics").text();
    assert!(metrics.contains("goodshed_stationmaster_connected 0\n"));
}
