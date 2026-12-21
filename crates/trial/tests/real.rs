//! Classes of the kind `aws` in a real account: a balancer in front of two machines, and a bucket. It costs
//! money, so it is left out unless somebody asks. Whoever starts it makes the network and the machines and
//! cleans up afterwards.
#[path = "common/bench.rs"]
#[allow(dead_code)]
mod bench;
#[path = "common/limit.rs"]
mod limit;
use bench::{Bench, TARGET, minutes};
use kermanich_aws_broker::{Account, Proof};
use kermanich_aws_trial::Real;
use kermanich_control::{builtin::aws::bucket::BUCKET, builtin::aws::entry::*, nodes::NodeState};
use kermanich_model::Value;
use kermanich_proto::secrets::Hidden;
use serde_json::{Value as Json, json};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

fn env(k: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| panic!("{k} is not set"))
}
fn hidden(k: &str) -> Hidden {
    Hidden::new(env(k).into_bytes())
}
/// What a machine behind the balancer says: its name and the address of its caller.
async fn call(address: &str, port: u16) -> Result<(String, String), String> {
    let work = async {
        let mut s = TcpStream::connect((address, port)).await.map_err(|e| e.to_string())?;
        s.write_all(b"GET / HTTP/1.0\r\n\r\n").await.map_err(|e| e.to_string())?;
        let mut all = String::new();
        s.read_to_string(&mut all).await.map_err(|e| e.to_string())?;
        let last = all.lines().last().unwrap_or_default().to_owned();
        let (a, b) = last.split_once(' ').ok_or(format!("a strange answer: {all:?}"))?;
        Ok((a.to_owned(), b.to_owned()))
    };
    tokio::time::timeout(Duration::from_secs(5), work).await.unwrap_or(Err("no answer in 5 s".into()))
}
async fn until_ok(address: &str, port: u16, limit: Duration) -> (String, String) {
    let start = Instant::now();
    loop {
        match call(address, port).await {
            Ok(x) => return x,
            Err(e) if start.elapsed() > limit => panic!("port {port}: {e}"),
            Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "uses a real account and costs money"]
async fn a_balancer_and_a_bucket() {
    let account = env("TRIAL_ACCOUNT");
    let one = Account {
        reader: "kermanich-reader".into(),
        writer: "kermanich-writer".into(),
        proof: Proof::Held(hidden("TRIAL_KEY")),
    };
    let real = Real {
        accounts: BTreeMap::from([(account.clone(), one)]),
        account,
        hand: (env("TRIAL_HAND_ID"), hidden("TRIAL_HAND_SECRET"), hidden("TRIAL_HAND_SESSION")),
    };
    let subnets: Vec<String> = env("TRIAL_SUBNETS").split(',').map(str::to_owned).collect();
    let b = Bench::real_account(real, env("TRIAL_VPC"), subnets);
    let (start, me, group) = (Instant::now(), env("TRIAL_ME"), env("TRIAL_GROUP"));
    let say = |t: String| println!("{:>5} s  {t}", start.elapsed().as_secs());
    for n in [11, 12] {
        b.machine(n, NodeState::Ready, |_, _| {}).await;
    }
    let text = format!(
        "kind: Entry\nname: public\nspec:\n  class: aws\n  aws:\n    vpc: {}\n    subnets: [{}, {}]\n    \
         callers: [{me}/32]\n---\nkind: Bucket\nname: media\nspec:\n  class: aws\n",
        b.vpc, b.subnets[0], b.subnets[1]
    );
    b.apply(&text).await;
    let has = |b: &Bench, l: &str| b.life.object(l).is_some_and(|o| o.is_ready());
    b.until("the bucket", minutes(10), |b| has(b, "Bucket/media")).await;
    say("the bucket is ready".into());
    b.ready(minutes(15)).await;
    say("the balancer is ready".into());

    let e = b.object("Entry/public");
    let said = |k: &str| e.status.get(k).and_then(Value::as_text).unwrap_or_default().to_owned();
    let hand = &b.trial.hand;
    let mut rules = vec![];
    for port in [80, 443] {
        let rule = json!({"GroupId": group, "IpProtocol": "tcp", "FromPort": port, "ToPort": port,
                          "SourceSecurityGroupId": said("securityGroup")});
        rules.push(hand.make("AWS::EC2::SecurityGroupIngress", rule).await.unwrap());
    }
    let mut wrong = vec![];
    for port in [80, 443] {
        let (_, caller) = until_ok(&said("address"), port, minutes(8)).await;
        say(format!("port {port} answers"));
        if caller != me {
            wrong.push(format!("port {port}: the machine sees another address than the caller's"));
        }
    }
    let mut who = BTreeMap::new();
    for _ in 0..30 {
        if let Ok((n, _)) = call(&said("address"), 80).await {
            *who.entry(n).or_insert(0) += 1;
        }
    }
    say(format!("answers by machine: {who:?}"));

    // One is drained. The list in AWS follows, and callers go on.
    b.drain(11, true).await;
    let id = b.object(&format!("{TARGETS}/public-http")).status.get("identifier").cloned().unwrap();
    let id = id.as_text().unwrap().to_owned();
    let limit = Instant::now();
    loop {
        let g: Json = hand.get(TARGETS, &id).await.unwrap().unwrap().to_json().unwrap();
        let all: Vec<_> = g["Targets"].as_array().into_iter().flatten().map(|t| t["Id"].clone()).collect();
        if all == [json!("10.0.1.12")] {
            break;
        }
        assert!(limit.elapsed() < minutes(8), "still {all:?}");
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    say("the drained machine is off the list".into());
    let (mut good, mut bad) = (0, 0);
    for _ in 0..40 {
        match call(&said("address"), 80).await {
            Ok(_) => good += 1,
            Err(_) => bad += 1,
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    say(format!("calls after the drain: {good} answered, {bad} not"));

    // What AWS gives back must not look like a change by somebody.
    b.ready(minutes(10)).await;
    tokio::time::sleep(minutes(2)).await;
    for o in b.life.of(&b.id) {
        if let Some(c) = o.condition("Drift").filter(|c| !c.text.is_empty()) {
            say(format!("{}: drift {:?}: {}", o.label(), c.answer, c.text));
        }
    }
    let p = b.plan(&text).await.unwrap();
    for l in p.lines.iter().filter(|l| l.action != kermanich_model::Action::None) {
        wrong.push(format!("the same files again would change {} {}", l.object, l.path));
    }
    let bucket = b.object(&format!("{BUCKET}/media"));
    say(format!("bucket: {}", bucket.status.to_json().unwrap()));

    // The end, signed. The rule of the machines names the group of the balancer, so it goes first.
    for r in &rules {
        hand.erase("AWS::EC2::SecurityGroupIngress", r).await.unwrap();
    }
    b.life.apply(&b.empty(), TARGET).await.unwrap();
    let end = Instant::now();
    while !b.life.of(&b.id).is_empty() {
        assert!(end.elapsed() < minutes(25), "not gone\n{}", b.state());
        for o in b.life.of(&b.id) {
            b.life.permit(&o.label()).await.unwrap();
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    say(format!("all gone after {} s", end.elapsed().as_secs()));
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
