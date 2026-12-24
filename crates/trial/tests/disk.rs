//! `Volume` with the class `aws`: a disk of EBS that follows its program, in a simulated account. The agents
//! of the machines are played here, with what `kermanich-node` promises. After every step it is checked that
//! no two machines can write to a disk, and that nothing which was written is ever gone.
#[path = "common/bench.rs"]
#[allow(dead_code)]
mod bench;
use bench::{Bench, REGION, TARGET, minutes};
use kermanich_aws_sim::Settings;
use kermanich_control::{
    builtin::aws::{
        bucket::{BUCKET, POLICY},
        domain::RECORD,
        entry::{BALANCER, LISTENER, TARGETS},
        volume::{ATTACHMENT, DISK, order},
    },
    courier::Courier,
    db::{CopyRow, OpKind, OpRow, Tx, View, VolumeRow},
    nodes::{MachineRow, NodeState},
};
use kermanich_model::{Id, Loss, Object, State, Value};
use kermanich_proto::tls::PublicKey;
use kermanich_proto::{
    BoxFuture, Fault,
    cases::{self, Act, Agent},
    client::Request,
    node::{CoreAt, EBS, ENCRYPTS, Phase, VolumeIs, VolumeOrder, VolumeState, VolumeWant},
    secrets,
};
use serde_json::{Value as Json, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

const INSTANCE: &str = "AWS::EC2::Instance";
const DATA: &str = "kind: Volume\nname: data\nspec:\n  class: aws\n  size: 10Gi\n";
const APP: &str = "---\nkind: Service\nname: app\nspec:\n  copies: 1\n  pod:\n    containers:\n      main:\n        image: r.example/app@sha256:1111111111111111111111111111111111111111111111111111111111111111\n        resources: {cpu: 100m, memory: 100Mi}\n  uses: [{ref: Volume/data, at: /data}]\n";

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
    /// What each agent wrote down about a volume.
    notes: BTreeMap<(u8, Id), Noted>,
    /// The last order that each agent has written down.
    last: BTreeMap<(u8, Id), (u64, VolumeWant)>,
}
/// What an agent remembers of a disk.
#[derive(Default)]
struct Noted {
    /// It was complete here.
    full: bool,
    anew: Vec<Id>,
}
/// What the agent does with an order, as in `ebs.rs`. `kermanich_proto::cases` binds both. `size`: of the disk, if it is
/// attached here. `made`: the disks with a file system.
fn answers(
    n: &mut Noted,
    want: &VolumeWant,
    size: Option<u64>,
    made: &mut Vec<String>,
    used: bool,
    locked: bool,
) -> VolumeIs {
    let (d, bytes, first, anew) = match want {
        VolumeWant::Released if used => return VolumeIs::Failed,
        VolumeWant::Released => return VolumeIs::Released,
        VolumeWant::Attached { disk, bytes, first, anew, .. } => (disk, *bytes, *first, anew),
        x => panic!("an order that this agent does not know: {x:?}"),
    };
    let decided = anew.clone().filter(|a| first && !n.anew.contains(a));
    if let (Some(a), false) = (&decided, used) {
        n.anew.push(a.clone());
        n.full = false;
    }
    if locked || size.is_none_or(|s| s < bytes + (16 << 20)) {
        return VolumeIs::Failed;
    }
    if !made.contains(d) {
        match first && !n.full && !used {
            true => made.push(d.clone()),
            false if used && decided.is_some() => return VolumeIs::Failed,
            false => return VolumeIs::Missing,
        }
    }
    n.full = true;
    n.anew.extend(decided.filter(|a| !n.anew.contains(a)));
    VolumeIs::Ready
}
/// One machine with one disk, for the table.
struct Table {
    notes: Noted,
    order: VolumeOrder,
    made: Vec<String>,
    used: bool,
    locked: bool,
}
impl Agent for Table {
    fn act(&mut self, a: &Act) -> VolumeState {
        match a {
            Act::Hears(o) if o.revision >= self.order.revision => self.order = o.clone(),
            // What it knows is what it wrote down.
            Act::Hears(_) | Act::Restarts => {}
            Act::Loses => self.made.clear(),
            Act::LosesAndUpgrades => {
                self.made.clear();
                self.notes = Noted::default();
            }
            Act::Used(is) => self.used = *is,
            Act::NoKey(no) => self.locked = *no,
            Act::Full(_) => panic!("a disk of its own has no pool"),
            Act::Comes(_) => panic!("a disk of EBS has no backup yet"),
            Act::Returns => panic!("only a local disk comes back"),
        }
        let VolumeOrder { volume, revision, want, .. } = self.order.clone();
        let state = answers(&mut self.notes, &want, Some(1 << 30), &mut self.made, self.used, self.locked);
        let text = String::new();
        VolumeState {
            volume,
            revision,
            state,
            text,
            encrypted: None,
            snapshots: None,
            trim: None,
            closed: None,
            copies: None,
        }
    }
}
#[test]
fn answers_as_a_real_agent() {
    let order =
        VolumeOrder { volume: Bench::node(1), revision: 0, want: VolumeWant::Released, closed_for: None };
    let new = |_: &str| Table {
        notes: Noted::default(),
        order: order.clone(),
        made: vec![],
        used: false,
        locked: false,
    };
    let wrong = cases::run(cases::disks(), new);
    assert!(wrong.is_empty(), "{wrong:#?}");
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
                m.key = Some(PublicKey([n; 32]));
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
            let want = order(&v, &r).expect("the machine of a volume has an order");
            // An older one comes too late. The answer is about the last one, with its number.
            let last = self.last.entry((n, r.volume.clone())).or_insert((r.order, want.clone()));
            if last.0 <= r.order {
                *last = (r.order, want);
            }
            let (number, want) = last.clone();
            let d = match &want {
                VolumeWant::Attached { disk, .. } => disk.clone(),
                _ => disk(&r).unwrap_or_default(),
            };
            let at = b.sim.disk_at(REGION, &d);
            let real = b.real(DISK).into_iter().find(|o| o.id == d);
            let size = real.map(|o| o.model["Size"].as_u64().unwrap() << 30);
            let size = size.filter(|_| at.as_ref() == Some(&self.instances[&n]));
            let notes = self.notes.entry((n, r.volume.clone())).or_default();
            let used = self.mounted.contains(&(d, n));
            let said = answers(notes, &want, size, &mut self.made, used, false);
            match number > r.order {
                true => {
                    let s = VolumeState {
                        volume: r.volume.clone(),
                        revision: number,
                        state: said,
                        text: String::new(),
                        encrypted: None,
                        snapshots: None,
                        trim: None,
                        closed: None,
                        copies: None,
                    };
                    kermanich_control::builtin::newer::answered(&mut new, &s);
                }
                false => kermanich_control::builtin::volume::reported(&mut new, r.order, said, ""),
            }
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
    /// It is heard again. The core forgets that a person called it dead only when it reports with another boot
    /// (`nodes::admit`), and then nothing is mounted there any more.
    async fn back(&mut self, b: &Bench, n: u8) {
        if b.life.view().row::<MachineRow>(Bench::node(n).as_str()).is_some_and(|m| m.dead.is_some()) {
            self.mounted.retain(|m| m.1 != n);
        }
        self.deaf.remove(&n);
        b.machine(n, NodeState::Ready, |m, _| (m.dead, m.drain) = (None, None)).await;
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

/// What the secret store says about the key of the disk. `None`: it does not answer.
struct Store(Mutex<Option<bool>>);
impl Courier for Store {
    fn ask(&self, q: secrets::Request) -> BoxFuture<'_, Result<secrets::Reply, Fault>> {
        let has = *self.0.lock().unwrap();
        Box::pin(async move {
            match (q, has) {
                (secrets::Request::Exists { .. }, Some(is)) => Ok(secrets::Reply::Exists(is)),
                (secrets::Request::Exists { .. }, None) => Err(Fault::new("NoCourier", "it does not answer")),
                _ => Ok(secrets::Reply::Ok),
            }
        })
    }
}
/// A machine throws the key away with the disk. If the secret store has lost it, the last one would go.
#[tokio::test(start_paused = true)]
async fn it_does_not_leave_the_machine_with_the_last_key() {
    let mut b = Bench::new(Settings::default());
    let store = Arc::new(Store(Mutex::new(Some(true))));
    b.trial.machine.courier = store.clone();
    let b = b.restart();
    let mut f = Fleet::new(&b, &["a", "a"]).await;
    b.apply(&both()).await;
    f.until(&b, "the program runs", 20, |b, _| runs_on(b).is_some()).await;
    for (says, code) in [(Some(false), "KeyOnlyThere"), (None, "CannotTell")] {
        let (from, real) = (runs_on(&b).unwrap(), rows(&b)[0].clone());
        *store.0.lock().unwrap() = says;
        b.drain(from, true).await;
        f.pass(&b, 60).await;
        let r = &rows(&b)[0];
        assert!(r.node == real.node && !r.cloud.as_ref().unwrap().released, "{r:?}");
        assert_eq!(b.sim.disk_at(REGION, &disk(&real).unwrap()), Some(f.instances[&from].clone()));
        let c = b.object("Volume/data").conditions;
        assert!(c.iter().any(|c| c.reason == code && c.text.contains("node undrain")), "{c:?}");
        // The program can run there again, and with the key the disk goes like any other.
        b.drain(from, false).await;
        f.until(&b, "it is back", 20, |b, _| runs_on(b) == Some(from)).await;
        b.drain(from, true).await;
        f.pass(&b, 10).await;
        *store.0.lock().unwrap() = Some(true);
        f.until(&b, "it runs elsewhere", 30, |b, _| runs_on(b).is_some_and(|n| n != from)).await;
        b.drain(from, false).await;
    }
    assert_eq!((f.made.len(), b.real(DISK).len(), calls(&b, "StopInstances")), (1, 1, 0));
}

/// The core comes back from a backup: its row is an old one, and its machines have heard later orders since then.
#[tokio::test(start_paused = true)]
async fn after_a_restore_it_goes_on_above_the_number_of_the_machine() {
    let b = Bench::new(Settings::default());
    let mut f = Fleet::new(&b, &["a", "a"]).await;
    b.apply(&both()).await;
    f.until(&b, "the program runs", 20, |b, _| runs_on(b).is_some()).await;
    let old = rows(&b)[0].clone();
    let first = runs_on(&b).unwrap();
    // To the other machine and back, so that both have heard later orders.
    for _ in 0..2 {
        let at = runs_on(&b).unwrap();
        b.drain(at, true).await;
        f.until(&b, "it runs elsewhere", 60, |b, _| runs_on(b).is_some_and(|n| n != at)).await;
        b.drain(at, false).await;
        f.pass(&b, 10).await;
    }
    assert_eq!(runs_on(&b), Some(first));
    let machine = rows(&b)[0].order;
    assert!(machine > old.order);
    let mut tx = b.life.db.tx("test");
    tx.put(VolumeRow { rev: rows(&b)[0].rev, state: None, ..old });
    b.life.db.commit(tx).await.unwrap();
    f.until(&b, "it is ready", 20, |b, _| rows(b)[0].order > machine && ready(&rows(b)[0])).await;
    let order = rows(&b)[0].order;
    f.pass(&b, 60).await;
    assert_eq!((rows(&b)[0].order, runs_on(&b)), (order, Some(first)), "it does not count up for ever");
    // And it can leave again, with a disk that nobody has made anew.
    b.drain(first, true).await;
    f.until(&b, "it runs elsewhere", 60, |b, _| runs_on(b).is_some_and(|n| n != first)).await;
    assert_eq!(f.made.len(), 1);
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

/// The answer of a person puts one empty file system on a disk, also if the core never hears that it is there.
#[tokio::test(start_paused = true)]
async fn a_blank_disk_is_filled_once_for_one_answer() {
    let b = Bench::new(Settings::default());
    let mut f = Fleet::new(&b, &["a"]).await;
    b.apply(&both()).await;
    f.until(&b, "the program runs", 20, |b, _| runs_on(b).is_some()).await;
    let disk = b.real(DISK)[0].id.clone();
    let asked = |b: &Bench| {
        let all = b.life.view().rows::<OpRow>("");
        all.into_iter()
            .find(|o| matches!(&o.kind, OpKind::Question { code, answer: None, .. } if code == "DataMissing"))
    };
    let begin = async |b: &Bench| {
        let answer = Request::Answer { question: asked(b).unwrap().id, choice: "create-empty".into() };
        b.life.ask(answer).await.unwrap();
    };
    // Something has wiped it. The agent sees that with the next order.
    let wiped = |f: &mut Fleet| (f.made.clear(), f.written.clear());
    wiped(&mut f);
    b.apply(&both().replace("10Gi", "20Gi")).await;
    f.until(&b, "a question", 60, |b, _| asked(b).is_some()).await;
    f.pass(&b, 30).await;
    assert!(f.made.is_empty());
    begin(&b).await;
    f.until(&b, "an empty file system", 20, |b, f| f.made == [disk.clone()] && ready(&rows(b)[0])).await;
    // The core never heard of it, and it is wiped again. AWS allows the next change of the size after six hours.
    let mut r = rows(&b).remove(0);
    let VolumeWant::Attached { first, anew, .. } = &mut r.want else { panic!() };
    let one = anew.clone().unwrap();
    assert!(!std::mem::replace(first, true));
    let mut tx = b.life.db.tx("test");
    tx.put(r);
    b.life.db.commit(tx).await.unwrap();
    wiped(&mut f);
    f.pass(&b, 7 * 60).await;
    b.apply(&both().replace("10Gi", "30Gi")).await;
    f.until(&b, "a question again", 60, |b, _| asked(b).is_some()).await;
    f.pass(&b, 30).await;
    assert!(f.made.is_empty(), "{:?}", f.made);
    begin(&b).await;
    f.until(&b, "another empty one", 20, |b, f| f.made == [disk.clone()] && ready(&rows(b)[0])).await;
    let VolumeWant::Attached { anew, .. } = &rows(&b)[0].want else { panic!() };
    assert!(anew.as_ref().is_some_and(|a| *a != one));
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
    b.machine(1, NodeState::Ready, |m, h| {
        m.key = Some(PublicKey([1; 32]));
        h.features = [EBS, ENCRYPTS].map(String::from).to_vec();
    })
    .await;
    b.apply(DATA).await;
    b.until("it says what is missing", minutes(5), |b| b.state().contains("has no label ec2-instance")).await;
    assert!(b.real(DISK).is_empty() && b.life.view().rows::<MachineRow>("").len() == 1);
    let _ = (Value::Null, Json::Null);
}

/// Three machines, and each hosts the core, as `start.yaml` makes them. The role may not touch them, so a label by hand
/// would only lead to a refusal for ever.
#[tokio::test(start_paused = true)]
async fn machines_with_the_core_never_get_a_disk() {
    let b = Bench::new(Settings::default());
    let mut f = Fleet::new(&b, &["a", "b", "c"]).await;
    let at = |n: u8| CoreAt {
        address: format!("10.0.1.{n}:14610").parse().unwrap(),
        key: PublicKey([200 + n; 32]),
    };
    b.life.engines.nodes.get().unwrap().set_cores((1..=3).map(at).collect());
    let never = "machines with the core of kermanich never get one (m1, m2, m3)";

    let notes = b.plan(&both()).await.unwrap().notes;
    let said: Vec<&String> = notes.iter().filter(|n| n.contains(never)).collect();
    assert_eq!(said.len(), 1, "{notes:#?}");
    assert!(said[0].starts_with("Volume/data: ") && said[0].contains("NodeGroup"), "{said:?}");
    assert!(!said[0].contains("label"), "a label would not help: {said:?}");
    let group = "kind: NodeGroup\nname: web\nspec:\n  class: aws\n  machines: 1\n  aws:\n    type: t4g.small\n    image: ami-0123456789abcdef0\n";
    let group = format!("{group}    subnet: {}\n---\n{}", b.subnets[0], both());
    let notes = b.plan(&group).await.unwrap().notes;
    assert!(!notes.iter().any(|n| n.contains(never)), "its machines are on their way: {notes:#?}");

    b.apply(&both()).await;
    b.until("it says so", minutes(5), |b| b.state().contains(never)).await;
    f.pass(&b, 60).await;
    let c = b.object("Volume/data").condition("Ready").cloned().unwrap();
    assert!(c.text.contains(never) && c.fix.contains("NodeGroup"), "{c:?}");
    assert!(
        b.real(DISK).is_empty() && b.real(ATTACHMENT).is_empty(),
        "a disk that nobody can use costs money"
    );

    // A machine without the core comes, and it goes on by itself.
    let zone = format!("{REGION}b");
    let id = b.sim.make(REGION, INSTANCE, json!({"AvailabilityZone": zone})).unwrap();
    f.instances.insert(4, id.clone());
    b.machine(4, NodeState::Ready, |m, h| {
        m.labels.insert("zone".into(), zone.clone());
        m.labels.insert("ec2-instance".into(), id.clone());
        m.key = Some(PublicKey([4; 32]));
        h.features = [EBS, ENCRYPTS].map(String::from).to_vec();
    })
    .await;
    f.until(&b, "the program runs there", 60, |b, _| runs_on(b) == Some(4)).await;
    b.drain(4, true).await;
    f.pass(&b, 60).await;
    let there = |r: &kermanich_aws_sim::Object| r.model["InstanceId"] == json!(f.instances[&4]);
    assert!(b.real(ATTACHMENT).iter().all(there), "it goes to a machine with the core\n{}", b.state());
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
                    f.back(&b, n).await;
                }
            }
            f.pass(&b, rng.u64(1..15)).await;
        }
    }
    for (n, id) in f.instances.clone() {
        b.sim.machine(REGION, &id, "running");
        f.back(&b, n).await;
    }
    f.until(&b, "it runs in the end", 120, |b, _| runs_on(b).is_some()).await;
    assert_eq!((f.made.len(), b.real(DISK).len()), (1, 1));
}

/// What was changed in the account since then, as `action kind`. Questions are not in it.
fn changed(b: &Bench, since: u64) -> Vec<String> {
    let asks = |a: &str| ["Get", "List", "Describe", "Head", "Assume"].iter().any(|p| a.starts_with(p));
    let all = b.sim.log().into_iter().filter(|e| e.at > since && !asks(&e.action));
    all.map(|e| format!("{} {}", e.action, e.kind).trim_end().to_owned()).collect()
}
/// One of each kind that AWS does the work for, and a program that uses the disk.
fn one_of_each(b: &Bench) -> String {
    let zone = b.sim.make(REGION, "AWS::Route53::HostedZone", json!({"Name": "example.com."})).unwrap();
    let (vpc, s) = (&b.vpc, &b.subnets);
    format!(
        "{}---\nkind: Bucket\nname: media\nspec: {{class: aws}}\n---\n\
         kind: Entry\nname: public\nspec:\n  class: aws\n  aws: {{vpc: {vpc}, subnets: [{}, {}]}}\n---\n\
         kind: Domain\nname: shop\nspec:\n  dnsName: shop.example.com\n  visibility: public\n  class: aws\n  \
         to: Entry/public\n  aws: {{zone: {zone}}}\n---\n\
         kind: NodeGroup\nname: web\nspec:\n  class: aws\n  machines: 2\n  \
         aws: {{type: t4g.small, image: ami-0123456789abcdef0, subnet: {}}}\n",
        both(),
        s[0],
        s[1],
        s[0]
    )
}
const OURS: [&str; 6] =
    ["Service/app", "Volume/data", "Bucket/media", "Entry/public", "Domain/shop", "NodeGroup/web"];
/// Instances of the group. They are no machines of the fleet: nobody plays their agents.
fn group(b: &Bench, f: &Fleet) -> BTreeSet<String> {
    let ours: Vec<&String> = f.instances.values().collect();
    b.real(INSTANCE).into_iter().map(|i| i.id).filter(|i| !ours.contains(&i)).collect()
}
/// Where the balancer sends callers.
fn behind(b: &Bench) -> BTreeSet<String> {
    let all =
        b.real(TARGETS).into_iter().flat_map(|g| g.model["Targets"].as_array().cloned().unwrap_or_default());
    all.map(|t| t["Id"].as_str().unwrap().to_owned()).collect()
}
/// What the public name leads to.
fn name(b: &Bench) -> Option<Json> {
    let all = b.real(RECORD);
    all.into_iter().find(|r| r.model["Name"] == "shop.example.com").map(|r| r.model["AliasTarget"].clone())
}
/// Who is there of the kinds whose loss hurts, by ID.
fn kept(b: &Bench) -> [Vec<String>; 3] {
    [BUCKET, BALANCER, DISK].map(|k| b.real(k).into_iter().map(|o| o.id).collect())
}
/// How many there are of each kind that a repeated create could double.
fn counts(b: &Bench) -> [usize; 7] {
    [RECORD, LISTENER, TARGETS, BUCKET, POLICY, BALANCER, DISK].map(|k| b.real(k).len())
}
fn addresses(all: &[u8]) -> BTreeSet<String> {
    all.iter().map(|n| format!("10.0.1.{n}")).collect()
}
async fn all_of_it_works(b: &Bench, f: &mut Fleet) {
    f.until(b, "all of it works", 60, |b, f| {
        runs_on(b).is_some() && group(b, f).len() == 2 && name(b).is_some() && behind(b) == addresses(&[1, 2])
    })
    .await;
    f.pass(b, 60).await;
    assert!(kept(b).iter().all(|t| t.len() == 1), "{:?}", kept(b));
    assert_eq!(counts(b), [2, 2, 2, 1, 1, 1, 1]);
}
fn waits(b: &Bench, label: &str) -> bool {
    b.life.view().work(&b.object(label).id).waits.is_some()
}

/// Everything leaves the repository. Until a person has signed, that is as if nobody had asked for it: the
/// account hears of nothing, and all of it goes on working, also what follows its machine or replaces one.
#[tokio::test(start_paused = true)]
async fn a_delete_that_waits_changes_nothing() {
    let mut b = Bench::new(Settings { read_lag: 20_000, ..Settings::default() });
    let mut f = Fleet::new(&b, &["a", "a"]).await;
    let all = one_of_each(&b);
    b.apply(&all).await;
    all_of_it_works(&b, &mut f).await;
    let (alias, was, things, many) = (name(&b), group(&b, &f), kept(&b), counts(&b));
    let passes_on = unasked(&b);

    // Hours, and another core in the middle of them.
    let now = b.trial.machine.world.now();
    b.life.apply(&b.empty(), TARGET).await.unwrap();
    f.pass(&b, 90).await;
    b = b.restart();
    f.pass(&b, 90).await;
    assert_eq!(changed(&b, now), Vec::<String>::new(), "{}", b.state());
    assert_eq!(unasked(&b), passes_on, "the listeners and target groups are the same ones\n{}", b.state());
    for label in OURS {
        assert!(waits(&b, label), "{label} was not ordered to go\n{}", b.state());
    }
    assert!(!asked(&b).is_empty());

    // The disk still follows its program, and the balancer the machines.
    let from = runs_on(&b).unwrap();
    b.drain(from, true).await;
    f.until(&b, "it runs elsewhere", 30, |b, _| runs_on(b).is_some_and(|n| n != from)).await;
    f.until(&b, "the balancer knows", 30, |b, _| behind(b) == addresses(&[3 - from])).await;
    b.drain(from, false).await;
    f.until(&b, "and that it is back", 30, |b, _| behind(b) == addresses(&[1, 2])).await;
    // A machine of the group vanishes from the account. That is found when AWS is asked again, within a day. A machine
    // counts as holding data, so a person is asked first, with a delete that waits or without. Then there is a new one.
    let lost = was.first().unwrap();
    assert!(b.sim.erase(REGION, INSTANCE, lost));
    let question = |b: &Bench| {
        let all = b.life.view().rows::<OpRow>("");
        all.into_iter().find(|o| {
            o.label.starts_with(INSTANCE)
                && matches!(&o.kind, OpKind::Question { code, answer: None, .. } if code == "DataMissing")
        })
    };
    f.until(&b, "a person is asked about the machine", 30 * 60, |b, _| question(b).is_some()).await;
    let answer = Request::Answer { question: question(&b).unwrap().id, choice: "create-empty".into() };
    b.life.ask(answer).await.unwrap();
    f.until(&b, "it is replaced", 120, |b, f| {
        let is = group(b, f);
        is.len() == 2 && !is.contains(lost) && is.intersection(&was).count() == 1
    })
    .await;
    f.pass(&b, 60).await;
    assert_eq!((&name(&b), &kept(&b), &counts(&b)), (&alias, &things, &many), "{}", b.state());
    assert_eq!(unasked(&b), passes_on, "{}", b.state());
    let ends = |c: &String| c.starts_with("Delete") || c.starts_with("Terminate");
    let ended: BTreeSet<String> = changed(&b, now).into_iter().filter(ends).collect();
    assert!(ended.iter().all(|d| d.ends_with(ATTACHMENT)), "{ended:?}");

    // The files come back, and nobody has signed. Nothing is made a second time.
    let (now, machines) = (b.trial.machine.world.now(), group(&b, &f));
    b.apply(&all).await;
    f.pass(&b, 90).await;
    assert_eq!(changed(&b, now), Vec::<String>::new(), "{}", b.state());
    assert_eq!((&name(&b), &kept(&b), &counts(&b)), (&alias, &things, &many), "{}", b.state());
    assert_eq!((group(&b, &f), unasked(&b)), (machines, passes_on));
    assert!(asked(&b).is_empty() && OURS.iter().all(|l| !waits(&b, l)), "{:?}\n{}", asked(&b), b.state());

    // Once more, and signed: all of it goes. The disk is kept for seven days, and its end is a question of its own.
    // Until both are signed, nothing that was written may be gone: the fleet looks at that with every tick.
    b.life.apply(&b.empty(), TARGET).await.unwrap();
    let mut signed = BTreeSet::new();
    for _ in 0..60 * 24 * 9 {
        for o in asked(&b) {
            if b.life.permit(&o.label).await.is_ok() {
                signed.insert(format!("{} {}", o.label, o.step));
            }
        }
        if signed.iter().filter(|s| s.contains("Volume/data")).count() >= 2 {
            f.written.clear();
        }
        f.pass(&b, 1).await;
        if b.life.of(&b.id).is_empty() {
            break;
        }
    }
    println!("signed: {signed:#?}");
    assert!(b.life.of(&b.id).is_empty(), "{}", b.state());
    assert_eq!((counts(&b), group(&b, &f).len()), ([0; 7], 0));
}

/// A person signs that the objects go, and nobody signs for their parts: disk, bucket, balancer and machines ask for
/// themselves. Then the files come back. Whatever still waited is the same as before and wanted, in the write that
/// brings its object back, and no question is left that would delete a part of something that is wanted.
#[tokio::test(start_paused = true)]
async fn parts_that_wait_come_back_with_their_object() {
    let mut b = Bench::new(Settings { read_lag: 20_000, ..Settings::default() });
    let mut f = Fleet::new(&b, &["a", "a"]).await;
    // The disk asks for itself only when its time in the trash is over.
    let all = one_of_each(&b).replace("size: 10Gi\n", "size: 10Gi\n  keepAfterDelete: 1h\n");
    b.apply(&all).await;
    all_of_it_works(&b, &mut f).await;
    let (alias, was, things, many) = (name(&b).unwrap(), group(&b, &f), kept(&b), counts(&b));

    b.life.apply(&b.empty(), TARGET).await.unwrap();
    let is_part = |b: &Bench, o: &OpRow| b.life.view().object(&o.object).is_some_and(|o| o.owner.is_some());
    let parts = |b: &Bench| -> BTreeSet<String> {
        asked(b).iter().filter(|o| is_part(b, o)).map(|o| o.label.split('/').next().unwrap().into()).collect()
    };
    let each: BTreeSet<String> = [DISK, BUCKET, BALANCER, INSTANCE].map(String::from).into();
    // Others ask only when too much goes within an hour, which depends on the order. These are signed as well.
    let stays = |o: &OpRow| each.iter().any(|k| o.label.starts_with(&format!("{k}/")));
    let mut calm = 0;
    for _ in 0..5 * 60 {
        for o in asked(&b).iter().filter(|o| !stays(o)) {
            b.life.sign(&o.id).await.unwrap();
        }
        f.pass(&b, 1).await;
        calm = if parts(&b) == each && asked(&b).iter().all(stays) { calm + 1 } else { 0 };
        if calm == 10 {
            break;
        }
    }
    b = b.restart();
    f.pass(&b, 10).await;
    let written = || b.life.db.view().revision();
    let before = written();
    f.pass(&b, 10).await;
    assert_eq!(written() - before, 0, "whoever waits for a signature writes nothing");
    let open = asked(&b);
    assert!(open.iter().all(|o| is_part(&b, o)), "{open:?}");
    assert_eq!(parts(&b), each, "{open:?}\n{}", b.state());
    assert_eq!(open.iter().filter(|o| o.label.starts_with(INSTANCE)).count(), 2);
    assert_eq!((&kept(&b), &group(&b, &f)), (&things, &was), "nobody signed for these");

    // This looks right after the write, before the controllers of the objects had a turn.
    b.apply(&all).await;
    let same = |b: &Bench| {
        for o in &open {
            let is = b.object(&o.label);
            assert_eq!((&is.id, is.state), (&o.object, State::Wanted), "{}\n{}", o.label, b.state());
        }
        assert!(asked(b).is_empty(), "{:?}\n{}", asked(b), b.state());
    };
    same(&b);
    f.until(&b, "the program runs", 60, |b, _| runs_on(b).is_some()).await;
    f.until(&b, "the name is back", 60, |b, _| name(b).is_some() && behind(b) == addresses(&[1, 2])).await;
    f.pass(&b, 20).await;
    same(&b);
    assert_eq!((&kept(&b), &group(&b, &f), counts(&b), f.made.len()), (&things, &was, many, 1));
    assert_eq!(name(&b).unwrap()["DNSName"], alias["DNSName"]);

    // Somebody signs the old questions after all, from an open page.
    let now = b.trial.machine.world.now();
    for o in &open {
        assert!(b.life.sign(&o.id).await.is_err(), "{} was still there to sign", o.label);
    }
    f.pass(&b, 20).await;
    b = b.restart();
    f.pass(&b, 20).await;
    assert_eq!(changed(&b, now), Vec::<String>::new(), "{}", b.state());
    same(&b);
}

/// Those that an older version ended without ever asking, by ID.
fn unasked(b: &Bench) -> [Vec<String>; 2] {
    [LISTENER, TARGETS].map(|k| b.real(k).into_iter().map(|o| o.id).collect())
}
/// Changes what the core knows about every object that is ordered to go.
async fn rewrite(b: &Bench, f: impl Fn(&mut Tx, &View, Object)) {
    for _ in 0..50 {
        let (mut tx, v) = (b.life.db.tx("test"), b.life.view());
        v.of_target(&b.id).into_iter().for_each(|o| f(&mut tx, &v, o));
        if b.life.db.commit(tx).await.is_ok() {
            return;
        }
    }
    panic!("the store was always busy");
}
/// What the release of 22 December 2026 let go without a signature, measured with its code against this simulator:
/// everything that loses nothing itself, as soon as an hour had passed and a new core looked.
const LET_GO: [&str; 6] = ["Service/app", "Domain/shop", RECORD, LISTENER, TARGETS, POLICY];
/// What an account lost by that comes back with the first core of a newer version, before anybody has synced or signed,
/// as far as the store still knows of it. The rest comes back with the files.
#[tokio::test(start_paused = true)]
async fn what_an_older_version_took_away_comes_back() {
    let mut b = Bench::new(Settings { read_lag: 20_000, ..Settings::default() });
    let mut f = Fleet::new(&b, &["a", "a"]).await;
    let all = one_of_each(&b);
    b.apply(&all).await;
    all_of_it_works(&b, &mut f).await;
    let (alias, was, things, many) = (name(&b).unwrap(), group(&b, &f), kept(&b), counts(&b));

    // The order as the older version gave it, and what it did after that.
    b.life.apply(&b.empty(), TARGET).await.unwrap();
    rewrite(&b, |tx, v, o| {
        let mut w = v.work(&o.id);
        let Some(order) = w.waits.take() else { return };
        tx.save(Some(&o), &Object { state: State::Retiring, ..o.clone() });
        w.restart(&order.plan, order.surprise);
        w.over.clear();
        w.begun = true;
        tx.put(w);
    })
    .await;
    f.written.clear();
    for _ in 0..90 {
        for o in asked(&b).iter().filter(|o| LET_GO.iter().any(|l| o.label.starts_with(l))) {
            b.life.permit(&o.label).await.unwrap();
        }
        f.pass(&b, 1).await;
    }
    assert_eq!(counts(&b), [0, 0, 0, 1, 0, 1, 1], "{}", b.state());
    let warning = |b: &Bench| {
        let e = b.object("Entry/public").status;
        e.get("warning").and_then(Value::as_text).unwrap_or_default().to_owned()
    };
    assert!(warning(&b).ends_with("so it passes nothing on"), "{}", b.state());
    for label in ["Service/app", "Domain/shop"] {
        assert!(b.life.object(label).is_none(), "{label}\n{}", b.state());
    }
    assert_eq!((&kept(&b), &group(&b, &f)), (&things, &was), "these wait for a signature");
    let about_machines: Vec<OpRow> =
        asked(&b).into_iter().filter(|o| o.label.starts_with(INSTANCE)).collect();
    assert_eq!(about_machines.len(), 2);
    // It had no mark, and then comes the newer one.
    rewrite(&b, |tx, v, o| {
        let mut w = v.work(&o.id);
        w.begun = false;
        tx.put(w);
    })
    .await;
    b = b.restart();
    f.pass(&b, 60).await;
    assert_eq!(counts(&b), [0, 2, 2, 1, 1, 1, 1], "{}", b.state());
    assert_eq!((&kept(&b), &group(&b, &f)), (&things, &was));
    assert_eq!((behind(&b), warning(&b)), (addresses(&[1, 2]), String::new()));
    for label in ["Volume/data", "Bucket/media", "Entry/public", "NodeGroup/web"] {
        assert!(waits(&b, label), "{label} is still ordered to go\n{}", b.state());
    }
    // What was gone altogether comes back with the files. The program finds its disk, and the name its balancer.
    b.apply(&all).await;
    f.until(&b, "the program runs", 30, |b, _| runs_on(b).is_some()).await;
    f.pass(&b, 60).await;
    assert_eq!((&kept(&b), &group(&b, &f), counts(&b), f.made.len()), (&things, &was, many, 1));
    assert_eq!(name(&b).unwrap()["DNSName"], alias["DNSName"]);
    // Somebody signs one of the old questions late, from an open page or a saved command. The machine is wanted again.
    let now = b.trial.machine.world.now();
    for o in &about_machines {
        let _ = b.life.sign(&o.id).await;
    }
    f.pass(&b, 90).await;
    b = b.restart();
    f.pass(&b, 90).await;
    assert_eq!(changed(&b, now), Vec::<String>::new(), "{}", b.state());
    assert_eq!((&kept(&b), &group(&b, &f), counts(&b)), (&things, &was, many));
    assert!(asked(&b).is_empty(), "{:?}", asked(&b));
}
