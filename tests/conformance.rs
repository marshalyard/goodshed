//! The standard's own tests, for all but deleting, which is not built yet.
//!
//! They are a program from <https://github.com/opencontainers/distribution-spec/tree/main/conformance>.
//! Build it with `go build -o conformance .` there, and run
//! `CONFORMANCE=<path of the program> cargo test --test conformance -- --ignored --nocapture`.

mod common;

use std::process::Command;

use common::*;

#[test]
#[ignore = "needs the standard's tests"]
fn pushing_and_pulling_follow_the_standard() {
    let program = std::env::var("CONFORMANCE").expect("CONFORMANCE names the program");
    let shed = Shed::new(", password: secret", |_| {});
    let mut command = Command::new(program);
    for (name, value) in [
        ("REGISTRY", &*shed.address),
        ("TLS", "disabled"),
        ("REPO1", "conformance/repo1"),
        ("REPO2", "conformance/repo2"),
        ("USERNAME", "anyone"),
        ("PASSWORD", "secret"),
        ("VERSION", "1.1"),
        ("RESULTS_DIR", &*shed.path("results").to_string_lossy()),
        // Not built yet.
        ("API_BLOBS_DELETE", "false"),
        ("API_MANIFESTS_DELETE", "false"),
        ("API_TAGS_DELETE", "false"),
        // What the standard leaves open: goodshed does all but take a file over from a repository that
        // the client does not name.
        ("API_BLOBS_MOUNT_ANONYMOUS", "false"),
        ("API_BLOBS_DIGEST_HEADER", "true"),
        ("API_BLOBS_UPLOAD_CANCEL", "true"),
        ("API_MANIFESTS_DIGEST_HEADER", "true"),
        ("API_MANIFESTS_TAG_PARAM", "true"),
    ] {
        command.env(format!("OCI_{name}"), value);
    }
    let output = command.current_dir(shed.folder.path()).output().unwrap();
    let said = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    println!("{said}");
    // Its status says little, as it is a success after some errors.
    assert!(said.contains("OCI Conformance Result: Pass\n"));
    let result = |name: &str| {
        let line = said.lines().find(|line| {
            let rest = line.trim_start().strip_prefix(name);
            rest.is_some_and(|rest| rest.starts_with('.'))
        });
        line.and_then(|line| line.rsplit(' ').next()).unwrap_or("")
    };
    // Two ask for a range that ends before it begins. HTTP has us ignore that and send everything.
    for (name, count) in [("FAIL", "0"), ("Error", "0"), ("Skip", "2")] {
        assert_eq!(result(name), count, "{name}");
    }
    for passed in [
        "Ping",
        "Tag listing",
        "Blob upload cancel",
        "Blob push",
        "Blob post only",
        "Blob post put",
        "Blob chunked",
        "Blob streaming",
        "Blob mount",
        "Blob get",
        "Blob get range",
        "Blob head",
        "Manifest put by digest",
        "Manifest put by tag",
        "Manifest put with tag params",
        "Manifest put with subject",
        "Manifest get by digest",
        "Manifest get by tag",
        "Manifest head by digest",
        "Manifest head by tag",
        "Referrers",
        "Digest Algorithm sha512",
    ] {
        assert_eq!(result(passed), "Pass", "{passed}");
    }
    assert_eq!(shed.log().matches("error").count(), 0, "{}", shed.log());
}
