//! From Terraform to kermanich and back, in a simulated account. What Terraform keeps is written down here in the form
//! of `terraform show -json`; Terraform itself does not run.
#[path = "common/bench.rs"]
#[allow(dead_code)]
mod bench;
#[path = "../../../../core/crates/cli/src/terraform.rs"]
mod terraform;
use bench::{Bench, REGION, minutes};
use kermanich_aws_sim::Settings;
use kermanich_aws_trial::life::Files;
use kermanich_model::{Id, Value};
use kermanich_proto::{
    client::{Reply, Request},
    cloud::{CloudReply, CloudRequest, ImportReport},
};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;

const FOLDER: &str = "targets/shop";

/// Everything in the account that is not made by AWS, without tags, by identifier.
fn all(b: &Bench) -> BTreeMap<String, Json> {
    let one = |o: kermanich_aws_sim::Object| {
        let mut m = o.model;
        if let Some(m) = m.as_object_mut() {
            m.retain(|k, _| !["Tags", "HostedZoneTags"].contains(&k.as_str()));
        }
        (format!("{} {}", o.kind, o.id), m)
    };
    b.sim.objects().into_iter().filter(|o| !o.by_aws).map(one).collect()
}
fn marks(b: &Bench) -> usize {
    b.sim.objects().iter().filter(|o| o.model.to_string().contains("kermanich:installation")).count()
}

#[tokio::test(start_paused = true)]
async fn from_terraform_and_back() {
    let b = Bench::new(Settings::default());
    let make = |k: &str, m: Json| b.sim.make(REGION, k, m).unwrap();
    let (vpc, gateway) = (&b.vpc, b.real("AWS::EC2::InternetGateway")[0].id.clone());
    let versions = json!({"Status": "Enabled"});
    make("AWS::S3::Bucket", json!({"BucketName": "shop", "VersioningConfiguration": versions}));
    make("AWS::S3::Bucket", json!({"BucketName": "of-somebody-else"}));
    make("AWS::Logs::LogGroup", json!({"LogGroupName": "/shop", "RetentionInDays": 7}));
    let zone = make("AWS::Route53::HostedZone", json!({"Name": "shop.example.com"}));
    let a = json!({"HostedZoneId": zone, "Name": "www.shop.example.com.", "Type": "A", "TTL": "300", "ResourceRecords": ["192.0.2.1"]});
    make("AWS::Route53::RecordSet", a);
    let group = json!({"GroupDescription": "web", "VpcId": vpc, "SecurityGroupIngress": [
        {"IpProtocol": "tcp", "FromPort": 443, "ToPort": 443, "CidrIp": "192.0.2.0/24"}]});
    let group = make("AWS::EC2::SecurityGroup", group);

    let resource = |address: &str, values: Json| json!({"address": address, "mode": "managed", "type": address.split('.').next(), "values": values});
    let state = json!({"format_version": "1.0", "values": {"root_module": {"resources": [
        resource("aws_vpc.main", json!({"id": vpc})),
        resource("aws_subnet.all[\"a\"]", json!({"id": b.subnets[0]})),
        resource("aws_subnet.all[\"b\"]", json!({"id": b.subnets[1]})),
        resource("aws_internet_gateway.main", json!({"id": gateway, "vpc_id": vpc})),
        resource("aws_security_group.web", json!({"id": group})),
        resource("aws_vpc_security_group_ingress_rule.web", json!({"id": "sgr-1", "security_group_id": group})),
        resource("aws_s3_bucket.shop", json!({"bucket": "shop", "region": REGION})),
        resource("aws_s3_bucket_versioning.shop", json!({"bucket": "shop"})),
        resource("aws_cloudwatch_log_group.shop", json!({"name": "/shop"})),
        resource("aws_cloudwatch_log_group.gone", json!({"name": "/gone"})),
        resource("aws_route53_zone.shop", json!({"zone_id": zone})),
        resource("aws_route53_record.www", json!({"zone_id": zone, "fqdn": "www.shop.example.com", "type": "A", "set_identifier": ""})),
        resource("aws_cloudwatch_event_rule.night", json!({"name": "night"})),
    ]}}});
    tokio::time::sleep(minutes(1)).await;
    let before = all(&b);
    let place = b.trial.machine.place.clone();
    let state = terraform::read(&state.to_string(), &place).unwrap();
    let r = CloudRequest::Import { place, folder: FOLDER.into(), kinds: vec![], only: state.wanted() };
    let Reply::Cloud(CloudReply::Import(r)) = b.life.ask(Request::Cloud(r)).await.unwrap() else { panic!() };
    let r: ImportReport = *r;
    assert!(r.not_empty.is_empty(), "{:?}", r.not_empty);
    let hands = state.hand_over(&r);
    let stays: Vec<&str> = hands.stays.iter().map(|x| x.0.as_str()).collect();
    assert_eq!(stays, ["aws_cloudwatch_event_rule.night", "aws_cloudwatch_log_group.gone"], "{hands:#?}");
    assert_eq!(hands.goes.len(), 11, "{hands:#?}");
    // The gateway and its place in the network are two objects here and one there.
    assert_eq!(r.imported.len(), 10, "{:#?}", r.imported);
    assert!(!r.imported.iter().any(|i| i.identifier == "of-somebody-else"));

    // 1. Only looking. Terraform still has everything.
    let looks: Files = r.files.iter().map(|(f, t)| (f.clone(), t.clone().into_bytes())).collect();
    let with = |old: &str, new: &str| -> Files {
        let change = |(f, t): &(String, String)| {
            let t = if f.ends_with("target.yaml") {
                assert!(t.contains(old), "{t}");
                t.replace(old, new)
            } else {
                t.clone()
            };
            (f.clone(), t.into_bytes())
        };
        r.files.iter().map(change).collect()
    };
    let p = b.life.apply(&looks, FOLDER).await.unwrap();
    let target = r.files.iter().find(|f| f.0.ends_with("target.yaml")).unwrap();
    let target = &kermanich_file::parse("target.yaml", target.1.as_bytes()).unwrap()[0].value;
    let id = Id::parse(target.get("target").and_then(Value::as_text).unwrap()).unwrap();
    assert!(
        p.lines
            .iter()
            .all(|l| l.action == kermanich_model::Action::None || l.object.starts_with("Namespace")),
        "{:#?}",
        p.lines
    );
    b.life.settled(&id, minutes(60)).await.unwrap();
    assert_eq!((all(&b) == before, marks(&b)), (true, 0));

    // 2. It changes hands. The plan names the account and nothing else, and only tags are written.
    let ours = with("manage: false", "manage: true");
    let p = b.life.apply(&ours, FOLDER).await.unwrap();
    let lines: Vec<_> = p.lines.iter().map(|l| (l.object.as_str(), l.path.as_str())).collect();
    assert_eq!(lines, [(format!("Account/{}", b.trial.machine.place.account).as_str(), "manage")]);
    tokio::time::sleep(minutes(48 * 60)).await;
    assert!(marks(&b) >= 6, "{}", marks(&b));
    assert_eq!(all(&b), before, "something else than tags has changed");

    // 3. And back: first only looking, then forgetting. Everything is still there.
    b.life.apply(&looks, FOLDER).await.unwrap();
    let mut gone = looks.clone();
    gone.retain(|f| f.0.ends_with("target.yaml"));
    gone[0].1.extend_from_slice(b"\nretire: true\n");
    b.life.apply(&gone, FOLDER).await.unwrap();
    // Many at once need a person, also when they are only forgotten. Some wait for others first.
    for _ in 0..5 {
        tokio::time::sleep(minutes(5)).await;
        for o in b.life.of(&id) {
            let _ = b.life.permit(&o.label()).await;
        }
    }
    let left = |_: &_| {
        let all = b.life.of(&id);
        let text = |o: &kermanich_model::Object| {
            format!("{} {:?} {:?}\n", o.label(), o.state, o.condition("Ready").map(|c| &c.text))
        };
        if all.is_empty() { Ok(()) } else { Err(all.iter().map(text).collect()) }
    };
    b.life.until("everything is forgotten", minutes(60), left).await.unwrap();
    assert_eq!(all(&b), before);
}

/// The type exists, and its identifier has as many parts as the table says.
#[test]
fn the_table_fits_the_types_of_aws() {
    let from = kermanich_aws_types::default_schemas();
    let schemas = kermanich_aws_types::schemas(&from).unwrap();
    let text = include_str!("../../../../core/crates/cli/src/aws/terraform.yaml");
    let table = kermanich_file::parse("terraform.yaml", text.as_bytes()).unwrap()[0].value.to_json().unwrap();
    for (name, row) in table.as_object().unwrap() {
        for r in [Some(row), row.get("and")].into_iter().flatten() {
            let kind = r["kind"].as_str().or(r["part"].as_str()).unwrap();
            let s = schemas.get(kind).unwrap_or_else(|| panic!("{name}: no type {kind}"));
            let parts = r["id"].as_str().unwrap_or("{id}").split('|').count();
            assert_eq!(s["primaryIdentifier"].as_array().unwrap().len(), parts, "{name}: {kind}");
        }
    }
}
