//! `kermanich-broker-aws`: lends credentials to the core, and to nobody else.
use kermanich_aws_broker::{Broker, accounts};
use kermanich_aws_wire::http::Http;
use kermanich_proto::{Fault, cloud::BrokerRequest, wire};
use std::{
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::net::UnixListener;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("kermanich-broker-aws: {e}");
        std::process::exit(1);
    }
}
async fn run() -> Result<(), String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let run = PathBuf::from(env("KERMANICH_RUN").unwrap_or("/run/kermanich".into()));
    let etc = PathBuf::from(env("KERMANICH_ETC").unwrap_or("/etc/kermanich".into()));
    let file = etc.join("accounts.yaml");
    let name = file.display().to_string();
    let accounts = accounts(&name, &std::fs::read(&file).map_err(|e| format!("cannot read {name}: {e}"))?)?;
    let transport = match env("KERMANICH_AWS_SIMULATION") {
        Some(url) => Http::simulation(&url)?,
        None => Http::real()?,
    };
    let ids = env("KERMANICH_CALLERS").ok_or("KERMANICH_CALLERS names the user ID of the core")?;
    let callers = ids
        .split(',')
        .map(|u| u.trim().parse::<u32>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "KERMANICH_CALLERS is not a list of user IDs")?;
    let socket = run.join("broker.sock");
    let at = |e: std::io::Error| format!("{}: {e}", socket.display());
    if tokio::net::UnixStream::connect(&socket).await.is_ok() {
        return Err(format!("{} is in use by another broker", socket.display()));
    }
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).map_err(at)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o660)).map_err(at)?;
    eprintln!("kermanich-broker-aws: {} accounts, listening on {}", accounts.len(), socket.display());
    let clock = Arc::new(|| SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64));
    let broker = Arc::new(Broker { accounts, transport: Arc::new(transport), clock });
    let serve = wire::serve(listener, move |who, r: BrokerRequest, _| {
        let (broker, allowed) = (broker.clone(), callers.contains(&who.uid()));
        async move {
            if !allowed {
                return Err(Fault::new("Forbidden", "only the core borrows credentials"));
            }
            broker.answer(r).await
        }
    });
    let mut stop = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| e.to_string())?;
    tokio::select! {
        e = serve => e.map_err(|e| e.to_string()),
        _ = stop.recv() => Ok(()),
    }
}
