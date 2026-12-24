//! `Domain` with the class `aws`: records on a simulated Route 53 and certificates of a simulated authority.
#[path = "common/bench.rs"]
#[allow(dead_code)]
mod bench;
#[path = "common/limit.rs"]
mod limit;
use bench::{Bench, REGION, minutes};
use kermanich_acme::sim::{Authority, DIRECTORY};
use kermanich_aws_sim::Settings;
use kermanich_control::{
    builtin::{
        aws::{domain::RECORD, entry::BALANCER},
        certificate::CertificateRow,
    },
    courier::{Courier, placements},
    nodes::NodeState,
    traffic,
};
use kermanich_courier::keys;
use kermanich_model::Value;
use kermanich_proto::{BoxFuture, Fault, secrets::*};
use serde_json::{Value as Json, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

/// The key work of the real courier, on a table in memory.
#[derive(Default)]
struct Keys(Mutex<BTreeMap<VersionRef, Vec<(String, Hidden)>>>);
impl Courier for Keys {
    fn ask(&self, q: Request) -> BoxFuture<'_, Result<Reply, Fault>> {
        Box::pin(async move {
            let mut all = self.0.lock().unwrap();
            let no = || Fault::new("NotStored", "there is no such version");
            Ok(match q {
                Request::KeyPair { what, purpose } => {
                    let v = all.entry(what).or_insert_with(|| keys::fresh(purpose).unwrap());
                    Reply::Public(keys::public(&v[0].1)?)
                }
                Request::SignAs { what, text } => {
                    let k = &all.get(&what).ok_or_else(no)?[0];
                    assert_eq!(k.0, ACCOUNT_KEY);
                    Reply::Signature(keys::sign(&k.1, &text)?)
                }
                Request::SigningRequest { what, name } => {
                    let k = &all.get(&what).ok_or_else(no)?[0];
                    assert_eq!(k.0, CERTIFICATE_KEY);
                    Reply::SigningRequest(keys::request(&k.1, &name)?)
                }
                Request::Forget { what, .. } => {
                    what.iter().for_each(|w| drop(all.remove(w)));
                    Reply::Ok
                }
                q => panic!("{q:?}"),
            })
        })
    }
}
struct World {
    b: Bench,
    keys: Arc<Keys>,
    authority: Authority,
    zone: String,
    /// The world outside sees no records.
    blind: Arc<Mutex<bool>>,
}
fn world(days: u64) -> World {
    let mut b = Bench::new(Settings::default());
    let zone = b.sim.make(REGION, "AWS::Route53::HostedZone", json!({"Name": "example.com."})).unwrap();
    let blind = Arc::new(Mutex::new(false));
    let (sim, closed) = (b.sim.clone(), blind.clone());
    let dns = move |name: &str| {
        let all = sim.objects().into_iter().filter(|o| o.kind == RECORD && o.model["Name"] == name);
        let texts = all.flat_map(|o| o.model["ResourceRecords"].as_array().cloned().unwrap_or_default());
        let texts = texts.filter_map(|t| Some(t.as_str()?.trim_matches('"').to_owned()));
        if *closed.lock().unwrap() { vec![] } else { texts.collect() }
    };
    let w = b.trial.machine.world.clone();
    let mut authority = Authority::new(move || w.now(), Arc::new(dns));
    authority.days = days;
    let keys = Arc::new(Keys::default());
    let m = &mut b.trial.machine;
    m.courier = keys.clone();
    m.authorities.wire = Arc::new(authority.clone());
    (m.authorities.staging, m.authorities.live) = (DIRECTORY.into(), "https://nobody.test/".into());
    World { b: b.restart(), keys, authority, zone, blind }
}
fn files(w: &World, certificate: &str) -> String {
    let (b, zone) = (&w.b, &w.zone);
    format!(
        "kind: Entry\nname: public\nspec:\n  class: aws\n  aws: {{vpc: {}, subnets: [{}, {}]}}\n---\n\
         kind: Domain\nname: shop\nspec:\n  dnsName: shop.example.com\n  visibility: public\n  class: aws\n  \
         to: Entry/public\n  aws: {{zone: {zone}}}\n{certificate}",
        b.vpc, b.subnets[0], b.subnets[1]
    )
}
const ACME: &str = "  certificate: {from: acme, agreeToTerms: true}\n";
fn record(b: &Bench, name: &str) -> Option<Json> {
    b.real(RECORD).into_iter().find(|r| r.model["Name"] == name).map(|r| r.model)
}
fn row(b: &Bench) -> CertificateRow {
    b.life.view().rows::<CertificateRow>("").pop().unwrap_or_else(|| panic!("no row\n{}", b.state()))
}

#[tokio::test(start_paused = true)]
async fn a_public_name_with_its_certificate() {
    let w = world(90);
    let b = &w.b;
    b.machine(1, NodeState::Ready, |_, _| {}).await;
    let text = files(&w, ACME);
    let p = b.plan(&text).await.unwrap();
    assert_eq!(p.lines.iter().filter(|l| l.object.starts_with(RECORD)).count(), 3, "{:?}", p.lines);
    assert_eq!(w.authority.count(), (0, 0, 0), "a plan asks nobody");
    b.apply(&text).await;
    b.ready(minutes(30)).await;

    let alias = record(b, "shop.example.com").unwrap();
    assert_eq!(alias["AliasTarget"]["DNSName"], b.real(BALANCER)[0].model["DNSName"]);
    assert_eq!(alias["Type"], "A");
    let mark = record(b, "_kermanich.shop.example.com").unwrap();
    assert!(mark["ResourceRecords"][0].as_str().unwrap().contains(&b.trial.run));
    assert_eq!(w.authority.count(), (1, 1, 1));
    let d = b.object("Domain/shop");
    let said = |k: &str| d.status.get(k).and_then(Value::as_text).unwrap_or_default().to_owned();
    assert_eq!(
        (said("certificate.state"), said("certificate.authority")),
        ("Issued".into(), "letsencrypt-staging".into())
    );
    assert!(said("certificate.warning").contains("staging"));

    // Nobody needs the key before a route serves the name. Only the courier has it.
    let good = row(b).good.unwrap();
    assert_eq!(good.version, 1);
    assert!(placements(&b.life.view()).copies.is_empty());
    assert!(w.keys.0.lock().unwrap().keys().any(|k| k.secret == d.id && k.version == 1));

    // Everything goes, the name before what it leads to.
    b.life.apply(&b.empty(), bench::TARGET).await.unwrap();
    for _ in 0..120 {
        for o in b.life.of(&b.id) {
            b.life.permit(&o.label()).await.unwrap();
        }
        let named = record(b, "shop.example.com").is_some();
        assert!(!named || !b.real(BALANCER).is_empty(), "the name leads to nothing");
        tokio::time::sleep(minutes(1)).await;
    }
    assert!(b.life.of(&b.id).is_empty(), "{}", b.state());
    assert!(b.real(RECORD).is_empty() && b.real(BALANCER).is_empty());
    assert!(b.life.view().rows::<CertificateRow>("").is_empty());
    assert_eq!(w.keys.0.lock().unwrap().len(), 1, "only the key of the account stays");
}

#[tokio::test(start_paused = true)]
async fn it_is_renewed_in_time_and_the_old_one_serves_until_then() {
    let mut w = world(3);
    w.b.machine(1, NodeState::Ready, |_, _| {}).await;
    let text = files(&w, ACME)
        + "---\nkind: Route\nname: shop\nspec:\n  hosts: [shop.example.com, other.example.com]\n  to: Service/web\n";
    let text = text
        + "---\nkind: Service\nname: web\nspec:\n  ports: [{name: http, port: 80, to: http, protocol: http}]\n  pod:\n    containers:\n      main:\n        image: r.example/web@sha256:"
        + &"1".repeat(64)
        + "\n        ports: {http: 8080}\n";
    w.b.apply(&text).await;
    let issued = |b: &Bench| {
        let all = b.life.view().rows::<CertificateRow>("");
        all.first().and_then(|r| r.good.as_ref()).map(|g| g.version)
    };
    w.b.until("the first", minutes(60), |b| issued(b) == Some(1)).await;
    let first = row(&w.b).good.unwrap();
    // The proxies hear of it, and the other host keeps the one that the node signs.
    let e = traffic::edge(&w.b.life.view());
    let c = &e.hosts[0].certificates;
    assert_eq!((c.len(), c[0].hosts.clone()), (1, vec!["shop.example.com".to_owned()]));
    assert_eq!((&c[0].chain, c[0].what.version), (&first.chain, 1));
    // A balancer reaches every machine, so each may fetch the key.
    let d = w.b.object("Domain/shop").id;
    let p = placements(&w.b.life.view());
    let one = p.copies.iter().find(|c| c.copy == d).expect("a machine with the key");
    assert_eq!((&one.node, one.secrets[0].version), (&Bench::node(1), 1));
    assert!(w.keys.0.lock().unwrap().contains_key(&one.secrets[0]));

    // Killed again and again. Two days of three pass before it begins.
    let begin = w.b.trial.machine.world.now();
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_secs(3600)).await;
        w.b = w.b.restart();
        assert_eq!(issued(&w.b), Some(1), "too early");
    }
    // Between a third and a fifth of its life is left then, so that not all come at once.
    for _ in 0..220 {
        if issued(&w.b) == Some(2) {
            break;
        }
        tokio::time::sleep(Duration::from_secs(301)).await;
        w.b = w.b.restart();
    }
    let second = row(&w.b).good.unwrap();
    assert_eq!(second.version, 2);
    let at = w.b.trial.machine.world.now();
    assert!(at < first.until - 13 * 3_600_000, "{} hours", (at - begin) / 3_600_000);
    assert!(w.authority.count().0 <= 6, "{:?}", w.authority.count());
    assert_eq!(traffic::edge(&w.b.life.view()).hosts[0].certificates[0].what.version, 2);
    // Later the old key goes.
    tokio::time::sleep(Duration::from_secs(26 * 3600)).await;
    let left = w.keys.0.lock().unwrap().keys().map(|k| k.version).filter(|v| *v != second.version).count();
    assert_eq!(left, 1, "only the account");
}

#[tokio::test(start_paused = true)]
async fn an_authority_that_refuses_is_asked_seldom() {
    let w = world(90);
    let b = &w.b;
    b.machine(1, NodeState::Ready, |_, _| {}).await;
    *w.blind.lock().unwrap() = true;
    w.authority.silent(2);
    b.apply(&files(&w, ACME)).await;
    tokio::time::sleep(minutes(90)).await;
    let (orders, good, _) = w.authority.count();
    assert!((2..=5).contains(&orders) && good == 0, "{orders} {good}");
    let d = b.object("Domain/shop");
    let why = d.status.get("certificate.problem").and_then(Value::as_text).unwrap_or_default();
    assert!(why.contains("no TXT record"), "{why}");
    assert!(record(b, "shop.example.com").is_some(), "the name itself works");
    // The cause is gone.
    *w.blind.lock().unwrap() = false;
    b.ready(minutes(13 * 60)).await;
    assert_eq!(w.authority.count().1, 1);
    assert_eq!(b.object("Domain/shop").status.get("certificate.problem"), None);
}

#[tokio::test(start_paused = true)]
async fn a_record_of_somebody_else_stays_as_it_is() {
    let w = world(90);
    let b = &w.b;
    b.machine(1, NodeState::Ready, |_, _| {}).await;
    let theirs = json!({
        "HostedZoneId": w.zone, "Name": "shop.example.com", "Type": "A", "TTL": "60", "ResourceRecords": ["192.0.2.7"],
    });
    b.sim.make(REGION, RECORD, theirs).unwrap();
    b.apply(&files(&w, "")).await;
    tokio::time::sleep(minutes(30)).await;
    assert_eq!(record(b, "shop.example.com").unwrap()["ResourceRecords"], json!(["192.0.2.7"]));
    let said = b.state();
    assert!(said.contains("does not carry our mark"), "{said}");
}

#[tokio::test(start_paused = true)]
async fn mistakes_are_found_in_the_plan() {
    let w = world(90);
    let good = files(&w, "");
    let bad = |from: &str, to: &str| {
        assert!(good.contains(from));
        good.replace(from, to)
    };
    for (text, why) in [
        (files(&w, "  certificate: {from: acme}\n"), "asks you to accept its terms"),
        (bad("  visibility: public\n", ""), "has to be public"),
        (bad("  class: aws\n  to:", "  to:"), "`aws` is only for the class aws"),
        (bad("  class: aws\n  aws: {vpc", "  aws: {vpc"), "has to be an Entry of the class aws"),
        (
            good.clone()
                + "---\n"
                + good.split("---\n").nth(1).unwrap().replace("name: shop", "name: too").as_str(),
            "already belongs to Domain/",
        ),
    ] {
        let e = w.b.plan(&text).await.unwrap_err();
        assert!(e.contains(why), "{why}: {e}");
    }
    let e = w.b.life.plan(&w.b.files_with(&good, false), bench::TARGET).await.unwrap_err();
    assert!(e.contains("does not say in which account"), "{e}");
}

/// The whole way: the first machines from CloudFormation, then what a shop needs, its price before, and at the end
/// nothing of it is left. Machines and their agents are played here.
#[tokio::test(start_paused = true)]
async fn from_an_empty_account_to_a_shop_and_back() {
    use kermanich_proto::{
        client::{Reply, Request},
        cloud::{CloudReply, CloudRequest, Cost},
        node::CoreAt,
        tls::PublicKey,
    };
    const INSTANCE: &str = "AWS::EC2::Instance";
    const STACK: &str = "kermanich-prod-start";
    let w = world(90);
    let b = &w.b;
    let ask = async |r: CloudRequest| match b.life.ask(Request::Cloud(r)).await.unwrap() {
        Reply::Cloud(r) => r,
        x => panic!("{x:?}"),
    };
    let left = async || match ask(CloudRequest::Left { place: b.trial.machine.place.clone() }).await {
        CloudReply::Left(l) => l.all,
        x => panic!("{x:?}"),
    };
    let there = || -> std::collections::BTreeSet<(String, String)> {
        b.sim.objects().into_iter().filter(|o| !o.by_aws).map(|o| (o.kind, o.id)).collect()
    };
    let empty = there();

    // 1. A person applies the file of `kermanich cloud start aws`.
    let file = include_str!("../../../../core/crates/cli/src/aws/start.yaml");
    let file = kermanich_file::parse("start.yaml", file.as_bytes()).unwrap()[0].value.to_json().unwrap();
    let given = json!({"Installation": "prod", "SshKey": "ssh-ed25519 AAAA", "SshFrom": "192.0.2.7/32"});
    let out = b.sim.apply_stack_with(REGION, STACK, &file, &given).unwrap();
    let subnets: Vec<&str> = out["Subnets"].split(' ').collect();
    let first = there();
    assert_eq!(b.real(INSTANCE).len(), 3);
    assert_eq!(left().await, [], "the first machines are not ours to change");
    let core = CoreAt { address: "10.80.0.10:14700".parse().unwrap(), key: PublicKey([200; 32]) };
    b.life.engines.nodes.get().unwrap().set_cores(vec![core]);
    for n in 1..=3 {
        b.machine(n, NodeState::Ready, |_, _| {}).await;
    }

    // 2. What it would cost, before anything is made.
    let (net, group) = (&out["Network"], &out["SecurityGroup"]);
    let text = format!(
        "kind: Entry\nname: public\nspec:\n  class: aws\n  aws:\n    vpc: {net}\n    subnets: [{}, {}]\n    machines: [{group}]\n---\n\
         kind: Domain\nname: shop\nspec:\n  dnsName: shop.example.com\n  visibility: public\n  class: aws\n  to: Entry/public\n  \
         aws: {{zone: {}}}\n{ACME}---\n\
         kind: Bucket\nname: media\nspec:\n  class: aws\n---\n\
         kind: AWS::RDS::DBSubnetGroup\nname: db\nspec:\n  DBSubnetGroupDescription: shop\n  SubnetIds: [{}, {}]\n---\n\
         kind: AWS::RDS::DBInstance\nname: db\nspec:\n  Engine: postgres\n  DBInstanceClass: db.t4g.micro\n  AllocatedStorage: '20'\n  \
         StorageType: gp3\n  MasterUsername: shop\n  ManageMasterUserPassword: true\n  DBSubnetGroupName: {{from: AWS::RDS::DBSubnetGroup/db}}\n---\n\
         kind: NodeGroup\nname: web\nspec:\n  class: aws\n  machines: 2\n  aws:\n    type: t4g.small\n    image: ami-0123456789abcdef0\n    \
         subnet: {}\n    securityGroups: [{group}]\n",
        subnets[0], subnets[1], w.zone, subnets[0], subnets[1], subnets[2]
    );
    let price = CloudRequest::Price { files: b.files(&text), target: bench::TARGET.into() };
    let CloudReply::Price(price) = ask(price).await else { panic!() };
    let sum: u64 = price.after.iter().map(|p| if let Cost::Month(m) = p.cost { m } else { 0 }).sum();
    assert!(price.now.is_empty() && (60_000_000..120_000_000).contains(&sum), "{sum} {:#?}", price.after);
    assert_eq!(there(), first, "asking for a price makes nothing");

    // 3. It is made. The two machines of the group join.
    b.apply(&text).await;
    let mut joined: Vec<String> = vec![];
    let play = async |joined: &mut Vec<String>| {
        for i in b.real(INSTANCE) {
            let ours = i.model["SubnetId"] == subnets[2] && !first.contains(&(i.kind.clone(), i.id.clone()));
            if ours && i.model["State"]["Name"] == "running" && !joined.contains(&i.id) {
                joined.push(i.id.clone());
                let (n, id) = (3 + joined.len() as u8, i.id.clone());
                b.machine(n, NodeState::Ready, move |m, _| {
                    m.labels.insert("group".into(), "web".into());
                    m.labels.insert("ec2-instance".into(), id.clone());
                    m.key = Some(PublicKey([n; 32]));
                })
                .await;
            }
        }
    };
    for _ in 0..90 {
        play(&mut joined).await;
        tokio::time::sleep(minutes(1)).await;
    }
    b.ready(minutes(30)).await;
    assert_eq!(joined.len(), 2, "{}", b.state());
    assert!(record(b, "shop.example.com").is_some() && row(b).good.is_some());
    // Members and machines of the group stand behind the balancer.
    let targets = &b.real("AWS::ElasticLoadBalancingV2::TargetGroup")[0].model["Targets"];
    assert_eq!(targets.as_array().unwrap().len(), 5, "{targets}");
    let all = left().await;
    assert!(all.len() >= 10 && all.iter().all(|x| x.1.is_some()), "{all:#?}");

    // 4. Everything goes, signed. The first machines are still there, and go with their file.
    b.life.apply(&b.empty(), bench::TARGET).await.unwrap();
    for _ in 0..240 {
        for o in b.life.of(&b.id) {
            b.life.permit(&o.label()).await.unwrap();
        }
        if b.life.of(&b.id).is_empty() {
            break;
        }
        tokio::time::sleep(minutes(1)).await;
    }
    assert!(b.life.of(&b.id).is_empty(), "{}", b.state());
    tokio::time::sleep(minutes(10)).await;
    assert_eq!(left().await, []);
    let more: Vec<_> = there().difference(&first).cloned().collect();
    assert!(more.iter().all(|o| o.0.contains("Snapshot")), "{more:#?}");
    assert!(first.is_subset(&there()), "nothing of the first machines was touched");
    assert!(b.sim.delete_stack(STACK));
    let more: Vec<_> = there().difference(&empty).cloned().collect();
    assert!(more.iter().all(|o| o.0.contains("Snapshot")), "{more:#?}");
}
