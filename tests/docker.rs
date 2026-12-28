//! Docker itself, which has to be on this machine: `cargo test --test docker -- --ignored`.

mod common;

use std::io::Write;
use std::process::{Command, Output, Stdio};

use goodshed::name::Digest;
use goodshed::store::Store;
use serde_json::json;

use common::*;

/// A container image with nothing in it.
fn add_container(store: &Store, name: &str, tag: &str) -> Digest {
    let to = repository(name);
    // The end of a tar file is two empty blocks.
    let layer = vec![0; 1024];
    let layer_digest = put_file(store, &to, &layer).to_string();
    let config = json!({
        "architecture": if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" },
        "os": "linux",
        "config": { "Labels": { "made-by": "goodshed" } },
        "rootfs": { "type": "layers", "diff_ids": [layer_digest] },
    });
    let config = config.to_string();
    let config_digest = put_file(store, &to, config.as_bytes()).to_string();
    let image = json!({
        "schemaVersion": 2,
        "mediaType": IMAGE,
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": config_digest,
            "size": config.len(),
        },
        "layers": [{
            "mediaType": "application/vnd.oci.image.layer.v1.tar",
            "digest": layer_digest,
            "size": layer.len(),
        }],
    });
    put_image(store, &to, image.to_string().as_bytes(), &[tag])
}

#[test]
#[ignore = "needs Docker"]
fn docker_signs_in_pulls_and_pushes() {
    let mut digest = None;
    let shed = Shed::new(", password: secret", |store| {
        digest = Some(add_container(store, "shop/empty", "v1"));
    });
    // Away from the settings of whoever runs this.
    let settings = shed.path("docker");
    let docker = |args: &[&str], input: &str| -> Output {
        let mut child = Command::new("docker")
            .args(args)
            .env("DOCKER_CONFIG", &settings)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
        child.wait_with_output().unwrap()
    };
    let at = |reference: &str| format!("{}/shop/empty{reference}", shed.address);
    let login = ["login", &*shed.address, "-u", "anyone", "--password-stdin"];
    assert!(!docker(&["pull", &at(":v1")], "").status.success());
    assert!(!docker(&login, "wrong").status.success());
    let good = docker(&login, "secret");
    assert!(good.status.success(), "{good:?}");

    for reference in [":v1".into(), format!("@{}", digest.unwrap())] {
        let image = at(&reference);
        let pulled = docker(&["pull", &image], "");
        assert!(pulled.status.success(), "{pulled:?}");
        let label = "{{ index .Config.Labels \"made-by\" }}";
        let seen = docker(&["image", "inspect", "-f", label, &image], "");
        assert_eq!(String::from_utf8_lossy(&seen.stdout).trim(), "goodshed");
        // To another repository, which has none of its files yet, and once more when it has them.
        for to in ["shop/copy", "shop/copy", "other/copy"] {
            let copy = format!("{}/{to}:v1", shed.address);
            docker(&["tag", &image, &copy], "");
            let pushed = docker(&["push", &copy], "");
            assert!(pushed.status.success(), "{pushed:?}");
            docker(&["image", "rm", &copy], "");
            let pulled = docker(&["pull", &copy], "");
            assert!(pulled.status.success(), "{pulled:?}");
            docker(&["image", "rm", &copy], "");
        }
        docker(&["image", "rm", &image], "");
    }
    assert!(!docker(&["pull", &at(":v2")], "").status.success());
    assert_eq!(shed.log().matches("error").count(), 0, "{}", shed.log());
}
