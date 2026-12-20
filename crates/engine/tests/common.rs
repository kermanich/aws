//! One simulated account, the engine on top of it, and a clock that jumps.
#![allow(dead_code)]
use kermanich_aws_sim::{Aws as Account, Settings};
use kermanich_engine_aws::{Aws, client::Budget};
use kermanich_model::{Object, Value};
use kermanich_proto::{
    cloud::{BudgetRequest, Credential, InCloud, Place, Urgency},
    secrets::Hidden,
};
use serde_json::{Value as Json, json};
use std::sync::{
    Arc, Once,
    atomic::{AtomicU64, Ordering},
};

pub const REGION: &str = "eu-north-1";
pub const START: u64 = 1_790_000_000_000;

pub struct World {
    pub account: Account,
    pub engine: Aws,
    pub calls: Arc<AtomicU64>,
    start: tokio::time::Instant,
}
pub fn types() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let p = kermanich_aws_types::test_package().unwrap_or_else(|e| panic!("{e}"));
        kermanich_types::install(p).unwrap();
    });
}
impl World {
    /// Needs a runtime with a paused clock.
    pub fn new(set: Settings) -> World {
        types();
        let start = tokio::time::Instant::now();
        let clock = move || START + start.elapsed().as_millis() as u64;
        let account = Account::new(set, clock);
        account.add_user(
            "test",
            "AKIATEST",
            "secret",
            vec![json!({"Statement": {"Effect": "Allow", "Action": "*"}})],
        );
        let calls = Arc::new(AtomicU64::new(0));
        let count = calls.clone();
        let budget: Budget = Arc::new(move |r| {
            if matches!(r, BudgetRequest::Take { .. }) {
                count.fetch_add(1, Ordering::Relaxed);
            }
            Box::pin(async {})
        });
        let engine = Aws::new(Arc::new(account.clone()), Arc::new(clock), budget, 4);
        World { account, engine, calls, start }
    }
    pub fn now(&self) -> u64 {
        START + self.start.elapsed().as_millis() as u64
    }
    pub fn cloud(&self, manage: bool) -> InCloud {
        InCloud {
            place: Place { cloud: "aws".into(), account: "123456789012".into(), region: REGION.into() },
            target: "t1".into(),
            manage,
            correct: false,
            credential: Some(Credential {
                key_id: "AKIATEST".into(),
                secret: Hidden::new(b"secret".to_vec()),
                session: Hidden::new(vec![]),
                expires: u64::MAX,
                name: "test".into(),
            }),
            urgency: Urgency::Change,
        }
    }
    /// A network with two subnets and a subnet group, made by hand.
    pub fn network(&self) -> (String, Vec<String>) {
        let vpc = self.account.make(REGION, "AWS::EC2::VPC", json!({"CidrBlock": "10.0.0.0/16"})).unwrap();
        let subnets: Vec<String> = [("a", 0), ("b", 1)]
            .map(|(z, i)| {
                let m = json!({"VpcId": vpc, "CidrBlock": format!("10.0.{i}.0/24"), "AvailabilityZone": format!("{REGION}{z}")});
                self.account.make(REGION, "AWS::EC2::Subnet", m).unwrap()
            })
            .to_vec();
        let g = json!({"DBSubnetGroupName": "group", "DBSubnetGroupDescription": "d", "SubnetIds": subnets});
        self.account.make(REGION, "AWS::RDS::DBSubnetGroup", g).unwrap();
        (vpc, subnets)
    }
    pub fn of(&self, kind: &str) -> Vec<kermanich_aws_sim::Object> {
        self.account.objects().into_iter().filter(|o| o.kind == kind && !o.by_aws).collect()
    }
}
pub fn v(j: Json) -> Value {
    Value::from_json(&j)
}
pub fn object(kind: &str, name: &str, spec: Json) -> Object {
    types();
    kermanich_conform::object(kind, name, &v(spec)).unwrap()
}
