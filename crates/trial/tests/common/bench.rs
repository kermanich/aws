//! Base resources whose class is `aws`, in a simulated account: files, a core, the engine, machines.
use kermanich_aws_sim::{Aws as Sim, Object as Real, Settings};
use kermanich_aws_trial::{
    Options, Trial,
    life::{Files, Life},
};
use kermanich_control::{
    db::NodeRow,
    nodes::{Drain, MachineRow, NodeState},
};
use kermanich_model::{Id, Object};
use kermanich_proto::{client::Plan, node::Hello};
use serde_json::{Value as Json, json};
use std::{net::Ipv4Addr, time::Duration};

pub const REGION: &str = "eu-central-1";
pub const TARGET: &str = "targets/edge";
pub struct Bench {
    pub trial: Trial,
    pub life: Life,
    pub sim: Sim,
    pub id: Id,
    pub vpc: String,
    pub subnets: Vec<String>,
}
pub fn minutes(n: u64) -> Duration {
    Duration::from_secs(60 * n)
}
/// A test can ask for several. `KERMANICH_SEED=2195,4225` gives them in this order, and the last one for all others.
pub fn seed() -> u64 {
    thread_local!(static ASKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });
    let n = ASKED.replace(ASKED.get() + 1);
    let all = std::env::var("KERMANICH_SEED").unwrap_or_default();
    let all: Vec<u64> = all.split(',').filter_map(|s| s.trim().parse().ok()).collect();
    let seed = all.get(n).or(all.last()).copied();
    let seed = seed.unwrap_or_else(|| fastrand::u64(..10_000));
    println!("KERMANICH_SEED={seed}");
    seed
}

impl Bench {
    /// An account with a network that somebody made before: two subnets and a way to the internet.
    pub fn new(set: Settings) -> Bench {
        let o = Options { region: REGION.into(), seed: seed(), creates: 0, kill_within: 0, real: None };
        let trial = Trial::new(o, set).unwrap();
        let sim = trial.sim.clone().unwrap();
        let make = |k: &str, m: Json| sim.make(REGION, k, m).unwrap();
        let vpc = make("AWS::EC2::VPC", json!({"CidrBlock": "10.0.0.0/16"}));
        let subnet = |i: u8, z: &str| {
            let zone = format!("{REGION}{z}");
            make(
                "AWS::EC2::Subnet",
                json!({"VpcId": vpc, "CidrBlock": format!("10.0.{i}.0/24"), "AvailabilityZone": zone}),
            )
        };
        let subnets = vec![subnet(1, "a"), subnet(2, "b")];
        let gateway = make("AWS::EC2::InternetGateway", json!({}));
        make("AWS::EC2::VPCGatewayAttachment", json!({"VpcId": vpc, "InternetGatewayId": gateway}));
        let life = trial.machine.start();
        Bench { life, sim, id: trial.machine.world.id(), vpc, subnets, trial }
    }
    /// A real account. The network was made before, and whoever made it cleans up. `sim` stays empty.
    #[allow(dead_code)]
    pub fn real_account(real: kermanich_aws_trial::Real, vpc: String, subnets: Vec<String>) -> Bench {
        let o = Options { region: REGION.into(), seed: seed(), creates: 0, kill_within: 0, real: Some(real) };
        let trial = Trial::new(o, Settings::default()).unwrap();
        let life = trial.machine.start();
        let sim = Sim::new(Settings::default(), || 0);
        Bench { life, sim, id: trial.machine.world.id(), vpc, subnets, trial }
    }
    /// Ends the core wherever it is, and starts another one on the same store.
    pub fn restart(self) -> Bench {
        drop(self.life);
        Bench { life: self.trial.machine.start(), ..self }
    }
    pub fn files(&self, objects: &str) -> Files {
        self.files_with(objects, true)
    }
    pub fn files_with(&self, objects: &str, account: bool) -> Files {
        let m = &self.trial.machine;
        let mut text = format!("target: {}\ninstallation: {}\nnamespace: /edge\n", self.id, m.installation);
        if account {
            text +=
                &format!("aws:\n  account: \"{}\"\n  region: {REGION}\n  manage: true\n", m.place.account);
        }
        vec![
            (format!("{TARGET}/target.yaml"), text.into_bytes()),
            (format!("{TARGET}/all.yaml"), objects.as_bytes().to_vec()),
        ]
    }
    /// Everything goes.
    pub fn empty(&self) -> Files {
        let mut f = self.files("");
        f[0].1.extend_from_slice(b"retire: true\n");
        f.truncate(1);
        f
    }
    pub async fn apply(&self, objects: &str) -> Plan {
        self.life.apply(&self.files(objects), TARGET).await.unwrap()
    }
    pub async fn plan(&self, objects: &str) -> Result<Plan, String> {
        self.life.plan(&self.files(objects), TARGET).await
    }
    pub async fn ready(&self, limit: Duration) {
        let r = self.life.settled(&self.id, limit).await;
        r.unwrap_or_else(|e| panic!("{e}\n{}", self.state()));
    }
    pub async fn until(&self, what: &str, limit: Duration, f: impl Fn(&Bench) -> bool) {
        let r = self.life.until(what, limit, |_| if f(self) { Ok(()) } else { Err(self.state()) }).await;
        r.unwrap_or_else(|e| panic!("{e}"));
    }
    pub fn state(&self) -> String {
        let all = self.life.of(&self.id);
        let line = |o: &Object| {
            let c = o.condition("Ready").map(|c| c.text.clone()).unwrap_or_default();
            format!("{} {:?}: {c} {}", o.label(), o.state, o.status.to_json().unwrap_or_default())
        };
        all.iter().map(line).collect::<Vec<_>>().join("\n")
    }
    pub fn real(&self, kind: &str) -> Vec<Real> {
        self.sim.objects().into_iter().filter(|o| o.kind == kind && !o.by_aws).collect()
    }
    pub fn object(&self, label: &str) -> Object {
        self.life.object(label).unwrap_or_else(|| panic!("no {label}\n{}", self.state()))
    }
    pub fn node(n: u8) -> Id {
        Id::parse(&format!("{n:0>26}")).unwrap()
    }
    /// A machine of ours at 10.0.1.n, as the core knows it.
    pub async fn machine(&self, n: u8, state: NodeState, f: impl Fn(&mut MachineRow, &mut Hello)) {
        let (db, node) = (&self.life.db, Bench::node(n));
        for _ in 0..20 {
            let v = db.view();
            let address = Ipv4Addr::new(100, 64, n, 1);
            let mut m = v.row::<MachineRow>(node.as_str()).unwrap_or_else(|| MachineRow {
                rev: 0,
                node: node.clone(),
                name: format!("m{n}"),
                key: None,
                address,
                labels: Default::default(),
                state,
                since: 0,
                why: String::new(),
                drain: None,
                dead: None,
                blocked: None,
                over: vec![],
                closed: None,
                locked: None,
                battery: None,
            });
            m.state = state;
            let mut row = v.row::<NodeRow>(node.as_str()).unwrap_or_else(|| {
                let hello = json!({
                    "node": node, "name": format!("m{n}"), "boot": "1", "agent_version": "0", "protocol_min": 1,
                    "protocol_max": 1, "platform": "linux/arm64", "kernel": "6", "cpu_milli": 1000,
                    "memory_bytes": 1u64 << 30, "slots": 10, "address": address,
                    "endpoint": format!("10.0.1.{n}:51820"),
                });
                NodeRow { rev: 0, hello: serde_json::from_value(hello).unwrap(), booted: 0 }
            });
            f(&mut m, &mut row.hello);
            let mut tx = db.tx("test");
            tx.put(m);
            tx.put(row);
            if db.commit(tx).await.is_ok() {
                return;
            }
        }
        panic!("the store was always busy");
    }
    pub async fn drain(&self, n: u8, on: bool) {
        let d = Drain { reason: "new kernel".into(), by: "tester".into(), until: u64::MAX };
        self.machine(n, NodeState::Ready, |m, _| m.drain = on.then(|| d.clone())).await;
    }
}
