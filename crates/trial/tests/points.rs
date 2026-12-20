//! The final test, all eight points, in a simulated account.
use kermanich_aws_sim::Settings;
use kermanich_aws_trial::{Options, Trial};

#[tokio::test(start_paused = true)]
async fn eight_points() {
    let seed = std::env::var("KERMANICH_SEED").ok().and_then(|s| s.parse().ok());
    let seed = seed.unwrap_or_else(|| fastrand::u64(..10_000));
    let creates = if cfg!(debug_assertions) { 60 } else { 200 };
    let o = Options { region: "eu-central-1".into(), seed, creates, kill_within: 20, real: None };
    let r = Trial::new(o, Settings::default()).unwrap().all().await;
    r.unwrap_or_else(|e| panic!("KERMANICH_SEED={seed}: {e}"));
}
