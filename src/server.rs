//! The HTTP API of the [standard](https://github.com/opencontainers/distribution-spec/blob/main/spec.md).

use std::future::Future;
use std::io;
use std::sync::Arc;

use base64::prelude::{Engine, BASE64_STANDARD};
use bytes::Bytes;
use http::header::{
    ACCEPT_RANGES, ALLOW, AUTHORIZATION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, IF_RANGE,
    LINK, RANGE, WWW_AUTHENTICATE, X_CONTENT_TYPE_OPTIONS,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{Either, Full};
use hyper::body::Incoming;
use serde_json::json;
use telegraph::server::{answer, operate, same_token, serve, with};
use telegraph::trace::{Context, Kind as SpanKind, Tracer};
use tokio::net::TcpListener;

use crate::config::Config;
use crate::metrics::Metrics;
use crate::name::{Digest, Reference, Repository};
use crate::send::Sending;
use crate::store::{Found, Store};

/// Further connections wait to be accepted.
const MAX_CONNECTIONS: usize = 128;
const API: &str = "/v2/";
/// The most tags in one answer. The rest is behind its `Link`.
const PAGE: usize = 1000;
const DIGEST: HeaderName = HeaderName::from_static("docker-content-digest");
/// Older versions of Docker look for it.
const VERSION: HeaderName = HeaderName::from_static("docker-distribution-api-version");

pub struct Server {
    listener: TcpListener,
    shared: Arc<Shared>,
}

struct Shared {
    store: Store,
    password: Option<String>,
    metrics: Metrics,
    tracer: Tracer,
}

/// A whole answer, or a file on its way.
type Answer = Response<Either<Full<Bytes>, Sending>>;

/// What an address names.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    /// Asked for to see whether this is a registry, and whether the password is right.
    Api,
    File(Repository, Digest),
    Image(Repository, Reference),
    Tags(Repository),
}

/// Why something is refused, in the words of the standard.
struct Refusal(StatusCode, &'static str, String);

impl Server {
    pub async fn bind(config: &Config, store: Store, tracer: Tracer) -> io::Result<Self> {
        let listener = TcpListener::bind(config.listen).await?;
        let shared = Arc::new(Shared {
            store,
            password: config.password.clone(),
            metrics: Metrics::default(),
            tracer,
        });
        Ok(Self { listener, shared })
    }

    pub fn local_addr(&self) -> io::Result<std::net::SocketAddr> {
        self.listener.local_addr()
    }

    /// Accepts connections until `stop` completes, then returns once the requests already in progress
    /// have been answered.
    pub async fn run_until(self, stop: impl Future<Output = ()>) {
        let shared = self.shared;
        serve(self.listener, MAX_CONNECTIONS, stop, move |request| {
            let shared = shared.clone();
            async move { respond(&shared, request).await }
        })
        .await;
    }
}

async fn respond(shared: &Arc<Shared>, request: Request<Incoming>) -> Answer {
    let metrics = || shared.metrics.render(shared.tracer.counts());
    if let Some(answer) = operate(&request, || Ok(()), metrics) {
        return answer.map(Either::Left);
    }
    let parent = request.headers().get("traceparent");
    let parent = parent.and_then(|v| Context::parse(v.to_str().ok()?));
    let span = shared
        .tracer
        .start_span("request", SpanKind::Server, parent);
    let work = {
        let shared = shared.clone();
        let (head, _) = request.into_parts();
        // The database and the files are read here.
        tokio::task::spawn_blocking(move || handle(&shared, &head))
    };
    let answer = work.await.unwrap_or_else(|problem| {
        Err(failed(&problem.to_string())) // It panicked.
    });
    let mut answer = answer.unwrap_or_else(|refusal| refusal.answer());
    let registry = HeaderValue::from_static("registry/2.0");
    answer.headers_mut().insert(VERSION, registry);
    let status = answer.status();
    shared.metrics.answered(status.as_u16());
    if let Some(mut span) = span {
        span.number("http.response.status_code", status.as_u16().into());
        span.end(
            status
                .is_server_error()
                .then(|| format!("answered {status}")),
        );
    }
    answer
}

fn handle(shared: &Arc<Shared>, head: &http::request::Parts) -> Result<Answer, Refusal> {
    // Before anything else, so that a stranger learns nothing of what there is.
    if let Some(password) = &shared.password {
        if !knows(&head.headers, password) {
            let text = "the password is missing or wrong".into();
            return Err(Refusal(StatusCode::UNAUTHORIZED, "UNAUTHORIZED", text));
        }
    }
    let target = target(head.uri.path())?;
    if !matches!(head.method, Method::GET | Method::HEAD) {
        let text = "goodshed can only be read so far".into();
        return Err(Refusal(StatusCode::METHOD_NOT_ALLOWED, "UNSUPPORTED", text));
    }
    let store = &shared.store;
    let broken = |problem: String| failed(&problem);
    match target {
        Target::Api => Ok(json_answer(&json!({}))),
        Target::Tags(repository) => {
            let page = Page::parse(head.uri.query())?;
            // One more, to see whether there are more.
            let tags = store.tags(&repository, page.count + 1, page.last);
            let Some(mut tags) = tags.map_err(broken)? else {
                return Err(unknown("NAME_UNKNOWN", "repository"));
            };
            let more = tags.len() > page.count && page.count > 0;
            tags.truncate(page.count);
            // As the client writes it, with the tenant `default` or without.
            let path = head.uri.path();
            let name = path.trim_start_matches(API).trim_end_matches("/tags/list");
            let mut answer = json_answer(&json!({ "name": name, "tags": tags }));
            if let (true, Some(last)) = (more, tags.last()) {
                let link = format!("<{path}?n={}&last={last}>; rel=\"next\"", page.count);
                let link = HeaderValue::from_str(&link).expect("checked parts of an address");
                answer.headers_mut().insert(LINK, link);
            }
            Ok(answer)
        }
        Target::File(repository, digest) => {
            let found = store.file(&repository, &digest).map_err(broken)?;
            let found = found.ok_or_else(|| unknown("BLOB_UNKNOWN", "file"))?;
            send(shared, head, &repository, found, "application/octet-stream")
        }
        Target::Image(repository, reference) => {
            let found = store.image(&repository, &reference).map_err(broken)?;
            let found = found.ok_or_else(|| unknown("MANIFEST_UNKNOWN", "image"));
            let (found, media_type) = found?;
            if head.method == Method::GET {
                shared.metrics.pulled(repository.tenant());
            }
            send(shared, head, &repository, found, &media_type)
        }
    }
}

/// Sends a file, or the part that is asked for.
fn send(
    shared: &Arc<Shared>,
    head: &http::request::Parts,
    repository: &Repository,
    found: Found,
    media_type: &str,
) -> Result<Answer, Refusal> {
    let size = found.size;
    let mut headers = HeaderMap::new();
    let value =
        |text: &str| HeaderValue::from_str(text).map_err(|problem| failed(&problem.to_string()));
    headers.insert(CONTENT_TYPE, value(media_type)?);
    headers.insert(DIGEST, value(&found.digest.to_string())?);
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    // A browser must not guess that this is a page.
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    let (status, start, length) = match range(&head.headers, size) {
        Part::Whole => (StatusCode::OK, 0, size),
        Part::Some(first, last) => {
            headers.insert(
                CONTENT_RANGE,
                value(&format!("bytes {first}-{last}/{size}"))?,
            );
            (StatusCode::PARTIAL_CONTENT, first, last - first + 1)
        }
        Part::Outside => {
            headers.insert(CONTENT_RANGE, value(&format!("bytes */{size}"))?);
            (StatusCode::RANGE_NOT_SATISFIABLE, 0, 0)
        }
    };
    headers.insert(CONTENT_LENGTH, length.into());
    let (counted, tenant) = (shared.clone(), repository.tenant().to_string());
    let sent = move |bytes| counted.metrics.sent(&tenant, bytes);
    let sending = Sending::new(found.file, start, length, sent);
    let sending = sending.map_err(|problem| failed(&problem.to_string()))?;
    // Nothing is read for `HEAD`, as hyper leaves the body out.
    let mut answer = Response::new(Either::Right(sending));
    *answer.status_mut() = status;
    *answer.headers_mut() = headers;
    Ok(answer)
}

#[derive(Debug, PartialEq, Eq)]
enum Part {
    Whole,
    /// The first and the last byte.
    Some(u64, u64),
    Outside,
}

/// The part of a file that is asked for. Anything but one range is not understood, and then the whole is
/// sent, as HTTP allows.
fn range(headers: &HeaderMap, size: u64) -> Part {
    // Only if it is still the same file, which clients name in a way that is not used here.
    if headers.contains_key(IF_RANGE) {
        return Part::Whole;
    }
    let range = headers.get(RANGE).and_then(|range| range.to_str().ok());
    let range = range.and_then(|range| range.strip_prefix("bytes="));
    let Some((first, last)) = range.and_then(|range| range.split_once('-')) else {
        return Part::Whole;
    };
    let end = size.saturating_sub(1);
    let (first, last) = match (first.parse::<u64>(), last.parse::<u64>()) {
        (Ok(first), Ok(last)) if first <= last => (first, last.min(end)),
        (Ok(first), Err(_)) if last.is_empty() => (first, end),
        // The last so many bytes.
        (Err(_), Ok(0)) if first.is_empty() => return Part::Outside,
        (Err(_), Ok(count)) if first.is_empty() => (size.saturating_sub(count), end),
        _ => return Part::Whole,
    };
    if first < size {
        Part::Some(first, last)
    } else {
        Part::Outside
    }
}

fn target(path: &str) -> Result<Target, Refusal> {
    let nothing = || {
        let text = "there is nothing at this address".into();
        Refusal(StatusCode::NOT_FOUND, "UNSUPPORTED", text)
    };
    let wrong = |code| move |text: &str| Refusal(StatusCode::BAD_REQUEST, code, text.into());
    let rest = match path {
        "/v2" => "",
        _ => path.strip_prefix(API).ok_or_else(nothing)?,
    };
    if rest.is_empty() {
        return Ok(Target::Api);
    }
    // From the end, as a repository can be called `tags` too.
    let mut parts = rest.rsplitn(3, '/');
    let (Some(last), Some(kind), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(nothing());
    };
    if !matches!((kind, last), ("blobs" | "manifests", _) | ("tags", "list")) {
        return Err(nothing());
    }
    let repository: Repository = name.parse().map_err(wrong("NAME_INVALID"))?;
    // Some clients write the `:` of a digest like this.
    let last = last.replace("%3A", ":").replace("%3a", ":");
    Ok(match kind {
        "blobs" => Target::File(repository, last.parse().map_err(wrong("DIGEST_INVALID"))?),
        "manifests" => Target::Image(repository, last.parse().map_err(wrong("MANIFEST_INVALID"))?),
        _ => Target::Tags(repository),
    })
}

/// Which tags are asked for, as `?n=10&last=v2`.
struct Page<'a> {
    count: usize,
    last: &'a str,
}

impl<'a> Page<'a> {
    fn parse(query: Option<&'a str>) -> Result<Self, Refusal> {
        let mut page = Self {
            count: PAGE,
            last: "",
        };
        for part in query.unwrap_or("").split('&') {
            match part.split_once('=') {
                Some(("n", count)) => {
                    let count: usize = count.parse().map_err(|_| {
                        let text = "`n` is not a number".into();
                        Refusal(StatusCode::BAD_REQUEST, "UNSUPPORTED", text)
                    })?;
                    page.count = count.min(PAGE);
                }
                Some(("last", last)) => page.last = last,
                _ => {}
            }
        }
        Ok(page)
    }
}

/// Whether a caller has the password. The name that comes with it does not matter.
fn knows(headers: &HeaderMap, password: &str) -> bool {
    let given = headers.get(AUTHORIZATION).and_then(|value| {
        let (scheme, value) = value.to_str().ok()?.split_once(' ')?;
        let value = scheme.eq_ignore_ascii_case("basic").then_some(value)?;
        let both = BASE64_STANDARD.decode(value.trim()).ok()?;
        let colon = both.iter().position(|byte| *byte == b':')?;
        Some(both[colon + 1..].to_vec())
    });
    given.is_some_and(|given| same_token(&given, password))
}

fn unknown(code: &'static str, what: &str) -> Refusal {
    Refusal(
        StatusCode::NOT_FOUND,
        code,
        format!("there is no such {what}"),
    )
}

/// The reason is for the log, not for the caller.
fn failed(problem: &str) -> Refusal {
    eprintln!("error: {problem}");
    Refusal(
        StatusCode::INTERNAL_SERVER_ERROR,
        "UNKNOWN",
        "it failed".into(),
    )
}

impl Refusal {
    fn answer(self) -> Answer {
        let Self(status, code, message) = self;
        let mut answer = json_answer(&json!({ "errors": [{ "code": code, "message": message }] }));
        *answer.status_mut() = status;
        let headers = answer.headers_mut();
        if status == StatusCode::UNAUTHORIZED {
            let how = HeaderValue::from_static("Basic realm=\"goodshed\"");
            headers.insert(WWW_AUTHENTICATE, how);
        }
        if status == StatusCode::METHOD_NOT_ALLOWED {
            headers.insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
        }
        answer
    }
}

fn json_answer(value: &serde_json::Value) -> Answer {
    let answer = answer(StatusCode::OK, &value.to_string());
    with(answer, CONTENT_TYPE, "application/json").map(Either::Left)
}
