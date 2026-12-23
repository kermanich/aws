//! `NodeGroup` with the class `aws`, in a simulated account. The agents of the machines are played here: an
//! instance that runs joins with its labels, once.
//!
//! The owner's decision of 2026-12-21: a group deletes one of its machines without a signature only if it
//! made the machine, emptied it, the machine holds no volume, and it is off the list of machines; and never
//! one that hosts a member of the core. Each test takes one of these away, and then a person has to sign.
#[path = "common/bench.rs"]
#[allow(dead_code)]
mod bench;
use bench::{Bench, REGION};
use kermanich_aws_sim::Settings;
use kermanich_control::{
    builtin::aws::group::{GoneMachineRow, facts},
    db::{OpKind, OpRow, Tx, View, VolumeRow},
    nodes::{MachineRow, NodeState},
};
use kermanich_model::{Action, Object, State, Value};
use kermanich_proto::{node::CoreAt, tls::PublicKey};
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, BTreeSet};

const INSTANCE: &str = "AWS::EC2::Instance";
const THIRD: &str = "AWS::EC2::Instance/web-3";
/// Where the only member of the core is: on no machine of the group.
const AWAY: &str = "10.9.9.9:14700";

fn group(b: &Bench, n: usize) -> String {
    format!(
        "kind: NodeGroup\nname: web\nspec:\n  class: aws\n  machines: {n}\n  aws:\n    type: t4g.small\n    image: ami-0123456789abcdef0\n    subnet: {}\n",
        b.subnets[0]
    )
}
fn core_at(address: &str) -> CoreAt {
    CoreAt { address: address.parse().unwrap(), key: PublicKey([200; 32]) }
}
fn cores(b: &Bench, all: &[&str]) {
    b.life.engines.nodes.get().unwrap().set_cores(all.iter().map(|a| core_at(a)).collect());
}
fn start(settings: Settings) -> Bench {
    let b = Bench::new(settings);
    cores(&b, &[AWAY]);
    b
}

/// The machines of a test, as their agents would act.
#[derive(Default)]
struct Fleet {
    /// Instance and the number of its machine.
    joined: BTreeMap<String, u8>,
    /// Instances whose agent never starts.
    silent: BTreeSet<String>,
    /// Most machines of the group that were being emptied at once.
    most_drained: usize,
}
impl Fleet {
    async fn tick(&mut self, b: &Bench) {
        for i in b.real(INSTANCE) {
            let running = i.model["State"]["Name"] == json!("running");
            if !running || self.joined.contains_key(&i.id) || self.silent.contains(&i.id) {
                continue;
            }
            let n = self.joined.len() as u8 + 1;
            self.joined.insert(i.id.clone(), n);
            let id = i.id.clone();
            b.machine(n, NodeState::Ready, move |m, _| {
                m.labels.insert("group".into(), "web".into());
                m.labels.insert("ec2-instance".into(), id.clone());
                m.key = Some(PublicKey([n; 32]));
            })
            .await;
        }
        let v = b.life.view();
        let ours = |m: &MachineRow| m.labels.get("group").is_some_and(|g| g == "web");
        let draining = v.rows::<MachineRow>("").into_iter().filter(|m| ours(m) && m.drain.is_some()).count();
        self.most_drained = self.most_drained.max(draining);
    }
    async fn until(&mut self, b: &Bench, what: &str, limit: u64, f: impl Fn(&Bench) -> bool) {
        for _ in 0..limit * 60 {
            self.tick(b).await;
            if f(b) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        panic!("{what}: not after {limit} minutes\n{}\nasked: {:#?}", b.state(), asked(b));
    }
    async fn pass(&mut self, b: &Bench, m: u64) {
        for _ in 0..m * 60 {
            self.tick(b).await;
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
    /// The number of a machine of the group that is not the last one.
    fn another(&self, b: &Bench, last: &str) -> u8 {
        self.joined[&b.real(INSTANCE).into_iter().map(|i| i.id).find(|i| i != last).unwrap()]
    }
}
fn asked(b: &Bench) -> Vec<String> {
    let open = |o: &OpRow| matches!(o.kind, OpKind::Permit { at: None });
    b.life
        .view()
        .rows::<OpRow>("")
        .into_iter()
        .filter(open)
        .map(|o| format!("{} {}", o.label, o.step))
        .collect()
}
fn asks_for_the_third(b: &Bench) -> bool {
    asked(b).iter().any(|a| a.starts_with(THIRD))
}
fn instances(b: &Bench) -> usize {
    b.real(INSTANCE).len()
}
fn on_list(b: &Bench) -> usize {
    b.life.view().rows::<MachineRow>("").len()
}
/// The instance of the highest number, as AWS knows it, once the core knows it too.
async fn last(b: &Bench) -> String {
    let id = |b: &Bench| {
        b.life.object(THIRD)?.status.get("identifier").and_then(Value::as_text).map(str::to_owned)
    };
    b.until("web-3 is known", bench::minutes(10), |b| id(b).is_some()).await;
    id(b).unwrap()
}
async fn three(b: &Bench, f: &mut Fleet) {
    b.apply(&group(b, 3)).await;
    f.until(b, "three machines join", 20, |b| on_list(b) == 3).await;
}
/// A disk that somebody made and attached without kermanich.
fn attach(b: &Bench, instance: &str) -> String {
    let i = b.real(INSTANCE).into_iter().find(|i| i.id == instance).unwrap();
    let disk = json!({"AvailabilityZone": i.model["AvailabilityZone"], "Size": 1});
    let disk = b.sim.make(REGION, "AWS::EC2::Volume", disk).unwrap();
    let a = json!({"VolumeId": disk, "InstanceId": instance, "Device": "/dev/xvdf"});
    b.sim.make(REGION, "AWS::EC2::VolumeAttachment", a).unwrap()
}
async fn write(b: &Bench, f: impl Fn(&mut Tx, &View)) {
    for _ in 0..20 {
        let mut tx = b.life.db.tx("test");
        f(&mut tx, &b.life.view());
        if b.life.db.commit(tx).await.is_ok() {
            return;
        }
    }
    panic!("the store was always busy");
}

#[tokio::test(start_paused = true)]
async fn it_shrinks_one_machine_at_a_time_without_a_signature() {
    let b = start(Settings { read_lag: 20_000, lose_answer: 0.02, ..Settings::default() });
    let mut f = Fleet::default();
    three(&b, &mut f).await;
    let t = b.real("AWS::EC2::LaunchTemplate").pop().unwrap();
    assert_eq!(t.model["LaunchTemplateData"]["MetadataOptions"]["HttpTokens"], json!("required"));
    let spot = &t.model["LaunchTemplateData"]["InstanceMarketOptions"]["SpotOptions"];
    let kind = (&spot["SpotInstanceType"], &spot["InstanceInterruptionBehavior"]);
    assert_eq!(kind, (&json!("persistent"), &json!("stop")));

    // The plan names the machines that would go.
    let p = b.plan(&group(&b, 1)).await.unwrap();
    let gone: Vec<&str> =
        p.lines.iter().filter(|l| l.action == Action::Delete).map(|l| l.object.as_str()).collect();
    assert_eq!(gone, [THIRD, "AWS::EC2::Instance/web-2"], "{:?}", p.lines);

    b.apply(&group(&b, 1)).await;
    f.until(&b, "one machine is left", 30, |b| instances(b) == 1 && on_list(b) == 1).await;
    assert!(f.most_drained <= 1, "more than one machine was emptied at a time");
    assert!(asked(&b).is_empty(), "{:?}", asked(&b));
    let records = b.life.view().rows::<GoneMachineRow>("");
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(|r| r.drained && !r.hosts.is_empty()), "{records:?}");
    assert_ne!(records[0].at, records[1].at, "two machines went at once");
}

#[tokio::test(start_paused = true)]
async fn a_restart_in_the_middle_changes_nothing() {
    let b = start(Settings { lose_answer: 0.02, ..Settings::default() });
    let mut f = Fleet::default();
    three(&b, &mut f).await;
    b.apply(&group(&b, 1)).await;
    let started = |b: &Bench| {
        let v = b.life.view();
        v.rows::<MachineRow>("").iter().any(|m| m.drain.is_some()) || !v.rows::<GoneMachineRow>("").is_empty()
    };
    f.until(&b, "a machine is emptied", 10, started).await;
    let b = b.restart();
    cores(&b, &[AWAY]);
    f.until(&b, "one machine is left", 30, |b| instances(b) == 1 && on_list(b) == 1).await;
    assert!(asked(&b).is_empty(), "{:?}", asked(&b));
}

/// A disk that kermanich does not know is attached to the machine: it is not deleted without a signature.
/// A disk that comes after the gate is checked once more by the engine: `engine/tests/machine.rs`.
#[tokio::test(start_paused = true)]
async fn a_machine_that_holds_a_disk_needs_a_signature() {
    let b = start(Settings { read_lag: 20_000, ..Settings::default() });
    let mut f = Fleet::default();
    three(&b, &mut f).await;
    let id = last(&b).await;
    attach(&b, &id);
    b.apply(&group(&b, 2)).await;
    f.until(&b, "a person is asked", 10, asks_for_the_third).await;
    f.pass(&b, 10).await;
    assert!(b.real(INSTANCE).iter().any(|i| i.id == id), "it went without a signature");
    // Three again: this one has left the list and cannot join twice, so it still goes, and only then comes a new one.
    b.apply(&group(&b, 3)).await;
    f.pass(&b, 10).await;
    assert!(asks_for_the_third(&b) && b.real(INSTANCE).iter().any(|i| i.id == id), "{}", b.state());
    b.life.permit(THIRD).await.unwrap();
    f.until(&b, "another one joins", 60, |b| on_list(b) == 3).await;
    assert!(instances(&b) == 3 && !b.real(INSTANCE).iter().any(|i| i.id == id), "{}", b.state());
}

#[tokio::test(start_paused = true)]
async fn a_machine_that_never_joined_needs_a_signature() {
    let b = start(Settings::default());
    let mut f = Fleet::default();
    b.apply(&group(&b, 2)).await;
    f.until(&b, "two machines join", 20, |b| on_list(b) == 2).await;
    // The third never says a word.
    b.apply(&group(&b, 3)).await;
    b.until("a third instance", bench::minutes(20), |b| instances(b) == 3).await;
    let id = last(&b).await;
    f.silent.insert(id.clone());
    b.apply(&group(&b, 2)).await;
    f.until(&b, "a person is asked", 10, asks_for_the_third).await;
    f.pass(&b, 10).await;
    assert_eq!(instances(&b), 3);

    // The files have three again: the question is gone, and who answers it late deletes nothing.
    let old = b.life.view().rows::<OpRow>("").into_iter().find(|o| o.label == THIRD).unwrap();
    let p = b.apply(&group(&b, 3)).await;
    assert!(!p.lines.iter().any(|l| l.object.starts_with(INSTANCE)), "it stays: {:?}", p.lines);
    f.until(&b, "nobody is asked any more", 10, |b| asked(b).is_empty()).await;
    let _ = b.life.sign(&old.id).await;
    let b = b.restart();
    f.pass(&b, 60).await;
    assert!(instances(&b) == 3 && b.real(INSTANCE).iter().any(|i| i.id == id), "{}", b.state());
    assert!(asked(&b).is_empty());
}

/// A member of the core has another key than the node beside it, so its address tells where it is.
#[tokio::test(start_paused = true)]
async fn a_machine_of_the_core_is_never_removed() {
    let b = start(Settings::default());
    let mut f = Fleet::default();
    three(&b, &mut f).await;
    let n = f.joined[&last(&b).await];
    let hosts = "hosts a member of the core, and a group never removes";
    let cannot_tell = "it cannot be told whether it hosts a member of the core";
    cores(&b, &[AWAY, &format!("10.0.1.{n}:14700")]);
    b.apply(&group(&b, 2)).await;
    f.pass(&b, 20).await;
    assert!(b.state().contains(hosts), "{}", b.state());
    // A member that names only an address which every machine has can be anywhere.
    cores(&b, &["127.0.0.1:14700"]);
    f.until(&b, "it cannot tell", 30, |b| b.state().contains(cannot_tell)).await;
    // After a restart no member is known at all.
    let b = b.restart();
    f.pass(&b, 30).await;
    assert!(b.state().contains(cannot_tell), "{}", b.state());
    assert_eq!((instances(&b), on_list(&b)), (3, 3));
    assert!(b.life.view().rows::<MachineRow>("").iter().all(|m| m.drain.is_none()));
    // The member has moved away.
    cores(&b, &[AWAY]);
    f.until(&b, "it goes", 30, |b| instances(b) == 2).await;
}

/// Do all conditions hold for the third machine, as the store is now?
fn good_now(b: &Bench, id: &str) -> bool {
    let (o, v) = (b.object(THIRD), b.life.view());
    assert_eq!(o.status.get("identifier").and_then(Value::as_text), Some(id));
    let handle = v.work(&o.id).handle;
    facts(&v, &[core_at(AWAY)], &o, handle.as_deref()).is_some_and(|f| f.all_hold())
}

/// What the gate finds in the store, with each condition taken away on its own. The machine is off the list
/// already, and waits for a signature only because of a disk that kermanich does not know.
#[tokio::test(start_paused = true)]
async fn each_condition_alone_is_enough_for_a_signature() {
    let b = start(Settings::default());
    let mut f = Fleet::default();
    three(&b, &mut f).await;
    let id = last(&b).await;
    let n = f.joined[&id];
    let attachment = attach(&b, &id);
    b.apply(&group(&b, 2)).await;
    f.until(&b, "a person is asked", 10, asks_for_the_third).await;

    let real = b.object(THIRD);
    let handle = b.life.view().work(&real.id).handle.unwrap();
    let away = [core_at(AWAY)];
    let holds = |o: &Object, c: &[CoreAt], h: Option<&str>| {
        facts(&b.life.view(), c, o, h).is_some_and(|f| f.all_hold())
    };
    // The instance with other words of AWS in its status.
    let with = |words: &[(&str, Option<Value>)]| {
        let mut o = real.clone();
        let Value::Map(m) = &mut o.status else { panic!("{:?}", o.status) };
        for (k, x) in words {
            match x {
                Some(x) => m.insert((*k).into(), x.clone()),
                None => m.remove(*k),
            };
        }
        o
    };
    let none = ("attachedDisks", Some(Value::Int(0)));
    let o = with(std::slice::from_ref(&none));
    let good = || holds(&o, &away, Some(&handle));
    assert!(!holds(&real, &away, Some(&handle)), "the unknown disk");
    assert!(good(), "{:?}", facts(&b.life.view(), &away, &o, Some(&handle)));

    // What AWS said, and what the call is about.
    assert!(!holds(&with(&[("attachedDisks", None)]), &away, Some(&handle)));
    for mark in [None, Some(Value::Bool(false)), Some(Value::text("true"))] {
        let x = with(&[none.clone(), ("marked", mark)]);
        assert!(!holds(&x, &away, Some(&handle)), "{:?}", x.status);
    }
    assert!(!holds(&o, &away, None));
    assert!(!holds(&o, &away, Some("123456789012/eu-north-1/i-0other")));
    let wanted = Object { state: State::Wanted, ..o.clone() };
    assert!(!holds(&wanted, &away, Some(&handle)));

    // A member of the core that came to this machine after it left the list, and members nobody can place.
    let here = [core_at(AWAY), core_at(&format!("10.0.1.{n}:14700"))];
    assert!(!holds(&o, &here, Some(&handle)));
    assert!(!holds(&o, &[core_at("127.0.0.1:14700")], Some(&handle)));
    assert!(!holds(&o, &[], Some(&handle)));

    // Our own record.
    let record: GoneMachineRow = b.life.view().row(&id).unwrap();
    let bad = [
        GoneMachineRow { drained: false, ..record.clone() },
        GoneMachineRow { key: None, ..record.clone() },
        GoneMachineRow { hosts: vec![], ..record.clone() },
        GoneMachineRow { group: Bench::node(77), ..record.clone() },
    ];
    for r in bad {
        let now = |v: &View| v.row::<GoneMachineRow>(&id).unwrap().rev;
        write(&b, |tx, v| tx.put(GoneMachineRow { rev: now(v), ..r.clone() })).await;
        assert!(!good(), "{r:?}");
    }
    write(&b, |tx, v| tx.drop_row(v.row::<GoneMachineRow>(&id).unwrap())).await;
    assert!(!good(), "no record");
    write(&b, |tx, _| tx.put(GoneMachineRow { rev: 0, ..record.clone() })).await;
    assert!(good());

    // Volumes: in use, in the trash, not yet destroyed, and one that is gone but has left a snapshot.
    let volume = |want: &str, state: Json, snapshots: Json| -> VolumeRow {
        serde_json::from_value(json!({
            "volume": Bench::node(88), "node": record.node, "order": 1, "want": want, "state": state,
            "text": "", "trashed_at": 0, "holder": null, "snapshots": snapshots,
        }))
        .unwrap()
    };
    let all = [
        (volume("Trashed", json!([1, "Ready"]), json!([])), false),
        (volume("Trashed", json!([1, "Trashed"]), json!([])), false),
        (volume("Destroyed", Json::Null, json!([])), false),
        (volume("Destroyed", json!([1, "Destroyed"]), json!([1])), false),
        (volume("Destroyed", json!([1, "Destroyed"]), json!([])), true),
    ];
    for (row, fine) in all {
        write(&b, |tx, _| tx.put(row.clone())).await;
        assert_eq!(good(), fine, "{row:?}");
        write(&b, |tx, v| tx.drop_row(v.row::<VolumeRow>(Bench::node(88).as_str()).unwrap())).await;
    }

    // Back on the list, as the same node, or as another one with the same instance.
    for k in [n, 66] {
        b.machine(k, NodeState::Ready, |m, _| _ = m.labels.insert("ec2-instance".into(), id.clone())).await;
        assert!(!good(), "machine {k}");
        write(&b, |tx, v| tx.drop_row(v.row::<MachineRow>(Bench::node(k).as_str()).unwrap())).await;
        assert!(good());
    }
    // The file has the old number again.
    b.apply(&group(&b, 3)).await;
    assert!(!good());
    assert!(b.real(INSTANCE).iter().any(|i| i.id == id), "it went without a signature");

    // A signature that was asked for stays asked for, also when its reason is gone.
    b.apply(&group(&b, 2)).await;
    assert!(b.sim.erase(REGION, "AWS::EC2::VolumeAttachment", &attachment));
    f.pass(&b, 30).await;
    // A new core looks at everything again.
    let b = b.restart();
    cores(&b, &[AWAY]);
    f.pass(&b, 60).await;
    assert!(good_now(&b, &id), "something else than the question keeps it");
    assert!(b.real(INSTANCE).iter().any(|i| i.id == id), "it went without a signature");
    assert!(asks_for_the_third(&b), "{:?}", asked(&b));
    // A signature that has run out is no yes. It is asked for again.
    let of_third = |v: &View| v.rows::<OpRow>("").into_iter().find(|op| op.label == THIRD).unwrap();
    write(&b, |tx, v| {
        let at = Some(tx.now - 2 * 3_600_000);
        tx.put(OpRow { kind: OpKind::Permit { at }, ..of_third(v) });
    })
    .await;
    assert!(!asks_for_the_third(&b));
    let b = b.restart();
    cores(&b, &[AWAY]);
    f.pass(&b, 60).await;
    assert!(good_now(&b, &id), "something else than the question keeps it");
    assert!(b.real(INSTANCE).iter().any(|i| i.id == id), "an old signature was taken for a new one");
    assert!(asks_for_the_third(&b), "{:?}", asked(&b));
    b.life.permit(THIRD).await.unwrap();
    f.until(&b, "it goes once signed", 20, |b| !b.real(INSTANCE).iter().any(|i| i.id == id)).await;

    // The usual case: everything holds from the beginning, so nobody is asked, and the machine goes.
    b.apply(&group(&b, 1)).await;
    let said = |b: &Bench| -> Vec<String> {
        let all = b.life.view().audit().into_iter();
        all.filter(|e| e.label == "AWS::EC2::Instance/web-2").map(|e| e.what).collect()
    };
    f.until(&b, "the next one goes", 30, |b| said(b).iter().any(|w| w == "removed")).await;
    assert_eq!((instances(&b), on_list(&b)), (1, 1));
    let said = said(&b);
    assert!(!said.iter().any(|w| w == "waits for a person"), "{said:?}");
}

/// Another machine of the group is being emptied by a person: the group waits.
#[tokio::test(start_paused = true)]
async fn it_waits_while_a_person_empties_another_machine() {
    let b = start(Settings::default());
    let mut f = Fleet::default();
    three(&b, &mut f).await;
    let other = f.another(&b, &last(&b).await);
    b.drain(other, true).await;
    b.apply(&group(&b, 2)).await;
    f.pass(&b, 10).await;
    assert_eq!(instances(&b), 3);
    assert!(b.state().contains("is being emptied by tester"), "{}", b.state());
    b.drain(other, false).await;
    f.until(&b, "it goes on", 20, |b| instances(b) == 2).await;
    assert!(asked(&b).is_empty(), "{:?}", asked(&b));
}

#[tokio::test(start_paused = true)]
async fn it_waits_while_another_machine_is_lost() {
    let b = start(Settings::default());
    let mut f = Fleet::default();
    three(&b, &mut f).await;
    let other = f.another(&b, &last(&b).await);
    b.machine(other, NodeState::Lost, |_, _| ()).await;
    b.apply(&group(&b, 2)).await;
    f.pass(&b, 10).await;
    assert_eq!((instances(&b), on_list(&b)), (3, 3));
    assert!(b.state().contains("is lost"), "{}", b.state());
    // It is heard again, in a boot that counts as over.
    let dead = json!({"boot": "1", "by": "tester", "reason": "off", "at": 1});
    b.machine(other, NodeState::Ready, |m, _| m.dead = serde_json::from_value(dead.clone()).unwrap()).await;
    f.pass(&b, 10).await;
    assert_eq!((instances(&b), on_list(&b)), (3, 3));
    assert!(b.state().contains("is barred"), "{}", b.state());
    b.machine(other, NodeState::Ready, |m, _| m.dead = None).await;
    f.until(&b, "it goes on", 20, |b| instances(b) == 2).await;
    assert!(asked(&b).is_empty(), "{:?}", asked(&b));
}

/// Deleting the group never uses the exception.
#[tokio::test(start_paused = true)]
async fn deleting_the_group_needs_signatures() {
    let b = start(Settings::default());
    let mut f = Fleet::default();
    b.apply(&group(&b, 1)).await;
    f.until(&b, "one machine joins", 20, |b| on_list(b) == 1).await;
    // A file without anything is refused as a whole.
    assert!(b.life.apply(&b.files(""), bench::TARGET).await.is_err());
    b.life.apply(&b.empty(), bench::TARGET).await.unwrap();
    f.pass(&b, 10).await;
    assert_eq!(instances(&b), 1);
    assert!(!asked(&b).is_empty(), "{}", b.state());
}
