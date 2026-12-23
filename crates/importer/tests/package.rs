//! The whole set of AWS types: how fast, how large, and how true.
use kermanich_aws_types::{build, data::DataList, default_schemas, schemas, test_package};
use kermanich_model::{Compare, Definition, HoldsData, Maturity, OnChange, Type, Value};
use kermanich_types::package::Package;
use std::{collections::HashMap, time::Instant};

fn memory_mib() -> f64 {
    let pid = std::process::id().to_string();
    let o = std::process::Command::new("ps").args(["-o", "rss=", "-p", &pid]).output().unwrap();
    String::from_utf8_lossy(&o.stdout).trim().parse::<f64>().unwrap() / 1024.0
}
fn get(p: &Package, k: &str) -> Definition {
    p.get(k).unwrap().unwrap()
}

/// Alone in its program, so that the numbers are its own: run with `--test-threads 1`.
#[test]
fn all_types_load_fast_and_small() {
    let list = DataList::parse("d", kermanich_aws_types::DATA_TYPES).unwrap();
    let b = build(&schemas(&default_schemas()).unwrap(), &list, "1", "s").unwrap();
    assert!(b.types >= 1955 && b.usable >= 1850, "{} {}", b.types, b.usable);
    // AWS adds types at any time, and the schemas are those of today. That may not stop anybody's change: `new` warns, and
    // a release fails. What the product does with such a type: the next test.
    println!("no entry in data-types.yaml: {:?}", b.missing);
    let known: Vec<_> = b.read_only.iter().filter(|(k, _)| list.has(k)).collect();
    assert!(known.len() <= 3, "{known:?}");
    let size = b.bytes.len();
    let (m0, t) = (memory_mib(), Instant::now());
    let p = Package::open(b.bytes).unwrap();
    let open = t.elapsed();
    let kinds: Vec<String> = p.kinds().map(str::to_owned).collect();
    // One at a time, as a program does that needs a few kinds.
    let t = Instant::now();
    kinds.iter().for_each(|k| drop(get(&p, k)));
    let each = t.elapsed();
    println!(
        "{} kinds, {:.1} MiB, opened in {open:?}, every one read in {each:?}, memory {:+.1} MiB",
        kinds.len(),
        size as f64 / (1 << 20) as f64,
        memory_mib() - m0
    );
    assert!(open.as_secs_f64() + each.as_secs_f64() < if cfg!(debug_assertions) { 10.0 } else { 1.0 });
    assert!(size < 20 << 20);
}

/// AWS has a type that is not in our list yet. Here it is one that is known to hold nothing, without its line.
#[test]
fn a_type_that_nobody_has_looked_at_counts_as_holding_data() {
    const NEW: &str = "AWS::EC2::VPC";
    let text = kermanich_aws_types::DATA_TYPES;
    let less: String =
        text.lines().filter(|l| !l.contains(&format!(" {NEW}: "))).map(|l| format!("{l}\n")).collect();
    let mut some = schemas(&default_schemas()).unwrap();
    some.retain(|k, _| [NEW, "AWS::EC2::Subnet"].contains(&k.as_str()));
    let holds = |text: &str| {
        let b = build(&some, &DataList::parse("d", text).unwrap(), "1", "s").unwrap();
        let d = get(&Package::open(b.bytes).unwrap(), NEW);
        let c = d.cloud.unwrap();
        (b.missing, d.holds_data, c.data, c.reviewed)
    };
    assert_eq!(holds(text), (vec![], false, HoldsData::No, true));
    assert_eq!(holds(&less), (vec![NEW.to_owned()], true, HoldsData::Missing, false));

    // The program says so, and only a release fails.
    let dir = std::env::temp_dir().join(format!("kermanich-new-types-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (i, j) in some.values().enumerate() {
        std::fs::write(dir.join(format!("{i}.json")), j.to_string()).unwrap();
    }
    std::fs::write(dir.join("less.yaml"), &less).unwrap();
    std::fs::write(dir.join("all.yaml"), text).unwrap();
    let run = |what: &[&str], list: &str, github: &str| {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_kermanich-aws-types"))
            .args(what)
            .arg("--schemas")
            .arg(&dir)
            .arg("--data")
            .arg(dir.join(list))
            .env("GITHUB_ACTIONS", github)
            .output()
            .unwrap();
        let text = [o.stdout, o.stderr].concat();
        (o.status.success(), String::from_utf8(text).unwrap())
    };
    let to = dir.join("aws.types");
    let (build, release) =
        (["build", "--to", to.to_str().unwrap()], ["build", "--release", "--to", to.to_str().unwrap()]);
    let (ok, said) = run(&["new"], "less.yaml", "");
    assert!(ok && said.starts_with(&format!("not in data-types.yaml: {NEW}. ")), "{said}");
    let (ok, said) = run(&["new"], "less.yaml", "true");
    assert!(
        ok && said.starts_with("::warning ") && said.contains(NEW) && said.lines().count() == 1,
        "{said}"
    );
    let (ok, said) = run(&["new"], "all.yaml", "true");
    assert!(ok && !said.contains("::warning"), "{said}");
    assert!(run(&build, "less.yaml", "").0);
    std::fs::remove_file(&to).unwrap();
    let (ok, said) = run(&release, "less.yaml", "");
    assert!(!ok && said.contains(NEW) && !to.exists(), "{said}");
    assert!(run(&release, "all.yaml", "").0);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_ten_types_have_the_rules_we_expect() {
    let p = test_package().unwrap();
    let rule = |k: &str, f: &str| get(&p, k).spec.at(f).unwrap_or_else(|| panic!("{k}.{f}")).clone();
    assert_eq!(rule("AWS::EC2::VPC", "CidrBlock").on_change, Some(OnChange::Replace));
    assert_eq!(rule("AWS::EC2::VPC", "EnableDnsSupport").on_change, None);
    assert_eq!(rule("AWS::RDS::DBInstance", "DBInstanceIdentifier").compare, Compare::Lower);
    assert!(!rule("AWS::RDS::DBInstance", "MasterUserPassword").readable);
    assert_eq!(rule("AWS::IAM::Role", "AssumeRolePolicyDocument").compare, Compare::Document);
    let rds = get(&p, "AWS::RDS::DBInstance");
    let c = rds.cloud.as_ref().unwrap();
    assert_eq!((c.data, c.maturity), (HoldsData::Yes, Maturity::Simulated));
    assert!(rds.holds_data && c.we_name_it && c.tags.on_create && !c.tags.as_map);
    assert!(c.given.iter().any(|g| g == "DBInstanceArn"));
    assert!(rds.operations["snapshot"].loss == kermanich_model::Loss::Nothing);
    let vpc = get(&p, "AWS::EC2::VPC");
    assert!(!vpc.holds_data && vpc.cloud.as_ref().unwrap().identifier == ["VpcId"]);
    // A write to something that only the cloud sets is refused with a reason.
    let v = Value::from_json(&serde_json::json!({"VpcId": "vpc-1", "CidrBlock": "10.0.0.0/16"}));
    assert!(vpc.check(&v).unwrap_err()[0].what.contains("given by the cloud"));
    let v = Value::from_json(
        &serde_json::json!({"CidrBlock": {"from": "AWS::EC2::IPAMPool/main", "field": "Cidr"}}),
    );
    vpc.check(&v).unwrap();
}

/// Nothing in the package is guessed: the fields of every definition are those of its schema.
#[test]
fn every_settable_property_is_there_and_no_other() {
    let p = test_package().unwrap();
    for (kind, j) in schemas(&default_schemas()).unwrap() {
        let d = get(&p, &kind);
        let Type::Object(m) = d.spec.shape() else {
            assert!(j["properties"].as_object().unwrap().len() <= d.cloud.unwrap().given.len(), "{kind}");
            continue;
        };
        let given = &d.cloud.as_ref().unwrap().given;
        for k in j["properties"].as_object().unwrap().keys() {
            assert!(m.contains_key(k) != given.contains(k), "{kind}.{k} is in both or in none");
        }
    }
}

fn snake(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut o = String::new();
    for i in 0..c.len() {
        let before = i > 0 && (c[i - 1].is_lowercase() || c[i - 1].is_ascii_digit());
        let inside = i > 0 && c[i - 1].is_uppercase() && c.get(i + 1).is_some_and(|n| n.is_lowercase());
        if c[i].is_uppercase() && (before || inside) {
            o.push('_');
        }
        o.extend(c[i].to_lowercase());
    }
    o
}
/// Compares "a change makes a new one" with what the Terraform provider does. The input are facts
/// that the prototype's tool read from its source (`tf-aws` 2e4ba701, see `design/prototype/tools`).
/// `KERMANICH_FORCENEW` names that file.
#[test]
#[ignore = "needs KERMANICH_FORCENEW"]
fn replacement_rules_agree_with_the_terraform_provider() {
    let text = std::fs::read_to_string(std::env::var("KERMANICH_FORCENEW").unwrap()).unwrap();
    let p = test_package().unwrap();
    let mut by: HashMap<String, String> = HashMap::new();
    for k in p.kinds() {
        let x: Vec<&str> = k.split("::").collect();
        if let [_, s, r] = x[..] {
            by.insert(format!("aws_{}_{}", snake(s).replace('_', ""), snake(r)), k.into());
            if s == "EC2" {
                by.insert(format!("aws_{}", snake(r)), k.into());
            }
        }
    }
    for (a, b) in [
        ("aws_db_instance", "AWS::RDS::DBInstance"),
        ("aws_instance", "AWS::EC2::Instance"),
        ("aws_s3_bucket", "AWS::S3::Bucket"),
        ("aws_sqs_queue", "AWS::SQS::Queue"),
        ("aws_db_subnet_group", "AWS::RDS::DBSubnetGroup"),
        ("aws_dynamodb_table", "AWS::DynamoDB::Table"),
        ("aws_rds_cluster", "AWS::RDS::DBCluster"),
        ("aws_lb", "AWS::ElasticLoadBalancingV2::LoadBalancer"),
        ("aws_lb_target_group", "AWS::ElasticLoadBalancingV2::TargetGroup"),
        ("aws_lb_listener", "AWS::ElasticLoadBalancingV2::Listener"),
        ("aws_sns_topic", "AWS::SNS::Topic"),
        ("aws_cloudwatch_log_group", "AWS::Logs::LogGroup"),
        ("aws_autoscaling_group", "AWS::AutoScaling::AutoScalingGroup"),
        ("aws_ebs_volume", "AWS::EC2::Volume"),
        ("aws_db_parameter_group", "AWS::RDS::DBParameterGroup"),
        ("aws_elasticache_replication_group", "AWS::ElastiCache::ReplicationGroup"),
    ] {
        by.insert(a.into(), b.into());
    }
    let (mut same, mut only_tf, mut only_us, mut depends) = (0, vec![], vec![], 0);
    for l in text.lines() {
        let j: serde_json::Value = serde_json::from_str(l).unwrap();
        let name = j["Name"].as_str().unwrap();
        let Some(kind) = by.get(name) else { continue };
        let d = get(&p, kind);
        if d.cloud.as_ref().unwrap().create.is_none() {
            continue;
        }
        let Type::Object(m) = d.spec.shape() else { continue };
        let fields: HashMap<String, &kermanich_model::Field> = m.iter().map(|(k, f)| (snake(k), f)).collect();
        for (a, x) in j["Args"].as_object().unwrap() {
            if x["Settable"] != true || a == "region" || a.starts_with("tags") {
                continue;
            }
            let Some(f) = fields.get(a) else { continue };
            let ours = f.on_change.or(d.spec.on_change);
            match (x["Force"] == true, ours) {
                (_, Some(OnChange::TryInPlace)) => depends += 1,
                (true, Some(OnChange::Replace)) => same += 1,
                (true, _) => only_tf.push(format!("{name}.{a}")),
                (false, Some(OnChange::Replace)) => only_us.push(format!("{name}.{a}")),
                _ => same += 1,
            }
        }
    }
    let all = same + only_tf.len() + only_us.len() + depends;
    let share = 100.0 * same as f64 / all as f64;
    println!(
        "{all} compared: same {share:.1}%, depends {depends}, only Terraform {}, only the model {}",
        only_tf.len(),
        only_us.len()
    );
    // The prototype had 3,185 of 3,513, which its report rounds to 91%.
    assert!(all >= 3513 && share >= 90.66);
}
