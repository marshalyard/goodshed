//! The HTTP API of the [standard](https://github.com/opencontainers/distribution-spec/blob/main/spec.md).

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{
    ACCEPT_RANGES, ALLOW, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, EXPECT, IF_RANGE, LINK,
    LOCATION, RANGE, RETRY_AFTER, WWW_AUTHENTICATE, X_CONTENT_TYPE_OPTIONS,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Either, Full};
use hyper::body::{Body, Incoming};
use serde_json::json;
use telegraph::server::{answer, operate, serve};
use telegraph::trace::{Context, Kind as SpanKind, Tracer};
use telegraph::{error, info};
use tokio::net::TcpListener;
use tokio::runtime::Handle;
use tokio::time::{sleep, timeout};

use crate::access::{Access, Caller, No, DELETE, PULL, PUSH};
use crate::clean::{Cleaned, Deleted};
use crate::config::Config;
use crate::image::Image;
use crate::metrics::Metrics;
use crate::name::{Algorithm, Digest, Reference, Repository, Tag};
use crate::send::Sending;
use crate::space::{free, NoSpace, Turn};
use crate::store::{Found, Store};
use crate::upload::{Trouble, Upload};

/// Between two looks at whether a deleted tenant can be removed.
const LOOK_EVERY: Duration = Duration::from_millis(500);
/// Further connections wait to be accepted.
const MAX_CONNECTIONS: usize = 128;
const API: &str = "/v2/";
/// The most tags in one answer. The rest is behind its `Link`.
const PAGE: usize = 1000;
/// The most bytes of an image, and about the most of a list of them.
const MAX_IMAGE: usize = 4 * 1024 * 1024;
/// How long a client may send nothing in the middle of a request.
const SILENCE: Duration = Duration::from_secs(30);
/// How long the rest of a refused request is still taken, and thrown away. A connection that is closed
/// while the client sends is reset, and then the client may never see why.
const LINGER: Duration = Duration::from_secs(5);
const LIST: &str = "application/vnd.oci.image.index.v1+json";
const DIGEST: HeaderName = HeaderName::from_static("docker-content-digest");
/// Older versions of Docker look for it.
const VERSION: HeaderName = HeaderName::from_static("docker-distribution-api-version");
const OCI_FILTERS: HeaderName = HeaderName::from_static("oci-filters-applied");
const OCI_SUBJECT: HeaderName = HeaderName::from_static("oci-subject");
const OCI_TAG: HeaderName = HeaderName::from_static("oci-tag");

pub struct Server {
    listener: TcpListener,
    keep_unused: Duration,
    shared: Arc<Shared>,
}

struct Shared {
    store: Store,
    access: Access,
    metrics: Metrics,
    tracer: Tracer,
}

/// A whole answer, or a file on its way.
type Answer = Response<Either<Full<Bytes>, Sending>>;

/// What an address names.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    /// Asked for to see whether this is a registry, and whether the caller is known.
    Api,
    File(Digest),
    Image(Reference),
    Tags,
    /// Where uploads begin.
    Uploads,
    Upload(String),
    /// The images about this one.
    Referrers(Digest),
}

impl Target {
    fn methods(&self) -> &'static str {
        match self {
            Self::Api | Self::Tags | Self::Referrers(_) => "GET, HEAD",
            Self::File(_) => "GET, HEAD, DELETE",
            Self::Image(_) => "GET, HEAD, PUT, DELETE",
            Self::Uploads => "POST",
            Self::Upload(_) => "GET, PATCH, PUT, DELETE",
        }
    }

    /// What a caller needs to be allowed.
    fn action(&self, method: &Method) -> &'static str {
        match (self, method) {
            (Self::Uploads | Self::Upload(_), _) | (_, &Method::PUT) => PUSH,
            (_, &Method::DELETE) => DELETE,
            _ => PULL,
        }
    }
}

/// A request, without its body.
struct Asked<'a> {
    shared: &'a Arc<Shared>,
    head: &'a http::request::Parts,
    caller: Caller,
    repository: Repository,
    /// The start of the repository's addresses, as the client writes it: with the tenant `default` or
    /// without.
    base: String,
    /// What follows the `?`.
    query: Vec<(String, String)>,
}

/// Why something is refused, in the words of the standard.
struct Refusal {
    status: StatusCode,
    code: &'static str,
    text: String,
    headers: Vec<(HeaderName, String)>,
}

/// The body of a request, for a thread that may wait.
struct Arriving {
    /// Until its end, or until it broke off.
    body: Option<Incoming>,
    /// The client sends nothing before it is asked to, which reading does.
    waits: bool,
    runtime: Handle,
}

impl Drop for Arriving {
    fn drop(&mut self) {
        let Some(mut body) = self.body.take().filter(|body| !body.is_end_stream()) else {
            return;
        };
        if !self.waits {
            self.runtime.spawn(timeout(LINGER, async move {
                while let Some(Ok(_)) = body.frame().await {}
            }));
        }
    }
}

impl Arriving {
    /// The next bytes, or `None` at the end.
    fn next(&mut self) -> Result<Option<Bytes>, Refusal> {
        self.waits = false;
        loop {
            let Some(body) = &mut self.body else {
                return Ok(None);
            };
            let frame = async { timeout(SILENCE, body.frame()).await };
            let problem = match self.runtime.block_on(frame) {
                Ok(None) => {
                    self.body = None;
                    return Ok(None);
                }
                Ok(Some(Ok(frame))) => match frame.into_data() {
                    Ok(bytes) => return Ok(Some(bytes)),
                    Err(_) => continue,
                },
                Ok(Some(Err(_))) => (StatusCode::BAD_REQUEST, "the request broke off"),
                Err(_) => (StatusCode::REQUEST_TIMEOUT, "nothing arrived for too long"),
            };
            self.body = None;
            return Err(refuse(problem.0, "BLOB_UPLOAD_INVALID", problem.1));
        }
    }
}

impl Server {
    pub async fn bind(
        config: &Config,
        access: Access,
        store: Store,
        tracer: Tracer,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(config.listen).await?;
        let shared = Arc::new(Shared {
            store,
            access,
            metrics: Metrics::default(),
            tracer,
        });
        Ok(Self {
            listener,
            keep_unused: config.keep_unused,
            shared,
        })
    }

    pub fn local_addr(&self) -> io::Result<std::net::SocketAddr> {
        self.listener.local_addr()
    }

    /// Accepts connections until `stop` completes, then returns once the requests already in progress
    /// have been answered.
    pub async fn run_until(self, stop: impl Future<Output = ()>) {
        let shared = self.shared.clone();
        let serve = serve(self.listener, MAX_CONNECTIONS, stop, move |request| {
            let shared = shared.clone();
            async move { respond(&shared, request).await }
        });
        tokio::select! {
            () = serve => {}
            () = keep_clean(self.shared.clone(), self.keep_unused) => {}
            () = remove_deleted(self.shared) => {}
        }
    }
}

/// Removes what deleted tenants had. Never returns.
async fn remove_deleted(shared: Arc<Shared>) {
    let deletions = shared.store.deletions.clone();
    loop {
        let shared = shared.clone();
        let work = tokio::task::spawn_blocking(move || {
            let deletions = &shared.store.deletions;
            for tenant in deletions.wanted() {
                match shared.store.remove_tenant(&tenant) {
                    Ok(true) => {
                        info!("removed what the deleted tenant {tenant} had");
                        deletions.done(&tenant);
                    }
                    Ok(false) => {}
                    Err(problem) => {
                        error!("cannot remove tenant {tenant}: {problem}");
                        deletions.failed(&tenant, &problem);
                    }
                }
            }
        });
        // If it panicked, that is in the log, and it tries again.
        let _ = work.await;
        // Also without being asked, as a request that still runs holds it up.
        tokio::select! {
            () = deletions.asked() => {}
            () = sleep(LOOK_EVERY) => {}
        }
    }
}

/// Cleans up every hour, or more often if things are kept for less than a day. Never returns.
async fn keep_clean(shared: Arc<Shared>, keep: Duration) {
    let every = (keep / 24).clamp(Duration::from_secs(1), Duration::from_secs(60 * 60));
    loop {
        let shared = shared.clone();
        let work = tokio::task::spawn_blocking(move || {
            let tenants = shared.store.all_tenants().unwrap_or_else(|problem| {
                error!("cannot clean up: {problem}");
                Vec::new()
            });
            for tenant in tenants {
                let Some(_inside) = shared.store.enter(&tenant) else {
                    continue;
                };
                match shared.store.clean(&tenant, keep) {
                    Ok(cleaned) if cleaned == Cleaned::default() => {}
                    Ok(cleaned) => {
                        let Cleaned {
                            files,
                            bytes,
                            uploads,
                        } = cleaned;
                        shared.metrics.cleaned(&tenant, bytes);
                        info!(
                            "cleaned up {tenant}: {files} unused files with {bytes} bytes, and \
                             {uploads} unfinished uploads"
                        );
                    }
                    Err(problem) => error!("cannot clean up {tenant}: {problem}"),
                }
            }
        });
        // If it panicked, that is in the log, and it tries again.
        let _ = work.await;
        sleep(every).await;
    }
}

async fn respond(shared: &Arc<Shared>, request: Request<Incoming>) -> Answer {
    let metrics = || {
        let guard = shared.access.guard();
        let used = shared.store.used();
        let free = free(shared.store.tenants()).ok();
        shared
            .metrics
            .render(shared.tracer.counts(), guard, &used, free)
    };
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
        let (mut head, body) = request.into_parts();
        let body = Arriving {
            body: Some(body),
            waits: head.headers.contains_key(EXPECT),
            runtime: Handle::current(),
        };
        // The database and the files are used here.
        tokio::task::spawn_blocking(move || handle(&shared, &mut head, body))
    };
    let answer = work.await.unwrap_or_else(|problem| {
        Err(failed(problem.to_string())) // It panicked.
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

fn handle(
    shared: &Arc<Shared>,
    head: &mut http::request::Parts,
    body: Arriving,
) -> Result<Answer, Refusal> {
    // Before anything else, so that a stranger learns nothing of what there is.
    let caller = shared.access.caller(&mut head.headers).map_err(refused)?;
    let head = &*head;
    let (name, target) = target(head.uri.path())?;
    let methods = target.methods();
    if !methods.split(", ").any(|one| head.method == one) {
        let text = format!("only {methods} can be used here");
        return Err(refuse(StatusCode::METHOD_NOT_ALLOWED, "UNSUPPORTED", &text)
            .with(ALLOW, methods.into()));
    }
    if target == Target::Api {
        return Ok(json_answer(&json!({})));
    }
    let repository = name.parse();
    let repository =
        repository.map_err(|text| refuse(StatusCode::BAD_REQUEST, "NAME_INVALID", text))?;
    // Before looking, so that a refusal does not say what there is.
    let action = target.action(&head.method);
    let allowed = shared.access.allow(&caller, action, &repository);
    allowed.map_err(refused)?;
    // Held until the request has been dealt with. After the permission, so that a stranger learns
    // nothing of what was here.
    let Some(_inside) = shared.store.enter(repository.tenant()) else {
        return Err(unknown("NAME_UNKNOWN", "tenant"));
    };
    let asked = Asked {
        shared,
        head,
        caller,
        repository,
        base: format!("{API}{name}"),
        query: query(head.uri.query().unwrap_or("")),
    };
    match (target, &head.method) {
        (Target::Api, _) => unreachable!("answered above"),
        (Target::Tags, _) => asked.tags(),
        (Target::Referrers(subject), _) => asked.referrers(&subject),
        (Target::File(digest), &Method::DELETE) => asked.delete_file(&digest),
        (Target::File(digest), _) => asked.file(&digest),
        (Target::Image(reference), &Method::PUT) => asked.push_image(&reference, body),
        (Target::Image(reference), &Method::DELETE) => asked.delete_image(&reference),
        (Target::Image(reference), _) => asked.image(&reference),
        (Target::Uploads, _) => asked.begin(body),
        (Target::Upload(id), &Method::GET) => asked.progress(&id),
        (Target::Upload(id), &Method::DELETE) => asked.cancel(&id),
        (Target::Upload(id), &Method::PATCH) => asked.go_on(&id, body),
        (Target::Upload(id), _) => asked.finish(&id, body),
    }
}

impl Asked<'_> {
    /// What the query says about `name`.
    fn says(&self, name: &str) -> Option<&str> {
        let mut query = self.query.iter();
        query.find_map(|(key, value)| (key == name).then_some(value.as_str()))
    }

    fn header(&self, name: &HeaderName) -> Option<&str> {
        self.head.headers.get(name)?.to_str().ok()
    }

    fn tags(&self) -> Result<Answer, Refusal> {
        let count = self.says("n").map(str::parse::<usize>).transpose();
        let count = count.map_err(|_| {
            refuse(
                StatusCode::BAD_REQUEST,
                "UNSUPPORTED",
                "`n` is not a number",
            )
        })?;
        let count = count.unwrap_or(PAGE).min(PAGE);
        let last = self.says("last").unwrap_or("");
        // One more, to see whether there are more.
        let tags = self.shared.store.tags(&self.repository, count + 1, last);
        let Some(mut tags) = tags.map_err(failed)? else {
            return Err(unknown("NAME_UNKNOWN", "repository"));
        };
        let more = tags.len() > count && count > 0;
        tags.truncate(count);
        let base = &self.base;
        let name = base.trim_start_matches(API);
        let answer = json_answer(&json!({ "name": name, "tags": tags }));
        Ok(match tags.last() {
            Some(last) if more => {
                let next = format!("<{base}/tags/list?n={count}&last={last}>; rel=\"next\"");
                with(answer, &LINK, &next)
            }
            _ => answer,
        })
    }

    fn referrers(&self, subject: &Digest) -> Result<Answer, Refusal> {
        let kind = self.says("artifactType");
        let last = self.says("last").unwrap_or("");
        let store = &self.shared.store;
        let found = store.referrers(&self.repository, subject, kind, last, MAX_IMAGE);
        let (found, more) = found.map_err(failed)?;
        // They are stored as JSON.
        let all = found.join(",");
        let all = format!("{{\"schemaVersion\":2,\"mediaType\":\"{LIST}\",\"manifests\":[{all}]}}");
        let mut answer = with(
            answer(StatusCode::OK, &all).map(Either::Left),
            &CONTENT_TYPE,
            LIST,
        );
        if let Some(last) = more {
            let base = &self.base;
            let kind = kind.map(|kind| format!("&artifactType={}", encode(kind)));
            let kind = kind.unwrap_or_default();
            let next = format!("<{base}/referrers/{subject}?last={last}{kind}>; rel=\"next\"");
            answer = with(answer, &LINK, &next);
        }
        if kind.is_some() {
            answer = with(answer, &OCI_FILTERS, "artifactType");
        }
        Ok(answer)
    }

    fn file(&self, digest: &Digest) -> Result<Answer, Refusal> {
        let store = &self.shared.store;
        // Before a push, clients ask which files they can leave out.
        let found = if self.head.method == Method::HEAD {
            store.ask(&self.repository, digest)
        } else {
            store.file(&self.repository, digest)
        };
        let found = found.map_err(failed)?;
        let found = found.ok_or_else(|| unknown("BLOB_UNKNOWN", "file"))?;
        self.send(found, "application/octet-stream")
    }

    fn image(&self, reference: &Reference) -> Result<Answer, Refusal> {
        let found = self.shared.store.image(&self.repository, reference);
        let found = found.map_err(failed)?;
        let (found, media_type) = found.ok_or_else(|| unknown("MANIFEST_UNKNOWN", "image"))?;
        if self.head.method == Method::GET {
            self.shared.metrics.pulled(self.repository.tenant());
        }
        self.send(found, &media_type)
    }

    /// Begins an upload. If the client says the digest, the whole file is in this request, or in another
    /// repository.
    fn begin(&self, mut body: Arriving) -> Result<Answer, Refusal> {
        let store = &self.shared.store;
        if let (Some(file), Some(from)) = (self.says("mount"), self.says("from")) {
            // Whatever is wrong with these, the client can upload the file.
            if let (Ok(file), Ok(from)) = (file.parse(), from.parse()) {
                if self.may_take(&from)
                    && store
                        .mount(&self.repository, &from, &file)
                        .map_err(failed)?
                {
                    return Ok(self.stored("blobs", &file));
                }
            }
        }
        let invalid = |text| refuse(StatusCode::BAD_REQUEST, "DIGEST_INVALID", text);
        let digest = self.says("digest").map(str::parse::<Digest>).transpose();
        let digest = digest.map_err(invalid)?;
        let algorithm = self.says("digest-algorithm").map(str::parse).transpose();
        let algorithm = algorithm.map_err(invalid)?.unwrap_or(Algorithm::Sha256);
        let algorithm = digest.as_ref().map_or(algorithm, Digest::algorithm);
        let _turn = match digest {
            Some(_) => Some(self.turn()?),
            None => None,
        };
        let begun = store.begin(&self.repository, algorithm);
        let (id, mut upload) = begun.map_err(|trouble| self.trouble(trouble))?;
        let Some(digest) = digest else {
            return Ok(self.state(StatusCode::ACCEPTED, &id, 0));
        };
        if let Err(refusal) = self.receive(&id, &mut upload, &mut body) {
            // The client does not know what it is called, and cannot go on.
            upload
                .discard()
                .map_err(|problem| failed(problem.to_string()))?;
            return Err(refusal);
        }
        self.keep(upload, &digest)
    }

    /// Whether the caller may read the files of another repository. Tenants never share any.
    fn may_take(&self, from: &Repository) -> bool {
        let access = &self.shared.access;
        from.tenant() == self.repository.tenant() && access.allow(&self.caller, PULL, from).is_ok()
    }

    fn progress(&self, id: &str) -> Result<Answer, Refusal> {
        let size = self.shared.store.progress(&self.repository, id);
        let size = size.map_err(failed)?;
        let size = size.ok_or_else(|| unknown("BLOB_UPLOAD_UNKNOWN", "upload"))?;
        Ok(self.state(StatusCode::NO_CONTENT, id, size))
    }

    fn cancel(&self, id: &str) -> Result<Answer, Refusal> {
        let discarded = self.resume(id)?.discard();
        discarded.map_err(|problem| failed(problem.to_string()))?;
        Ok(empty(StatusCode::NO_CONTENT))
    }

    fn go_on(&self, id: &str, mut body: Arriving) -> Result<Answer, Refusal> {
        let _turn = self.turn()?;
        let mut upload = self.resume(id)?;
        self.receive(id, &mut upload, &mut body)?;
        Ok(self.state(StatusCode::ACCEPTED, id, upload.size()))
    }

    fn finish(&self, id: &str, mut body: Arriving) -> Result<Answer, Refusal> {
        let digest = self.says("digest").unwrap_or("").parse();
        let digest =
            digest.map_err(|text| refuse(StatusCode::BAD_REQUEST, "DIGEST_INVALID", text))?;
        let _turn = self.turn()?;
        let mut upload = self.resume(id)?;
        self.receive(id, &mut upload, &mut body)?;
        self.keep(upload, &digest)
    }

    fn resume(&self, id: &str) -> Result<Upload, Refusal> {
        let upload = self.shared.store.resume(&self.repository, id);
        upload.map_err(|trouble| self.trouble(trouble))
    }

    /// Lets this request send something, if not too many of the tenant do.
    fn turn(&self) -> Result<Turn, Refusal> {
        let space = self.shared.store.space(self.repository.tenant());
        let space = space.map_err(failed)?;
        space.turn().ok_or_else(|| {
            let most = space.limits().uploads;
            let text = format!("only {most} uploads of a tenant can run at once; try again");
            refuse(StatusCode::TOO_MANY_REQUESTS, "TOOMANYREQUESTS", &text)
                .with(RETRY_AFTER, "1".into())
        })
    }

    fn trouble(&self, trouble: Trouble) -> Refusal {
        match trouble {
            Trouble::Unknown => unknown("BLOB_UPLOAD_UNKNOWN", "upload"),
            Trouble::Busy => {
                let text = "another request still adds to this upload";
                refuse(StatusCode::CONFLICT, "BLOB_UPLOAD_INVALID", text)
            }
            Trouble::TooLarge(most) => {
                let text = format!("a file has at most {most} bytes");
                refuse(StatusCode::PAYLOAD_TOO_LARGE, "SIZE_INVALID", &text)
            }
            Trouble::NoSpace(NoSpace { left, limit }) => {
                let tenant = self.repository.tenant();
                let text = format!(
                    "the tenant {tenant} may use {limit} bytes and has {left} left; what is deleted \
                     makes space later, once nothing has used it for a while"
                );
                refuse(StatusCode::FORBIDDEN, "DENIED", &text)
            }
            Trouble::DiskFull(problem) => {
                error!("a push was refused, as the disk is full: {problem}");
                let text = "goodshed has no space left; try again later";
                refuse(StatusCode::SERVICE_UNAVAILABLE, "UNAVAILABLE", text)
            }
            Trouble::Failed(problem) => failed(problem),
        }
    }

    /// For an upload that got into trouble. One that is too large is over, and gives its space back.
    fn stop(&self, upload: &mut Upload, trouble: Trouble) -> Refusal {
        if matches!(trouble, Trouble::TooLarge(_) | Trouble::NoSpace(_)) {
            if let Err(problem) = upload.discard() {
                error!("cannot discard an upload: {problem}");
            }
        }
        self.trouble(trouble)
    }

    /// Adds what the client sends to an upload.
    fn receive(&self, id: &str, upload: &mut Upload, body: &mut Arriving) -> Result<(), Refusal> {
        if let Some(range) = self.head.headers.get(CONTENT_RANGE) {
            let wrong = |text| refuse(StatusCode::BAD_REQUEST, "SIZE_INVALID", text);
            let range = range.to_str().ok().and_then(|range| {
                let (first, last) = range.split_once('-')?;
                let (first, last) = (first.parse::<u64>().ok()?, last.parse::<u64>().ok()?);
                Some((first, last.checked_sub(first)?.checked_add(1)?))
            });
            let (first, length) =
                range.ok_or_else(|| wrong("Content-Range is not like 0-99 here"))?;
            if first != upload.size() {
                let text = format!("the upload goes on at byte {}", upload.size());
                let status = StatusCode::RANGE_NOT_SATISFIABLE;
                let refusal = refuse(status, "BLOB_UPLOAD_INVALID", &text);
                let there = self.place(id, upload.size());
                return Err(there
                    .into_iter()
                    .fold(refusal, |refusal, (name, value)| refusal.with(name, value)));
            }
            let sent = self.header(&CONTENT_LENGTH);
            if sent.is_some_and(|sent| sent.parse() != Ok(length)) {
                return Err(wrong("Content-Range and Content-Length do not agree"));
            }
        }
        // Before anything is sent for nothing.
        let sent = self.header(&CONTENT_LENGTH);
        let sent = sent.and_then(|sent| sent.parse().ok()).unwrap_or(0);
        if let Err(trouble) = upload.fits(sent) {
            return Err(self.stop(upload, trouble));
        }
        let before = upload.size();
        let result = loop {
            match body.next() {
                Ok(Some(bytes)) => {
                    if let Err(trouble) = upload.add(&bytes) {
                        break Err(self.stop(upload, trouble));
                    }
                }
                Ok(None) => break Ok(()),
                Err(refusal) => break Err(refusal),
            }
        };
        let received = upload.size() - before;
        let metrics = &self.shared.metrics;
        metrics.received(self.repository.tenant(), received);
        result
    }

    fn keep(&self, upload: Upload, digest: &Digest) -> Result<Answer, Refusal> {
        let kept = self.shared.store.finish(&self.repository, upload, digest);
        if kept.map_err(|trouble| self.trouble(trouble))? {
            return Ok(self.stored("blobs", digest));
        }
        let text = "what arrived has another digest";
        Err(refuse(StatusCode::BAD_REQUEST, "DIGEST_INVALID", text))
    }

    fn push_image(&self, reference: &Reference, mut body: Arriving) -> Result<Answer, Refusal> {
        let _turn = self.turn()?;
        let mut content = Vec::new();
        while let Some(bytes) = body.next()? {
            if content.len() + bytes.len() > MAX_IMAGE {
                let text = format!("an image has at most {MAX_IMAGE} bytes, without its files");
                return Err(refuse(StatusCode::PAYLOAD_TOO_LARGE, "SIZE_INVALID", &text));
            }
            content.extend_from_slice(&bytes);
        }
        let tenant = self.repository.tenant();
        self.shared.metrics.received(tenant, content.len() as u64);
        let invalid = |text: &str| refuse(StatusCode::BAD_REQUEST, "MANIFEST_INVALID", text);
        let more = self.query.iter().filter(|(name, _)| name == "tag");
        let more: Result<Vec<Tag>, _> = more.map(|(_, tag)| tag.parse()).collect();
        let more = more.map_err(invalid)?;
        let mut tags = more.clone();
        let digest = match reference {
            Reference::Digest(said) => {
                let digest = Digest::of(said.algorithm(), &content);
                if digest != *said {
                    let text = "what arrived has another digest";
                    return Err(refuse(StatusCode::BAD_REQUEST, "DIGEST_INVALID", text));
                }
                digest
            }
            Reference::Tag(tag) => {
                tags.push(tag.clone());
                Digest::of(Algorithm::Sha256, &content)
            }
        };
        let image = Image::parse(self.header(&CONTENT_TYPE), &content);
        let image = image.map_err(|text| invalid(&text))?;
        let store = &self.shared.store;
        let missing = store.put_image(&self.repository, &digest, &image, &content, &tags);
        let missing = missing.map_err(|trouble| self.trouble(trouble))?;
        if let Some(one) = missing.first() {
            let count = missing.len();
            let text =
                format!("{one} is not in this repository, and {count} in all; upload them first");
            return Err(refuse(
                StatusCode::BAD_REQUEST,
                "MANIFEST_BLOB_UNKNOWN",
                &text,
            ));
        }
        self.shared.metrics.pushed(tenant);
        let tags: Vec<_> = tags.iter().map(Tag::as_str).collect();
        let by = self.caller.by();
        info!(about: &self.repository.about(), "pushed {}@{digest} as {tags:?}{by}", self.repository);
        let mut answer = self.stored("manifests", &digest);
        if let Some(subject) = &image.subject {
            answer = with(answer, &OCI_SUBJECT, &subject.to_string());
        }
        if !more.is_empty() {
            let more: Vec<_> = more.iter().map(Tag::as_str).collect();
            answer = with(answer, &OCI_TAG, &more.join(", "));
        }
        Ok(answer)
    }

    fn delete_file(&self, digest: &Digest) -> Result<Answer, Refusal> {
        let deleted = self.shared.store.delete_file(&self.repository, digest);
        self.deleted(&deleted.map_err(failed)?, "BLOB_UNKNOWN", "file")?;
        let by = self.caller.by();
        info!(about: &self.repository.about(), "deleted the file {digest} from {}{by}", self.repository);
        Ok(empty(StatusCode::ACCEPTED))
    }

    fn delete_image(&self, reference: &Reference) -> Result<Answer, Refusal> {
        let deleted = self.shared.store.delete_image(&self.repository, reference);
        self.deleted(&deleted.map_err(failed)?, "MANIFEST_UNKNOWN", "image")?;
        let by = self.caller.by();
        match reference {
            Reference::Tag(tag) => {
                info!(about: &self.repository.about(), "deleted the tag {}:{}{by}", self.repository, tag.as_str())
            }
            Reference::Digest(digest) => {
                self.shared.metrics.deleted(self.repository.tenant());
                info!(about: &self.repository.about(), "deleted {}@{digest}{by}", self.repository);
            }
        }
        Ok(empty(StatusCode::ACCEPTED))
    }

    fn deleted(&self, deleted: &Deleted, code: &'static str, what: &str) -> Result<(), Refusal> {
        match deleted {
            Deleted::Done => Ok(()),
            Deleted::Unknown => Err(unknown(code, what)),
            Deleted::Used => {
                let text = format!("an image needs this {what}; delete that image first");
                let refusal = refuse(StatusCode::METHOD_NOT_ALLOWED, "DENIED", &text);
                Err(refusal.with(ALLOW, "GET, HEAD".into()))
            }
        }
    }

    /// Says that a file or an image is there, and where.
    fn stored(&self, kind: &str, digest: &Digest) -> Answer {
        let location = format!("{}/{kind}/{digest}", self.base);
        let answer = with(empty(StatusCode::CREATED), &LOCATION, &location);
        with(answer, &DIGEST, &digest.to_string())
    }

    /// Says how far an upload is.
    fn state(&self, status: StatusCode, id: &str, size: u64) -> Answer {
        let there = self.place(id, size);
        there
            .into_iter()
            .fold(empty(status), |answer, (name, value)| {
                with(answer, &name, &value)
            })
    }

    fn place(&self, id: &str, size: u64) -> [(HeaderName, String); 2] {
        let location = format!("{}/blobs/uploads/{id}", self.base);
        // There is no way to say that nothing is there. Other registries send this too.
        let range = format!("0-{}", size.saturating_sub(1));
        [(LOCATION, location), (RANGE, range)]
    }

    /// Sends a file, or the part that is asked for.
    fn send(&self, found: Found, media_type: &str) -> Result<Answer, Refusal> {
        let size = found.size;
        let mut headers = HeaderMap::new();
        let value =
            |text: &str| HeaderValue::from_str(text).map_err(|problem| failed(problem.to_string()));
        headers.insert(CONTENT_TYPE, value(media_type)?);
        headers.insert(DIGEST, value(&found.digest.to_string())?);
        headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        // A browser must not guess that this is a page.
        headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        let (status, start, length) = match range(&self.head.headers, size) {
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
        let (counted, tenant) = (self.shared.clone(), self.repository.tenant().to_string());
        let sent = move |bytes| counted.metrics.sent(&tenant, bytes);
        let sending = Sending::new(found.file, start, length, sent);
        let sending = sending.map_err(|problem| failed(problem.to_string()))?;
        // Nothing is read for `HEAD`, as hyper leaves the body out.
        let mut answer = Response::new(Either::Right(sending));
        *answer.status_mut() = status;
        *answer.headers_mut() = headers;
        Ok(answer)
    }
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

/// The name of a repository, still to be checked, and what is asked for in it.
fn target(path: &str) -> Result<(&str, Target), Refusal> {
    let nothing = || {
        let text = "there is nothing at this address";
        refuse(StatusCode::NOT_FOUND, "UNSUPPORTED", text)
    };
    let wrong = |code| move |text| refuse(StatusCode::BAD_REQUEST, code, text);
    let rest = match path {
        "/v2" => "",
        _ => path.strip_prefix(API).ok_or_else(nothing)?,
    };
    if rest.is_empty() {
        return Ok(("", Target::Api));
    }
    // From the end, as a repository can be called `tags` too.
    let mut parts = rest.rsplitn(3, '/');
    let (Some(last), Some(kind), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(nothing());
    };
    // Some clients write the `:` of a digest like this.
    let last = last.replace("%3A", ":").replace("%3a", ":");
    let invalid = wrong("DIGEST_INVALID");
    let target = match kind {
        "blobs" if last == "uploads" => Target::Uploads,
        "blobs" => Target::File(last.parse().map_err(invalid)?),
        "manifests" => Target::Image(last.parse().map_err(wrong("MANIFEST_INVALID"))?),
        "referrers" => Target::Referrers(last.parse().map_err(invalid)?),
        "tags" if last == "list" => Target::Tags,
        "uploads" => {
            let name = name.strip_suffix("/blobs").ok_or_else(nothing)?;
            let target = if last.is_empty() {
                Target::Uploads
            } else {
                Target::Upload(last)
            };
            return Ok((name, target));
        }
        _ => return Err(nothing()),
    };
    Ok((name, target))
}

/// The parts of a query, such as `n=10&last=v2`. A `+` stays one, as nothing here has a space.
fn query(text: &str) -> Vec<(String, String)> {
    let parts = text.split('&').filter_map(|part| part.split_once('='));
    parts
        .map(|(name, value)| (decode(name), decode(value)))
        .collect()
}

/// Turns `%2F` into `/`, and so on. What is not written like that stays as it is.
fn decode(text: &str) -> String {
    let mut bytes = Vec::new();
    let mut rest = text.as_bytes();
    while let [first, more @ ..] = rest {
        let code = more
            .get(..2)
            .filter(|two| *first == b'%' && two.iter().all(u8::is_ascii_hexdigit));
        let code = code.and_then(|two| u8::from_str_radix(std::str::from_utf8(two).ok()?, 16).ok());
        bytes.push(code.unwrap_or(*first));
        rest = if code.is_some() { &more[2..] } else { more };
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn encode(text: &str) -> String {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-._~".contains(&b);
    text.bytes().fold(String::new(), |all, b| {
        if plain(b) {
            all + &char::from(b).to_string()
        } else {
            all + &format!("%{b:02X}")
        }
    })
}

fn refuse(status: StatusCode, code: &'static str, text: &str) -> Refusal {
    Refusal {
        status,
        code,
        text: text.into(),
        headers: Vec::new(),
    }
}

/// What the shared rules say, in the words of the standard.
fn refused((status, text): No) -> Refusal {
    match status {
        // `docker` then says to sign in.
        StatusCode::UNAUTHORIZED => {
            let how = "Basic realm=\"goodshed\"".into();
            refuse(status, "UNAUTHORIZED", &text).with(WWW_AUTHENTICATE, how)
        }
        StatusCode::FORBIDDEN => refuse(status, "DENIED", &text),
        _ => refuse(status, "UNAVAILABLE", &text),
    }
}

fn unknown(code: &'static str, what: &str) -> Refusal {
    refuse(
        StatusCode::NOT_FOUND,
        code,
        &format!("there is no such {what}"),
    )
}

/// The reason is for the log, not for the caller.
fn failed(problem: String) -> Refusal {
    error!("{problem}");
    refuse(StatusCode::INTERNAL_SERVER_ERROR, "UNKNOWN", "it failed")
}

impl Refusal {
    fn with(mut self, name: HeaderName, value: String) -> Self {
        self.headers.push((name, value));
        self
    }

    fn answer(self) -> Answer {
        let error = json!({ "code": self.code, "message": self.text });
        let mut answer = json_answer(&json!({ "errors": [error] }));
        *answer.status_mut() = self.status;
        let headers = self.headers.iter();
        headers.fold(answer, |answer, (name, value)| with(answer, name, value))
    }
}

fn empty(status: StatusCode) -> Answer {
    answer(status, "").map(Either::Left)
}

fn json_answer(value: &serde_json::Value) -> Answer {
    let answer = answer(StatusCode::OK, &value.to_string()).map(Either::Left);
    with(answer, &CONTENT_TYPE, "application/json")
}

/// `value` is made of parts that were checked, so it can be a header.
fn with(mut answer: Answer, name: &HeaderName, value: &str) -> Answer {
    let value = HeaderValue::from_str(value).expect("checked parts");
    answer.headers_mut().insert(name, value);
    answer
}
