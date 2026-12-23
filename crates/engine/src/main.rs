//! `kermanich-engine-aws`: answers the core on a Unix socket.
use kermanich_aws_wire::http::Http;
use kermanich_engine_aws::{Aws, client::Budget};
use kermanich_proto::{
    Fault,
    cloud::{BudgetReply, BudgetRequest},
    engine, wire,
};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::net::UnixListener;

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        None => {}
        // For `kermanich cloud connect`. It asks nobody and needs no rights.
        Some("access") if args.len() == 0 => {
            return match access() {
                Ok(text) => println!("{text}"),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            };
        }
        Some(_) => {
            eprintln!(
                "kermanich-engine-aws takes no options. `access` reads what is wanted as JSON and prints the file with the rights"
            );
            std::process::exit(1);
        }
    }
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build();
    let end = rt.map_err(|e| e.to_string()).and_then(|rt| rt.block_on(run()));
    if let Err(e) = end {
        eprintln!("kermanich-engine-aws: {e}");
        std::process::exit(1);
    }
}

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}
fn install_types() -> Result<(), String> {
    match env("KERMANICH_TYPES") {
        Some(list) => kermanich_types::install_from(Path::new(&list))?,
        None => {
            let programs = env("KERMANICH_PROGRAMS").unwrap_or("/usr/local/lib/kermanich".into());
            let etc = env("KERMANICH_ETC").unwrap_or("/etc/kermanich".into());
            kermanich_types::install_here(Path::new(&etc), Path::new(&programs))?
        }
    };
    Ok(())
}
fn access() -> Result<String, String> {
    use kermanich_aws_access::{Names, OWN, Options, template};
    install_types()?;
    let mut o: Options = serde_json::from_reader(std::io::stdin().lock()).map_err(|e| e.to_string())?;
    o.kinds.extend(OWN.iter().map(|k| (*k).to_owned()));
    o.kinds.sort();
    o.kinds.dedup();
    let (file, mut notes) = template(&o)?;
    let n = Names::new(&o.account, &o.installation);
    // CloudFormation takes a file of 51,200 bytes directly, and a larger one only from a bucket.
    let most = 51_200;
    let mut text = format!("{file:#}\n");
    if text.len() > most {
        text = file.to_string();
    }
    if text.len() > most {
        notes.push(
            "the file is large: `aws cloudformation deploy` needs `--s3-bucket <a bucket of yours>` too"
                .into(),
        );
    }
    Ok(serde_json::json!({
        "file": text, "notes": notes, "stack": n.stack(), "stem": n.stem(),
        "reader": n.reader(), "writer": n.writer(),
    })
    .to_string())
}

async fn run() -> Result<(), String> {
    let run = PathBuf::from(env("KERMANICH_RUN").unwrap_or("/run/kermanich".into()));
    install_types()?;
    let package = kermanich_types::package("aws").ok_or("there is no package with the types of AWS")?;
    let most = env("KERMANICH_AWS_MOST")
        .map_or(Ok(4), |m| m.parse())
        .map_err(|_| "KERMANICH_AWS_MOST is no number")?;
    let transport = match env("KERMANICH_AWS_SIMULATION") {
        Some(url) => Http::simulation(&url)?,
        None => Http::real()?,
    };
    let socket = run.join("engines/aws.sock");
    std::fs::create_dir_all(run.join("engines")).map_err(|e| format!("{}: {e}", socket.display()))?;
    if tokio::net::UnixStream::connect(&socket).await.is_ok() {
        return Err(format!("{} is in use by another engine", socket.display()));
    }
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    let open = std::fs::Permissions::from_mode(0o666);
    std::fs::set_permissions(&socket, open).map_err(|e| format!("{}: {e}", socket.display()))?;

    let callers = callers(env("KERMANICH_CALLERS"))?;
    let clock = Arc::new(|| SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64));
    let engine = Arc::new(Aws::new(Arc::new(transport), clock, budget(run.join("budget.sock")), most));
    eprintln!(
        "kermanich-engine-aws: {} types, version {}, listening on {}",
        package.kinds().count(),
        package.head.version,
        socket.display()
    );
    if let Some(why) = engine.client.locked() {
        eprintln!("kermanich-engine-aws: reads only: {why}");
    }
    let serve = wire::serve(listener, move |who, r: engine::Request, _| {
        let (engine, allowed) = (engine.clone(), callers.contains(&who.uid()));
        async move {
            if !allowed {
                return Err(Fault::new("Forbidden", "this user may not ask the engine"));
            }
            engine::answer(&*engine, r).await
        }
    });
    let mut stop = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| e.to_string())?;
    tokio::select! {
        e = serve => e.map_err(|e| e.to_string()),
        _ = stop.recv() => Ok(()),
    }
}

/// Asks the core before each call. If the core does not answer, one call a second is made: slow
/// enough to do no harm, and calls that already run can be followed to their end.
fn budget(socket: PathBuf) -> Budget {
    let alone = Arc::new(tokio::sync::Mutex::new(()));
    Arc::new(move |r: BudgetRequest| {
        let (socket, alone) = (socket.clone(), alone.clone());
        Box::pin(async move {
            let wait = matches!(r, BudgetRequest::Take { .. });
            if ask(&socket, &r).await.is_none() && wait {
                let _turn = alone.lock().await;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        })
    })
}
async fn ask(socket: &Path, r: &BudgetRequest) -> Option<BudgetReply> {
    wire::call(socket, r).await.ok()
}

/// User IDs that may call: the list in the setting, or the user `kermanich` and ourselves.
fn callers(setting: Option<String>) -> Result<Vec<u32>, String> {
    if let Some(s) = setting {
        let ids = s.split(',').map(|u| u.trim().parse::<u32>()).collect::<Result<_, _>>();
        return ids.map_err(|_| "KERMANICH_CALLERS is not a list of user IDs".into());
    }
    let mut ids: Vec<u32> = std::fs::read_to_string("/etc/passwd")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut f = l.split(':');
            (f.next()? == "kermanich").then(|| f.nth(1)?.parse().ok()).flatten()
        })
        .collect();
    if let Ok(own) = std::fs::metadata("/proc/self") {
        ids.push(std::os::unix::fs::MetadataExt::uid(&own));
    }
    Ok(ids)
}
