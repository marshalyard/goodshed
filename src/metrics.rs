//! Counts of what has happened, served in the Prometheus text format.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use telegraph::guard::Guard;
use telegraph::metrics::Text;

#[derive(Default)]
pub struct Metrics(Mutex<Counts>);

#[derive(Default)]
struct Counts {
    /// By the status answered.
    requests: BTreeMap<u16, u64>,
    /// By tenant. Only those that have something are counted, as anyone can make names up.
    pulls: BTreeMap<String, u64>,
    sent: BTreeMap<String, u64>,
    pushes: BTreeMap<String, u64>,
    received: BTreeMap<String, u64>,
    deletes: BTreeMap<String, u64>,
    cleaned: BTreeMap<String, u64>,
}

impl Metrics {
    pub fn answered(&self, status: u16) {
        *self.counts().requests.entry(status).or_default() += 1;
    }

    /// Someone was given an image of `tenant`.
    pub fn pulled(&self, tenant: &str) {
        *self.counts().pulls.entry(tenant.into()).or_default() += 1;
    }

    pub fn sent(&self, tenant: &str, bytes: u64) {
        *self.counts().sent.entry(tenant.into()).or_default() += bytes;
    }

    /// An image of `tenant` was stored.
    pub fn pushed(&self, tenant: &str) {
        *self.counts().pushes.entry(tenant.into()).or_default() += 1;
    }

    pub fn received(&self, tenant: &str, bytes: u64) {
        *self.counts().received.entry(tenant.into()).or_default() += bytes;
    }

    /// An image of `tenant` was deleted.
    pub fn deleted(&self, tenant: &str) {
        *self.counts().deletes.entry(tenant.into()).or_default() += 1;
    }

    pub fn cleaned(&self, tenant: &str, bytes: u64) {
        *self.counts().cleaned.entry(tenant.into()).or_default() += bytes;
    }

    fn counts(&self) -> MutexGuard<'_, Counts> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `spans` is how many were sent and dropped, when tracing is on, and `used` the bytes of tenants.
    /// `free` is those of the disk.
    pub fn render(
        &self,
        spans: Option<(u64, u64)>,
        guard: Option<&Guard>,
        used: &[(String, u64)],
        free: Option<u64>,
    ) -> String {
        let mut text = Text::default();
        let counts = self.counts();
        let name = "goodshed_requests_total";
        text.head(name, "counter", "Requests, by the status answered.");
        for (status, count) in &counts.requests {
            text.sample(name, &format!("status=\"{status}\""), count);
        }
        let tenants = [
            ("pulls", "Images given out, by tenant.", &counts.pulls),
            (
                "sent_bytes",
                "Bytes of files and images sent, by tenant.",
                &counts.sent,
            ),
            ("pushes", "Images stored, by tenant.", &counts.pushes),
            (
                "received_bytes",
                "Bytes of files and images received, by tenant.",
                &counts.received,
            ),
            ("deletes", "Images deleted, by tenant.", &counts.deletes),
            (
                "cleaned_bytes",
                "Bytes of unused files deleted, by tenant.",
                &counts.cleaned,
            ),
        ];
        for (name, help, values) in tenants {
            let name = format!("goodshed_{name}_total");
            text.head(&name, "counter", help);
            for (tenant, value) in values {
                text.sample(&name, &format!("tenant=\"{tenant}\""), value);
            }
        }
        let name = "goodshed_used_bytes";
        let help = "Space that counts for the limit of a tenant, with unfinished uploads.";
        text.head(name, "gauge", help);
        for (tenant, bytes) in used {
            text.sample(name, &format!("tenant=\"{tenant}\""), bytes);
        }
        if let Some(free) = free {
            let name = "goodshed_free_bytes";
            text.head(name, "gauge", "Bytes that are free on the disk.");
            text.sample(name, "", free);
        }
        if let Some(guard) = guard {
            guard.metrics("goodshed", &mut text);
        }
        if let Some((exported, dropped)) = spans {
            let name = "goodshed_spans_total";
            let help =
                "Spans of sampled traces, by whether they reached the collector or were dropped.";
            text.head(name, "counter", help);
            text.sample(name, "result=\"exported\"", exported);
            text.sample(name, "result=\"dropped\"", dropped);
        }
        text.finish()
    }
}
