//! Loading and checking the config file.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use telegraph::config::{address, duration, parse, Check, TracingFile};
pub use telegraph::config::{Errors, Tracing};

#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    /// Whoever has it may do everything. Without one, only this machine can reach goodshed, and
    /// everyone on it may.
    pub password: Option<String>,
    pub storage: PathBuf,
    /// How long a file stays that no image uses, and an upload that nobody goes on with.
    pub keep_unused: Duration,
    /// Absent unless an endpoint is named.
    pub tracing: Option<Tracing>,
}

// The file as written, before checking.

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    server: ServerFile,
    #[serde(default)]
    storage: StorageFile,
    #[serde(default)]
    tracing: TracingFile,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerFile {
    listen: Option<String>,
    password: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct StorageFile {
    path: Option<String>,
    keep_unused: Option<String>,
}

/// Reads a config file's `text`. `env` looks up environment variables.
pub fn load(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Config, Errors> {
    let file: File = parse(text)?;
    let mut check = Check::new(env);
    let everywhere = SocketAddr::from(([0, 0, 0, 0], 8070));
    let listen = check.value("server.listen", file.server.listen, everywhere, address);
    let has_password = file.server.password.is_some();
    let password = file.server.password;
    let password = password.and_then(|text| check.token("server.password", &text));
    if !has_password && !listen.ip().is_loopback() {
        let problem =
            "is needed, as other machines can reach goodshed. Without one, listen on 127.0.0.1";
        check.fail("server.password", problem);
    }
    let storage = "/var/lib/goodshed".into();
    let storage = check.value("storage.path", file.storage.path, storage, |text| {
        Ok(PathBuf::from(text))
    });
    let keep_unused = check.value(
        "storage.keep_unused",
        file.storage.keep_unused,
        Duration::from_secs(24 * 60 * 60),
        duration,
    );
    let tracing = check.tracing(file.tracing);
    check.finish(Config {
        listen,
        password,
        storage,
        keep_unused,
        tracing,
    })
}
