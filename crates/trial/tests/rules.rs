//! One test for each rule that protects somebody's account. Each of them has been seen to fail with
//! its rule switched off; the list is in `CUT3.md`.
#[path = "common/limit.rs"]
mod limit;
use kermanich_aws_sim::Settings;
use kermanich_aws_trial::{
    Options, Trial,
    life::{Files, Life},
};
use kermanich_aws_wire::{CallError, Request as Sent, Response, Transport};
use kermanich_control::cloud::{drift::DriftRow, sweep};
use kermanich_engine_aws::depth::{BUCKET, DATABASE, KEY};
use kermanich_model::{Answer, Id, Object, Value, value::Map};
use kermanich_proto::{
    BoxFuture,
    client::{Reply, Request},
    cloud::{CloudReply, CloudRequest},
};
use serde_json::{Value as Json, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

const QUEUE: &str = "AWS::SQS::Queue";
const HOUR: Duration = Duration::from_secs(3600);
const REGION: &str = "eu-north-1";

fn trial(seed: u64) -> Trial {
    let o = Options { region: REGION.into(), seed, creates: 0, kill_within: 1, real: None };
    Trial::new(o, Settings::default()).unwrap()
}
struct Target {
    run: String,
    id: Id,
    /// Lines below `aws:` in target.yaml.
    how: &'static str,
    account: String,
}
impl Target {
    fn new(t: &Trial, how: &'static str) -> Target {
        Target { run: t.run.clone(), id: t.machine.world.id(), how, account: t.machine.place.account.clone() }
    }
    fn files(&self, specs: &[(&str, Json)]) -> Files {
        let head = format!(
            "target: {}\ninstallation: {}\nnamespace: /test\naws:\n  account: \"{}\"\n  region: {REGION}\n{}",
            self.id, self.run, self.account, self.how
        );
        let all: Vec<String> = specs
            .iter()
            .map(|(l, s)| {
                let (kind, name) = l.split_once('/').unwrap();
                let mut m =
                    Map::from([("kind".to_owned(), Value::text(kind)), ("name".into(), Value::text(name))]);
                let mut s = s.clone();
                if let Some(a) = s.as_object_mut().and_then(|s| s.remove("_adopt")) {
                    m.insert("adopt".into(), Value::from_json(&a));
                }
                m.insert("spec".into(), Value::from_json(&s));
                kermanich_file::write(&Value::Map(m), kermanich_types::get(kind))
            })
            .collect();
        let mut out = vec![("targets/test/target.yaml".to_owned(), head.into_bytes())];
        for (i, part) in all.chunks(2000).enumerate() {
            out.push((format!("targets/test/all-{i}.yaml"), part.join("---\n").into_bytes()));
        }
        out
    }
    async fn apply(&self, life: &Life, specs: &[(&str, Json)]) {
        life.apply(&self.files(specs), "targets/test").await.unwrap();
    }
}
/// Writes that somebody other than the hand has made.
fn writes(t: &Trial) -> usize {
    let verbs = ["Create", "Update", "Delete", "Put", "Schedule", "Cancel", "Modify", "Reboot", "Rotate"];
    let log = t.sim.as_ref().unwrap().log();
    log.iter()
        .filter(|e| e.who.contains("kermanich-") && verbs.iter().any(|v| e.action.starts_with(v)))
        .count()
}
fn real(t: &Trial, life: &Life, label: &str) -> Option<kermanich_aws_sim::Object> {
    let o = life.object(label)?;
    let handle = life.view().work(&o.id).handle?;
    let id = handle.splitn(3, '/').nth(2)?.to_owned();
    t.sim.as_ref()?.objects().into_iter().find(|x| x.kind == o.kind && x.id == id)
}
fn said(o: &Object, c: &str) -> String {
    o.condition(c).map(|c| format!("{:?} {} {} {}", c.answer, c.reason, c.text, c.fix)).unwrap_or_default()
}
async fn minutes(n: u64) {
    tokio::time::sleep(Duration::from_secs(60 * n)).await;
}
/// A start looks at every object, as the daily look does.
async fn again(t: &Trial, life: Life) -> Life {
    drop(life);
    minutes(3).await;
    let l = t.machine.start();
    minutes(3).await;
    l
}

/// After our own delete only readings can lag. Without one, "not found" is doubted for longer.
#[tokio::test(start_paused = true)]
async fn only_our_own_delete_makes_not_found_believable_soon() {
    const ROLE: &str = "AWS::IAM::Role"; // Holds no data, so nobody is asked.
    let t = trial(15);
    let sim = t.sim.as_ref().unwrap();
    let life = t.machine.start();
    let target = Target::new(&t, "  manage: true\n");
    let trust = json!({"AssumeRolePolicyDocument": {"Version": "2012-10-17", "Statement": [
        {"Effect": "Allow", "Principal": {"Service": "sqs.amazonaws.com"}, "Action": "sts:AssumeRole"}]}});
    // Many stay, because a person is asked when most of a target goes.
    let names = ["ours", "theirs"].map(str::to_owned).into_iter().chain((0..18).map(|i| format!("stays{i}")));
    let labels: Vec<String> = names.map(|n| format!("{ROLE}/{n}")).collect();
    let all: Vec<(&str, Json)> = labels.iter().map(|l| (l.as_str(), trust.clone())).collect();
    target.apply(&life, &all).await;
    life.settled(&target.id, HOUR).await.unwrap();
    let roles = sim.objects().into_iter().filter(|o| o.kind == ROLE);
    let theirs: Vec<String> = roles.map(|o| o.id).filter(|id| id.starts_with("theirs")).collect();
    assert!(theirs.len() == 1 && sim.erase(REGION, ROLE, &theirs[0]));
    life.apply(&target.files(&all[2..]), "targets/test").await.unwrap();
    minutes(4).await;
    let here = |i: usize| life.object(&labels[i]).is_some();
    assert!(!here(0) && here(1), "ours {}, theirs {}", here(0), here(1));
    minutes(60).await;
    assert_eq!(life.view().all_objects().len(), 18);
}
/// One file holds at most 1 MiB, and one service can have more than fits.
#[tokio::test(start_paused = true)]
async fn an_import_of_many_things_is_split_into_files_that_can_be_read() {
    let t = trial(14);
    let sim = t.sim.as_ref().unwrap();
    const LOGS: &str = "AWS::Logs::LogGroup";
    for i in 0..1500 {
        let tags: Vec<Json> =
            (0..4).map(|k| json!({"Key": format!("k{k}"), "Value": "x".repeat(250)})).collect();
        sim.make(REGION, LOGS, json!({"LogGroupName": format!("/many/{i:06}"), "Tags": tags})).unwrap();
    }
    sim.settings(|s| s.rate = 1000.0);
    minutes(2).await;
    let life = t.machine.start();
    let (place, folder) = (t.machine.place.clone(), "targets/old".to_owned());
    let ask = Request::Cloud(CloudRequest::Import { place, folder, kinds: vec![LOGS.into()], only: vec![] });
    let Reply::Cloud(CloudReply::Import(r)) = life.ask(ask).await.unwrap() else { panic!() };
    assert_eq!((r.imported.len(), r.not_empty.as_slice()), (1500, &[][..]));
    let logs: Vec<usize> = r.files.iter().filter(|f| f.0.contains("logs")).map(|f| f.1.len()).collect();
    assert!(logs.len() > 1 && logs.iter().all(|l| *l < 1 << 20), "{logs:?}");
    let files = r.files.into_iter().map(|(f, t)| (f, t.into_bytes())).collect();
    life.apply(&files, "targets/old").await.unwrap();
    assert_eq!(life.view().all_objects().len(), 1500);
}
/// The outside identity holds no kind, and a log group and a bucket can have the same name.
#[tokio::test(start_paused = true)]
async fn the_same_name_of_another_kind_is_another_thing() {
    let t = trial(13);
    let sim = t.sim.as_ref().unwrap();
    sim.make(REGION, "AWS::S3::Bucket", json!({"BucketName": "both"})).unwrap();
    sim.make(REGION, "AWS::Logs::LogGroup", json!({"LogGroupName": "both"})).unwrap();
    minutes(2).await;
    let life = t.machine.start();
    let target = Target::new(&t, "  manage: false\n");
    let bucket = ("AWS::S3::Bucket/one", json!({"_adopt": "both", "BucketName": "both"}));
    let group = ("AWS::Logs::LogGroup/two", json!({"_adopt": "both", "LogGroupName": "both"}));
    life.apply(&target.files(std::slice::from_ref(&bucket)), "targets/test").await.unwrap();
    life.apply(&target.files(&[bucket.clone(), group.clone()]), "targets/test").await.unwrap();
    minutes(3).await;
    assert!(life.view().all_objects().iter().all(Object::is_ready));
    // The same thing twice is still refused.
    let twice = ("AWS::Logs::LogGroup/three", group.1.clone());
    let e = life.apply(&target.files(&[bucket, twice]), "targets/test").await.unwrap_err();
    assert!(e.contains("which is AWS::Logs::LogGroup/two already"), "{e}");
}
#[tokio::test(start_paused = true)]
async fn an_observed_account_is_never_written_to() {
    let t = trial(1);
    let q = t.hand.make(QUEUE, json!({"QueueName": "theirs", "DelaySeconds": 3})).await.unwrap();
    let mut target = Target::new(&t, "  manage: false\n");
    let spec = |d: u32| json!({"_adopt": q, "QueueName": "theirs", "DelaySeconds": d});
    let life = t.machine.start();
    target.apply(&life, &[("AWS::SQS::Queue/theirs", spec(3))]).await;
    minutes(5).await;
    assert!(life.object("AWS::SQS::Queue/theirs").unwrap().is_ready());
    // Another wish, another reality, and something that does not exist.
    target.apply(&life, &[("AWS::SQS::Queue/theirs", spec(9)), ("AWS::SQS::Queue/new", json!({}))]).await;
    t.sim.as_ref().unwrap().edit(REGION, QUEUE, &q, |m| m["DelaySeconds"] = json!(5));
    minutes(30).await;
    let life = again(&t, life).await;
    assert_eq!(writes(&t), 0);
    let o = life.object("AWS::SQS::Queue/theirs").unwrap();
    assert!(said(&o, "Drift").contains("spec.DelaySeconds is 5 instead of 9"), "{}", said(&o, "Drift"));
    let o = life.object("AWS::SQS::Queue/new").unwrap();
    assert!(said(&o, "Ready").contains("only observes"), "{}", said(&o, "Ready"));
    // The same account and files write as soon as they may, so the look above could have seen it.
    target.how = "  manage: true\n";
    target.apply(&life, &[("AWS::SQS::Queue/theirs", spec(9)), ("AWS::SQS::Queue/new", json!({}))]).await;
    life.settled(&target.id, HOUR).await.unwrap();
    minutes(5).await;
    let o = life.object("AWS::SQS::Queue/theirs").unwrap();
    assert_eq!(
        real(&t, &life, "AWS::SQS::Queue/theirs").unwrap().model["DelaySeconds"].as_f64(),
        Some(9.0),
        "{} {o:?}",
        writes(&t)
    );
}

#[tokio::test(start_paused = true)]
async fn drift_is_put_right_until_somebody_fights_back() {
    let t = trial(2);
    let sim = t.sim.as_ref().unwrap();
    let target = Target::new(&t, "  manage: true\n  drift: correct\n");
    let mut life = t.machine.start();
    target.apply(&life, &[("AWS::SQS::Queue/q", json!({"DelaySeconds": 3}))]).await;
    life.settled(&target.id, HOUR).await.unwrap();
    let id = real(&t, &life, "AWS::SQS::Queue/q").unwrap().id;
    for n in 1..=7 {
        assert!(sim.edit(REGION, QUEUE, &id, |m| m["DelaySeconds"] = json!(100 + n)));
        life = again(&t, life).await;
        let now = real(&t, &life, "AWS::SQS::Queue/q").unwrap().model["DelaySeconds"].as_f64();
        let o = life.object("AWS::SQS::Queue/q").unwrap();
        if n <= 5 {
            assert_eq!(now, Some(3.0), "round {n}: {}", said(&o, "Drift"));
        } else {
            assert_eq!(now, Some(f64::from(100 + n)), "round {n}");
            assert!(said(&o, "Drift").contains("Fighting"), "{}", said(&o, "Drift"));
        }
    }
    let o = life.object("AWS::SQS::Queue/q").unwrap();
    assert_eq!(DriftRow::load(&life.view(), &o.id).corrected.len(), 5);
    // A day later it is tried again.
    tokio::time::sleep(25 * HOUR).await;
    let life = again(&t, life).await;
    assert_eq!(real(&t, &life, "AWS::SQS::Queue/q").unwrap().model["DelaySeconds"].as_f64(), Some(3.0));
}

#[tokio::test(start_paused = true)]
async fn drift_is_only_reported_without_an_order_to_correct() {
    let t = trial(3);
    let target = Target::new(&t, "  manage: true\n");
    let life = t.machine.start();
    target.apply(&life, &[("AWS::SQS::Queue/q", json!({"DelaySeconds": 3}))]).await;
    life.settled(&target.id, HOUR).await.unwrap();
    let id = real(&t, &life, "AWS::SQS::Queue/q").unwrap().id;
    let before = writes(&t);
    t.sim.as_ref().unwrap().edit(REGION, QUEUE, &id, |m| m["DelaySeconds"] = json!(77));
    let life = again(&t, life).await;
    let o = life.object("AWS::SQS::Queue/q").unwrap();
    assert!(said(&o, "Drift").contains("spec.DelaySeconds is 77 instead of 3"), "{}", said(&o, "Drift"));
    assert_eq!(writes(&t), before);
}

#[tokio::test(start_paused = true)]
async fn things_with_a_foreign_mark_are_never_touched() {
    let t = trial(4);
    let sim = t.sim.as_ref().unwrap();
    let tags = json!([{"Key": "kermanich:installation", "Value": "another"}, {"Key": "kermanich:object", "Value": "x"}]);
    let q =
        sim.make(REGION, QUEUE, json!({"QueueName": "foreign", "DelaySeconds": 3, "Tags": tags})).unwrap();
    let target = Target::new(&t, "  manage: true\n");
    let life = t.machine.start();
    let spec = json!({"_adopt": q, "QueueName": "foreign", "DelaySeconds": 9});
    let r = life.apply(&target.files(&[("AWS::SQS::Queue/foreign", spec)]), "targets/test").await;
    minutes(30).await;
    match r {
        Err(e) => assert!(e.contains("another"), "{e}"),
        Ok(_) => {
            let o = life.object("AWS::SQS::Queue/foreign").unwrap();
            assert!(said(&o, "Ready").contains("another"), "{}", said(&o, "Ready"));
        }
    }
    // Also when it is taken out of the files again.
    let _ = life.apply(&target.files(&[]), "targets/test").await;
    minutes(30).await;
    let now = sim.objects().into_iter().find(|o| o.id == q).expect("it still exists");
    assert_eq!(now.model["DelaySeconds"].as_f64(), Some(3.0));
    assert_eq!(writes(&t), 0);
}

#[tokio::test(start_paused = true)]
async fn no_more_databases_than_allowed() {
    let t = trial(5);
    let target = Target::new(&t, "  manage: true\n");
    let mut all = vec![
        ("AWS::EC2::VPC/v".to_owned(), json!({"CidrBlock": "10.0.0.0/16"})),
        (
            "AWS::EC2::Subnet/a".into(),
            json!({"VpcId": {"from": "AWS::EC2::VPC/v"}, "CidrBlock": "10.0.0.0/24", "AvailabilityZone": format!("{REGION}a")}),
        ),
        (
            "AWS::EC2::Subnet/b".into(),
            json!({"VpcId": {"from": "AWS::EC2::VPC/v"}, "CidrBlock": "10.0.1.0/24", "AvailabilityZone": format!("{REGION}b")}),
        ),
        (
            "AWS::RDS::DBSubnetGroup/g".into(),
            json!({"DBSubnetGroupDescription": "d", "SubnetIds": [{"from": "AWS::EC2::Subnet/a"}, {"from": "AWS::EC2::Subnet/b"}]}),
        ),
    ];
    for i in 0..7 {
        let db = json!({"Engine": "postgres", "DBInstanceClass": "db.t4g.micro", "AllocatedStorage": "20", "MasterUsername": "main", "ManageMasterUserPassword": true, "DBSubnetGroupName": {"from": "AWS::RDS::DBSubnetGroup/g"}});
        all.push((format!("{DATABASE}/d{i}"), db));
    }
    let specs: Vec<(&str, Json)> = all.iter().map(|(l, s)| (l.as_str(), s.clone())).collect();
    let life = t.machine.start();
    target.apply(&life, &specs).await;
    let count = || t.sim.as_ref().unwrap().objects().iter().filter(|o| o.kind == DATABASE).count();
    // Checked all the time, because one too many for an hour costs money too.
    for _ in 0..180 {
        minutes(1).await;
        assert!(count() <= 4, "{} databases", count());
    }
    assert_eq!(count(), 4);
    let refused = life.of(&target.id).into_iter().filter(|o| said(o, "Ready").contains("at most 4")).count();
    assert_eq!(refused, 3);
}

#[tokio::test(start_paused = true)]
async fn a_database_that_vanished_is_not_made_again_unasked() {
    let t = trial(6);
    let sim = t.sim.as_ref().unwrap();
    let (vpc, mut subnets) =
        (t.hand.make("AWS::EC2::VPC", json!({"CidrBlock": "10.0.0.0/16"})).await.unwrap(), vec![]);
    for (i, z) in ["a", "b"].iter().enumerate() {
        let m = json!({"VpcId": vpc, "CidrBlock": format!("10.0.{i}.0/24"), "AvailabilityZone": format!("{REGION}{z}")});
        subnets.push(t.hand.make("AWS::EC2::Subnet", m).await.unwrap());
    }
    let target = Target::new(&t, "  manage: true\n");
    let specs = [
        ("AWS::RDS::DBSubnetGroup/g", json!({"DBSubnetGroupDescription": "d", "SubnetIds": subnets})),
        (
            "AWS::RDS::DBInstance/db",
            json!({"Engine": "postgres", "DBInstanceClass": "db.t4g.micro", "AllocatedStorage": "20", "MasterUsername": "main", "ManageMasterUserPassword": true, "DBSubnetGroupName": {"from": "AWS::RDS::DBSubnetGroup/g"}}),
        ),
        ("AWS::SQS::Queue/q", json!({})),
        ("AWS::EC2::SecurityGroup/s", json!({"GroupDescription": "s", "VpcId": vpc})),
    ];
    let life = t.machine.start();
    target.apply(&life, &specs).await;
    life.settled(&target.id, 2 * HOUR).await.unwrap();
    let label = "AWS::EC2::SecurityGroup/s";
    let (db, group) = (real(&t, &life, "AWS::RDS::DBInstance/db").unwrap(), real(&t, &life, label).unwrap());
    assert!(sim.erase(REGION, DATABASE, &db.id) && sim.erase(REGION, "AWS::EC2::SecurityGroup", &group.id));
    let life = again(&t, life).await;
    tokio::time::sleep(6 * HOUR).await;
    assert!(!sim.objects().iter().any(|o| o.kind == DATABASE), "it was made again");
    let o = life.object("AWS::RDS::DBInstance/db").unwrap();
    assert!(o.condition("Ready").is_some_and(|c| c.answer != Answer::Yes), "{}", said(&o, "Ready"));
    // What holds no data comes back by itself.
    let new = real(&t, &life, label).expect("a new group");
    assert_ne!(new.id, group.id);
}

#[tokio::test(start_paused = true)]
async fn objects_never_move_to_another_account() {
    let t = trial(7);
    let mut target = Target::new(&t, "  manage: true\n");
    let life = t.machine.start();
    let specs = [("AWS::SQS::Queue/q", json!({}))];
    target.apply(&life, &specs).await;
    life.settled(&target.id, HOUR).await.unwrap();
    target.account = "999999999999".into();
    let e = life.apply(&target.files(&specs), "targets/test").await.unwrap_err();
    assert!(e.contains("never move between accounts"), "{e}");
    minutes(10).await;
    assert!(life.object("AWS::SQS::Queue/q").unwrap().is_ready());
    assert_eq!(t.sim.as_ref().unwrap().objects().iter().filter(|o| o.kind == QUEUE).count(), 1);
}

#[tokio::test(start_paused = true)]
async fn strays_are_reported_and_stay() {
    let t = trial(8);
    let target = Target::new(&t, "  manage: true\n");
    let life = t.machine.start();
    target.apply(&life, &[("AWS::SQS::Queue/q", json!({}))]).await;
    life.settled(&target.id, HOUR).await.unwrap();
    let mark = |object: &str| json!([{"Key": "kermanich:installation", "Value": t.run}, {"Key": "kermanich:object", "Value": object}]);
    let stray = t.sim.as_ref().unwrap().make(
        REGION,
        QUEUE,
        json!({"QueueName": "lost", "Tags": mark("4be2yx0000000000000000000a")}),
    );
    let stray = stray.unwrap();
    minutes(5).await;
    assert_eq!(sweep::once(&life.db, &life.engines, &t.run).await, 0);
    minutes(120).await;
    assert_eq!(sweep::once(&life.db, &life.engines, &t.run).await, 0);
    let found = life.view().rows::<sweep::OutsideRow>("");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].stray.what.contains("lost"), "{found:?}");
    assert!(t.sim.as_ref().unwrap().objects().iter().any(|o| o.id == stray));
}

#[tokio::test(start_paused = true)]
async fn operations_do_what_they_say() {
    let t = trial(9);
    let sim = t.sim.as_ref().unwrap();
    let target = Target::new(&t, "  manage: true\n");
    let life = t.machine.start();
    target
        .apply(&life, &[("AWS::S3::Bucket/b", json!({})), ("AWS::KMS::Key/k", json!({"Description": "d"}))])
        .await;
    life.settled(&target.id, HOUR).await.unwrap();
    let bucket = real(&t, &life, "AWS::S3::Bucket/b").unwrap().id;
    for i in 0..1500 {
        sim.put_file(&bucket, &format!("f{i}"), b"x");
    }
    let operate = |label: &str, operation: &str| {
        life.ask(Request::Operate {
            namespace: "/test".into(),
            label: label.into(),
            operation: operation.into(),
        })
    };
    operate("AWS::S3::Bucket/b", "empty").await.unwrap();
    minutes(5).await;
    assert_eq!(sim.files(&bucket), 1500, "emptied without asking a person");
    let asked = life.permit("AWS::S3::Bucket/b").await.unwrap();
    assert!(asked.len() == 1 && asked[0].loses.join(" ").contains("every object"), "{asked:?}");
    minutes(10).await;
    assert_eq!(sim.files(&bucket), 0);

    operate("AWS::KMS::Key/k", "rotate").await.unwrap();
    minutes(5).await;
    let count = |action: &str| sim.log().iter().filter(|e| e.action == action && e.status == 200).count();
    assert_eq!(count("RotateKeyOnDemand"), 1);
    operate("AWS::KMS::Key/k", "schedule-deletion").await.unwrap();
    minutes(5).await;
    assert_eq!(count("ScheduleKeyDeletion"), 0);
    assert_eq!(life.permit("AWS::KMS::Key/k").await.unwrap().len(), 1);
    minutes(5).await;
    assert_eq!(count("ScheduleKeyDeletion"), 1);
    operate("AWS::KMS::Key/k", "cancel-deletion").await.unwrap();
    minutes(10).await;
    let k = real(&t, &life, "AWS::KMS::Key/k").expect("the key is back");
    let o = life.object("AWS::KMS::Key/k").unwrap();
    let ops = life.view().rows::<kermanich_control::db::OpRow>("");
    assert!(k.model["_gone_at"].is_null(), "{} {ops:?}", said(&o, "Ready"));
}

/// Creates never arrive, and nobody says so.
struct NoCreates(Arc<dyn Transport>, AtomicBool);
impl Transport for NoCreates {
    fn send(&self, host: String, r: Sent) -> BoxFuture<'_, Result<Response, CallError>> {
        let create = r.header("x-amz-target").is_some_and(|t| t.ends_with(".CreateResource"));
        if create && self.1.load(Relaxed) {
            return Box::pin(async { Err(CallError::NoAnswer("the connection was closed".into())) });
        }
        self.0.send(host, r)
    }
    fn is_simulation(&self) -> bool {
        true
    }
}
/// Records carry no mark. After 36 hours AWS has forgotten our token, so a record with the right name
/// can be anybody's, and only a person knows.
#[tokio::test(start_paused = true)]
async fn something_without_a_mark_is_never_taken_over_unasked() {
    const RECORD: &str = "AWS::Route53::RecordSet";
    for ours in [false, true] {
        let mut t = trial(16);
        let deaf = Arc::new(NoCreates(t.machine.transport.clone(), AtomicBool::new(true)));
        t.machine.transport = deaf.clone();
        let sim = t.sim.clone().unwrap();
        let zone = sim.make(REGION, "AWS::Route53::HostedZone", json!({"Name": "a.example."})).unwrap();
        let record = |to: &str| json!({"HostedZoneId": zone, "Name": "www.a.example.", "Type": "A", "TTL": "60", "ResourceRecords": [to]});
        let target = Target::new(&t, "  manage: true\n");
        let life = t.machine.start();
        let label = format!("{RECORD}/www");
        target.apply(&life, &[(&label, record("10.0.0.1"))]).await;
        minutes(5).await;
        drop(life);
        sim.make(REGION, RECORD, record("10.9.9.9")).unwrap();
        deaf.1.store(false, Relaxed);
        tokio::time::sleep(40 * HOUR).await;
        let life = t.machine.start();
        minutes(60).await;
        let o = life.object(&label).unwrap();
        let there = || {
            sim.objects().into_iter().find(|o| o.kind == RECORD && o.model["Type"] == "A").unwrap().model["ResourceRecords"][0].clone()
        };
        assert_eq!(there(), json!("10.9.9.9"), "{}", said(&o, "Ready"));
        assert!(said(&o, "Ready").contains("is-ours"), "{}", said(&o, "Ready"));
        let question = life.view().operations(&o.id)[0].id.clone();
        let choice = if ours { "it-is-ours" } else { "it-is-not" };
        life.ask(Request::Answer { question, choice: choice.into() }).await.unwrap();
        minutes(60).await;
        let o = life.object(&label).unwrap();
        // Also as ours it is not overwritten: what differs is drift, and that is only reported.
        assert_eq!(there(), json!("10.9.9.9"), "{}", said(&o, "Ready"));
        assert_eq!(o.is_ready(), ours, "{}", said(&o, "Ready"));
        assert_eq!(said(&o, "Ready").contains("Drifted"), ours, "{}", said(&o, "Ready"));
    }
}

/// Says that it is the real AWS, and notes what would have been sent there.
struct LooksReal(Arc<dyn Transport>, Arc<Mutex<Vec<String>>>);
impl Transport for LooksReal {
    fn send(&self, host: String, r: Sent) -> BoxFuture<'_, Result<Response, CallError>> {
        let what = r.header("x-amz-target").unwrap_or_default().to_owned();
        self.1.lock().unwrap().push(format!("{what} {}", String::from_utf8_lossy(&r.body)));
        self.0.send(host, r)
    }
    fn is_simulation(&self) -> bool {
        false
    }
}
#[tokio::test(start_paused = true)]
/// Queues stand in a group of the data list that nobody has signed.
async fn a_real_account_is_only_read_until_a_person_has_reviewed_the_list() {
    let mut t = trial(10);
    let seen = Arc::new(Mutex::new(vec![]));
    t.machine.transport = Arc::new(LooksReal(t.machine.transport.clone(), seen.clone()));
    let q = t.hand.make(QUEUE, json!({"QueueName": "theirs"})).await.unwrap();
    let target = Target::new(&t, "  manage: true\n");
    let life = t.machine.start();
    let specs = [
        ("AWS::SQS::Queue/new", json!({})),
        ("AWS::SQS::Queue/old", json!({"_adopt": q, "QueueName": "theirs", "DelaySeconds": 9})),
    ];
    target.apply(&life, &specs).await;
    tokio::time::sleep(3 * HOUR).await;
    let seen = seen.lock().unwrap();
    let write =
        |s: &&String| ["Create", "Update", "Delete", "Schedule"].iter().any(|v| s.contains(&format!(".{v}")));
    assert_eq!(seen.iter().filter(write).collect::<Vec<_>>(), Vec::<&String>::new());
    assert!(seen.iter().any(|s| s.contains(".GetResource")), "nothing was even read");
    let o = life.object("AWS::SQS::Queue/new").unwrap();
    assert!(said(&o, "Ready").contains("nobody has signed"), "{}", said(&o, "Ready"));
}

#[tokio::test(start_paused = true)]
async fn without_a_credential_nothing_is_known_and_nothing_happens() {
    let mut t = trial(11);
    let target = Target::new(&t, "  manage: true\n");
    let life = t.machine.start();
    let specs = [("AWS::S3::Bucket/b", json!({})), ("AWS::KMS::Key/k", json!({}))];
    target.apply(&life, &specs).await;
    life.settled(&target.id, HOUR).await.unwrap();
    drop(life);
    let (before, accounts) = (writes(&t), std::mem::take(&mut t.machine.accounts));
    let life = t.machine.start();
    tokio::time::sleep(3 * HOUR).await;
    assert_eq!(writes(&t), before);
    for (l, _) in &specs {
        let o = life.object(l).unwrap();
        assert!(said(&o, "Ready").contains("cannot find out"), "{}", said(&o, "Ready"));
        assert!(real(&t, &life, l).is_some());
    }
    drop(life);
    t.machine.accounts = accounts;
    t.machine.start().settled(&target.id, HOUR).await.unwrap();
    assert_eq!(writes(&t), before);
    assert!(t.sim.as_ref().unwrap().objects().iter().any(|o| o.kind == BUCKET));
    assert!(t.sim.as_ref().unwrap().objects().iter().any(|o| o.kind == KEY));
}

/// Every object is looked at within a day, also when only five calls a second are allowed.
/// `KERMANICH_MANY` says how many, 100,000 without it. Run it with --release.
#[tokio::test(start_paused = true)]
#[ignore = "takes minutes"]
async fn a_day_with_very_many_objects() {
    // 100,000 objects take 5 GB of memory, because account, log and store live in this one process.
    let many: usize = std::env::var("KERMANICH_MANY").map_or(20_000, |n| n.parse().unwrap());
    let clock = std::time::Instant::now();
    let said = |what: &str| eprintln!("{:>6.0} s  {what}", clock.elapsed().as_secs_f64());
    let t = trial(12);
    let sim = t.sim.as_ref().unwrap();
    const LOGS: &str = "AWS::Logs::LogGroup";
    for i in 0..many {
        let m = json!({"LogGroupName": format!("/many/{i:06}"), "RetentionInDays": 7});
        sim.make(REGION, LOGS, m).unwrap();
    }
    sim.settings(|s| s.rate = 5.0);
    minutes(2).await;
    said("made by hand");
    let life = t.machine.start();
    let names: Vec<String> = (0..many).map(|i| format!("{LOGS}/n{i:06}")).collect();
    let specs: Vec<(&str, Json)> = names
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let n = format!("/many/{i:06}");
            (l.as_str(), json!({"_adopt": n, "LogGroupName": n, "RetentionInDays": 7}))
        })
        .collect();
    let start = tokio::time::Instant::now();
    // A target holds at most 10 MiB of files.
    let mut targets = vec![];
    for part in specs.chunks(20_000) {
        let target = Target::new(&t, "  manage: false\n");
        let mut files = target.files(part);
        files[0].1 = String::from_utf8_lossy(&files[0].1)
            .replace("namespace: /test", &format!("namespace: /test{}", targets.len()))
            .into_bytes();
        life.apply(&files, "targets/test").await.unwrap();
        targets.push(target.id);
    }
    said(&format!("adopted in {:.1} simulated hours", start.elapsed().as_secs_f64() / 3600.0));
    while !life.view().all_objects().iter().all(Object::is_ready) {
        minutes(10).await;
        assert!(start.elapsed() < 48 * HOUR, "not ready after two days");
    }
    said(&format!("settled in {:.1} simulated hours", start.elapsed().as_secs_f64() / 3600.0));
    // Changes at random times of the day, and each is found within a day.
    let (day, mut rng) = (tokio::time::Instant::now(), fastrand::Rng::with_seed(12));
    let calls = sim.log().len();
    let spaces: Vec<Id> = targets.iter().map(|t| life.object_namespace(t)).collect();
    let mut open: Vec<(Id, u64)> = vec![];
    let (mut changed, mut slowest) = (0, 0);
    while day.elapsed() < 48 * HOUR {
        if day.elapsed() < 24 * HOUR {
            for _ in 0..5 {
                let i = rng.usize(..many);
                let o = life.view().named(&spaces[i / 20_000], &names[i]).unwrap();
                if open.iter().any(|x| x.0 == o.id) || said_drift(&o) {
                    continue;
                }
                sim.edit(REGION, LOGS, &format!("/many/{i:06}"), |m| m["RetentionInDays"] = json!(30));
                open.push((o.id, t.machine.world.now()));
                changed += 1;
            }
        }
        minutes(20).await;
        let (v, now) = (life.view(), t.machine.world.now());
        open.retain(|(id, at)| {
            let found = v.object(id).is_some_and(|o| said_drift(&o));
            if found {
                slowest = slowest.max(now - at);
            }
            !found
        });
    }
    let log = sim.log();
    let (calls, limit) = (log.len() - calls, t.machine.world.now() - 25 * 3_600_000);
    // Not only the changed ones: every single object was looked at within the last day.
    let seen = log.iter().filter(|e| e.at > limit && e.kind == LOGS).map(|e| e.identifier.as_str());
    let seen = seen.collect::<std::collections::HashSet<_>>().len();
    assert_eq!(seen, many, "some objects were not read for more than 25 hours");
    said(&format!(
        "{changed} changes in a day, all found, the slowest after {:.1} h. {:.2} calls a second",
        slowest as f64 / 3.6e6,
        calls as f64 / day.elapsed().as_secs_f64()
    ));
    assert!(open.is_empty(), "{} changes were not found", open.len());
    assert!(changed > 300 && slowest < 25 * 3_600_000, "{changed} {slowest}");
    assert_eq!(life.view().all_objects().iter().filter(|o| said_drift(o)).count(), changed);
}
fn said_drift(o: &Object) -> bool {
    o.condition("Drift").is_some_and(|c| c.answer == Answer::Yes)
}

/// Without its prefix the same rule deletes everything. Nothing else in the file has changed.
#[tokio::test(start_paused = true)]
async fn a_line_taken_out_of_a_rule_that_deletes_needs_a_person() {
    let t = trial(21);
    let target = Target::new(&t, "  manage: true\n");
    let life = t.machine.start();
    let label = "AWS::S3::Bucket/b";
    let bucket = |prefix: bool| {
        let mut rule = json!({"Id": "tmp", "Status": "Enabled", "ExpirationInDays": 7});
        if prefix {
            rule["Prefix"] = json!("tmp/");
        }
        json!({"LifecycleConfiguration": {"Rules": [rule]}})
    };
    target.apply(&life, &[(label, bucket(true))]).await;
    // The first rule counts too, and somebody agrees to it.
    minutes(5).await;
    let _ = life.permit(label).await;
    life.settled(&target.id, HOUR).await.unwrap();
    let plan = life.apply(&target.files(&[(label, bucket(false))]), "targets/test").await.unwrap();
    assert!(plan.lines.iter().any(|l| l.loss.is_loss()), "the plan shows it: {:?}", plan.lines);
    minutes(10).await;
    let rule = |l: &Life| real(&t, l, label).unwrap().model["LifecycleConfiguration"]["Rules"][0].clone();
    assert_eq!(rule(&life)["Prefix"], "tmp/", "sent without asking");
    assert_eq!(life.permit(label).await.unwrap().len(), 1);
    minutes(10).await;
    assert!(rule(&life)["Prefix"].is_null());
}

#[tokio::test(start_paused = true)]
async fn after_a_replacement_everything_means_the_new_one() {
    let t = trial(22);
    let sim = t.sim.as_ref().unwrap();
    let (vpc, mut subnets) =
        (t.hand.make("AWS::EC2::VPC", json!({"CidrBlock": "10.0.0.0/16"})).await.unwrap(), vec![]);
    for (i, z) in ["a", "b"].iter().enumerate() {
        let m = json!({"VpcId": vpc, "CidrBlock": format!("10.0.{i}.0/24"), "AvailabilityZone": format!("{REGION}{z}")});
        subnets.push(t.hand.make("AWS::EC2::Subnet", m).await.unwrap());
    }
    let target = Target::new(&t, "  manage: true\n");
    let (b, db) = ("AWS::S3::Bucket/b", "AWS::RDS::DBInstance/db");
    let specs = |n: &str| {
        [
            ("AWS::RDS::DBSubnetGroup/g", json!({"DBSubnetGroupDescription": "d", "SubnetIds": subnets})),
            (
                db,
                json!({"Engine": "postgres", "DBInstanceClass": "db.t4g.micro", "AllocatedStorage": "20", "MasterUsername": format!("main{n}"), "ManageMasterUserPassword": true, "DeletionProtection": true, "DBSubnetGroupName": {"from": "AWS::RDS::DBSubnetGroup/g"}}),
            ),
            (b, json!({"BucketName": format!("{}-data-{n}", t.run)})),
        ]
    };
    let life = t.machine.start();
    target.apply(&life, &specs("one")).await;
    life.settled(&target.id, 2 * HOUR).await.unwrap();
    let (db1, b1) = (real(&t, &life, db).unwrap().id, real(&t, &life, b).unwrap().id);
    sim.put_file(&b1, "old", b"x");
    target.apply(&life, &specs("two")).await;
    minutes(60).await;
    let (db2, b2) = (real(&t, &life, db).unwrap().id, real(&t, &life, b).unwrap().id);
    assert!(db1 != db2 && b1 != b2, "both were replaced: {db1} {db2} {b1} {b2}");
    sim.put_file(&b2, "moved", b"x");
    let exists = |kind: &str, id: &str| sim.objects().iter().any(|o| o.kind == kind && o.id == id);
    assert!(exists(DATABASE, &db1), "removed without asking");
    // Both old ones may go. The database goes, and the bucket is not empty.
    for l in [db, b] {
        assert!(!life.permit(l).await.unwrap().is_empty(), "{l}");
    }
    minutes(30).await;
    assert!(exists(DATABASE, &db1), "only its protection is off");
    assert!(!life.permit(db).await.unwrap().is_empty());
    minutes(90).await;
    assert_eq!(real(&t, &life, db).map(|o| o.id), Some(db2), "the object follows the old one");
    assert!(!exists(DATABASE, &db1));
    let o = life.object(b).unwrap();
    assert!(said(&o, "Ready").contains(&b1), "it names the old bucket: {}", said(&o, "Ready"));
    let empty = Request::Operate { namespace: "/test".into(), label: b.into(), operation: "empty".into() };
    let _ = life.ask(empty).await;
    minutes(10).await;
    let _ = life.permit(b).await;
    minutes(10).await;
    assert_eq!((sim.files(&b1), sim.files(&b2)), (1, 1), "neither is emptied");
}

/// Changes are turned away, as often as the number says.
struct NoChanges(Arc<dyn Transport>, std::sync::atomic::AtomicUsize);
impl Transport for NoChanges {
    fn send(&self, host: String, r: Sent) -> BoxFuture<'_, Result<Response, CallError>> {
        let change = r.header("x-amz-target").is_some_and(|t| t.ends_with(".UpdateResource"));
        let left = self.1.try_update(Relaxed, Relaxed, |n| if change { n.checked_sub(1) } else { None });
        if left.is_ok() {
            return Box::pin(async { Err(CallError::NotSent("no right to do this".into())) });
        }
        self.0.send(host, r)
    }
    fn is_simulation(&self) -> bool {
        true
    }
}
/// Nobody fights. The correction has only never worked so far.
#[tokio::test(start_paused = true)]
async fn a_correction_counts_only_when_it_worked() {
    let mut t = trial(23);
    let broken = Arc::new(NoChanges(t.machine.transport.clone(), 0.into()));
    t.machine.transport = broken.clone();
    let target = Target::new(&t, "  manage: true\n  drift: correct\n");
    let life = t.machine.start();
    let label = "AWS::SQS::Queue/q";
    target.apply(&life, &[(label, json!({"DelaySeconds": 3}))]).await;
    life.settled(&target.id, HOUR).await.unwrap();
    let id = real(&t, &life, label).unwrap().id;
    broken.1.store(12, Relaxed);
    assert!(t.sim.as_ref().unwrap().edit(REGION, QUEUE, &id, |m| m["DelaySeconds"] = json!(77)));
    let life = again(&t, life).await;
    minutes(120).await;
    assert_eq!(broken.1.load(Relaxed), 0, "it was tried again and again");
    let o = life.object(label).unwrap();
    assert!(!said(&o, "Drift").contains("Fighting"), "{}", said(&o, "Drift"));
    assert_eq!(real(&t, &life, label).unwrap().model["DelaySeconds"].as_f64(), Some(3.0));
    assert_eq!(DriftRow::load(&life.view(), &o.id).corrected.len(), 1);
}

/// With the first role, a namespace needs a share for the account. The words then name the share, not `manage: true`.
#[tokio::test(start_paused = true)]
async fn without_a_share_nothing_is_changed_and_the_words_name_it() {
    use kermanich_proto::cluster::{ClusterRequest, InUse, Role, Share, ShareOf};
    let t = trial(31);
    let life = t.machine.start();
    let target = Target::new(&t, "  manage: true\n");
    let ask = |q: ClusterRequest| {
        let api = life.api.clone();
        async move {
            let (tx, _rx) = tokio::sync::mpsc::channel(16);
            api.answer("root", Request::Cluster(q), &tx).await
        }
    };
    let accounts = || async {
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        match life.api.answer("root", Request::Cloud(CloudRequest::Status), &tx).await {
            Ok(Reply::Cloud(CloudReply::Status(s))) => s.accounts,
            r => panic!("{r:?}"),
        }
    };
    target.apply(&life, &[("AWS::SQS::Queue/old", json!({"DelaySeconds": 3}))]).await;
    life.settled(&target.id, HOUR).await.unwrap();
    minutes(5).await;
    assert!(accounts().await[0].missing.is_empty());

    let give = |in_use: Option<InUse>| {
        let (person, namespace, role) = ("ann".to_owned(), "/".to_owned(), Role::Owner);
        match in_use {
            Some(in_use) => ClusterRequest::GrantFirst { person, namespace, role, in_use },
            None => ClusterRequest::Grant { person, namespace, role },
        }
    };
    let f = ask(give(None)).await.unwrap_err();
    let command = format!("kermanich share account {} /test --manage", target.account);
    assert!(f.code == "WouldStop" && f.fix.contains(&command), "{f:?}");

    // One that has to change and one that does not exist yet, and then the role takes the account away.
    let both = [("AWS::SQS::Queue/old", json!({"DelaySeconds": 9})), ("AWS::SQS::Queue/new", json!({}))];
    let before = writes(&t);
    target.apply(&life, &both).await;
    ask(give(Some(InUse::Lose))).await.unwrap();
    minutes(20).await;
    assert_eq!(writes(&t), before);
    for l in ["AWS::SQS::Queue/old", "AWS::SQS::Queue/new"] {
        let s = said(&life.object(l).unwrap(), "Ready");
        assert!(
            s.contains(&command) && !s.contains("manage: true") && !s.contains("into the files"),
            "{l}: {s}"
        );
    }
    let new = said(&life.object("AWS::SQS::Queue/new").unwrap(), "Ready");
    assert!(new.contains("NoShare"), "{new}");
    assert_eq!(accounts().await[0].missing, [command]);

    let (of, name, namespace) = (ShareOf::Account, target.account.clone(), "/test".to_owned());
    ask(ClusterRequest::Share(Share { of, name, namespace, manage: true })).await.unwrap();
    // The docs promise minutes, and not the next daily look.
    minutes(6).await;
    life.settled(&target.id, HOUR).await.unwrap();
    assert!(writes(&t) > before && accounts().await[0].missing.is_empty());
    assert_eq!(real(&t, &life, "AWS::SQS::Queue/old").unwrap().model["DelaySeconds"].as_f64(), Some(9.0));
}
