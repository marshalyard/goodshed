//! goodshed: the registry for the code of functions.

use std::process::ExitCode;

use telegraph::connection::Times;
use telegraph::deletion::Deletions;
use telegraph::guard::Guard;
use telegraph::log::{self, Shipper};
use telegraph::trace::Tracer;
use telegraph::{info, process, warn};
use tokio::sync::oneshot;

use goodshed::access::Access;
use goodshed::config::Config;
use goodshed::server::Server;
use goodshed::store::Store;

const USAGE: &str = "usage:
  goodshed run <config.yaml>
  goodshed check <config.yaml>
  goodshed --version | --help";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["--version" | "-V"] => {
            println!("goodshed {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        ["--help" | "-h"] => {
            println!("{USAGE}");
            Ok(())
        }
        ["check", path] => load(path).map(|_| println!("ok")),
        ["run", path] => run(path),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("{problem}");
            ExitCode::FAILURE
        }
    }
}

fn load(path: &str) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    goodshed::config::load(&text, &|name| std::env::var(name).ok())
        .map_err(|problems| format!("{path}:\n{problems}"))
}

fn run(path: &str) -> Result<(), String> {
    let config = load(path)?;
    let store = Store::open(&config.storage)?.with_limits(config.limits);
    let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
    let result = runtime.block_on(serve(config, store));
    // Without waiting for a cleaning, or for uploads that were cut off. Both can end at any point.
    runtime.shutdown_background();
    result
}

async fn serve(config: Config, store: Store) -> Result<(), String> {
    let tracer = match &config.tracing {
        Some(tracing) => Tracer::start("goodshed", env!("CARGO_PKG_VERSION"), tracing)
            .map_err(|error| error.to_string())?,
        None => Tracer::off(),
    };
    let deletions = Deletions::default();
    let mut me = None;
    let access = match (&config.stationmaster, &config.password) {
        (Some(settings), _) => {
            let (folder, times) = (&config.storage, Times::default());
            let opened = Guard::open_removing("goodshed", settings, folder, times, &deletions);
            let (guard, follow) = opened.await.map_err(|error| error.to_string())?;
            tokio::spawn(follow);
            me = Some(guard.identity().clone());
            Access::Policies(Box::new(guard))
        }
        (None, Some(password)) => Access::Password(password.clone()),
        (None, None) => Access::Everyone,
    };
    let shipper = match &config.logbook {
        Some(logbook) => {
            let shipper = Shipper::start(&logbook.url, "goodshed", me.clone())
                .map_err(|error| format!("logbook: {error}"))?;
            log::send_to(shipper.clone());
            Some(shipper)
        }
        None => None,
    };
    if let Some(me) = &me {
        info!("{} has the public key {}", me.name, me.key.public());
    }
    if matches!(access, Access::Everyone) {
        warn!("no password is set, so everyone on this machine may use goodshed");
    }
    let server = Server::bind(&config, access, store.removing(deletions), tracer.clone())
        .await
        .map_err(|error| format!("cannot listen: {error}"))?;
    // Installed before saying we are listening; until then a signal ends the process.
    let (mut hang_up, mut end) = process::signals().map_err(|error| error.to_string())?;
    let address = server.local_addr().map_err(|error| error.to_string())?;
    info!("listening on {address}");
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(server.run_until(async {
        let _ = stopped.await;
    }));
    loop {
        tokio::select! {
            () = hang_up.asked() => warn!("a change of the config needs a restart"),
            () = end.asked() => break,
        }
    }
    info!("stopping");
    let _ = stop.send(());
    let finish = async {
        let _ = server.await;
        // After the last spans have ended and the last lines were written.
        let lines = async {
            if let Some(shipper) = &shipper {
                shipper.flush().await;
            }
        };
        tokio::join!(tracer.flush(), lines);
    };
    end.finish(finish, "cutting off requests that still run")
        .await;
    Ok(())
}
