use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use fdrive_core::remote::{self, normalize_server, Remote};
use fdrive_linux::adapter::Adapter;
use fdrive_linux::session;
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use tokio::signal::unix::{signal, SignalKind};

mod wire;

use wire::NfsFs;

#[derive(Parser)]
#[command(name = "fdrive-nfs", about = "Serve a Filestash remote as an NFSv3 share")]
struct Args {
    #[arg(long, env = "FILESTASH_SERVER")]
    server: String,
    #[arg(long, env = "FILESTASH_TOKEN", hide_env_values = true)]
    token: String,
    #[arg(long, default_value = "127.0.0.1:11111")]
    listen: String,
    #[arg(long)]
    data: Option<PathBuf>,
}

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    if let Err(err) = run(Args::parse()).await {
        eprintln!("fdrive-nfs: {err}");
        std::process::exit(1);
    }
}

async fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let data = args.data.unwrap_or_else(|| session::default_data().join("nfs"));
    std::fs::create_dir_all(&data)?;
    session::instance_lock(&data)?;
    let sdk = Remote::builder(&data)
        .url(normalize_server(&args.server))
        .token(args.token)
        .build()?;
    match sdk.ls("/").await {
        Err(err @ (remote::Error::NotAuthenticated | remote::Error::NotFilestash)) => return Err(err.into()),
        Err(err) => log::warn!("server unreachable, serving from cache: {err}"),
        Ok(_) => {}
    }
    let adapter = Arc::new(Adapter::new(tokio::runtime::Handle::current(), Arc::new(sdk), &data)?);
    let fs = NfsFs::new(adapter.clone());
    let _watch = fs.watch();
    tokio::spawn(fs.clone().reap());
    let listener = NFSTcpListener::bind(&args.listen, fs.clone()).await?;
    let (ip, port) = (listener.get_listen_ip(), listener.get_listen_port());
    log::info!("serving on {ip}:{port}, mount with: mount -o vers=3,tcp,nolock,port={port},mountport={port} {ip}:/ <dir>");

    let mut term = signal(SignalKind::terminate())?;
    tokio::select! {
        result = listener.handle_forever() => result?,
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    fs.close_all();
    adapter.system().flush(Duration::from_secs(30)).await;
    Ok(())
}
