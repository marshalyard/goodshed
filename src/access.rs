//! Who may do what: everyone, whoever has the password, or those whom stationmaster's policies let.

use base64::prelude::{Engine, BASE64_STANDARD};
use http::header::AUTHORIZATION;
use http::{HeaderMap, StatusCode};
use http_body_util::BodyExt;
use telegraph::access::Ask;
use telegraph::guard::Guard;
use telegraph::identity::{take, Name};
use telegraph::server::{same_token, Reply};
use telegraph::trace::trace_id;
use tokio::runtime::Handle;

use crate::name::Repository;

pub const PULL: &str = "goodshed:PullImage";
pub const PUSH: &str = "goodshed:PushImage";
pub const DELETE: &str = "goodshed:DeleteImage";

pub enum Access {
    /// Only this machine can reach goodshed.
    Everyone,
    /// Whoever has it may do everything.
    Password(String),
    Policies(Box<Guard>),
}

/// Who sent a request.
pub struct Caller {
    /// Only known when stationmaster is asked.
    name: Option<Name>,
    trace: Option<String>,
}

/// Why a request is refused.
pub type No = (StatusCode, String);

impl Access {
    pub fn guard(&self) -> Option<&Guard> {
        match self {
            Self::Policies(guard) => Some(guard),
            _ => None,
        }
    }

    /// Who sent a request with these headers. What proves it is taken out of them, if it is a token.
    pub fn caller(&self, headers: &mut HeaderMap) -> Result<Caller, No> {
        let name = match self {
            Self::Everyone => None,
            Self::Password(password) => {
                if !basic(headers).is_some_and(|given| same_token(&given, password)) {
                    let text = "the password is missing or wrong";
                    return Err((StatusCode::UNAUTHORIZED, text.into()));
                }
                None
            }
            Self::Policies(guard) => {
                // `docker login` has only a password to send it in.
                let token = take(headers, true);
                let token = token.or_else(|| String::from_utf8(basic(headers)?).ok());
                Some(guard.signed_in(token.as_deref()).map_err(no)?)
            }
        };
        let trace = headers.get("traceparent");
        let trace = trace.and_then(|value| trace_id(value.to_str().ok()?));
        Ok(Caller { name, trace })
    }

    pub fn allow(&self, caller: &Caller, action: &str, on: &Repository) -> Result<(), No> {
        let (Self::Policies(guard), Some(name)) = (self, &caller.name) else {
            return Ok(());
        };
        let resource = format!("goodshed:{}:repository/{}", on.tenant(), on.name());
        let resource = resource
            .parse()
            .map_err(|problem| (StatusCode::BAD_REQUEST, problem))?;
        let ask = Ask {
            caller: name,
            action,
            resource: &resource,
            facts: &[],
        };
        guard.allow(&ask, caller.trace.as_deref()).map_err(no)
    }
}

impl Caller {
    /// ` by …` for the log, if it is known.
    pub fn by(&self) -> String {
        let name = self.name.as_ref();
        name.map_or_else(String::new, |name| format!(" by {name}"))
    }
}

/// The password of a request. The name that comes with it does not matter.
fn basic(headers: &HeaderMap) -> Option<Vec<u8>> {
    let (scheme, value) = headers.get(AUTHORIZATION)?.to_str().ok()?.split_once(' ')?;
    let value = scheme.eq_ignore_ascii_case("basic").then_some(value)?;
    let mut both = BASE64_STANDARD.decode(value.trim()).ok()?;
    let colon = both.iter().position(|byte| *byte == b':')?;
    Some(both.split_off(colon + 1))
}

/// The text of the shared answer, which the standard wants in other words. This is only used on
/// threads that may wait, and the text is there already.
fn no(reply: Reply) -> No {
    let status = reply.status();
    let Ok(text) = Handle::current().block_on(reply.into_body().collect());
    let text = String::from_utf8_lossy(&text.to_bytes()).trim().into();
    (status, text)
}
