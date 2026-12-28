//! A goodshed that asks a stationmaster.

use std::time::Duration;

use goodshed::store::Store;
use serde_json::json;
use telegraph::guard::component;
use telegraph::identity::SIGN_IN;
use telegraph::testing::{signs, Stationmaster, TIMES};
use tokio::runtime::Runtime;

use super::*;

pub const CI: &str = "stationmaster:shop:account/ci";
pub const PULL: &str = "goodshed:PullImage";
pub const PUSH: &str = "goodshed:PushImage";
pub const DELETE: &str = "goodshed:DeleteImage";
pub const ALL: &[&str] = &["*"];

/// A goodshed with `shop/resize:v1`, and a stationmaster that knows nobody yet.
pub struct Station {
    pub shed: Shed,
    pub stationmaster: Stationmaster,
    pub runtime: Runtime,
    pub more: String,
    pub code: String,
    pub image: String,
}

impl Station {
    /// `fill` stores more before it starts.
    pub fn new(fill: impl FnOnce(&Store)) -> Self {
        let runtime = Runtime::new().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let data = folder.path().join("data");
        let store = Store::open(&data).unwrap();
        let (code, image) = add(&store, "shop/resize", b"code", &["v1"]);
        fill(&store);
        drop(store);
        // Its times do not matter: goodshed has its own.
        let stationmaster = Stationmaster::new("goodshed", &data, folder.path(), TIMES);
        let stationmaster = runtime.block_on(stationmaster);
        let more = format!(
            "stationmaster: {{ url: 'http://{}', public_key: '{}' }}\n",
            stationmaster.address,
            stationmaster.identity.key.public()
        );
        Self {
            shed: Shed::with(folder, "", "", &more),
            stationmaster,
            runtime,
            more,
            code: code.to_string(),
            image: image.to_string(),
        }
    }

    pub fn settled(&self) {
        self.runtime.block_on(self.stationmaster.settled());
    }

    /// Lets the account `who` do only this.
    pub fn allow(&mut self, who: &str, actions: &[&str], resources: &[&str]) {
        let policy = format!("{}-only", who.replace(":account/", ":policy/"));
        let content = json!({"policy": {"applies_to": "holders", "statements": [
            {"effect": "allow", "actions": actions, "resources": resources}]}});
        let content = serde_json::from_value(content).unwrap();
        self.stationmaster.set(&policy, &content);
        let mut entry = signs(&self.stationmaster.identity(who), &[]);
        entry.holds = vec![policy.parse().unwrap()];
        self.stationmaster.set(who, &entry);
        self.settled();
        // Otherwise a test may see refusals for another reason than it says.
        let log = self.shed.log();
        assert!(!log.contains("warning: policy"), "{log}");
    }

    /// A token as `stationmaster token --for goodshed` makes it.
    pub fn token(&self, who: &str, valid: Duration) -> String {
        let who = self.stationmaster.identity(who);
        who.token(&who.name, &[&component("goodshed").unwrap()], valid)
    }

    pub fn signed(&self, who: &str) -> String {
        format!("Marshalyard-Token: {}\r\n", self.token(who, SIGN_IN))
    }

    /// Every kind of request about a repository, with what it needs.
    pub fn requests(&self, name: &str) -> Vec<(&'static str, String, &'static str)> {
        let (code, image) = (&self.code, &self.image);
        let at = |rest: &str| format!("/v2/{name}/{rest}");
        vec![
            ("GET", at("manifests/v1"), PULL),
            ("HEAD", at("manifests/v1"), PULL),
            ("GET", at(&format!("manifests/{image}")), PULL),
            ("GET", at(&format!("blobs/{code}")), PULL),
            ("HEAD", at(&format!("blobs/{code}")), PULL),
            ("GET", at("tags/list"), PULL),
            ("GET", at(&format!("referrers/{image}")), PULL),
            ("POST", at("blobs/uploads/"), PUSH),
            ("POST", at(&format!("blobs/uploads/?digest={code}")), PUSH),
            ("GET", at("blobs/uploads/0"), PUSH),
            ("PATCH", at("blobs/uploads/0"), PUSH),
            ("PUT", at(&format!("blobs/uploads/0?digest={code}")), PUSH),
            ("DELETE", at("blobs/uploads/0"), PUSH),
            ("PUT", at("manifests/v2"), PUSH),
            ("PUT", at("manifests/v1"), PUSH),
            ("DELETE", at("manifests/none"), DELETE),
            ("DELETE", at(&format!("blobs/{}", sha256(b"none"))), DELETE),
            ("DELETE", at("manifests/v1"), DELETE),
        ]
    }

    /// Whether what was there at first still is, and nothing else.
    pub fn untouched(&mut self) {
        self.allow(CI, ALL, &["*:shop:*"]);
        let ci = self.signed(CI);
        let tags = self.shed.send("GET", "/v2/shop/resize/tags/list", &ci);
        assert!(tags.text().contains("\"tags\":[\"v1\"]"), "{}", tags.text());
        assert_eq!(unfinished(&self.shed, "shop"), 0);
        assert!(!self.shed.path("data/tenants/billing").exists());
    }
}
