//! What holds the memory when a cell has many cloud objects: the simulated account and its log, the store
//! (here in memory, on a machine on the disk), or the core. Each is dropped by itself and the difference counts.
//! `N=50000 cargo test --release -p kermanich-aws-trial --test bytes -- --ignored --nocapture`
use kermanich_aws_sim::Settings;
use kermanich_aws_trial::{Options, Trial};
use serde_json::json;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
    time::Duration,
};

static USED: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
struct Counted;
#[global_allocator]
static MEMORY: Counted = Counted;
// SAFETY: every call goes unchanged to the system's allocator; only sizes are counted here.
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let now = USED.fetch_add(l.size(), Relaxed) + l.size();
        PEAK.fetch_max(now, Relaxed);
        assert!(now < 3 << 30, "more than 3 GiB");
        // SAFETY: the caller keeps the same promises to us.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        USED.fetch_sub(l.size(), Relaxed);
        // SAFETY: `p` came from `System` with this layout.
        unsafe { System.dealloc(p, l) }
    }
}

const REGION: &str = "eu-north-1";
const LOGS: &str = "AWS::Logs::LogGroup";
async fn minutes(n: u64) {
    tokio::time::sleep(Duration::from_secs(60 * n)).await;
}

#[tokio::test(start_paused = true)]
#[ignore = "a measurement"]
async fn who_holds_the_memory() {
    let n: usize = std::env::var("N").map_or(5_000, |n| n.parse().unwrap());
    let o = Options { region: REGION.into(), seed: 12, creates: 0, kill_within: 1, real: None };
    let mut t = Trial::new(o, Settings::default()).unwrap();
    let mut last = USED.load(Relaxed);
    let mut say = |what: &str| {
        let now = USED.load(Relaxed);
        let each = (now as i64 - last as i64) / n as i64;
        let most = PEAK.swap(now, Relaxed).saturating_sub(last) / n;
        println!("{what:34} {each:+7} bytes for each, {:5} MiB in all, peak {most}", now >> 20);
        last = now;
    };
    let sim = t.sim.clone().unwrap();
    for i in 0..n {
        let m = json!({"LogGroupName": format!("/many/{i:06}"), "RetentionInDays": 7});
        sim.make(REGION, LOGS, m).unwrap();
    }
    say("account");
    sim.settings(|s| s.rate = 5.0);
    minutes(2).await;
    let life = t.machine.start();
    for part in 0..n.div_ceil(10_000) {
        let head = format!(
            "target: {}\ninstallation: {}\nnamespace: /test{part}\naws:\n  account: \"{}\"\n  region: {REGION}\n  manage: false\n",
            t.machine.world.id(),
            t.run,
            t.machine.place.account
        );
        let mut files = vec![("targets/test/target.yaml".to_owned(), head.into_bytes())];
        let all: Vec<usize> = (part * 10_000..((part + 1) * 10_000).min(n)).collect();
        for (f, some) in all.chunks(500).enumerate() {
            let docs: Vec<String> = some
                .iter()
                .map(|i| {
                    let name = format!("/many/{i:06}");
                    format!("kind: {LOGS}\nname: n{i:06}\nadopt: {name}\nspec:\n  LogGroupName: {name}\n  RetentionInDays: 7\n")
                })
                .collect();
            files.push((format!("targets/test/f{f}.yaml"), docs.join("---\n").into_bytes()));
        }
        life.apply(&files, "targets/test").await.unwrap();
    }
    say("core, log and store: applied");
    let start = tokio::time::Instant::now();
    while !life.view().all_objects().iter().all(|o| o.is_ready()) {
        minutes(10).await;
        assert!(start.elapsed().as_secs() < 48 * 3600, "not ready after two days");
    }
    say("  adopted");
    // `EARLY=1`: who holds what is only there for a while.
    if std::env::var("EARLY").is_err() {
        minutes(24 * 60).await;
        say("  a day of looks");
    }
    // `HOLD=1`: time for `malloc_history <pid> -callTree` with `MallocStackLogging=1`.
    if std::env::var("HOLD").is_ok() {
        std::thread::sleep(Duration::from_secs(3600));
    }
    drop(life);
    minutes(1).await;
    say("core dropped");
    t.machine.store = Default::default();
    say("store dropped");
    println!("the account's log has {} entries", sim.log().len());
    drop((t, sim));
    minutes(1).await;
    say("account and log dropped");
}
