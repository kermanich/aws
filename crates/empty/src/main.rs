//! `kermanich-aws-empty`: removes what test runs left in an account. Without `--delete` it only looks.
use clap::{ArgGroup, Parser};
use kermanich_aws_empty::{Runs, empty, key_file};
use kermanich_aws_wire::{Transport, http::Http};
use kermanich_engine_aws::Aws;
use kermanich_proto::cloud::{Credential, InCloud, Place, Urgency};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Parser)]
#[command(about = "Removes everything that carries the mark of a test run, and nothing else")]
#[command(group(ArgGroup::new("which").required(true).args(["run", "older_than_hours"])))]
struct Args {
    /// The account must be this one, or nothing happens
    #[arg(long)]
    account: String,
    #[arg(long)]
    region: String,
    /// One run, such as trial-1790000000
    #[arg(long)]
    run: Option<String>,
    /// Every run that started longer ago than this. For a timer
    #[arg(long)]
    older_than_hours: Option<u64>,
    /// File with the key: key ID, space, secret, and a session token if there is one
    #[arg(long)]
    key: PathBuf,
    /// Delete. Without it the program only says what it would delete
    #[arg(long)]
    delete: bool,
    /// Address of a simulated AWS on this machine
    #[arg(long)]
    simulation: Option<String>,
    /// Types package list, as for the engine. Without it: the one of this machine, or `aws.types` beside this program
    #[arg(long)]
    types: Option<PathBuf>,
    #[arg(long, default_value_t = 60)]
    minutes: u64,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Args::parse()).await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(2),
        Err(e) => {
            eprintln!("kermanich-aws-empty: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Is the account empty now?
async fn run(a: Args) -> Result<bool, String> {
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let runs = match (a.run, a.older_than_hours) {
        (Some(r), _) if Runs::number(&r).is_none() => {
            return Err(format!("{r} is no test run. Their names are trial-<number>"));
        }
        (Some(r), _) => Runs::One(r),
        (None, Some(h)) => Runs::Before((now() / 1000).saturating_sub(h.saturating_mul(3600))),
        _ => return Err("name a run or an age".into()),
    };
    let here = std::env::current_exe().map_err(|e| e.to_string())?;
    let types = match &a.types {
        Some(t) => kermanich_types::install_from(t),
        None => kermanich_types::install_here(Path::new("/etc/kermanich"), here.parent().unwrap_or(&here)),
    };
    if types?.is_empty() {
        return Err(
            "no types of AWS are installed: put aws.types beside this program, or name `--types`".into()
        );
    }
    let transport: Arc<dyn Transport> = match &a.simulation {
        Some(url) => Arc::new(Http::simulation(url)?),
        None => Arc::new(Http::real()?),
    };
    let aws = Aws::new(transport, Arc::new(now), Arc::new(|_| Box::pin(async {})), 0);
    if a.delete
        && let Some(why) = aws.client.locked()
    {
        return Err(why.into());
    }
    let (key_id, secret, session) = key_file(&a.key)?;
    let c = InCloud {
        place: Place { cloud: "aws".into(), account: a.account.clone(), region: a.region },
        target: String::new(),
        manage: a.delete,
        correct: false,
        credential: Some(Credential { key_id, secret, session, expires: u64::MAX, name: "empty".into() }),
        urgency: Urgency::PersonWaits,
    };
    let who = aws.client.account(&c).await.map_err(|e| e.to_string())?;
    if who != a.account {
        return Err(format!("the key belongs to account {who}, and not to {}", a.account));
    }
    let r = empty(&aws, &c, &runs, !a.delete, Duration::from_secs(a.minutes * 60))
        .await
        .map_err(|e| e.to_string())?;
    r.deleted.iter().for_each(|(k, i)| println!("deleted  {k} {i}"));
    r.waiting
        .iter()
        .for_each(|k| println!("waits    key {k}: AWS deletes it after 7 days, and it costs nothing"));
    r.left.iter().for_each(|(w, why)| println!("left     {w}: {why}"));
    r.others
        .iter()
        .for_each(|(k, i)| println!("COSTS    {k} {i}: carries no mark of these runs, not touched"));
    println!("{} deleted, {} left, {} others cost money", r.deleted.len(), r.left.len(), r.others.len());
    Ok(r.left.is_empty())
}
