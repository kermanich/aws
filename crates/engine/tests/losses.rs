//! What a change in place can destroy. A list of known cases must never end in "nothing is lost".
mod common;
use kermanich_engine_aws::{compare::Diff, depth::loses};
use kermanich_model::{Loss, Value};
use serde_json::{Value as Json, json};

fn diff(path: &str, found: &Json, wanted: &Json) -> Diff {
    Diff {
        path: path.into(),
        wanted: Value::from_json(wanted),
        found: Value::from_json(found),
        certain: true,
    }
}
fn asks(kind: &str, path: &str, found: Json, wanted: Json) -> bool {
    loses(kind, &diff(path, &found, &wanted)).is_loss()
}
#[test]
fn rules_that_delete_data_need_a_person() {
    common::types();
    let rules = json!({"LifecyclePolicyText": "{}"});
    assert!(asks("AWS::ECR::Repository", "LifecyclePolicy", Json::Null, rules));
    for p in ["TimeToLiveSpecification", "Replicas", "PointInTimeRecoverySpecification"] {
        assert!(asks("AWS::DynamoDB::GlobalTable", p, json!({"a": 1}), json!({"a": 2})), "{p}");
    }
    assert!(asks("AWS::Timestream::Table", "RetentionProperties", json!({"d": 9}), json!({"d": 1})));
    // Also where the list says that a type holds nothing, and where nobody knows the type.
    assert!(asks("AWS::SQS::QueuePolicy", "ExpirationInDays", json!(9), json!(1)));
    assert!(asks("AWS::New::Thing", "Anything", json!(1), json!(2)));
}
/// Whatever AWS adds to a type that holds data asks, until somebody has looked at it.
#[test]
fn a_property_that_nobody_has_looked_at_counts_as_a_loss() {
    common::types();
    let (mut kinds, mut quiet) = (0, vec![]);
    for kind in kermanich_types::package("aws").unwrap().kinds() {
        if !kermanich_types::get(kind).unwrap().holds_data {
            continue;
        }
        kinds += 1;
        if !asks(kind, "SomethingNew", json!("a"), json!("b")) {
            quiet.push(kind.to_owned());
        }
    }
    assert!(kinds > 0 && quiet.is_empty(), "{kinds} types, silent: {quiet:?}");
}
/// If everything asked, people would sign without reading.
#[test]
fn harmless_changes_do_not_ask() {
    common::types();
    let queue = "AWS::SQS::Queue";
    assert!(!asks(queue, "DelaySeconds", json!(1), json!(2)));
    assert!(!asks(queue, "Tags", json!([]), json!([{"Key": "a", "Value": "b"}])));
    assert!(!asks(queue, "MessageRetentionPeriod", json!(60), json!(600)));
    assert!(asks(queue, "MessageRetentionPeriod", json!(600), json!(60)));
    assert!(!asks("AWS::RDS::DBInstance", "DBInstanceClass", json!("a"), json!("b")));
    assert!(!asks("AWS::RDS::DBInstance", "BackupRetentionPeriod", json!(1), json!(7)));
    assert!(!asks("AWS::RDS::DBInstance", "DeletionProtection", json!(false), json!(true)));
    assert!(asks("AWS::RDS::DBInstance", "DeletionProtection", json!(true), json!(false)));
    assert!(!asks("AWS::EC2::Subnet", "MapPublicIpOnLaunch", json!(true), json!(false)));
    assert_eq!(loses("AWS::KMS::Key", &diff("Description", &json!("a"), &json!("b"))), Loss::Nothing);
}
