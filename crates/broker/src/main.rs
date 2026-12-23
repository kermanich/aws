//! `kermanich-broker-aws`: lends credentials to the core, and to nobody else.
use kermanich_aws_broker::{Broker, Courier, Office, accounts};
use kermanich_aws_wire::{Transport, http::Http};
use kermanich_proto::{BoxFuture, Fault, cloud::BrokerRequest, secrets, wire};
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
    let url = env("KERMANICH_AWS_SIMULATION");
    let metadata: Arc<dyn Transport> = match &url {
        Some(u) => Arc::new(Http::simulation(u)?),
        None => Arc::new(Http::metadata()),
    };
    // `kermanich cloud connect aws` asks this. An empty line: the machine has none.
    if std::env::args().nth(1).as_deref() == Some("role") {
        let role = match kermanich_aws_broker::role(&*metadata).await {
            Ok(r) => r.0,
            Err(f) if f.code == "NoRole" => String::new(),
            Err(f) => return Err(f.to_string()),
        };
        println!("{role}");
        return Ok(());
    }
    let run = PathBuf::from(env("KERMANICH_RUN").unwrap_or("/run/kermanich".into()));
    let etc = PathBuf::from(env("KERMANICH_ETC").unwrap_or("/etc/kermanich".into()));
    let file = etc.join("accounts.yaml");
    let name = file.display().to_string();
    let accounts = accounts(&name, &std::fs::read(&file).map_err(|e| format!("cannot read {name}: {e}"))?)?;
    let transport: Arc<dyn Transport> = match &url {
        Some(u) => Arc::new(Http::simulation(u)?),
        None => Arc::new(Http::real()?),
    };
    let callers = callers(env("KERMANICH_CALLERS"))?;
    let socket = run.join("broker.sock");
    let at = |e: std::io::Error| format!("{}: {e}", socket.display());
    if tokio::net::UnixStream::connect(&socket).await.is_ok() {
        return Err(format!("{} is in use by another broker", socket.display()));
    }
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).map_err(at)?;
    // Who may borrow is decided by the user ID below, not by the file: the core has another group.
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)).map_err(at)?;
    eprintln!("kermanich-broker-aws: {} accounts, listening on {}", accounts.len(), socket.display());
    let clock: kermanich_aws_broker::Clock =
        Arc::new(|| SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64));
    let office = Office::new(courier(run.join("courier.sock")), clock.clone());
    let broker = Arc::new(Broker { accounts, transport, metadata, office, clock });
    let serve = wire::serve(listener, move |who, r: BrokerRequest, _| {
        let (broker, core) = (broker.clone(), callers.contains(&who.uid()));
        // `doctor` asks as root how the accounts are, and gets no credential.
        let allowed = core || who.uid() == 0 && matches!(r, BrokerRequest::Health);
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

/// Asks the courier of this machine, who sees by our user ID who we are.
fn courier(socket: PathBuf) -> Courier {
    Arc::new(move |csr| {
        let socket = socket.clone();
        let ask = async move {
            use secrets::{Reply, Request};
            match wire::call::<_, Reply>(&socket, &Request::BrokerCertificate { csr }).await? {
                Reply::Certificate(c) => Ok(c),
                _ => Err(Fault::new("NoProof", "the courier sent no certificate")),
            }
        };
        Box::pin(ask) as BoxFuture<'static, _>
    })
}

/// User IDs that may borrow: the list in the setting, or the user `kermanich`, which is the core.
fn callers(setting: Option<String>) -> Result<Vec<u32>, String> {
    if let Some(s) = setting {
        let ids = s.split(',').map(|u| u.trim().parse::<u32>()).collect::<Result<_, _>>();
        return ids.map_err(|_| "KERMANICH_CALLERS is not a list of user IDs".into());
    }
    let users = std::fs::read_to_string("/etc/passwd").map_err(|e| format!("/etc/passwd: {e}"))?;
    let id = users.lines().find_map(|l| l.strip_prefix("kermanich:")?.split(':').nth(1)?.parse().ok());
    Ok(vec![id.ok_or("there is no user `kermanich`, so nobody may borrow")?])
}
