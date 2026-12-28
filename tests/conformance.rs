//! The standard's own tests, for what can be done so far: reading.
//!
//! They are a program from <https://github.com/opencontainers/distribution-spec/tree/main/conformance>.
//! Build it with `go build -o conformance .` there, and run
//! `CONFORMANCE=<path of the program> cargo test --test conformance -- --ignored --nocapture`.

mod common;

use std::process::Command;

use common::*;

const NAME: &str = "conformance/repo1";

#[test]
#[ignore = "needs the standard's tests"]
fn reading_follows_the_standard() {
    let program = std::env::var("CONFORMANCE").expect("CONFORMANCE names the program");
    let mut made = None;
    let shed = Shed::new(", password: secret", |store| {
        made = Some(add(store, NAME, b"code", &["v1", "v2"]));
    });
    let (file, image) = made.unwrap();
    let mut command = Command::new(program);
    for (name, value) in [
        ("REGISTRY", &*shed.address),
        ("TLS", "disabled"),
        ("REPO1", NAME),
        ("REPO2", "conformance/repo2"),
        ("USERNAME", "anyone"),
        ("PASSWORD", "secret"),
        ("VERSION", "1.1"),
        ("RESULTS_DIR", &*shed.path("results").to_string_lossy()),
        // Not built yet.
        ("API_PUSH", "false"),
        ("API_BLOBS_DELETE", "false"),
        ("API_MANIFESTS_DELETE", "false"),
        ("API_TAGS_DELETE", "false"),
        ("API_REFERRER", "false"),
        ("RO_DATA_TAGS", "v1 v2"),
        ("RO_DATA_MANIFESTS", &*image.to_string()),
        ("RO_DATA_BLOBS", &*file.to_string()),
    ] {
        command.env(format!("OCI_{name}"), value);
    }
    let output = command.current_dir(shed.folder.path()).output().unwrap();
    let said = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    println!("{said}");
    // Its status says little: it is a success after some errors, and a failure after reading only, as
    // it then crashes while it writes a report.
    assert!(said.contains("OCI Conformance Result: Pass\n"));
    let result = |name: &str| {
        let line = said.lines().find(|line| {
            let rest = line.trim_start().strip_prefix(name);
            rest.is_some_and(|rest| rest.starts_with('.'))
        });
        line.and_then(|line| line.rsplit(' ').next()).unwrap_or("")
    };
    for none in ["FAIL", "Error", "Skip"] {
        assert_eq!(result(none), "0", "{none}");
    }
    for passed in [
        "Ping",
        "Tag listing",
        "Blob get",
        "Blob head",
        "Manifest get by digest",
        "Manifest get by tag",
        "Manifest head by digest",
        "Manifest head by tag",
        "Read Only Inputs",
    ] {
        assert_eq!(result(passed), "Pass", "{passed}");
    }
    assert_eq!(shed.log().matches("error").count(), 0, "{}", shed.log());
}
