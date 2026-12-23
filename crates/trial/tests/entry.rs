//! `Entry` with the class `aws`, in a simulated account.
#[path = "common/bench.rs"]
mod bench;
#[path = "common/limit.rs"]
mod limit;
use bench::{Bench, REGION, TARGET, minutes};
use kermanich_aws_sim::Settings;
use kermanich_control::{builtin::aws::entry::*, nodes::NodeState};
use kermanich_model::{Action, Value};
use serde_json::json;
use std::time::Duration;

fn entry(b: &Bench, more: &str) -> String {
    let (vpc, s) = (&b.vpc, &b.subnets);
    format!(
        "kind: Entry\nname: public\nspec:\n  class: aws\n{more}  aws:\n    vpc: {vpc}\n    subnets: [{}, {}]\n",
        s[0], s[1]
    )
}
/// Addresses and ports that the balancer sends callers to, by outside port.
fn behind(b: &Bench) -> Vec<(i64, Vec<String>)> {
    let groups = b.real(TARGETS);
    let mut all: Vec<(i64, Vec<String>)> = b
        .real(LISTENER)
        .iter()
        .map(|l| {
            let to = l.model["DefaultActions"][0]["TargetGroupArn"].as_str().unwrap();
            let g = groups.iter().find(|g| g.id == to).unwrap();
            let one = |t: &serde_json::Value| format!("{}:{}", t["Id"].as_str().unwrap(), t["Port"]);
            let mut to: Vec<String> = g.model["Targets"].as_array().into_iter().flatten().map(one).collect();
            to.sort();
            (l.model["Port"].as_i64().unwrap(), to)
        })
        .collect();
    all.sort();
    all
}
fn serves(b: &Bench, last: &[u8]) -> bool {
    let at = |port: i64| (port, last.iter().map(|n| format!("10.0.1.{n}:{port}")).collect());
    behind(b) == [at(80), at(443)]
}

#[tokio::test(start_paused = true)]
async fn a_balancer_follows_the_machines() {
    let b = Bench::new(Settings::default());
    b.machine(1, NodeState::Ready, |_, _| {}).await;
    b.machine(2, NodeState::Ready, |_, _| {}).await;
    let text = entry(&b, "");
    // The plan names every part, and changes nothing.
    let p = b.plan(&text).await.unwrap();
    let new =
        |k: &str| p.lines.iter().filter(|l| l.action == Action::Create && l.object.starts_with(k)).count();
    assert_eq!((new(GROUP), new(BALANCER), new(TARGETS), new(LISTENER), new("Entry")), (1, 1, 2, 2, 1));
    assert!(b.real(BALANCER).is_empty());

    b.apply(&text).await;
    b.ready(minutes(20)).await;
    assert!(serves(&b, &[1, 2]), "{:?}", behind(&b));
    let real = &b.real(BALANCER)[0];
    assert_eq!((&real.model["Type"], &real.model["Scheme"]), (&json!("network"), &json!("internet-facing")));
    assert_eq!(real.model["SecurityGroups"].as_array().unwrap().len(), 1);
    let keeps = |g: &kermanich_aws_sim::Object| {
        let all = g.model["TargetGroupAttributes"].as_array().unwrap();
        all.iter().any(|a| a["Key"] == "preserve_client_ip.enabled" && a["Value"] == "true")
    };
    assert!(b.real(TARGETS).iter().all(keeps), "the caller's address");
    let e = b.object("Entry/public");
    assert_eq!(e.status.get("address").and_then(Value::as_text), real.model["DNSName"].as_str());
    assert_eq!(e.status.get("zone").and_then(Value::as_text), Some("Z3F0SRJ5LGBH90"));

    // One joins, one is drained, one is lost.
    b.machine(3, NodeState::Ready, |_, _| {}).await;
    b.until("3 joins", minutes(5), |b| serves(b, &[1, 2, 3])).await;
    b.drain(1, true).await;
    b.until("1 is drained", minutes(5), |b| serves(b, &[2, 3])).await;
    b.machine(3, NodeState::Lost, |_, _| {}).await;
    b.until("3 is lost", minutes(5), |b| serves(b, &[2])).await;
    b.drain(1, false).await;
    b.until("1 is back", minutes(5), |b| serves(b, &[1, 2])).await;
    // Silent ones may work all the same, and a public address is of no use to the balancer.
    b.machine(2, NodeState::Silent, |_, _| {}).await;
    b.machine(4, NodeState::Ready, |_, h| h.endpoint = "8.8.8.8:1".parse().ok()).await;
    tokio::time::sleep(minutes(5)).await;
    assert!(serves(&b, &[1, 2]));
    let left = b.object("Entry/public").status.get("left.m4").and_then(Value::as_text).map(str::to_owned);
    assert!(left.unwrap().contains("not inside a network"));

    // Everybody is lost at once: more likely it is us. A new core on the same store thinks the same.
    for n in 1..=4 {
        b.machine(n, NodeState::Lost, |_, _| {}).await;
    }
    let b = b.restart();
    tokio::time::sleep(minutes(30)).await;
    assert!(serves(&b, &[1, 2]), "{:?}", behind(&b));
    assert!(b.object("Entry/public").status.get("warning").and_then(Value::as_text).is_some());
}

#[tokio::test(start_paused = true)]
async fn the_machines_let_in_the_balancer_and_nobody_else() {
    let b = Bench::new(Settings::default());
    b.machine(1, NodeState::Ready, |_, _| {}).await;
    let g = json!({"GroupDescription": "machines", "VpcId": b.vpc});
    let machines = b.sim.make(REGION, GROUP, g).unwrap();
    let text = |ports: &str| format!("{}    machines: [{machines}]\n", entry(&b, ports));
    b.apply(&text("")).await;
    b.ready(minutes(20)).await;
    let rules = |b: &Bench| {
        let of = |r: &kermanich_aws_sim::Object| {
            assert_eq!(r.model["GroupId"], machines.as_str());
            assert!(r.model["CidrIp"].is_null(), "{}", r.model);
            (
                r.model["FromPort"].as_i64().unwrap(),
                r.model["SourceSecurityGroupId"].as_str().unwrap().to_owned(),
            )
        };
        let mut all: Vec<_> = b.real(RULE).iter().map(of).collect();
        all.sort();
        all
    };
    let callers =
        b.object("Entry/public").status.get("securityGroup").and_then(Value::as_text).unwrap().to_owned();
    assert_eq!(rules(&b), [(80, callers.clone()), (443, callers.clone())]);
    // Another port is another rule, and the old one goes.
    b.apply(&text("  httpPort: 8080\n")).await;
    b.until("the new rule", minutes(30), |b| rules(b) == [(443, callers.clone()), (8080, callers.clone())])
        .await;
    // The entry goes with its rules. The group is not ours.
    b.life.apply(&b.empty(), TARGET).await.unwrap();
    for _ in 0..40 {
        for o in b.life.of(&b.id) {
            let _ = b.life.permit(&o.label()).await;
        }
        tokio::time::sleep(minutes(1)).await;
    }
    assert!(b.real(RULE).is_empty() && b.real(BALANCER).is_empty(), "{}", b.state());
    assert!(b.real(GROUP).iter().any(|g| g.id == machines));
}

/// `internal: true`: the balancer has no address in the internet.
#[tokio::test(start_paused = true)]
async fn an_internal_balancer_is_not_public() {
    let b = Bench::new(Settings::default());
    b.machine(1, NodeState::Ready, |_, _| {}).await;
    b.apply(&(entry(&b, "") + "    internal: true\n")).await;
    b.ready(minutes(40)).await;
    assert_eq!(b.real(BALANCER)[0].model["Scheme"], json!("internal"));
}
#[tokio::test(start_paused = true)]
async fn other_ports_other_callers_and_the_end() {
    let b = Bench::new(Settings { read_lag: 20_000, lose_answer: 0.02, ..Settings::default() });
    b.machine(1, NodeState::Ready, |_, _| {}).await;
    b.machine(2, NodeState::Ready, |_, _| {}).await;
    b.apply(&entry(&b, "")).await;
    b.ready(minutes(40)).await;
    let name = b.real(BALANCER)[0].model["DNSName"].clone();
    // The balancer, and with it the name that callers use, stays through all of this.
    let text = entry(&b, "  httpPort: 8080\n  httpsPort: 8443\n") + "    callers: [192.0.2.0/24]\n";
    b.apply(&text).await;
    b.until("new ports", minutes(20), |b| {
        behind(b)
            == [
                (80, vec!["10.0.1.1:8080".into(), "10.0.1.2:8080".into()]),
                (443, vec!["10.0.1.1:8443".into(), "10.0.1.2:8443".into()]),
            ]
    })
    .await;
    b.until("new callers", minutes(20), |b| {
        let all = b.real(GROUP);
        let rules = all[0].model["SecurityGroupIngress"].as_array().unwrap();
        rules.len() == 2 && rules.iter().all(|r| r["CidrIp"] == "192.0.2.0/24")
    })
    .await;
    b.ready(minutes(20)).await;
    assert_eq!(b.real(BALANCER)[0].model["DNSName"], name);

    // Somebody changes the list by hand: that is drift like any other. The files say `report`.
    let id = b.real(TARGETS)[0].id.clone();
    assert!(b.sim.edit(REGION, TARGETS, &id, |m| m["Targets"] = json!([])));

    // The end takes the name with it, so a person has to sign.
    let p = b.life.plan(&b.empty(), TARGET).await.unwrap();
    let lost: Vec<_> = p.lines.iter().filter(|l| l.loss != kermanich_model::Loss::Nothing).collect();
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert!(lost[0].object.starts_with(BALANCER));
    b.life.apply(&b.empty(), TARGET).await.unwrap();
    tokio::time::sleep(minutes(60)).await;
    assert_eq!(b.real(BALANCER).len(), 1, "nobody has signed");
    let label = format!("{BALANCER}/public");
    assert_eq!(b.life.permit(&label).await.unwrap().len(), 1);
    // In such a small target the last parts are a large share of all, and the gate asks for that too.
    for _ in 0..90 {
        for o in b.life.of(&b.id) {
            b.life.permit(&o.label()).await.unwrap();
        }
        tokio::time::sleep(minutes(1)).await;
    }
    assert!(b.life.of(&b.id).is_empty(), "{}", b.state());
    for k in [BALANCER, TARGETS, LISTENER, GROUP] {
        assert!(b.real(k).is_empty(), "{k}");
    }
}

/// Its address is there and the machines are well, and still nobody gets through.
#[tokio::test(start_paused = true)]
async fn a_balancer_that_passes_nothing_on_says_so() {
    let b = Bench::new(Settings::default());
    b.machine(1, NodeState::Ready, |_, _| {}).await;
    b.machine(2, NodeState::Ready, |_, _| {}).await;
    b.apply(&entry(&b, "")).await;
    let warning = |b: &Bench| {
        let e = b.object("Entry/public");
        e.status.get("warning").and_then(Value::as_text).unwrap_or_default().to_owned()
    };
    b.until("it has no listener yet", minutes(40), |b| warning(b).ends_with("so it passes nothing on")).await;
    b.ready(minutes(40)).await;
    b.until("and then it has", minutes(5), |b| warning(b).is_empty()).await;
    // Somebody deletes them by hand. What nobody changes here is read once a day, and then they are made again.
    let ids: Vec<String> = b.real(LISTENER).into_iter().map(|l| l.id).collect();
    assert!(ids.len() == 2 && ids.iter().all(|i| b.sim.erase(REGION, LISTENER, i)));
    b.until("they are back", minutes(30 * 60), |b| b.real(LISTENER).len() == 2).await;
}

#[tokio::test(start_paused = true)]
async fn mistakes_are_found_in_the_plan() {
    let b = Bench::new(Settings::default());
    let good = entry(&b, "");
    let refused = |r: Result<kermanich_proto::client::Plan, String>, text: &str| {
        let e = r.expect_err(text);
        assert!(e.contains(text), "{e}");
    };
    refused(b.life.plan(&b.files_with(&good, false), TARGET).await, "does not say in which account");
    refused(
        b.plan("kind: Entry\nname: public\nspec:\n  class: aws\n").await,
        "is required for the class aws",
    );
    let one = format!(
        "kind: Entry\nname: public\nspec:\n  class: aws\n  aws: {{vpc: {}, subnets: [{}]}}\n",
        b.vpc, b.subnets[0]
    );
    refused(b.plan(&one).await, "two subnets");
    for wrong in ["10.0.0.1/8", "::/0", "all"] {
        refused(b.plan(&format!("{good}    callers: [\"{wrong}\"]\n")).await, "no range of IPv4");
    }
    refused(b.plan(&format!("{good}    callers: []\n")).await, "lets nobody in");
    refused(b.plan(&good.replace("  class: aws\n", "")).await, "only for the class aws");

    // Without a machine nothing is made, and it says why.
    b.apply(&good).await;
    tokio::time::sleep(Duration::from_secs(300)).await;
    assert!(b.real(BALANCER).is_empty());
    assert!(b.state().contains("no machine can serve callers yet"), "{}", b.state());
    refused(b.plan("kind: Entry\nname: public\nspec: {}\n").await, "cannot be taken away");
}
