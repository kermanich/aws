//! The final test, all eight points, in a simulated account.
#[path = "common/limit.rs"]
mod limit;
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

/// Everything takes three times as long, readings lag by up to 40 seconds and lists by up to 55, and
/// one call of fifty is lost, from the first minute on.
#[tokio::test(start_paused = true)]
async fn eight_points_in_a_bad_week() {
    let seed = std::env::var("KERMANICH_SEED").ok().and_then(|s| s.parse().ok());
    let seed = seed.unwrap_or_else(|| fastrand::u64(..10_000));
    let o = Options { region: "eu-north-1".into(), seed, creates: 60, kill_within: 60, real: None };
    let bad = Settings {
        read_lag: 40_000,
        list_lag: 55_000,
        slow: 3.0,
        rate: 8.0,
        lose_answer: 0.01,
        lose_request: 0.01,
        ..Settings::default()
    };
    let r = Trial::new(o, bad).unwrap().all().await;
    r.unwrap_or_else(|e| panic!("KERMANICH_SEED={seed}: {e}"));
}
