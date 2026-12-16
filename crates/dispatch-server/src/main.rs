//! `dispatchd`: the Project Dispatch server.

use dispatch_server::{
    api, bench, export, frame, ingest, mcp, ops, pipeline, replay, store, synth,
};

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::time::Duration;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use dispatch_core::engine::EngineConfig;
use dispatch_core::geo::BBox;
use dispatch_feeds::fetch::{Http, HttpConfig};
use dispatch_feeds::sources::{AwcSource, ProviderConfig};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use dispatch_server::frame::Recorder;
use dispatch_server::store::{Clock, Mode, Store};

#[derive(Parser)]
#[command(
    name = "dispatchd",
    version,
    about = "Real-time flight ops decision support"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the server on live feeds, or on a recording with --replay.
    Serve(ServeArgs),
    /// Poll the live feeds for a while and save the frames (no server).
    Record(RecordArgs),
    /// Measure engine throughput and frame-to-socket latency.
    Bench(BenchArgs),
    /// Bake a recording into a static timeline for the web console's offline mode.
    Export(ExportArgs),
    /// Write a synthetic recording (fictional DSP flights) for tests and offline work.
    Synth(SynthArgs),
}

#[derive(Args)]
struct SynthArgs {
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = 12)]
    minutes: i64,
}

#[derive(Args, Clone)]
struct FeedArgs {
    /// Seconds to refresh every ADS-B watch area once.
    #[arg(long, env = "ADSB_CYCLE_S", default_value_t = 30)]
    adsb_cycle_s: u64,
    /// Comma-separated provider order (adsb.lol, airplanes.live, opensky).
    #[arg(
        long,
        env = "ADSB_PROVIDERS",
        default_value = "adsb.lol,airplanes.live,opensky"
    )]
    providers: String,
    #[arg(long, env = "AWC_BASE", default_value = "https://aviationweather.gov")]
    awc_base: String,
    /// Save the first raw response of each feed here (for parser fixtures).
    #[arg(long)]
    raw_dir: Option<PathBuf>,
}

#[derive(Args)]
struct ServeArgs {
    /// Listen address. Render and similar hosts set PORT.
    #[arg(long, env = "BIND")]
    bind: Option<SocketAddr>,
    /// Play this recording instead of polling live feeds.
    #[arg(long, env = "REPLAY")]
    replay: Option<PathBuf>,
    /// Replay speed multiplier.
    #[arg(long, env = "REPLAY_SPEED", default_value_t = 1.0)]
    speed: f64,
    /// Also write every live frame to this recording.
    #[arg(long)]
    record: Option<PathBuf>,
    /// Allowed browser origins, comma-separated. Empty allows any.
    #[arg(long, env = "CORS_ORIGINS", default_value = "")]
    cors: String,
    /// Public hostnames for the MCP endpoint's Host check (Render sets RENDER_EXTERNAL_HOSTNAME).
    #[arg(long, env = "PUBLIC_HOSTS", default_value = "")]
    public_hosts: String,
    #[arg(long, env = "MAX_WS_CLIENTS", default_value_t = 500)]
    max_ws_clients: usize,
    /// Public demo: refuse alert acknowledgements over REST and MCP.
    #[arg(long, env = "READ_ONLY")]
    read_only: bool,
    /// Engine tick when no new data arrives, seconds.
    #[arg(long, env = "ENGINE_TICK_S", default_value_t = 5)]
    engine_tick_s: u64,
    #[command(flatten)]
    feeds: FeedArgs,
}

#[derive(Args)]
struct RecordArgs {
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = 15)]
    minutes: u64,
    #[command(flatten)]
    feeds: FeedArgs,
}

#[derive(Args)]
struct BenchArgs {
    #[arg(long, value_delimiter = ',', default_value = "1000,5000,10000,25000")]
    flights: Vec<usize>,
    #[arg(long, default_value_t = 30)]
    iterations: usize,
    #[arg(long, default_value_t = 100)]
    ws_clients: usize,
}

#[derive(Args)]
struct ExportArgs {
    #[arg(long)]
    recording: PathBuf,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = 20)]
    every_s: i64,
    #[arg(long, default_value_t = 60)]
    max_frames: usize,
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("info,tower_http=warn,rmcp=warn,hyper=warn,reqwest=warn")
    });
    let json = std::env::var("LOG_FORMAT").is_ok_and(|v| v == "json");
    let b = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false);
    if json { b.json().init() } else { b.init() }
}

fn split_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_string)
        .collect()
}

fn live_config(f: &FeedArgs) -> anyhow::Result<ingest::LiveConfig> {
    let all = ProviderConfig::defaults();
    let mut providers = Vec::new();
    for name in split_list(&f.providers) {
        let p = all
            .iter()
            .find(|p| p.name == name)
            .with_context(|| format!("unknown ADS-B provider {name:?}"))?;
        providers.push(p.clone());
    }
    anyhow::ensure!(
        !providers.is_empty(),
        "at least one ADS-B provider is required"
    );
    Ok(ingest::LiveConfig {
        areas: ingest::default_areas(),
        adsb_cycle: Duration::from_secs(f.adsb_cycle_s.max(5)),
        providers,
        awc_base: f.awc_base.clone(),
        airsigmet_every: Duration::from_secs(300),
        gairmet_every: Duration::from_secs(900),
        pirep_every: Duration::from_secs(300),
        metar_every: Duration::from_secs(600),
        metar_stations: ingest::HUB_STATIONS.iter().map(|s| s.to_string()).collect(),
        pirep_bbox: BBox {
            min_lat: 20.0,
            min_lon: -130.0,
            max_lat: 55.0,
            max_lon: -60.0,
        },
        raw_dir: f.raw_dir.clone(),
    })
}

fn shutdown_signal(stop: CancellationToken) {
    tokio::spawn(async move {
        let ctrl_c = tokio::signal::ctrl_c();
        #[cfg(unix)]
        let term = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut s) => {
                    s.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
        };
        #[cfg(not(unix))]
        let term = std::future::pending::<()>();
        tokio::select! {
            _ = ctrl_c => {}
            _ = term => {}
        }
        tracing::info!("shutting down");
        stop.cancel();
    });
}

async fn serve(a: ServeArgs) -> anyhow::Result<()> {
    let metrics = metrics_exporter_prometheus::PrometheusBuilder::new()
        .set_buckets(&[
            0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
        ])?
        .install_recorder()?;
    let stop = CancellationToken::new();
    shutdown_signal(stop.clone());

    let (clock, mode, frames) = match &a.replay {
        Some(path) => {
            let frames = frame::read_recording(path)
                .with_context(|| format!("reading {}", path.display()))?;
            anyhow::ensure!(!frames.is_empty(), "{} has no frames", path.display());
            tracing::info!(frames = frames.len(), file = %path.display(), speed = a.speed, "replay mode");
            let name = path
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_default();
            (
                Clock::Virtual(Arc::new(AtomicI64::new(frames[0].t()))),
                Mode::Replay {
                    file: name,
                    speed: a.speed,
                },
                Some(frames),
            )
        }
        None => (Clock::System, Mode::Live, None),
    };
    let store = Store::new(clock, mode, EngineConfig::default(), 256);
    let (tx, rx) = mpsc::channel(64);
    let recorder = a.record.as_deref().map(Recorder::create).transpose()?;

    let http = Http::new(HttpConfig::default())?;
    let live = if let Some(frames) = frames {
        tokio::spawn(replay::run(
            frames,
            store.clone(),
            tx,
            a.speed,
            true,
            stop.clone(),
        ));
        None
    } else {
        let cfg = live_config(&a.feeds)?;
        let awc_base = cfg.awc_base.clone();
        ingest::spawn(cfg, http.clone(), store.clone(), tx, stop.clone());
        Some(Arc::new(ops::LiveLinks {
            http,
            awc: AwcSource::new(awc_base),
        }))
    };
    let applier = tokio::spawn(pipeline::apply_loop(
        rx,
        store.clone(),
        recorder,
        stop.clone(),
    ));
    tokio::spawn(pipeline::engine_loop(
        store.clone(),
        Duration::from_secs(a.engine_tick_s.max(1)),
        Duration::from_millis(25),
        stop.clone(),
    ));

    let app = ops::App::new(store.clone(), live).read_only(a.read_only);
    let mut hosts = split_list(&a.public_hosts);
    if let Ok(h) = std::env::var("RENDER_EXTERNAL_HOSTNAME") {
        hosts.push(h);
    }
    let state = api::AppState {
        app: app.clone(),
        max_ws_clients: a.max_ws_clients,
        stop: stop.clone(),
        metrics: Some(metrics),
    };
    let router = api::router(
        state,
        &split_list(&a.cors),
        Some(mcp::router(app, &hosts, stop.clone())),
    );

    let bind = a.bind.unwrap_or_else(|| {
        let port = std::env::var("PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(8080);
        SocketAddr::from(([0, 0, 0, 0], port))
    });
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding {bind}"))?;
    tracing::info!(%bind, "listening; MCP at /mcp, WebSocket at /ws");
    let s = stop.clone();
    axum::serve(listener, router)
        .with_graceful_shutdown(async move { s.cancelled().await })
        .await?;

    if let Ok(Some(rec)) = applier.await {
        let n = rec.frames;
        rec.finish()?;
        tracing::info!(frames = n, "recording closed");
    }
    Ok(())
}

async fn record(a: RecordArgs) -> anyhow::Result<()> {
    let stop = CancellationToken::new();
    shutdown_signal(stop.clone());
    let store = Store::new(Clock::System, Mode::Live, EngineConfig::default(), 16);
    let (tx, rx) = mpsc::channel(64);
    let http = Http::new(HttpConfig::default())?;
    ingest::spawn(
        live_config(&a.feeds)?,
        http,
        store.clone(),
        tx,
        stop.clone(),
    );
    let applier = tokio::spawn(pipeline::apply_loop(
        rx,
        store.clone(),
        Some(Recorder::create(&a.out)?),
        stop.clone(),
    ));
    let s = stop.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(a.minutes * 60)).await;
        s.cancel();
    });
    let mut report = tokio::time::interval(Duration::from_secs(60));
    loop {
        tokio::select! {
            _ = stop.cancelled() => break,
            _ = report.tick() => {
                for f in store.health.view(store.clock.now()) {
                    tracing::info!(feed = %f.status.name, condition = ?f.condition, records = f.status.records,
                                   provider = ?f.status.provider, error = ?f.status.last_error, "feed");
                }
            }
        }
    }
    let rec = applier
        .await?
        .context("recorder was dropped after an error")?;
    let n = rec.frames;
    rec.finish()?;
    println!("recorded {n} frames to {}", a.out.display());
    for f in store.health.view(store.clock.now()) {
        println!(
            "{:<14} {:?} records={} provider={:?} error={:?}",
            f.status.name, f.condition, f.status.records, f.status.provider, f.status.last_error
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();
    match Cli::parse().cmd {
        Cmd::Serve(a) => serve(a).await,
        Cmd::Record(a) => record(a).await,
        Cmd::Bench(a) => bench::run(&a.flights, a.iterations, a.ws_clients).await,
        Cmd::Export(a) => export::run(&a.recording, &a.out, a.every_s, a.max_frames),
        Cmd::Synth(a) => {
            let n = synth::write(&a.out, store::Clock::System.now(), a.minutes)?;
            println!("wrote {n} synthetic frames to {}", a.out.display());
            Ok(())
        }
    }
}
