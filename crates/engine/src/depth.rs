//! What schemas do not say about single types: ways to lose data, names that block a replacement,
//! things that AWS made itself, and things that cost money. Checked against `tf-aws` 2e4ba701; see
//! `spec3.md`, "Prior art read".
use crate::compare::Diff;
use kermanich_model::{Loss, Value};

pub const DATABASE: &str = "AWS::RDS::DBInstance";
pub const BUCKET: &str = "AWS::S3::Bucket";
pub const KEY: &str = "AWS::KMS::Key";
/// Types that AWS lists only within a parent, if we know which kind that is.
pub fn parent(kind: &str) -> Option<(&'static str, &'static str)> {
    (kind == "AWS::Route53::RecordSet").then_some(("AWS::Route53::HostedZone", "HostedZoneId"))
}
pub const ROLE: &str = "AWS::IAM::Role";

/// Kinds that cost money for every hour that they exist, beyond the cap.
pub const COUNTED: &[&str] = &[
    "AWS::RDS::DBInstance",
    "AWS::RDS::DBCluster",
    "AWS::DocDB::DBInstance",
    "AWS::Neptune::DBInstance",
    "AWS::Redshift::Cluster",
    "AWS::ElastiCache::ReplicationGroup",
    "AWS::OpenSearchService::Domain",
    "AWS::EKS::Cluster",
    "AWS::MSK::Cluster",
    "AWS::EC2::NatGateway",
];

fn number(v: &Value) -> Option<i64> {
    v.as_int().or_else(|| v.as_text()?.parse().ok())
}
fn yes(v: &Value) -> bool {
    v.as_bool() == Some(true) || v.as_text() == Some("true")
}
/// What a change in place destroys.
/// The whole property, or only its `Status`.
fn versions(v: &Value) -> bool {
    v.as_text().or_else(|| v.get("Status")?.as_text()) == Some("Enabled")
}
pub fn loses(kind: &str, d: &Diff) -> Loss {
    let named = |s: &str| Loss::Named(s.into());
    let smaller = || number(&d.wanted).is_none_or(|w| number(&d.found).is_some_and(|f| w < f));
    match (kind, d.top()) {
        (DATABASE | "AWS::RDS::DBCluster", "BackupRetentionPeriod") if smaller() => {
            named("backups that are older than the new, shorter window")
        }
        (_, "DeletionProtection" | "DeletionProtectionEnabled") if yes(&d.found) && !yes(&d.wanted) => {
            named("the protection against being deleted")
        }
        (BUCKET, "VersioningConfiguration") if versions(&d.found) && !versions(&d.wanted) => {
            named("the older versions of everything that is overwritten from now on")
        }
        // Nobody can say which of two sets of rules deletes more, so every change counts.
        (BUCKET, "LifecycleConfiguration") => named("objects that the changed rules delete"),
        (BUCKET, "ObjectLockConfiguration") => named("the protection of objects against being deleted"),
        ("AWS::SQS::Queue", "MessageRetentionPeriod") if smaller() => {
            named("messages that are older than the new, shorter time")
        }
        ("AWS::Kinesis::Stream", "RetentionPeriodHours") if smaller() => {
            named("records that are older than the new, shorter time")
        }
        ("AWS::Logs::LogGroup", "RetentionInDays") if d.found == Value::Null || smaller() => {
            named("log entries that are older than the new, shorter time")
        }
        ("AWS::DynamoDB::Table", "TimeToLiveSpecification") => named("items that the changed rule deletes"),
        ("AWS::DynamoDB::Table", "PointInTimeRecoverySpecification") if !yes(&d.wanted) => {
            named("the backups of the last 35 days")
        }
        _ => Loss::Nothing,
    }
}
/// Refuse at once what AWS would only refuse after a while, or never repair.
pub fn never(kind: &str, d: &Diff) -> Option<&'static str> {
    let smaller = matches!((number(&d.wanted), number(&d.found)), (Some(w), Some(f)) if w < f);
    match (kind, d.top()) {
        (DATABASE, "AllocatedStorage") if smaller => Some("the storage of a database cannot become smaller"),
        _ => None,
    }
}
/// Waiting times by type, in seconds, and how long a list can lag behind. From AWS's documentation
/// where it says so; otherwise generous.
pub fn times(kind: &str, minutes: u32) -> (u32, u32) {
    let longest = match kind {
        DATABASE | "AWS::RDS::DBCluster" => 3600,
        _ => (minutes * 60).clamp(300, 3600),
    };
    (longest, 60)
}
/// The new one cannot exist next to the old one.
pub fn blocks(kind: &str, spec: &Value, changed: &[&str]) -> bool {
    let kept = |k: &str| spec.get(k).is_some_and(|v| *v != Value::Null) && !changed.contains(&k);
    match kind {
        "AWS::EC2::Subnet" => kept("CidrBlock"),
        "AWS::EC2::SecurityGroup" => kept("GroupName"),
        _ => false,
    }
}
/// Why this belongs to AWS and not to a person.
pub fn made_by_aws(kind: &str, id: &str, v: &Value) -> Option<String> {
    let t = |k: &str| v.get(k).and_then(Value::as_text).unwrap_or_default();
    let name = id.rsplit(['/', '|']).next().unwrap_or(id);
    let why = match kind {
        "AWS::EC2::SecurityGroup" if t("GroupName") == "default" => "the default security group of a VPC",
        "AWS::EC2::NetworkAcl" if v.get("Tags").is_none() => "probably the default network ACL of a VPC",
        ROLE if t("Path").starts_with("/aws-service-role/") => "a role that a service made for itself",
        ROLE if t("Path").starts_with("/aws-reserved/") => "a role that IAM Identity Center made",
        "AWS::IAM::ManagedPolicy" if id.contains("::aws:policy/") => "a policy of AWS",
        "AWS::RDS::DBParameterGroup"
        | "AWS::RDS::DBClusterParameterGroup"
        | "AWS::ElastiCache::ParameterGroup"
            if name.starts_with("default.") =>
        {
            "a default parameter group"
        }
        "AWS::RDS::OptionGroup" if name.starts_with("default:") => "a default option group",
        "AWS::RDS::DBSnapshot" if t("SnapshotType") == "automated" => "an automated backup",
        "AWS::Events::EventBus" if name == "default" => "the default event bus",
        "AWS::KMS::Alias" if name.starts_with("aws") && id.contains("alias/aws/") => {
            "the name of a key of AWS"
        }
        "AWS::Athena::WorkGroup" if name == "primary" => "the first workgroup",
        "AWS::SSM::Document" if name.starts_with("AWS-") => "a document of AWS",
        _ => return None,
    };
    Some(why.into())
}
