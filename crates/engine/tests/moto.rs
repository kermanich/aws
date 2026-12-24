//! The calls that go to the services themselves, against `moto`: a simulation that other people have
//! written from AWS's behaviour. It has no Cloud Control, so it says nothing about the rest.
mod common;
use kermanich_aws_broker::{Account, Broker, Proof};
use kermanich_aws_wire::http::Http;
use kermanich_engine_aws::{Aws, decide, depth};
use kermanich_model::{Loss, Object, Value};
use kermanich_proto::{
    cloud::{BrokerReply, BrokerRequest, InCloud, Role},
    engine::{Again, Call, Effect, Outcome, Perform, Reading, Subject},
};
use serde_json::{Value as Json, json};
use std::{
    collections::BTreeMap,
    process::{Child, Command},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
struct Moto {
    _server: Server,
    python: String,
    url: String,
}
impl Moto {
    async fn start() -> Moto {
        let python = std::env::var("KERMANICH_BOTO_PYTHON")
            .expect("KERMANICH_BOTO_PYTHON is a Python with boto3 and moto[server]");
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut c = Command::new(&python);
        c.args(["-c", "from moto.server import main; main()", "-H", "127.0.0.1", "-p", &port.to_string()]);
        let server = Server(c.stderr(std::process::Stdio::null()).spawn().unwrap());
        for _ in 0..300 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Moto { _server: server, python, url: format!("http://127.0.0.1:{port}") };
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("moto did not start");
    }
    fn ask(&self, args: &[&str]) -> Json {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/moto.py");
        let o = Command::new(&self.python).arg(script).arg(&self.url).args(args).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice(&o.stdout).unwrap()
    }
}
fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}
fn perform(c: &InCloud, o: &Object, id: &str, request: Json) -> Perform {
    let handle = decide::handle(c, id);
    Perform {
        subject: Subject {
            object: o.clone(),
            installation: "i".into(),
            namespace_path: "/n".into(),
            handle: Some(handle.clone()),
            reading: None,
            children: vec![],
            used: BTreeMap::new(),
            done: vec![],
            answers: BTreeMap::new(),
            operation: None,
            now: now(),
            cloud: Some(c.clone()),
            machine: None,
            copied_from: None,
        },
        call: Call {
            step: "x".into(),
            effect: Effect::Run,
            again: Again::Never,
            target: Some(handle),
            loss: Loss::Nothing,
            longest_seconds: 60,
            request: Value::from_json(&request),
        },
        token: "token".into(),
        fresh_name: "name".into(),
        attempt: 1,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs KERMANICH_BOTO_PYTHON, a Python with boto3 and moto[server]"]
async fn own_calls_against_moto() {
    let moto = Moto::start().await;
    let key = moto.ask(&["make"])["key"].as_str().unwrap().to_owned();
    let transport = Arc::new(Http::simulation(&moto.url).unwrap());
    let aws = Aws::new(transport.clone(), Arc::new(now), Arc::new(|_| Box::pin(async {})), 4);
    let w = common::World::new(Default::default());
    let mut c = w.cloud(true);

    // The broker and who we are.
    let file = std::env::temp_dir().join(format!("kermanich-moto-{}", std::process::id()));
    std::fs::write(&file, "AKIATEST secret").unwrap();
    let a = Account { reader: "reader".into(), writer: "writer".into(), proof: Proof::Key(file.clone()) };
    let accounts = BTreeMap::from([("123456789012".to_owned(), a)]);
    let broker = Broker::with_keys(accounts, transport, Arc::new(now));
    let lend = BrokerRequest::Lend { place: c.place.clone(), role: Role::Reader, reason: "read".into() };
    let Ok(BrokerReply::Credential(lent)) = broker.answer(lend).await else { panic!("no credential") };
    std::fs::remove_file(file).unwrap();
    assert!(lent.expires > now() + 1_800_000, "{}", lent.expires);
    c.credential = Some(lent);
    assert_eq!(aws.client.account(&c).await.unwrap(), "123456789012");

    let before = moto.ask(&["look", &key]);
    assert_eq!((before["versions"].as_u64(), before["uploads"].as_u64()), (Some(31), Some(1)), "{before}");

    // A bucket with versions, a delete marker, an unfinished upload and names that need care.
    let bucket = common::object(depth::BUCKET, "b", json!({}));
    let r = aws.act(&perform(&c, &bucket, "bbb", json!({"operation": "empty"}))).await;
    assert!(matches!(r, Outcome::Done { .. }), "{r:?}");
    let now_ = moto.ask(&["look", &key]);
    assert_eq!((now_["versions"].as_u64(), now_["uploads"].as_u64()), (Some(0), Some(0)), "{now_}");

    // Tags as the sweep reads them.
    let j = aws.client.tagged(&c, json!({"TagFilters": [{"Key": "kermanich:installation"}]})).await.unwrap();
    assert_eq!(j["ResourceTagMappingList"][0]["ResourceARN"], "arn:aws:s3:::bbb", "{j}");

    // Keys.
    let k = common::object(depth::KEY, "k", json!({}));
    for (op, state) in
        [("rotate", "Enabled"), ("schedule-deletion", "PendingDeletion"), ("cancel-deletion", "Enabled")]
    {
        let r = aws.act(&perform(&c, &k, &key, json!({"operation": op}))).await;
        assert!(matches!(r, Outcome::Done { .. }), "{op}: {r:?}");
        assert_eq!(moto.ask(&["look", &key])["key"], state, "after {op}");
    }
    assert_eq!(moto.ask(&["look", &key])["rotations"], 1);

    // Databases. The same token gives the same snapshot.
    let db = common::object(depth::DATABASE, "db", json!({"DBInstanceClass": "db.t4g.micro"}));
    for _ in 0..2 {
        let r = aws.act(&perform(&c, &db, "db", json!({"operation": "snapshot"}))).await;
        assert!(matches!(r, Outcome::Done { .. }), "{r:?}");
    }
    let l = moto.ask(&["look", &key]);
    let all = l["snapshots"].as_object().unwrap();
    let mine: Vec<_> = all.iter().filter(|(n, _)| n.starts_with("db-")).collect();
    assert_eq!(mine.len(), 1, "{l}");
    assert_eq!(mine[0].1["kermanich:installation"], "i", "{l}");
    let r = aws.act(&perform(&c, &db, "db", json!({"operation": "reboot"}))).await;
    assert!(matches!(r, Outcome::Done { .. }), "{r:?}");
    let r = aws.act(&perform(&c, &db, "db", json!({"delete": "db", "snapshot": "db-final"}))).await;
    assert!(matches!(r, Outcome::Done { .. }), "{r:?}");
    let l = moto.ask(&["look", &key]);
    assert!(l["databases"].as_array().unwrap().is_empty() && l["snapshots"].get("db-final").is_some(), "{l}");
    let r = aws.act(&perform(&c, &db, "db", json!({"delete": "db", "snapshot": "db-final"}))).await;
    assert!(matches!(r, Outcome::Done { reading: Some(Reading::NotFound), .. }), "{r:?}");
}
