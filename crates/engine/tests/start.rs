//! The CloudFormation file for the first machines of an account: is it right as far as the types of AWS and the
//! simulator can say? Not tried in a real account.
use kermanich_aws_sim::{Aws, Settings};
use serde_json::{Value as Json, json};
use std::{collections::BTreeMap, sync::OnceLock};

const FILE: &str = include_str!("../../../../core/crates/cli/src/aws/start.yaml");
const REGION: &str = "eu-central-1";
const STACK: &str = "kermanich-prod-start";

fn schemas() -> &'static BTreeMap<String, Json> {
    static S: OnceLock<BTreeMap<String, Json>> = OnceLock::new();
    S.get_or_init(|| {
        let from = kermanich_aws_types::default_schemas();
        kermanich_aws_types::schemas(&from).unwrap_or_else(|e| panic!("{e}"))
    })
}
fn file() -> Json {
    kermanich_file::parse("start.yaml", FILE.as_bytes()).unwrap()[0].value.to_json().unwrap()
}
fn account() -> Aws {
    Aws::new(Settings { read_lag: 0, list_lag: 0, ..Default::default() }, || 1_000_000)
}
fn given(more: &[(&str, &str)]) -> Json {
    let mut p = json!({"Installation": "prod", "SshKey": "ssh-ed25519 AAAA", "SshFrom": "192.0.2.7/32"});
    more.iter().for_each(|(k, v)| p[*k] = json!(v));
    p
}
fn all(a: &Aws, kind: &str) -> Vec<Json> {
    a.objects().into_iter().filter(|o| o.kind == kind).map(|o| o.model).collect()
}
fn applied(a: &Aws, more: &[(&str, &str)]) -> BTreeMap<String, String> {
    a.apply_stack_with(REGION, STACK, &file(), &given(more)).unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn every_property_is_known_to_aws() {
    let f = file();
    for (name, r) in f["Resources"].as_object().unwrap() {
        let kind = r["Type"].as_str().unwrap();
        let schema = schemas().get(kind).unwrap_or_else(|| panic!("{name}: no type {kind}"));
        for k in r["Properties"].as_object().unwrap().keys() {
            assert!(!schema["properties"][k].is_null(), "{name}: {kind} has no {k}");
        }
        for k in schema["required"].as_array().into_iter().flatten().filter_map(Json::as_str) {
            assert!(!r["Properties"][k].is_null(), "{name}: {kind} needs {k}");
        }
    }
    let template = &schemas()["AWS::EC2::LaunchTemplate"]["definitions"]["LaunchTemplateData"]["properties"];
    for k in f["Resources"]["Machine"]["Properties"]["LaunchTemplateData"].as_object().unwrap().keys() {
        assert!(!template[k].is_null(), "a launch template has no {k}");
    }
}
#[test]
fn three_machines_in_three_zones() {
    let a = account();
    let out = applied(&a, &[]);
    assert_eq!(out["Subnets"].split(' ').count(), 3, "{out:?}");
    assert_eq!(all(&a, "AWS::EC2::VPC").iter().filter(|v| v["VpcId"] == out["Network"].as_str()).count(), 1);
    let machines = all(&a, "AWS::EC2::Instance");
    let mut zones: Vec<&str> = machines.iter().map(|m| m["AvailabilityZone"].as_str().unwrap()).collect();
    zones.sort_unstable();
    assert_eq!(zones, ["eu-central-1a", "eu-central-1b", "eu-central-1c"]);
    assert!(
        machines.iter().all(|m| m["DisableApiTermination"] == true && m["LaunchTemplate"]["Version"] == "1")
    );
    let mut nets: Vec<Json> = all(&a, "AWS::EC2::Subnet").iter().map(|s| s["CidrBlock"].clone()).collect();
    nets.sort_by_key(Json::to_string);
    assert_eq!(nets, ["10.80.0.0/20", "10.80.16.0/20", "10.80.32.0/20"]);
    let t = &all(&a, "AWS::EC2::LaunchTemplate")[0]["LaunchTemplateData"];
    assert_eq!(t["ImageId"], "resolve:ssm:/aws/service/debian/release/13/latest/arm64");
    assert!(t["InstanceMarketOptions"].is_null(), "members are no spot machines: {t}");
    assert_eq!(t["MetadataOptions"], json!({"HttpTokens": "required", "HttpPutResponseHopLimit": 1}));
    assert!(t["BlockDeviceMappings"].as_array().unwrap().iter().all(|d| d["Ebs"]["Encrypted"] == true));
    // From outside only SSH, and only from the person.
    let group = all(&a, "AWS::EC2::SecurityGroup").into_iter().find(|g| g["GroupName"] != "default").unwrap();
    let inside = group["SecurityGroupIngress"].as_array().unwrap();
    assert!(inside.iter().any(|r| r["FromPort"] == 22 && r["CidrIp"] == "192.0.2.7/32"), "{group}");
    assert!(all(&a, "AWS::EC2::SecurityGroupIngress").iter().all(|r| r["CidrIp"].is_null()));
    // The role may do one thing.
    let role = &all(&a, "AWS::IAM::Role")[0];
    let may = &role["Policies"][0]["PolicyDocument"]["Statement"];
    assert_eq!(role["RoleName"], "kermanich-prod-machine");
    assert_eq!(may.as_array().unwrap().len(), 1);
    assert_eq!(may[0]["Action"], "sts:AssumeRole");
    assert!(may[0]["Resource"][0].as_str().unwrap().ends_with(":role/kermanich-prod-reader"), "{may}");
}
#[test]
fn one_can_become_three_and_nothing_is_left() {
    let a = account();
    applied(&a, &[("Members", "1"), ("Trial", "yes")]);
    let first = all(&a, "AWS::EC2::Instance");
    assert_eq!((first.len(), &first[0]["DisableApiTermination"]), (1, &json!(false)));
    let t = &all(&a, "AWS::EC2::LaunchTemplate")[0]["LaunchTemplateData"];
    assert_eq!(t["InstanceMarketOptions"]["MarketType"], "spot");
    applied(&a, &[("Members", "3"), ("Trial", "yes")]);
    let now = all(&a, "AWS::EC2::Instance");
    assert_eq!(now.len(), 3);
    assert!(now.iter().any(|m| m["InstanceId"] == first[0]["InstanceId"]), "the first one stays");
    assert!(a.delete_stack(STACK));
    let left: Vec<(String, String)> = a.objects().into_iter().map(|o| (o.kind, o.id)).collect();
    assert_eq!(left, []);
}
/// Whoever steals the writer must not be able to end the members, and nobody shall report them as left behind.
#[test]
fn nothing_has_the_mark_of_our_own_objects() {
    assert!(!FILE.contains(kermanich_aws_access::TAG));
    let tagged = |o: &Json| {
        o["Tags"].as_array().is_some_and(|t| t.iter().any(|t| t["Key"] == kermanich_aws_access::FIRST))
    };
    let a = account();
    applied(&a, &[]);
    let machines = all(&a, "AWS::EC2::Instance");
    assert!(machines.len() == 3 && machines.iter().all(tagged), "{machines:#?}");
}
#[test]
fn a_parameter_that_makes_no_sense_is_refused() {
    let a = account();
    let refused = |more: &[(&str, &str)]| a.apply_stack_with(REGION, STACK, &file(), &given(more)).is_err();
    assert!(refused(&[("Members", "2")]) && refused(&[("Trial", "maybe")]) && refused(&[("Member", "3")]));
}
