//! Machines of a `NodeGroup` that join by themselves, against the simulated account: the core, the engine and AWS's
//! answers are real programs here, the agents are played. `core/spec4.md`, section 21.
#[path = "common/bench.rs"]
#[allow(dead_code)]
mod bench;
use bench::{Bench, REGION};
use kermanich_aws_sim::Settings;
use kermanich_control::{
    db::{OpKind, OpRow},
    link::Links,
    nodes::{self, MachineRow, NodeState},
    proof::InstanceRow,
};
use kermanich_model::{Answer, Value};
use kermanich_proto::{
    cloud::{access_boundary, access_path},
    join::unbase64 as base64,
    node::{CoreAt, Hello, JoinAnswer, JoinRequest},
    proof::{CloudProof, GroupToken, JOIN, RoleKeys},
    secrets::Hidden,
    tls::PublicKey,
};
use serde_json::json;
use std::{net::IpAddr, sync::Arc};

const INSTANCE: &str = "AWS::EC2::Instance";
const TEMPLATE: &str = "AWS::EC2::LaunchTemplate";
const ROLE: &str = "web-machines";
const HOUR: i64 = 3_600_000;

fn group(b: &Bench, n: usize) -> String {
    format!(
        "kind: NodeGroup\nname: web\nspec:\n  class: aws\n  machines: {n}\n  aws:\n    type: t4g.small\n    image: ami-0123456789abcdef0\n    role: {ROLE}\n    subnet: {}\n",
        b.subnets[0]
    )
}
fn links(b: &Bench) -> Links {
    let nodes = b.life.engines.nodes.get().unwrap().clone();
    nodes.set_cores(vec![CoreAt { address: "10.9.9.9:14610".parse().unwrap(), key: PublicKey([200; 32]) }]);
    Links {
        db: b.life.db.clone(),
        nodes,
        engines: b.life.engines.clone(),
        placements: Arc::new(kermanich_control::courier::PlacementFile::new(None)),
        installation: b.trial.machine.installation.clone(),
        history: String::new(),
    }
}
/// A machine as it stands before the core: an instance, its keys, and where it calls from.
#[derive(Clone)]
struct Asker {
    instance: String,
    role: &'static str,
    key: PublicKey,
    from: IpAddr,
    /// How wrong its clock is.
    off: i64,
}
impl Asker {
    fn of(b: &Bench, n: usize) -> Asker {
        let mut all = b.real(INSTANCE);
        all.sort_by_key(|i| i.model["PrivateIp"].as_str().unwrap().to_owned());
        let i = &all[n];
        let from = i.model["PrivateIp"].as_str().unwrap().parse().unwrap();
        Asker { instance: i.id.clone(), role: ROLE, key: PublicKey([n as u8 + 1; 32]), from, off: 0 }
    }
    /// From what the first start of the machine runs.
    fn token(b: &Bench) -> GroupToken {
        let [t] = &b.real(TEMPLATE)[..] else { panic!("one template\n{}", b.state()) };
        let d = &t.model["LaunchTemplateData"];
        let script = String::from_utf8(base64(d["UserData"].as_str().unwrap()).unwrap()).unwrap();
        let line = script.lines().last().unwrap();
        assert!(script.starts_with("#!/bin/sh\n"), "{script}");
        assert_eq!(d["IamInstanceProfile"]["Name"], ROLE);
        assert_eq!(d["MetadataOptions"]["HttpPutResponseHopLimit"], 1);
        GroupToken::read(line.strip_prefix("exec kermanich setup --join ").unwrap()).unwrap()
    }
    fn asks(&self, b: &Bench) -> JoinRequest {
        let (id, secret, session) = b.sim.login_of(&self.instance, self.role);
        let secret = Hidden::new(secret.into_bytes());
        let k = RoleKeys { id: &id, secret: &secret, session: &session };
        let now = b.life.db.world.now().saturating_add_signed(self.off);
        let proof = CloudProof::sign(&Asker::token(b), &k, &self.key, "", now).unwrap();
        let hello = json!({
            "node": Bench::node(0), "name": "", "boot": "1", "agent_version": "0", "protocol_min": 1,
            "protocol_max": 1, "platform": "linux/arm64", "kernel": "6", "cpu_milli": 1000,
            "memory_bytes": 1u64 << 30, "slots": 10, "address": "0.0.0.0",
        });
        let facts: Hello = serde_json::from_value(hello).unwrap();
        JoinRequest { secret: String::new(), name: String::new(), facts, routes: vec![], proof: Some(proof) }
    }
    async fn join(&self, b: &Bench) -> JoinAnswer {
        links(b).prove(&self.asks(b), &self.key, Some(self.from)).await
    }
}
fn name(a: &JoinAnswer) -> &str {
    if let JoinAnswer::Accepted(a) = a { &a.name } else { panic!("{a:?}") }
}
fn no(a: JoinAnswer, why: &str) {
    assert!(matches!(&a, JoinAnswer::Refused { why: w } if w.contains(why)), "{why}: {a:?}");
}
/// Gives the time of the core.
fn yet(a: JoinAnswer, why: &str) -> u64 {
    match a {
        JoinAnswer::Pending { why: w, now, .. } if w.contains(why) => now,
        a => panic!("{why}: {a:?}"),
    }
}
fn list(b: &Bench) -> Vec<MachineRow> {
    b.life.view().rows::<MachineRow>("")
}
fn ready(b: &Bench) -> bool {
    b.object("NodeGroup/web").condition("Ready").is_some_and(|c| c.answer == Answer::Yes)
}
fn said(b: &Bench) -> String {
    b.object("NodeGroup/web").condition("Ready").map(|c| c.text.clone()).unwrap_or_default()
}
fn asked(b: &Bench) -> Vec<String> {
    let open = |o: &OpRow| matches!(o.kind, OpKind::Permit { at: None });
    let all = b.life.view().rows::<OpRow>("");
    all.into_iter().filter(open).map(|o| format!("{} {}", o.label, o.step)).collect()
}
async fn heard(b: &Bench, m: &MachineRow, state: NodeState) {
    for _ in 0..20 {
        let mut tx = b.life.db.tx("test");
        let now = b.life.view().row::<MachineRow>(m.node.as_str()).unwrap();
        tx.put(MachineRow { state, ..now });
        if b.life.db.commit(tx).await.is_ok() {
            return;
        }
    }
    panic!("the store was always busy");
}
/// A group whose instances run, and none has joined.
async fn started(n: usize) -> Bench {
    // EC2 refuses a machine with a profile that is younger than this, and shows a new version of a template late.
    let slow = Settings { check_time: true, role_lag: 60_000, read_lag: 40_000, ..Settings::default() };
    let b = Bench::new(slow);
    b.apply(&group(&b, n)).await;
    links(&b);
    let known = |b: &Bench| {
        let v = b.life.view();
        let made = |o: &&kermanich_model::Object| {
            o.kind == INSTANCE && v.work(&o.id).handle.is_some() && o.is_ready()
        };
        b.life.of(&b.id).iter().filter(made).count() == n
    };
    b.until("the instances run", bench::minutes(20), known).await;
    b
}

#[tokio::test(start_paused = true)]
async fn the_machines_of_a_group_join_and_then_it_is_ready() {
    let b = started(2).await;
    tokio::time::sleep(bench::minutes(3)).await;
    assert!(!ready(&b) && said(&b).contains("web-1 joins"), "{}", said(&b));
    let (one, two) = (Asker::of(&b, 0), Asker::of(&b, 1));
    let a = one.join(&b).await;
    assert!(name(&a).starts_with("web-"), "{a:?}");
    // An answer can get lost. The same machine gets the same one again.
    assert_eq!(one.join(&b).await, a);
    let m = list(&b).pop().unwrap();
    let label = |k: &str| m.labels.get(k).map(String::as_str);
    assert_eq!((label("group"), label("ec2-instance")), (Some("web"), Some(one.instance.as_str())));
    assert_eq!(label("zone"), Some(format!("{REGION}a").as_str()));
    assert_ne!(name(&two.join(&b).await), name(&a));
    assert_eq!(list(&b).len(), 2);
    for m in list(&b) {
        heard(&b, &m, NodeState::Ready).await;
    }
    b.until("the group is ready", bench::minutes(10), ready).await;
    // One that is not heard is not ready, and the group says so.
    heard(&b, &m, NodeState::Lost).await;
    b.until("the group misses it", bench::minutes(10), |b| !ready(b) && said(b).contains(&m.name)).await;
    let status = b.object("NodeGroup/web").status.get("notReady").cloned();
    assert!(matches!(status, Some(Value::List(l)) if l.len() == 1));
    assert!(asked(&b).is_empty(), "nothing is deleted because of that: {:?}", asked(&b));
}

/// The group makes the role itself: without rights, within our limit, and with a profile for the machines.
#[tokio::test(start_paused = true)]
async fn the_role_of_the_machines_and_its_end() {
    let b = started(1).await;
    let of = |k: &str| b.real(k).pop().map(|o| o.model).unwrap_or_default();
    let role = of("AWS::IAM::Role");
    let installation = &b.trial.machine.installation;
    assert_eq!((&role["RoleName"], &role["Path"]), (&json!(ROLE), &json!(access_path(installation))));
    assert!(role["PermissionsBoundary"].as_str().unwrap().ends_with(&access_boundary(installation)));
    assert!(role["Policies"].is_null() && role["ManagedPolicyArns"].is_null(), "{role}");
    assert_eq!(of("AWS::IAM::InstanceProfile")["Roles"], json!([ROLE]));
    let first = Asker::token(&b);
    assert_eq!(first.cores.len(), 1);

    // A new member of the core is in the template for the machines that come later. Nothing happens to this one.
    let machine = b.real(INSTANCE).pop().unwrap().id;
    let nodes = b.life.engines.nodes.get().unwrap().clone();
    let mut two = first.cores.clone();
    two.push(CoreAt { address: "10.9.9.8:14610".parse().unwrap(), key: PublicKey([201; 32]) });
    nodes.set_cores(two.clone());
    b.until("the template names both", bench::minutes(20), |b| Asker::token(b).cores.len() == 2).await;
    // Who leads now lists them in another order.
    let versions = of(TEMPLATE)["LatestVersionNumber"].clone();
    two.reverse();
    nodes.set_cores(two);
    tokio::time::sleep(bench::minutes(30)).await;
    assert_eq!(of(TEMPLATE)["LatestVersionNumber"], versions, "the same members are no change");
    assert_eq!(b.real(INSTANCE).pop().unwrap().id, machine);

    assert_ne!(versions, "1");

    // Without the name in the file both go, after a signature: they are 2 of 5 objects. The machine stays.
    b.apply(&group(&b, 1).replace(&format!("    role: {ROLE}\n"), "")).await;
    let gone = |b: &Bench| {
        ["AWS::IAM::Role", "AWS::IAM::InstanceProfile"].iter().all(|k| b.real(k).iter().all(|o| o.id != ROLE))
    };
    for of in ["AWS::IAM::InstanceProfile", "AWS::IAM::Role"] {
        let asks = |b: &Bench| asked(b).iter().any(|a| a.starts_with(of));
        b.until("it is asked for", bench::minutes(30), asks).await;
        b.life.permit(&format!("{of}/{ROLE}")).await.unwrap();
    }
    b.until("the role is gone", bench::minutes(30), gone).await;
    tokio::time::sleep(bench::minutes(30)).await;
    assert!(asked(&b).is_empty(), "{:?}", asked(&b));
    // A machine more is made with the template as it is now, and the first one stays.
    let plan = b.apply(&group(&b, 2).replace(&format!("    role: {ROLE}\n"), "")).await;
    assert!(!plan.lines.iter().any(|l| l.object.ends_with("web-1")), "{:?}", plan.lines);
    b.until("a second one runs", bench::minutes(20), |b| b.real(INSTANCE).len() == 2).await;
    let made = b.real(INSTANCE).into_iter().map(|i| i.model["LaunchTemplate"]["Version"].clone());
    let mut all: Vec<_> = made.collect();
    all.sort_by_key(|v| v.to_string());
    assert_eq!(all, [json!("1"), json!("3")]);
    let data = of(TEMPLATE)["LaunchTemplateData"].clone();
    assert!(data["UserData"].is_null() && data["IamInstanceProfile"].is_null(), "{data}");
    assert!(b.real(INSTANCE).iter().any(|i| i.id == machine));
}

/// Each takes one thing away, and nobody gets in.
#[tokio::test(start_paused = true)]
async fn who_does_not_get_in() {
    let b = started(1).await;
    let good = Asker::of(&b, 0);
    // Another machine of the account, with the same role: not made by this group.
    let small = json!({"SubnetId": b.subnets[0], "InstanceType": "t4g.small"});
    let other = b.sim.make(REGION, INSTANCE, small).unwrap();
    no(Asker { instance: other, ..good.clone() }.join(&b).await, "has not made");
    let role = Asker { role: "kermanich-reader", ..good.clone() };
    no(role.join(&b).await, "does not have the account and the role");
    let far = Asker { from: "203.0.113.7".parse().unwrap(), ..good.clone() };
    yet(far.join(&b).await, "none of the addresses");
    // Somebody who has read the call of the machine and shows it with keys of their own.
    let (l, q) = (links(&b), good.asks(&b));
    no(l.prove(&q, &PublicKey([9; 32]), Some(good.from)).await, "signed for another machine");
    // One whose hash was made to fit afterwards: only AWS can tell that the signature does not.
    let thief = Asker { key: PublicKey([9; 32]), ..good.clone() };
    let mut p = thief.asks(&b);
    let real = q.proof.clone().unwrap();
    for h in p.proof.as_mut().unwrap().headers.iter_mut().filter(|h| h.0 != JOIN) {
        h.1 = real.header(&h.0).unwrap().to_owned();
    }
    no(l.prove(&p, &thief.key, Some(good.from)).await, "SignatureDoesNotMatch");
    // A machine that is stopped, and an account that nobody can ask.
    let turn = |to: &str| b.sim.edit(REGION, INSTANCE, &good.instance, |m| m["State"]["Name"] = json!(to));
    turn("stopped");
    yet(good.join(&b).await, "not shown as running");
    turn("running");
    b.sim.settings(|s| s.server_error = 1.0);
    yet(good.join(&b).await, "");
    b.sim.settings(|s| s.server_error = 0.0);
    assert!(list(&b).is_empty(), "nobody is on the list");
    let row = b.life.view().rows::<InstanceRow>("").pop().unwrap();
    assert!(row.key.is_none() && row.trouble.contains("203.0.113.7"), "{row:?}");
    // And after all that, the right one still gets in.
    assert_eq!(name(&good.join(&b).await), "web-1");
}

/// The clock of the core counts. A machine whose own is wrong learns it from the first answer.
#[tokio::test(start_paused = true)]
async fn a_machine_with_a_wrong_clock() {
    let b = started(1).await;
    let good = Asker::of(&b, 0);
    let before = b.sim.log().iter().filter(|e| e.action == "GetCallerIdentity").count();
    for off in [-30 * 24 * HOUR, -6 * 60_000, 6 * 60_000, 30 * 24 * HOUR] {
        let theirs = yet(Asker { off, ..good.clone() }.join(&b).await, "min apart");
        assert_eq!(theirs, b.life.db.world.now());
    }
    let after = b.sim.log().iter().filter(|e| e.action == "GetCallerIdentity").count();
    assert_eq!(before, after, "nobody has asked AWS about these");
    // A little is no reason.
    assert_eq!(name(&Asker { off: 4 * 60_000, ..good }.join(&b).await), "web-1");
}

/// It joined, and its keys are gone. Nobody can tell it from a thief, so it does not come back by itself.
#[tokio::test(start_paused = true)]
async fn a_machine_that_lost_its_keys() {
    let b = started(1).await;
    let good = Asker::of(&b, 0);
    good.join(&b).await;
    let m = list(&b).pop().unwrap();
    heard(&b, &m, NodeState::Ready).await;
    b.until("the group is ready", bench::minutes(10), ready).await;

    let new = Asker { key: PublicKey([77; 32]), ..good.clone() };
    no(new.join(&b).await, "other keys");
    heard(&b, &m, NodeState::Lost).await;
    b.until("the group says why", bench::minutes(10), |b| !ready(b) && said(b).contains("other keys")).await;
    tokio::time::sleep(bench::minutes(60)).await;
    assert!(asked(&b).is_empty() && b.real(INSTANCE).len() == 1, "nothing goes without a person");

    // A person takes it off the list. Its instance never comes back, and the group wants another one: that delete
    // needs a signature, because nobody has seen the machine empty.
    let mut tx = b.life.db.tx("test");
    tx.drop_row(b.life.view().row::<MachineRow>(m.node.as_str()).unwrap());
    b.life.db.commit(tx).await.unwrap();
    no(new.join(&b).await, "joins only once");
    no(good.join(&b).await, "joins only once");
    b.until("it asks for a signature", bench::minutes(30), |b| !asked(b).is_empty()).await;
    assert!(said(&b).contains("needs a signature"), "{}", said(&b));
    tokio::time::sleep(bench::minutes(60)).await;
    assert_eq!(b.real(INSTANCE).len(), 1, "it stays until somebody has signed");
    assert_eq!(b.life.permit("AWS::EC2::Instance/web-1").await.unwrap().len(), 1);
    let old = good.instance.clone();
    let another = |b: &Bench| {
        b.real(INSTANCE).into_iter().find(|i| i.id != old && i.model["State"]["Name"] == "running")
    };
    b.until("another one runs", bench::minutes(60), |b| another(b).is_some()).await;
    let next = another(&b).unwrap();
    let from = next.model["PrivateIp"].as_str().unwrap().parse().unwrap();
    let next = Asker { instance: next.id, key: PublicKey([78; 32]), from, ..good };
    for _ in 0..60 {
        if let JoinAnswer::Accepted(a) = next.join(&b).await {
            assert_eq!(a.name, "web-1");
            assert!(nodes::by_key(&b.life.view(), &next.key).is_some());
            return;
        }
        tokio::time::sleep(bench::minutes(1)).await;
    }
    panic!("the new one does not get in: {:?}\n{}", next.join(&b).await, b.state());
}
