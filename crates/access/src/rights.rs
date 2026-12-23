//! Which actions are needed for the types in use, and how far each one may reach.
use crate::Names;
use serde_json::{Value as Json, json};
use std::collections::BTreeSet;

/// Needed whatever the types are.
const READER: &[&str] = &[
    "cloudformation:GetResource",
    "cloudformation:ListResources",
    "cloudformation:GetResourceRequestStatus",
    "ce:GetCostAndUsage",
    // Which machine is it that asks to join a group?
    "ec2:DescribeInstances",
    "iam:SimulatePrincipalPolicy",
    "pricing:GetProducts",
    "rds:DescribeDBInstances",
    "rds:DescribeDBSnapshots",
    "tag:GetResources",
];
const WRITER: &[&str] =
    &["cloudformation:CreateResource", "cloudformation:UpdateResource", "cloudformation:DeleteResource"];
/// AWS's list of tagged things has no roles. So the search for everything with our mark reads all of them, also where
/// no file has one.
const ROLE: &str = "AWS::IAM::Role";
/// Rights for what Cloud Control does not offer.
fn own_calls(kind: &str) -> &'static [&'static str] {
    match kind {
        "AWS::RDS::DBInstance" => {
            &["rds:DeleteDBInstance", "rds:CreateDBSnapshot", "rds:AddTagsToResource", "rds:RebootDBInstance"]
        }
        "AWS::S3::Bucket" => &[
            "s3:ListBucketVersions",
            "s3:DeleteObjectVersion",
            "s3:DeleteObject",
            "s3:ListBucketMultipartUploads",
            "s3:AbortMultipartUpload",
        ],
        // For a disk that follows its copy away from a machine that nobody reaches.
        "AWS::EC2::VolumeAttachment" => &["ec2:DescribeInstances", "ec2:StopInstances"],
        "AWS::KMS::Key" => {
            &["kms:RotateKeyOnDemand", "kms:ScheduleKeyDeletion", "kms:CancelKeyDeletion", "kms:EnableKey"]
        }
        _ => &[],
    }
}
/// Named by AWS's model for a type, but only used for one property, and with it anybody could run commands on every
/// machine of the account. Without the right that one property cannot be used.
const TOO_MUCH: &[(&str, &str)] = &[
    ("ssm:CreateAssociation", "`SsmAssociations` of a machine"),
    ("ssm:DeleteAssociation", "`SsmAssociations` of a machine"),
    ("iam:DeleteRolePermissionsBoundary", "taking the boundary from a role"),
];

/// What the types in use need.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Need {
    pub actions: BTreeSet<String>,
    /// Actions that are not given to anybody, and what does not work without them.
    pub refused: BTreeSet<(String, String)>,
}
/// Fails for a type that no installed package has.
pub fn needs<S: AsRef<str>>(kinds: &[S], write: bool) -> Result<Need, String> {
    let mut all: BTreeSet<String> = READER.iter().map(|s| (*s).to_owned()).collect();
    if write {
        all.extend(WRITER.iter().map(|s| (*s).to_owned()));
    }
    let used = kinds.iter().map(|k| (k.as_ref(), write));
    for (kind, write) in used.chain([(ROLE, false)]) {
        let d = kermanich_types::get(kind).and_then(|d| d.cloud.as_deref());
        let c = d.ok_or_else(|| format!("{kind} is in no installed type package"))?;
        let mut handlers = vec![&c.read, &c.list];
        if write {
            handlers.extend([&c.create, &c.update, &c.delete]);
            all.extend(own_calls(kind).iter().map(|s| (*s).to_owned()));
        }
        all.extend(handlers.into_iter().flatten().flat_map(|h| h.permissions.iter().cloned()));
    }
    let mut n = Need::default();
    for a in all {
        let why = TOO_MUCH.iter().find(|t| t.0 == a).map(|t| t.1.to_owned());
        match why
            .or_else(|| (limit(&a) == Limit::Never).then(|| "a type that changes who may do what".into()))
        {
            Some(why) => n.refused.insert((a, why)),
            None => n.actions.insert(a),
        };
    }
    Ok(n)
}

/// How far an action may reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Limit {
    Everything,
    /// Roles below our path, and only while they have the boundary.
    BoundRoles,
    /// Roles below our path.
    Roles,
    /// Instance profiles and policies below our path.
    Profiles,
    /// Roles that AWS makes for its own services.
    ServiceRoles,
    /// Grants that a service of AWS uses, never a person.
    Grants,
    /// Passwords that RDS makes and keeps itself.
    DatabaseSecrets,
    /// Nobody gets it.
    Never,
}
/// Services whose own roles may be made.
const SERVICES: &[&str] = &[
    "autoscaling.amazonaws.com",
    "ec2.amazonaws.com",
    "elasticloadbalancing.amazonaws.com",
    "rds.amazonaws.com",
    "spot.amazonaws.com",
];
fn reads(name: &str) -> bool {
    ["Get", "List", "Describe", "Simulate", "BatchGet", "Search", "Lookup"]
        .iter()
        .any(|v| name.starts_with(v))
}
pub fn limit(action: &str) -> Limit {
    let (service, name) = action.split_once(':').unwrap_or((action, ""));
    if name.contains('*') && matches!(service, "iam" | "sts" | "organizations" | "account" | "rolesanywhere")
    {
        return Limit::Never;
    }
    match (service, name) {
        // With credentials of another role all limits would end.
        ("sts", n) if n != "GetCallerIdentity" => Limit::Never,
        (_, n) if reads(n) => Limit::Everything,
        ("iam", "PassRole" | "TagRole" | "UntagRole") => Limit::Roles,
        (
            "iam",
            "CreateRole"
            | "DeleteRole"
            | "UpdateRole"
            | "UpdateRoleDescription"
            | "UpdateAssumeRolePolicy"
            | "PutRolePolicy"
            | "DeleteRolePolicy"
            | "AttachRolePolicy"
            | "DetachRolePolicy"
            | "PutRolePermissionsBoundary",
        ) => Limit::BoundRoles,
        ("iam", "CreateServiceLinkedRole") => Limit::ServiceRoles,
        ("iam", n) if n.contains("InstanceProfile") => Limit::Profiles,
        (
            "iam",
            "CreatePolicy"
            | "DeletePolicy"
            | "CreatePolicyVersion"
            | "DeletePolicyVersion"
            | "SetDefaultPolicyVersion"
            | "TagPolicy"
            | "UntagPolicy",
        ) => Limit::Profiles,
        ("iam" | "organizations" | "account" | "rolesanywhere" | "sso" | "identitystore", _) => Limit::Never,
        // The five calls of Cloud Control have names of CloudFormation. Stacks are not our business: one of them holds
        // our own rights.
        ("cloudformation", "CreateResource" | "UpdateResource" | "DeleteResource") => Limit::Everything,
        ("cloudformation", _) => Limit::Never,
        ("kms", "CreateGrant") => Limit::Grants,
        ("secretsmanager", "CreateSecret" | "TagResource" | "RotateSecret") => Limit::DatabaseSecrets,
        _ => Limit::Everything,
    }
}
impl Limit {
    /// Resources and conditions of the statement.
    pub(crate) fn scope(self, n: &Names) -> (Vec<String>, Json) {
        let below = |what: &str| n.iam(&format!("{what}{}*", n.path()));
        match self {
            Limit::Everything | Limit::Never => (vec!["*".into()], Json::Null),
            Limit::Roles => (vec![below("role")], Json::Null),
            Limit::BoundRoles => (
                vec![below("role")],
                json!({"StringEquals": {"iam:PermissionsBoundary": n.iam(&format!("policy/{}", n.boundary()))}}),
            ),
            Limit::Profiles => (vec![below("instance-profile"), below("policy")], Json::Null),
            Limit::ServiceRoles => (
                vec![n.iam("role/aws-service-role/*")],
                json!({"StringEquals": {"iam:AWSServiceName": SERVICES}}),
            ),
            Limit::Grants => (vec!["*".into()], json!({"Bool": {"kms:GrantIsForAWSResource": "true"}})),
            Limit::DatabaseSecrets => {
                (vec![format!("arn:aws:secretsmanager:*:{}:secret:rds!*", n.account)], Json::Null)
            }
        }
    }
    /// One resource and the facts with which AWS's own simulator has to say yes. `None` for the resource: any.
    pub fn example(self, n: &Names, action: &str) -> (Option<String>, Vec<(&'static str, String)>) {
        let below = |what: &str| Some(n.iam(&format!("{what}{}example", n.path())));
        match self {
            Limit::Everything | Limit::Never => (None, vec![]),
            Limit::Roles => (below("role"), vec![]),
            Limit::BoundRoles => {
                (below("role"), vec![("iam:PermissionsBoundary", n.iam(&format!("policy/{}", n.boundary())))])
            }
            Limit::Profiles => {
                (below(if action.contains("Policy") { "policy" } else { "instance-profile" }), vec![])
            }
            Limit::ServiceRoles => (
                Some(n.iam("role/aws-service-role/spot.amazonaws.com/example")),
                vec![("iam:AWSServiceName", "spot.amazonaws.com".into())],
            ),
            Limit::Grants => (None, vec![("kms:GrantIsForAWSResource", "true".into())]),
            Limit::DatabaseSecrets => {
                let a = format!("arn:aws:secretsmanager:us-east-1:{}:secret:rds!example", n.account);
                (Some(a), vec![])
            }
        }
    }
}

/// Actions with which the reader would see content and not only settings. The person who gives the rights has to know.
pub fn reads_data(action: &str) -> bool {
    let (service, name) = action.split_once(':').unwrap_or((action, ""));
    match service {
        "s3" => name.starts_with("GetObject") && !name.contains("Lock"),
        "secretsmanager" => name == "GetSecretValue" || name == "BatchGetSecretValue",
        "ssm" => name.starts_with("GetParameter"),
        "kms" => name == "Decrypt",
        "dynamodb" => ["GetItem", "BatchGetItem", "Query", "Scan", "GetRecords"].contains(&name),
        "sqs" => name == "ReceiveMessage",
        "logs" => ["GetLogEvents", "FilterLogEvents", "StartQuery", "GetQueryResults"].contains(&name),
        "kinesis" => name == "GetRecords",
        "lambda" => name == "GetFunction",
        "ec2" => name == "GetPasswordData" || name == "GetConsoleOutput",
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nobody_gets_a_way_around_the_limits() {
        for a in [
            "sts:AssumeRole",
            "iam:CreateUser",
            "iam:CreateAccessKey",
            "iam:AttachUserPolicy",
            "iam:CreateOpenIDConnectProvider",
            "iam:*",
            "rolesanywhere:UpdateTrustAnchor",
            "cloudformation:UpdateStack",
            "organizations:LeaveOrganization",
        ] {
            assert_eq!(limit(a), Limit::Never, "{a}");
        }
        assert_eq!(limit("iam:PassRole"), Limit::Roles);
        assert_eq!(limit("iam:GetRole"), Limit::Everything);
        assert_eq!(limit("cloudformation:GetResource"), Limit::Everything);
        assert_eq!(limit("ec2:RunInstances"), Limit::Everything);
    }
}
