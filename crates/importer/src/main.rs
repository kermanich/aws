//! `kermanich-aws-types`: makes the type package, checks the data list, and takes down reviews.
use clap::{Parser, Subcommand};
use kermanich_aws_types::{build, data::DataList, default_schemas, schemas};
use kermanich_types::package::Package;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::PathBuf, process::ExitCode};

#[derive(Parser)]
#[command(about = "Type packages for AWS")]
struct Args {
    #[command(subcommand)]
    what: What,
}
#[derive(Subcommand)]
enum What {
    /// Makes a package from the schemas and prints its hash
    Build {
        #[arg(long)]
        schemas: Option<PathBuf>,
        #[arg(long, default_value = "data-types.yaml")]
        data: PathBuf,
        #[arg(long, default_value = "aws.types")]
        to: PathBuf,
        /// Fails if a type has no entry in the data list. For releases.
        #[arg(long)]
        release: bool,
        /// What the package calls itself. Otherwise the day of today
        #[arg(long)]
        version: Option<String>,
    },
    /// Shows what another package changes for some kinds, or for all
    Compare { old: PathBuf, new: PathBuf, kinds: Vec<String> },
    /// Names the types of AWS that have no entry in the data list. No failure: they count as holding data, and in a real
    /// account nothing is written to them
    New {
        #[arg(long)]
        schemas: Option<PathBuf>,
        #[arg(long, default_value = "data-types.yaml")]
        data: PathBuf,
    },
    /// Shows which groups of the data list a person has reviewed
    Reviews {
        #[arg(long, default_value = "data-types.yaml")]
        data: PathBuf,
    },
    /// Writes down that a person has read a group of the data list. Only for people
    Reviewed {
        #[arg(long)]
        group: String,
        #[arg(long)]
        by: String,
        #[arg(long, default_value = "data-types.yaml")]
        data: PathBuf,
    },
}

fn run(a: Args) -> Result<(), String> {
    let read = |p: &PathBuf| std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()));
    match a.what {
        What::Build { schemas: from, data, to, release, version } => {
            let list = DataList::parse(&data.display().to_string(), &read(&data)?)?;
            let from = from.unwrap_or_else(default_schemas);
            let source = match std::fs::read(&from) {
                Ok(b) => Sha256::digest(b).iter().map(|b| format!("{b:02x}")).collect(),
                Err(_) => from.display().to_string(),
            };
            let version = version.unwrap_or_else(|| jiff::Timestamp::now().strftime("%Y.%m.%d").to_string());
            let b = build(&schemas(&from)?, &list, &version, &source)?;
            if release && !b.missing.is_empty() {
                return Err(format!("not in the data list: {}", b.missing.join(", ")));
            }
            std::fs::write(&to, &b.bytes).map_err(|e| format!("{}: {e}", to.display()))?;
            let p = Package::open(b.bytes).map_err(|e| e.to_string())?;
            println!("{} types, {} usable through Cloud Control", b.types, b.usable);
            println!("{} can only be read:", b.read_only.len());
            b.read_only.iter().for_each(|(k, why)| println!("  {k}: {why}"));
            println!("{} types are not reviewed. Writing to a real account is refused", b.unreviewed);
            println!("not in the data list: {} {}", b.missing.len(), b.missing.join(", "));
            println!("types.yaml:\npackages:\n  - {{file: {}, hash: {}}}", to.display(), p.hash);
        }
        What::New { schemas: from, data } => {
            let list = DataList::parse(&data.display().to_string(), &read(&data)?)?;
            let all = schemas(&from.unwrap_or_else(default_schemas))?;
            let new: Vec<&str> = all.keys().map(String::as_str).filter(|k| !list.has(k)).collect();
            if new.is_empty() {
                println!("all {} types of AWS are in the data list", all.len());
                return Ok(());
            }
            let text = format!(
                "not in data-types.yaml: {}. Each counts as holding data, and is only read in a real account. The next \
                 release needs an entry for each",
                new.join(", ")
            );
            // GitHub shows such a line at the top of the run.
            let on_github = std::env::var("GITHUB_ACTIONS").is_ok_and(|v| v == "true");
            println!("{}{text}", if on_github { "::warning title=New types of AWS::" } else { "" });
        }
        What::Compare { old, new, kinds } => {
            let open = |p: &PathBuf| {
                let b = std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
                Package::open(b).map_err(|e| e.to_string())
            };
            let (old, new) = (open(&old)?, open(&new)?);
            let mut used: BTreeSet<String> = kinds.into_iter().collect();
            if used.is_empty() {
                used = old.kinds().map(str::to_owned).collect();
            }
            for l in kermanich_types::package::changes(&old, &new, &used).map_err(|e| e.to_string())? {
                println!("{} {}: {:?} -> {:?}", l.object, l.path, l.before, l.after);
            }
        }
        What::Reviews { data } => {
            let list = DataList::parse(&data.display().to_string(), &read(&data)?)?;
            for g in &list.groups {
                let state = match &g.review {
                    Some((by, on, _)) if g.is_reviewed() => format!("reviewed by {by} on {on}"),
                    Some(_) => "CHANGED since its review".into(),
                    None => "not reviewed".into(),
                };
                println!("{:5} types  {:45} {state}", g.types.len(), g.name);
            }
        }
        What::Reviewed { group, by, data } => {
            let today = jiff::Timestamp::now().strftime("%Y-%m-%d").to_string();
            let new = DataList::with_review(&read(&data)?, &group, &by, &today)?;
            std::fs::write(&data, new).map_err(|e| format!("{}: {e}", data.display()))?;
            println!("`{group}` is reviewed by {by}");
        }
    }
    Ok(())
}
fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
