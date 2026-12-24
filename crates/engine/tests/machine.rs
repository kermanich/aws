//! The last look before a machine group deletes an instance without a signature: a disk that came after the
//! gate was asked still stops the call. The owner's decision of 2026-12-21.
mod common;
use common::{REGION, World, object};
use kermanich_aws_sim::Settings;
use kermanich_engine_aws::decide;
use kermanich_model::{Loss, State, Value};
use kermanich_proto::engine::{Again, Call, Effect, Machine, Outcome, Perform, Subject};
use serde_json::json;
use std::collections::BTreeMap;

const INSTANCE: &str = "AWS::EC2::Instance";

fn delete(w: &World, id: &str, free: bool) -> Perform {
    let c = w.cloud(true);
    let handle = decide::handle(&c, id);
    let mut o = object(INSTANCE, "web-3", json!({"ImageId": "ami-0123456789abcdef0"}));
    o.state = State::Retiring;
    let machine = Machine { name: "m3".into(), instance: id.into(), released: false, free };
    Perform {
        subject: Subject {
            object: o,
            installation: "i".into(),
            namespace_path: "/n".into(),
            handle: Some(handle.clone()),
            reading: None,
            children: vec![],
            used: BTreeMap::new(),
            done: vec![],
            answers: BTreeMap::new(),
            operation: None,
            now: w.now(),
            cloud: Some(c),
            machine: Some(machine),
            copied_from: None,
        },
        call: Call {
            step: "delete".into(),
            effect: Effect::Delete,
            again: Again::Token,
            target: Some(handle),
            loss: Loss::Named("the machine".into()),
            longest_seconds: 600,
            request: Value::map([("delete", Value::text(id))]),
        },
        token: format!("token-{id}"),
        fresh_name: "name".into(),
        attempt: 1,
    }
}

#[tokio::test(start_paused = true)]
async fn a_disk_that_comes_late_stops_an_unsigned_delete() {
    let w = World::new(Settings::default());
    let (_, subnets) = w.network();
    let make = |m| w.account.make(REGION, INSTANCE, m).unwrap();
    let with_disk = make(json!({"SubnetId": subnets[0]}));
    let without = make(json!({"SubnetId": subnets[0]}));
    let zone =
        w.of(INSTANCE).into_iter().find(|i| i.id == with_disk).unwrap().model["AvailabilityZone"].clone();
    let disk =
        w.account.make(REGION, "AWS::EC2::Volume", json!({"AvailabilityZone": zone, "Size": 1})).unwrap();
    let a = json!({"VolumeId": disk, "InstanceId": with_disk, "Device": "/dev/xvdf"});
    w.account.make(REGION, "AWS::EC2::VolumeAttachment", a).unwrap();

    match w.engine.act(&delete(&w, &with_disk, true)).await {
        Outcome::Refused { fault, permanent: false } => assert_eq!(fault.code, "NeedsSignature", "{fault:?}"),
        o => panic!("deleted a machine with a disk: {o:?}"),
    }
    assert!(w.of(INSTANCE).iter().any(|i| i.id == with_disk));
    // A signed delete does not look: the person has seen the plan.
    assert!(!matches!(w.engine.act(&delete(&w, &with_disk, false)).await, Outcome::Refused { .. }));
    assert!(!matches!(w.engine.act(&delete(&w, &without, true)).await, Outcome::Refused { .. }));
}
