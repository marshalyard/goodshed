//! What goodshed reads in an image: its type, and what it refers to. The rest is stored as it came.

use http::HeaderValue;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::name::Digest;

/// Layers that may only be fetched from their maker, so that a registry does not have them.
const ELSEWHERE: [&str; 2] = [
    "application/vnd.oci.image.layer.nondistributable.v1.",
    "application/vnd.docker.image.rootfs.foreign.diff.",
];

#[derive(Debug, PartialEq)]
pub struct Image {
    pub media_type: String,
    /// What it cannot be used without: files, or the images of a list.
    pub needs: Vec<Digest>,
    /// The image that this one says something about, such as a signature. It may come later.
    pub subject: Option<Digest>,
    /// What this one is, for those who look for images about a subject.
    pub kind: Option<String>,
    pub annotations: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    schema_version: Option<u64>,
    media_type: Option<String>,
    artifact_type: Option<String>,
    config: Option<Descriptor>,
    layers: Option<Vec<Descriptor>>,
    blobs: Option<Vec<Descriptor>>,
    manifests: Option<Vec<Descriptor>>,
    subject: Option<Descriptor>,
    annotations: Option<Map<String, Value>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Descriptor {
    #[serde(default)]
    media_type: String,
    digest: String,
}

impl Image {
    /// Reads an image that was sent as `content_type`. Types that are not known are fine.
    pub fn parse(content_type: Option<&str>, content: &[u8]) -> Result<Self, String> {
        let document: Document = serde_json::from_slice(content)
            .map_err(|problem| format!("the image is not understood: {problem}"))?;
        if document.schema_version == Some(1) {
            return Err("Docker's first image format is not supported".into());
        }
        let sent = content_type.map(|text| text.split(';').next().unwrap_or("").trim());
        let media_type = match (sent, document.media_type) {
            (Some(sent), Some(said)) if sent != said => {
                return Err(format!("it was sent as {sent:?} and says it is {said:?}"));
            }
            (Some(one), _) => one.to_string(),
            (None, Some(one)) => one,
            (None, None) => return Err("it does not say its media type".into()),
        };
        // It is sent as a header later.
        if !media_type.contains('/') || HeaderValue::from_str(&media_type).is_err() {
            return Err(format!("{media_type:?} is not a media type"));
        }
        let digest = |one: &Descriptor| {
            let digest = one.digest.parse::<Digest>();
            digest.map_err(|problem| format!("{:?}: {problem}", one.digest))
        };
        let lists = [document.layers, document.blobs, document.manifests];
        let needs = lists
            .iter()
            .flatten()
            .flatten()
            .chain(&document.config)
            .filter(|one| {
                !ELSEWHERE
                    .iter()
                    .any(|kind| one.media_type.starts_with(kind))
            })
            .map(digest)
            .collect::<Result<_, _>>()?;
        let subject = document.subject.as_ref().map(digest).transpose()?;
        let kind = document.artifact_type.filter(|kind| !kind.is_empty());
        let config = document.config.map(|config| config.media_type);
        Ok(Self {
            media_type,
            needs,
            subject,
            kind: kind.or(config),
            annotations: document.annotations.unwrap_or_default(),
        })
    }

    /// How a list names this image.
    pub fn descriptor(&self, digest: &Digest, size: usize) -> Value {
        let mut all = json!({
            "mediaType": self.media_type,
            "digest": digest.to_string(),
            "size": size,
        });
        if let Some(kind) = &self.kind {
            all["artifactType"] = json!(kind);
        }
        if !self.annotations.is_empty() {
            all["annotations"] = json!(self.annotations);
        }
        all
    }
}
