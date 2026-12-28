//! Counts of what has happened, served in the Prometheus text format.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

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

    fn counts(&self) -> MutexGuard<'_, Counts> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `spans` is how many were sent and dropped, when tracing is on.
    pub fn render(&self, spans: Option<(u64, u64)>) -> String {
        let mut text = Text::default();
        let counts = self.counts();
        let name = "goodshed_requests_total";
        text.head(name, "counter", "Requests, by the status answered.");
        for (status, count) in &counts.requests {
            text.sample(name, &format!("status=\"{status}\""), count);
        }
        let name = "goodshed_pulls_total";
        text.head(name, "counter", "Images given out, by tenant.");
        for (tenant, count) in &counts.pulls {
            text.sample(name, &format!("tenant=\"{tenant}\""), count);
        }
        let name = "goodshed_sent_bytes_total";
        text.head(
            name,
            "counter",
            "Bytes of files and images sent, by tenant.",
        );
        for (tenant, bytes) in &counts.sent {
            text.sample(name, &format!("tenant=\"{tenant}\""), bytes);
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
