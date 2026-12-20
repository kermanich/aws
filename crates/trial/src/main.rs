//! `kermanich-aws-trial`: the final test of build 3. Without `--real` nothing leaves this machine.
use clap::Parser;
use kermanich_aws_empty::key_file;
use kermanich_aws_sim::Settings;
use kermanich_aws_trial::{Options, Real, Trial};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "The final test of build 3 against one account. The default is a simulated one")]
struct Args {
    /// The switch: use this real account, which must be used for nothing else. It costs money.
    #[arg(long, requires = "accounts", requires = "hand")]
    real: Option<String>,
    /// accounts.yaml of the broker, with the roles for the core
    #[arg(long)]
    accounts: Option<PathBuf>,
    /// File with the key of the person who tests: key ID, space, secret
    #[arg(long)]
    hand: Option<PathBuf>,
    #[arg(long, default_value = "eu-north-1")]
    region: String,
    #[arg(long)]
    seed: Option<u64>,
    #[arg(long, default_value_t = 200)]
    creates: usize,
    /// Kills come after 0.2 to this many seconds
    #[arg(long, default_value_t = 20)]
    kill_within: u64,
}

fn main() -> Result<(), String> {
    let a = Args::parse();
    let real = match (a.real, a.accounts, a.hand) {
        (Some(account), Some(f), Some(h)) => {
            let text = std::fs::read(&f).map_err(|e| format!("{}: {e}", f.display()))?;
            let accounts = kermanich_aws_broker::accounts(&f.display().to_string(), &text)?;
            if !accounts.contains_key(&account) {
                return Err(format!("{} does not name {account}", f.display()));
            }
            Some(Real { account, accounts, hand: key_file(&h)? })
        }
        _ => None,
    };
    let simulated = real.is_none();
    let options = Options {
        region: a.region,
        seed: a.seed.unwrap_or_else(|| fastrand::u64(..)),
        creates: a.creates,
        kill_within: a.kill_within,
        real,
    };
    let rt = if simulated {
        // Hours of the simulation pass in seconds.
        tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build()
    } else {
        tokio::runtime::Builder::new_multi_thread().enable_all().build()
    };
    rt.map_err(|e| e.to_string())?.block_on(async { Trial::new(options, Settings::default())?.all().await })
}
