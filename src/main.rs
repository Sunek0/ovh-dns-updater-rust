use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpStream, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

use ovh_dns_updater::config::{self, Config};
use ovh_dns_updater::state::StateStore;
use ovh_dns_updater::updater::Updater;
use ovh_dns_updater::{http, log, scheduler};

/// Below the 10 s that RouterOS and Docker wait before killing a container.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(8);

fn main() -> ExitCode {
    let result = match std::env::args().nth(1).as_deref() {
        None => config::load().and_then(run),
        Some("healthcheck") => config::load().and_then(|config| healthcheck(&config)),
        Some("--version") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(_) => Err("Usage: ovh-dns-updater-rust [healthcheck | --version]".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run(config: Config) -> Result<(), String> {
    let json = std::env::var("LOG_FORMAT").is_ok_and(|format| format == "json");
    log::init(config.log_level, json);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_keep_alive(Duration::from_secs(1))
        .build()
        .map_err(|err| format!("Cannot start: {err}"))?;
    let result = runtime.block_on(run_until_stopped(Arc::new(config)));
    // Do not wait for a request to OVH that outlived the shutdown timeout.
    runtime.shutdown_background();
    result
}

async fn run_until_stopped(config: Arc<Config>) -> Result<(), String> {
    let listen_error = |err| format!("Cannot listen on {}:{}: {err}", config.host, config.port);
    let signal_error = |err| format!("Cannot handle signals: {err}");
    let mut terminate = signal(SignalKind::terminate()).map_err(signal_error)?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(signal_error)?;

    if config.allow_legacy_global_account_tokens {
        log!(Warn, "Account tokens can trigger global syncs (allowLegacyGlobalAccountTokens)");
    }

    let (stop, stopped) = watch::channel(false);
    let store = Arc::new(StateStore::new(&config));
    let updater = Updater::new(&config, store.clone());
    let router = http::router(config.clone(), updater.clone(), store.clone(), stopped.clone());

    let listener = tokio::net::TcpListener::bind((config.host.as_str(), config.port))
        .await
        .map_err(listen_error)?;
    log!(
        Info,
        "Listening",
        version = env!("CARGO_PKG_VERSION"),
        host = config.host,
        port = config.port,
        accounts = config.accounts.iter().filter(|a| a.enabled).count()
    );

    let mut server =
        tokio::spawn(http::serve(listener, router, http::HEADER_TIMEOUT, stopped.clone()));
    let schedule = config
        .scheduler
        .then(|| tokio::spawn(scheduler::run(updater, store, config.interval, stopped)));

    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
        _ = &mut server => return Err("The HTTP server stopped unexpectedly".into()),
    }

    log!(Info, "Shutting down");
    let _ = stop.send(true);
    let finish = async {
        let _ = server.await;
        if let Some(schedule) = schedule {
            let _ = schedule.await;
        }
    };
    tokio::time::timeout(SHUTDOWN_TIMEOUT, finish)
        .await
        .map_err(|_| "Shutdown timed out with a sync still running".to_owned())
}

/// Asks the running service for `/health`. The image has no shell or HTTP client to do it.
fn healthcheck(config: &Config) -> Result<(), String> {
    const TIMEOUT: Duration = Duration::from_secs(3);
    let failed = |err: std::io::Error| format!("Unhealthy: {err}");

    let mut address = (config.host.as_str(), config.port)
        .to_socket_addrs()
        .map_err(failed)?
        .next()
        .ok_or("Unhealthy: no address to connect to")?;
    if address.ip().is_unspecified() {
        address.set_ip(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }

    let mut stream = TcpStream::connect_timeout(&address, TIMEOUT).map_err(failed)?;
    stream.set_read_timeout(Some(TIMEOUT)).map_err(failed)?;
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .map_err(failed)?;
    let mut status = [0; 12];
    stream.read_exact(&mut status).map_err(failed)?;
    if &status == b"HTTP/1.1 200" { Ok(()) } else { Err("Unhealthy: unexpected response".into()) }
}
