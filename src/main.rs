//! goodshed: the registry for the code of functions.

use std::process::ExitCode;

use telegraph::process;
use telegraph::trace::Tracer;
use tokio::sync::oneshot;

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
    let store = Store::open(&config.storage)?;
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
    if config.password.is_none() {
        eprintln!("warning: no password is set, so everyone on this machine may use goodshed");
    }
    let server = Server::bind(&config, store, tracer.clone())
        .await
        .map_err(|error| format!("cannot listen: {error}"))?;
    // Installed before saying we are listening; until then a signal ends the process.
    let (mut hang_up, mut end) = process::signals().map_err(|error| error.to_string())?;
    let address = server.local_addr().map_err(|error| error.to_string())?;
    eprintln!("listening on {address}");
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(server.run_until(async {
        let _ = stopped.await;
    }));
    loop {
        tokio::select! {
            () = hang_up.asked() => eprintln!("a change of the config needs a restart"),
            () = end.asked() => break,
        }
    }
    eprintln!("stopping");
    let _ = stop.send(());
    let finish = async {
        let _ = server.await;
        // After the last spans have ended.
        tracer.flush().await;
    };
    end.finish(finish, "cutting off requests that still run")
        .await;
    Ok(())
}
