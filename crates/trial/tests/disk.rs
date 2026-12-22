//! `Volume` with the class `aws`: a disk of EBS that follows its program, in a simulated account. The agents
//! of the machines are played here, with what `kermanich-node` promises. After every step it is checked that
//! no two machines can write to a disk, and that nothing which was written is ever gone.
#[path = "common/bench.rs"]
#[allow(dead_code)]
mod bench;
use bench::{Bench, REGION, TARGET, minutes};
use kermanich_aws_sim::Settings;
use kermanich_control::{
    builtin::aws::volume::{ATTACHMENT, DISK, order},
    db::{CopyRow, OpKind, OpRow, VolumeRow},
    nodes::{MachineRow, NodeState},
};
use kermanich_model::{Id, Loss, Value};
use kermanich_proto::node::{EBS, ENCRYPTS, Phase, VolumeIs, VolumeWant};
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, BTreeSet};

const INSTANCE: &str = "AWS::EC2::Instance";
const DATA: &str = "kind: Volume\nname: data\nspec:\n  class: aws\n  size: 10Gi\n";
const APP: &str = "---\nkind: Service\nname: app\nspec:\n  copies: 1\n  pod:\n    containers:\n      main:\n        image: r.example/app@sha256:0000000000000000000000000000000000000000000000000000000000000000\n        resources: {cpu: 100m, memory: 100Mi}\n  uses: [{ref: Volume/data, at: /data}]\n";

/// The machines of a test: which of them run, and what their agents have done.
#[derive(Default)]
struct Fleet {
    instances: BTreeMap<u8, String>,
    /// Machines whose agent does not answer, although they may run.
    deaf: BTreeSet<u8>,
    /// Disk and machine where it is mounted.
    mounted: BTreeSet<(String, u8)>,
    /// Disks with something on them.
    written: BTreeSet<String>,
    made: Vec<String>,
}
impl Fleet {
    async fn new(b: &Bench, zones: &[&str]) -> Fleet {
        let mut f = Fleet::default();
        for (i, z) in zones.iter().enumerate() {
            let n = i as u8 + 1;
            let zone = format!("{REGION}{z}");
            let id = b.sim.make(REGION, INSTANCE, json!({"AvailabilityZone": zone})).unwrap();
            f.instances.insert(n, id.clone());
            b.machine(n, NodeState::Ready, |m, h| {
                m.labels.insert("zone".into(), zone.clone());
                m.labels.insert("ec2-instance".into(), id.clone());
                h.features = [EBS, ENCRYPTS].map(String::from).to_vec();
            })
            .await;
        }
        f
    }
    fn number(&self, node: &Id) -> u8 {
        *self.instances.keys().find(|n| Bench::node(**n) == *node).expect("a machine of the test")
    }
    /// One look of every agent that answers.
    async fn tick(&mut self, b: &Bench) {
        let v = b.life.view();
        let off = |n: u8| b.sim.machine_state(REGION, &self.instances[&n]) != "running";
        let gone: Vec<(String, u8)> = self.mounted.iter().filter(|m| off(m.1)).cloned().collect();
        gone.iter().for_each(|m| _ = self.mounted.remove(m));
        let mut tx = b.life.db.tx("agents");
        for mut c in v.rows::<CopyRow>("") {
            let n = self.number(&c.node);
            if c.is_over() || self.deaf.contains(&n) || off_or(b, &self.instances[&n]) {
                continue;
            }
            let disks: Vec<String> = c.volumes.iter().filter_map(|i| disk(&v.row(i.as_str())?)).collect();
            let old = c.clone();
            if c.stop.is_some() {
                disks.iter().for_each(|d| _ = self.mounted.remove(&(d.clone(), n)));
                (c.phase, c.ready) = (Some(Phase::Gone), false);
            } else {
                let there = |d: &String| b.sim.disk_at(REGION, d).as_ref() == Some(&self.instances[&n]);
                let ready = c.volumes.iter().filter_map(|i| v.row::<VolumeRow>(i.as_str())).all(|r| {
                    matches!(order(&v, &r), Some(VolumeWant::Attached { .. }))
                        && r.node == c.node
                        && ready(&r)
                });
                if ready && disks.iter().all(there) {
                    self.mounted.extend(disks.iter().map(|d| (d.clone(), n)));
                    self.written.extend(disks);
                    (c.phase, c.ready) = (Some(Phase::Running), true);
                    c.ready_since = if c.ready_since == 0 { tx.now } else { c.ready_since };
                }
            }
            if c != old {
                tx.put(c);
            }
        }
        for r in v.rows::<VolumeRow>("") {
            let n = self.number(&r.node);
            let answered = r.state.is_some_and(|(o, s)| o == r.order && s != VolumeIs::Failed);
            if answered || self.deaf.contains(&n) || off_or(b, &self.instances[&n]) {
                continue;
            }
            let mut new = r.clone();
            let said = match order(&v, &r) {
                Some(VolumeWant::Released) => {
                    let d = disk(&r).unwrap_or_default();
                    if self.mounted.contains(&(d, n)) { VolumeIs::Failed } else { VolumeIs::Released }
                }
                Some(VolumeWant::Attached { disk: d, first, bytes, .. }) => {
                    let at = b.sim.disk_at(REGION, &d);
                    let real = b.real(DISK).into_iter().find(|o| o.id == d);
                    let size = real.map_or(0, |o| o.model["Size"].as_u64().unwrap() << 30);
                    match () {
                        () if at.as_ref() != Some(&self.instances[&n]) || size < bytes + (16 << 20) => {
                            VolumeIs::Failed
                        }
                        () if self.made.contains(&d) => VolumeIs::Ready,
                        () if first => {
                            self.made.push(d);
                            VolumeIs::Ready
                        }
                        () => VolumeIs::Missing,
                    }
                }
                x => panic!("an order that this agent does not know: {x:?}"),
            };
            kermanich_control::builtin::volume::reported(&mut new, r.order, said, "");
            tx.put(new);
        }
        let _ = b.life.db.commit(tx).await; // A conflict: the next look.
        for d in b.real(DISK) {
            let on: Vec<u8> = self.mounted.iter().filter(|m| m.0 == d.id).map(|m| m.1).collect();
            b.sim.mounted(REGION, &d.id, !on.is_empty());
            assert!(on.len() < 2, "two machines write to {}: {on:?}", d.id);
        }
        for (d, n) in &self.mounted {
            let at = b.sim.disk_at(REGION, d);
            assert_eq!(at.as_ref(), Some(&self.instances[n]), "{d} was taken from a machine that used it");
        }
        for d in &self.written {
            assert!(b.real(DISK).iter().any(|o| o.id == *d), "{d} is gone, with its content");
        }
    }
    async fn until(&mut self, b: &Bench, what: &str, limit: u64, f: impl Fn(&Bench, &Fleet) -> bool) {
        for _ in 0..limit * 60 {
            self.tick(b).await;
            if f(b, self) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        let ops: Vec<String> =
            asked(b).into_iter().map(|o| format!("{} {}: {:?}", o.label, o.step, o.loses)).collect();
        panic!("{what}: not after {limit} minutes\n{}\nasked: {ops:#?}\n{:#?}", b.state(), rows(b));
    }
    async fn pass(&mut self, b: &Bench, m: u64) {
        for _ in 0..m * 60 {
            self.tick(b).await;
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
    /// The machine is not heard any more, as `failure::turn` writes it. Whether it runs is another matter.
    async fn lose(&mut self, b: &Bench, n: u8) {
        self.deaf.insert(n);
        b.machine(n, NodeState::Lost, |_, _| ()).await;
    }
    /// What `kermanich node confirm-dead` writes.
    async fn confirm_dead(&self, b: &Bench, n: u8) {
        let dead = json!({"boot": "1", "by": "tester", "reason": "off", "at": 1});
        b.machine(n, NodeState::Lost, |m, _| m.dead = serde_json::from_value(dead.clone()).ok()).await;
        let mut tx = b.life.db.tx("tester");
        for c in b.life.view().rows::<CopyRow>("").into_iter().filter(|c| c.node == Bench::node(n)) {
            tx.put(CopyRow { lost: true, reason: "NodeDead".into(), ..c });
        }
        b.life.db.commit(tx).await.unwrap();
    }
}
fn off_or(b: &Bench, instance: &str) -> bool {
    b.sim.machine_state(REGION, instance) != "running"
}
fn disk(r: &VolumeRow) -> Option<String> {
    match &r.want {
        VolumeWant::Attached { disk, .. } if !disk.is_empty() => Some(disk.clone()),
        _ => None,
    }
}
fn ready(r: &VolumeRow) -> bool {
    r.state == Some((r.order, VolumeIs::Ready))
}
fn rows(b: &Bench) -> Vec<VolumeRow> {
    b.life.view().rows("")
}
fn asked(b: &Bench) -> Vec<OpRow> {
    let open = |o: &OpRow| matches!(o.kind, OpKind::Permit { at: None });
    b.life.view().rows::<OpRow>("").into_iter().filter(open).collect()
}
fn runs_on(b: &Bench) -> Option<u8> {
    let all = b.life.view().rows::<CopyRow>("");
    let c = all.into_iter().find(|c| c.ready && !c.is_over())?;
    (1..9).find(|n| Bench::node(*n) == c.node)
}
async fn sign(b: &Bench, step: &str) {
    let all: Vec<OpRow> = asked(b).into_iter().filter(|o| o.step == step).collect();
    assert!(!all.is_empty(), "nobody asks for `{step}`\n{}", b.state());
    for o in all {
        b.life.permit(&o.label).await.unwrap();
    }
}
/// Signs what the brake for many deletes asks about this object, until it is gone.
async fn signs_until_gone(b: &Bench, f: &mut Fleet, label: &str) {
    for _ in 0..20 * 60 {
        if b.life.object(label).is_none() {
            return;
        }
        for o in asked(b).into_iter().filter(|o| o.label == label) {
            let _ = b.life.permit(&o.label).await;
        }
        f.tick(b).await;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    panic!("{label} stays\n{}", b.state());
}
fn both() -> String {
    format!("{DATA}{APP}")
}
fn calls(b: &Bench, action: &str) -> usize {
    b.sim.log().iter().filter(|e| e.action == action && e.status == 200).count()
}

#[tokio::test(start_paused = true)]
async fn it_follows_its_program_when_a_machine_is_emptied() {
    let b = Bench::new(Settings { read_lag: 20_000, lose_answer: 0.02, ..Settings::default() });
    let mut f = Fleet::new(&b, &["a", "a", "b"]).await;
    let p = b.plan(&both()).await.unwrap();
    assert_eq!(
        p.lines.iter().filter(|l| l.object.starts_with("AWS::EC2::Volume")).count(),
        2,
        "{:?}",
        p.lines
    );
    b.apply(&both()).await;
    f.until(&b, "the program runs", 20, |b, _| runs_on(b).is_some()).await;
    let real = b.real(DISK).pop().unwrap();
    // 10 GiB of content and 16 MiB for LUKS.
    assert_eq!((&real.model["Size"], &real.model["VolumeType"]), (&json!(11), &json!("gp3")));

    // Often enough that every machine of the zone had it, and never the one in another zone.
    let zone = real.model["AvailabilityZone"].as_str().unwrap().to_owned();
    for _ in 0..3 {
        let from = runs_on(&b).unwrap();
        b.drain(from, true).await;
        if zone.ends_with('b') {
            f.pass(&b, 10).await;
            assert!(b.state().contains("is not in the zone"), "{}", b.state());
            b.drain(from, false).await;
            f.until(&b, "it is back", 10, |b, _| runs_on(b) == Some(from)).await;
            continue;
        }
        f.until(&b, "it runs elsewhere", 20, |b, _| runs_on(b).is_some_and(|n| n != from)).await;
        b.drain(from, false).await;
        f.pass(&b, 5).await;
    }
    assert_eq!((f.made.len(), b.real(DISK).len(), calls(&b, "StopInstances")), (1, 1, 0));
    assert!(asked(&b).is_empty(), "a move that hurts nobody needs no signature: {:?}", asked(&b));
}

#[tokio::test(start_paused = true)]
async fn it_leaves_a_silent_machine_only_with_proof() {
    let b = Bench::new(Settings { lose_answer: 0.02, ..Settings::default() });
    let mut f = Fleet::new(&b, &["a", "a"]).await;
    b.apply(&both()).await;
    f.until(&b, "the program runs", 20, |b, _| runs_on(b).is_some()).await;
    let from = runs_on(&b).unwrap();
    let real = rows(&b)[0].clone();
    f.lose(&b, from).await;
    // Time is no proof, and neither is silence.
    f.pass(&b, 180).await;
    assert_eq!(rows(&b)[0].node, real.node, "{}", b.state());
    assert_eq!(b.sim.disk_at(REGION, &disk(&real).unwrap()), Some(f.instances[&from].clone()));
    // Neither is the word of a person: the machine goes on writing.
    f.confirm_dead(&b, from).await;
    f.until(&b, "somebody is asked", 20, |b, _| asked(b).iter().any(|o| o.step == "stop-machine")).await;
    let ask = asked(&b).pop().unwrap();
    assert!(
        ask.loses[0].contains(&f.instances[&from]) && ask.loses[0].contains(&format!("m{from}")),
        "{ask:?}"
    );
    f.pass(&b, 60).await;
    assert_eq!(b.sim.disk_at(REGION, &disk(&real).unwrap()), Some(f.instances[&from].clone()));
    assert_eq!(calls(&b, "StopInstances"), 0, "nobody has signed");
    sign(&b, "stop-machine").await;
    f.until(&b, "it runs elsewhere", 30, |b, _| runs_on(b).is_some_and(|n| n != from)).await;
    assert_eq!(b.sim.machine_state(REGION, &f.instances[&from]), "stopped");
    assert_eq!((f.made.len(), b.real(DISK).len()), (1, 1));

    // It comes back. Nothing of its old state gives it the disk again.
    b.sim.machine(REGION, &f.instances[&from], "running");
    f.deaf.clear();
    b.machine(from, NodeState::Ready, |m, _| m.dead = None).await;
    f.pass(&b, 30).await;
    assert_ne!(runs_on(&b), Some(from));
}

#[tokio::test(start_paused = true)]
async fn a_machine_that_is_off_already_needs_no_stop() {
    for word in ["stopped", "terminated"] {
        let b = Bench::new(Settings::default());
        let mut f = Fleet::new(&b, &["a", "a"]).await;
        b.apply(&both()).await;
        f.until(&b, "the program runs", 20, |b, _| runs_on(b).is_some()).await;
        let from = runs_on(&b).unwrap();
        f.lose(&b, from).await;
        b.sim.machine(REGION, &f.instances[&from], word);
        f.confirm_dead(&b, from).await;
        f.until(&b, "it runs elsewhere", 20, |b, _| runs_on(b).is_some_and(|n| n != from)).await;
        assert_eq!((calls(&b, "StopInstances"), f.made.len()), (0, 1), "{word}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_machine_that_aws_does_not_find_proves_nothing() {
    let b = Bench::new(Settings::default());
    let mut f = Fleet::new(&b, &["a", "a"]).await;
    b.apply(&both()).await;
    f.until(&b, "the program runs", 20, |b, _| runs_on(b).is_some()).await;
    let from = runs_on(&b).unwrap();
    let d = disk(&rows(&b)[0]).unwrap();
    f.lose(&b, from).await;
    let model = b.real(INSTANCE).into_iter().find(|o| o.id == f.instances[&from]).unwrap().model;
    // The answer of AWS is wrong for a while. The attachment is still there.
    assert!(b.sim.erase(REGION, INSTANCE, &f.instances[&from]));
    f.confirm_dead(&b, from).await;
    f.mounted.clear(); // The simulation cannot say any more what it does.
    f.pass(&b, 120).await;
    assert_eq!(b.sim.disk_at(REGION, &d), Some(f.instances[&from].clone()), "{}", b.state());
    assert!(b.state().contains("cannot find out whether the machine"), "{}", b.state());
    drop(model);
}

#[tokio::test(start_paused = true)]
async fn it_grows_and_waits_when_aws_allows_no_more_changes() {
    let b = Bench::new(Settings { slow: 0.1, ..Settings::default() });
    let mut f = Fleet::new(&b, &["a"]).await;
    let with = |n: u32| both().replace("10Gi", &format!("{n}Gi"));
    b.apply(&with(10)).await;
    f.until(&b, "the program runs", 20, |b, _| runs_on(b).is_some()).await;
    let size = |b: &Bench| b.real(DISK)[0].model["Size"].as_u64().unwrap();
    let uses = |b: &Bench| match rows(b)[0].want {
        VolumeWant::Attached { bytes, .. } if ready(&rows(b)[0]) => bytes >> 30,
        _ => 0,
    };
    for n in 11..15 {
        b.apply(&with(n)).await;
        f.until(&b, "it has grown", 30, |b, _| uses(b) == u64::from(n) && size(b) == u64::from(n) + 1).await;
    }
    b.apply(&with(20)).await;
    f.until(&b, "it says why", 60, |b, _| b.state().contains("four changes of one disk in 24 hours")).await;
    assert_eq!((size(&b), runs_on(&b)), (15, Some(1)), "the program goes on");
    f.until(&b, "it has grown in the end", 28 * 60, |b, _| uses(b) == 20).await;
    let e = b.plan(&with(9)).await.expect_err("smaller");
    assert!(e.contains("size"), "{e}");
}

#[tokio::test(start_paused = true)]
async fn a_delete_needs_two_signatures_and_can_be_taken_back() {
    let b = Bench::new(Settings::default());
    let mut f = Fleet::new(&b, &["a", "a"]).await;
    b.apply(&both()).await;
    f.until(&b, "the program runs", 20, |b, _| runs_on(b).is_some()).await;
    let p = b.life.apply(&b.empty(), TARGET).await.unwrap();
    assert!(p.lines.iter().any(|l| l.loss != Loss::Nothing), "{:?}", p.lines);
    // Everything of the target goes, which the brake for many deletes asks about.
    signs_until_gone(&b, &mut f, "Service/app").await;
    f.until(&b, "the first question", 20, |b, _| asked(b).iter().any(|o| o.step == "trash")).await;
    f.pass(&b, 60).await;
    assert_eq!(b.real(DISK).len(), 1);
    sign(&b, "trash").await;
    signs_until_gone(&b, &mut f, &format!("{ATTACHMENT}/data")).await;
    f.until(&b, "it is off its machine", 20, |b, _| b.real(ATTACHMENT).is_empty()).await;
    f.pass(&b, 60 * 24).await;
    assert_eq!(b.real(DISK).len(), 1, "it is kept for seven days");

    // Back, with its content.
    b.apply(&both()).await;
    f.until(&b, "the program runs again", 20, |b, _| runs_on(b).is_some()).await;
    assert_eq!((f.made.len(), b.real(DISK).len()), (1, 1));

    b.life.apply(&b.empty(), TARGET).await.unwrap();
    signs_until_gone(&b, &mut f, "Service/app").await;
    f.until(&b, "the first question again", 20, |b, _| asked(b).iter().any(|o| o.step == "trash")).await;
    sign(&b, "trash").await;
    signs_until_gone(&b, &mut f, &format!("{ATTACHMENT}/data")).await;
    f.pass(&b, 60 * 24 * 7 + 120).await;
    assert_eq!(b.real(DISK).len(), 1, "nobody has signed the end");
    let end: Vec<OpRow> = asked(&b).into_iter().filter(|o| o.label == format!("{DISK}/data")).collect();
    assert_eq!(end.len(), 1, "{}", b.state());
    f.written.clear();
    b.life.permit(&end[0].label).await.unwrap();
    f.until(&b, "everything is gone", 60, |b, _| b.real(DISK).is_empty() && b.life.of(&b.id).is_empty())
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_blank_disk_is_never_taken_for_the_old_one() {
    let b = Bench::new(Settings::default());
    let mut f = Fleet::new(&b, &["a"]).await;
    b.apply(&both()).await;
    f.until(&b, "the program runs", 20, |b, _| runs_on(b).is_some()).await;
    // Somebody deletes the disk in the console. A new one with the same name is not the same disk.
    let old = b.real(DISK)[0].id.clone();
    f.written.clear();
    f.mounted.clear();
    let at = b.real(ATTACHMENT)[0].id.clone();
    assert!(b.sim.erase(REGION, ATTACHMENT, &at) && b.sim.erase(REGION, DISK, &old));
    let mut tx = b.life.db.tx("agents");
    for c in b.life.view().rows::<CopyRow>("") {
        tx.put(CopyRow { phase: Some(Phase::Gone), ready: false, ..c });
    }
    b.life.db.commit(tx).await.unwrap();
    let asks = |b: &Bench| {
        let all = b.life.view().rows::<OpRow>("");
        all.iter().any(|o| matches!(&o.kind, OpKind::Question { code, .. } if code == "DataMissing"))
    };
    f.until(&b, "a person is asked", 60 * 30, |b, _| asks(b)).await;
    f.pass(&b, 60).await;
    assert_eq!(f.made, [old], "nobody made a new file system");
}

#[tokio::test(start_paused = true)]
async fn mistakes_are_found_in_the_plan() {
    let b = Bench::new(Settings::default());
    let _f = Fleet::new(&b, &["a"]).await;
    for (more, why) in [
        ("  snapshots: {every: 1h, keep: 1d}\n", "are not made for the class aws"),
        ("  from: Volume/x@2026-12-21T10:00:00Z\n", "snapshots of local disks"),
        ("  aws: {type: io2}\n", "is required for io2"),
        ("  aws: {type: st1}\n", "125 to 16384"),
        ("  aws: {iops: 100}\n", "3000 to 80000"),
        ("  aws: {type: gp2, throughput: 200}\n", "cannot be chosen for gp2"),
    ] {
        let e = b.plan(&format!("{DATA}{more}")).await.expect_err(why);
        assert!(e.contains(why), "{e}");
    }
    let e = b.life.plan(&b.files_with(DATA, false), TARGET).await.unwrap_err();
    assert!(e.contains("does not say in which account"), "{e}");
}

#[tokio::test(start_paused = true)]
async fn without_labels_nothing_is_made() {
    let b = Bench::new(Settings::default());
    b.machine(1, NodeState::Ready, |_, h| h.features = [EBS, ENCRYPTS].map(String::from).to_vec()).await;
    b.apply(DATA).await;
    b.until("it says what is missing", minutes(5), |b| b.state().contains("has no label ec2-instance")).await;
    assert!(b.real(DISK).is_empty() && b.life.view().rows::<MachineRow>("").len() == 1);
    let _ = (Value::Null, Json::Null);
}

/// Machines are emptied, fall silent, are switched off and come back in any order, while answers get lost
/// and the core restarts. The rules are checked in every look of `Fleet::tick`.
#[tokio::test(start_paused = true)]
async fn whatever_happens_only_one_machine_writes() {
    let mut b = Bench::new(Settings {
        read_lag: 30_000,
        lose_answer: 0.05,
        server_error: 0.02,
        ..Settings::default()
    });
    let mut f = Fleet::new(&b, &["a", "a", "a"]).await;
    let mut rng = fastrand::Rng::with_seed(bench::seed());
    b.apply(&both()).await;
    f.until(&b, "the program runs", 60, |b, _| runs_on(b).is_some()).await;
    for _ in 0..25 {
        let n = rng.u8(1..=3);
        match rng.u8(0..7) {
            0 => b.drain(n, true).await,
            1 => b.drain(n, false).await,
            2 if f.deaf.is_empty() => f.lose(&b, n).await,
            3 => {
                let id = f.instances[&n].clone();
                f.lose(&b, n).await;
                b.sim.machine(REGION, &id, "stopped");
            }
            4 => {
                for n in f.deaf.clone() {
                    f.confirm_dead(&b, n).await;
                }
            }
            5 => {
                for o in asked(&b).into_iter().filter(|o| o.step == "stop-machine") {
                    let _ = b.life.permit(&o.label).await;
                }
            }
            _ => b = b.restart(),
        }
        f.pass(&b, rng.u64(1..15)).await;
        if rng.bool() {
            // Everybody comes back.
            for (n, id) in f.instances.clone() {
                if ["stopped", "running"].contains(&b.sim.machine_state(REGION, &id).as_str()) {
                    b.sim.machine(REGION, &id, "running");
                    f.deaf.remove(&n);
                    b.machine(n, NodeState::Ready, |m, _| (m.dead, m.drain) = (None, None)).await;
                }
            }
            f.pass(&b, rng.u64(1..15)).await;
        }
    }
    for (n, id) in f.instances.clone() {
        b.sim.machine(REGION, &id, "running");
        f.deaf.remove(&n);
        b.machine(n, NodeState::Ready, |m, _| (m.dead, m.drain) = (None, None)).await;
    }
    f.until(&b, "it runs in the end", 120, |b, _| runs_on(b).is_some()).await;
    assert_eq!((f.made.len(), b.real(DISK).len()), (1, 1));
}
