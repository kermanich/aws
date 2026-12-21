//! What schemas do not say about single types: ways to lose data, names that block a replacement,
//! things that AWS made itself, and things that cost money. Compared with `tf-aws` 2e4ba701; see
//! `spec3.md`, "Prior art read".
use crate::compare::Diff;
use kermanich_model::{Loss, Value};

pub const DATABASE: &str = "AWS::RDS::DBInstance";
pub const BUCKET: &str = "AWS::S3::Bucket";
pub const KEY: &str = "AWS::KMS::Key";
pub const VOLUME: &str = "AWS::EC2::Volume";
pub const ATTACHMENT: &str = "AWS::EC2::VolumeAttachment";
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
/// The whole property, or only its `Status`.
fn versions(v: &Value) -> bool {
    v.as_text().or_else(|| v.get("Status")?.as_text()) == Some("Enabled")
}
/// Properties of types that hold data whose change destroys none of it, whatever the new value is.
/// Somebody has looked at each of them. What is not here counts as a loss.
const HARMLESS: &[(&str, &[&str])] = &[
    (
        DATABASE,
        &[
            "AllocatedStorage",
            "AutoMinorVersionUpgrade",
            "CopyTagsToSnapshot",
            "DBInstanceClass",
            "DBParameterGroupName",
            "EnableCloudwatchLogsExports",
            "EnablePerformanceInsights",
            "Iops",
            "ManageMasterUserPassword",
            "MasterUserPassword",
            "MaxAllocatedStorage",
            "MonitoringInterval",
            "MultiAZ",
            "PreferredBackupWindow",
            "PreferredMaintenanceWindow",
            "PubliclyAccessible",
            "StorageThroughput",
            "StorageType",
            "VPCSecurityGroups",
        ],
    ),
    (
        BUCKET,
        &[
            "AccelerateConfiguration",
            "BucketEncryption",
            "CorsConfiguration",
            "LoggingConfiguration",
            "MetricsConfigurations",
            "NotificationConfiguration",
            "OwnershipControls",
            "PublicAccessBlockConfiguration",
        ],
    ),
    // `ModifyVolume` works on a disk in use and keeps what is on it. Smaller is refused, see `never`.
    (VOLUME, &["AutoEnableIO", "Iops", "Size", "Throughput", "VolumeType"]),
    (KEY, &["EnableKeyRotation", "Enabled", "RotationPeriodInDays"]),
    (
        "AWS::SQS::Queue",
        &[
            "DelaySeconds",
            "MaximumMessageSize",
            "ReceiveMessageWaitTimeSeconds",
            "RedriveAllowPolicy",
            "VisibilityTimeout",
        ],
    ),
    // Its name is what outsiders rely on, and that stays.
    ("AWS::ElasticLoadBalancingV2::LoadBalancer", &["SecurityGroups", "Subnets"]),
    ("AWS::DynamoDB::Table", &["BillingMode", "ProvisionedThroughput", "TableClass"]),
];
/// Such a name means that something is deleted after a time, or that a backup ends. In any type.
const DELETES: &[&str] = &["Lifecycle", "Retention", "TimeToLive", "Expir", "Backup", "Recovery"];

/// What a change in place destroys. Nothing only if somebody has looked at it: a list of known losses
/// would let pass whatever AWS adds.
pub fn loses(kind: &str, d: &Diff) -> Loss {
    let named = |s: &str| Loss::Named(s.into());
    let (top, definition) = (d.top(), kermanich_types::get(kind));
    let tags = definition.and_then(|d| d.cloud.as_deref()).map(|c| c.tags.property.as_str());
    if top == "Description" || !top.is_empty() && Some(top) == tags {
        return Loss::Nothing;
    }
    // Of a number that says how long something is kept, only a smaller one deletes.
    let kept_longer = matches!((number(&d.wanted), number(&d.found)), (Some(w), Some(f)) if w >= f);
    match (kind, top) {
        (_, "DeletionProtection" | "DeletionProtectionEnabled") => {
            if yes(&d.wanted) || !yes(&d.found) {
                Loss::Nothing
            } else {
                named("the protection against being deleted")
            }
        }
        (DATABASE | "AWS::RDS::DBCluster", "BackupRetentionPeriod")
        | ("AWS::SQS::Queue", "MessageRetentionPeriod")
        | ("AWS::Kinesis::Stream", "RetentionPeriodHours")
        | ("AWS::Logs::LogGroup", "RetentionInDays")
            if kept_longer =>
        {
            Loss::Nothing
        }
        // Without a number a log group keeps everything.
        ("AWS::Logs::LogGroup", "RetentionInDays") if d.wanted == Value::Null => Loss::Nothing,
        (DATABASE | "AWS::RDS::DBCluster", "BackupRetentionPeriod") => {
            named("backups that are older than the new, shorter window")
        }
        ("AWS::SQS::Queue", "MessageRetentionPeriod") => {
            named("messages that are older than the new, shorter time")
        }
        // SQS: in the other queue a message keeps its age.
        ("AWS::SQS::Queue", "RedrivePolicy") => named(
            "possibly messages: after too many tries they move to the other queue, which may keep them for a shorter time",
        ),
        ("AWS::Kinesis::Stream", "RetentionPeriodHours") => {
            named("records that are older than the new, shorter time")
        }
        ("AWS::Logs::LogGroup", "RetentionInDays") => {
            named("log entries that are older than the new, shorter time")
        }
        (BUCKET, "VersioningConfiguration") if versions(&d.wanted) || !versions(&d.found) => Loss::Nothing,
        (BUCKET, "VersioningConfiguration") => {
            named("the older versions of everything that is overwritten from now on")
        }
        // Nobody can say which of two sets of rules deletes more, so every change counts.
        (BUCKET, "LifecycleConfiguration") => named("objects that the changed rules delete"),
        (BUCKET, "ObjectLockConfiguration") => named("the protection of objects against being deleted"),
        _ if HARMLESS.iter().any(|(k, all)| *k == kind && all.contains(&top)) => Loss::Nothing,
        _ if DELETES.iter().any(|w| top.contains(w)) => {
            named(&format!("possibly data: `{top}` can decide what is deleted, or which backups are kept"))
        }
        _ if definition.is_some_and(|d| !d.holds_data) => Loss::Nothing,
        _ => named(&format!("possibly data: nobody has looked at what a change of `{top}` does")),
    }
}
/// Refuse at once what AWS would only refuse after a while, or never repair.
pub fn never(kind: &str, d: &Diff) -> Option<&'static str> {
    let smaller = matches!((number(&d.wanted), number(&d.found)), (Some(w), Some(f)) if w < f);
    match (kind, d.top()) {
        (DATABASE, "AllocatedStorage") if smaller => Some("the storage of a database cannot become smaller"),
        (VOLUME, "Size") if smaller => Some("a disk cannot become smaller"),
        // The schema does not mark them, its text says it: "the update request fails", so that nobody
        // loses a key by changing a field. `tf-aws`, `kms/key.go`, replaces the key here.
        (KEY, "KeySpec" | "KeyUsage" | "MultiRegion" | "Origin") => {
            Some("this can never change for a key. Make a new key, and delete this one when nothing needs it")
        }
        _ => None,
    }
}
/// Databases that AWS deletes only without a last snapshot: their data also lives elsewhere.
pub fn copy_of(spec: &Value) -> Option<String> {
    let t = |k: &str| spec.get(k).and_then(Value::as_text).filter(|t| !t.is_empty());
    if let Some(c) = t("DBClusterIdentifier") {
        return Some(format!("a member of the cluster {c}, which keeps the data"));
    }
    t("SourceDBInstanceIdentifier").map(|s| format!("a read replica of {s}, which keeps the data"))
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
        // A disk is attached to one machine at a time.
        ATTACHMENT => kept("VolumeId"),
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
