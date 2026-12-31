//! Loading and checking the config file.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use telegraph::config::{
    address, duration, parse, size, Check, LogbookFile, StationmasterFile, TracingFile,
};
pub use telegraph::config::{Errors, Logbook, Tracing};
use telegraph::guard::Settings;

use crate::space::Limits;

#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    /// Whoever has it may do everything. Without it and without stationmaster, only this machine can
    /// reach goodshed, and everyone on it may.
    pub password: Option<String>,
    /// Whose policies decide who may do what.
    pub stationmaster: Option<Settings>,
    pub storage: PathBuf,
    /// How long a file stays that no image uses, and an upload that nobody goes on with.
    pub keep_unused: Duration,
    pub limits: Limits,
    /// Absent unless an endpoint is named.
    pub tracing: Option<Tracing>,
    /// Where goodshed's own lines go, besides standard error.
    pub logbook: Option<Logbook>,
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
    limits: LimitsFile,
    stationmaster: Option<StationmasterFile>,
    #[serde(default)]
    tracing: TracingFile,
    logbook: Option<LogbookFile>,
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

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LimitsFile {
    tenant: Option<String>,
    file: Option<String>,
    uploads: Option<usize>,
    keep_free: Option<String>,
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
    let asks = file.stationmaster.is_some();
    let stationmaster = check.stationmaster(file.stationmaster);
    if has_password && asks {
        let problem = "cannot be used with stationmaster, as its holder may do everything";
        check.fail("server.password", problem);
    }
    if !has_password && !asks && !listen.ip().is_loopback() {
        let problem = "is needed, or stationmaster, as other machines can reach goodshed. Without \
                       either, listen on 127.0.0.1";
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
    let default = Limits::default();
    let limits = Limits {
        tenant: check.value("limits.tenant", file.limits.tenant, default.tenant, size),
        file: check.value("limits.file", file.limits.file, default.file, size),
        uploads: file.limits.uploads.unwrap_or(default.uploads),
        keep_free: check.value(
            "limits.keep_free",
            file.limits.keep_free,
            default.keep_free,
            size,
        ),
    };
    if limits.uploads == 0 {
        check.fail("limits.uploads", "must be at least 1");
    }
    let tracing = check.tracing(file.tracing);
    let logbook = file.logbook.and_then(|raw| check.logbook(raw));
    check.finish(Config {
        listen,
        password,
        stationmaster,
        storage,
        keep_unused,
        limits,
        tracing,
        logbook,
    })
}
