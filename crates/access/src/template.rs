//! The CloudFormation file. A person applies it with rights of their own, and can read it before.
use crate::{FIRST, Limit, Names, TAG, limit, needs, reads_data};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Options {
    pub account: String,
    pub installation: String,
    pub kinds: Vec<String>,
    /// Without it there is only the role that reads.
    #[serde(default)]
    pub write: bool,
    /// The writer may put our mark on machines and disks that exist already. Only while they are taken over.
    #[serde(default)]
    pub take_over: bool,
    /// Services, such as `dynamodb`, that roles made by kermanich may use although no type of theirs is in use.
    #[serde(default)]
    pub also: Vec<String>,
    pub way: Way,
}
/// How the broker proves to AWS who it is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum Way {
    /// It runs on machines in AWS that have this role, whole name. Empty: the file makes the role and an instance
    /// profile.
    Machine { role: String },
    /// It runs elsewhere, and shows a certificate of this authority (PEM) with these names.
    Certificate { authority: String, name: String, uri: String },
}

/// AWS counts at most 6144 characters for a policy, without spaces.
const POLICY: usize = 6000;
/// Policies that a role can have, if nobody asked AWS for more.
const POLICIES: usize = 10;

/// Machines and disks: whoever may do one of these reads their content or runs programs with their role.
const REACHES_IN: &[&str] = &[
    "ec2:AssociateIamInstanceProfile",
    "ec2:AttachVolume",
    "ec2:CreateImage",
    "ec2:CreateReplaceRootVolumeTask",
    "ec2:CreateSnapshot",
    "ec2:CreateSnapshots",
    "ec2:DeleteVolume",
    "ec2:DetachVolume",
    "ec2:DisassociateIamInstanceProfile",
    "ec2:GetPasswordData",
    "ec2:ModifyInstanceAttribute",
    "ec2:ModifyInstanceMetadataOptions",
    "ec2:ModifyVolume",
    "ec2:RebootInstances",
    "ec2:ReplaceIamInstanceProfileAssociation",
    "ec2:StartInstances",
    "ec2:StopInstances",
    "ec2:TerminateInstances",
];

/// Statements that allow these actions, each as far as it has to reach.
fn allow(n: &Names, actions: &BTreeSet<String>) -> Vec<Json> {
    let mut by: BTreeMap<Limit, Vec<&String>> = BTreeMap::new();
    for a in actions {
        by.entry(limit(a)).or_default().push(a);
    }
    by.remove(&Limit::Never);
    let one = |(l, a): (Limit, Vec<&String>)| {
        let (on, when) = l.scope(n);
        let mut s = json!({"Effect": "Allow", "Action": a, "Resource": on});
        if !when.is_null() {
            s["Condition"] = when;
        }
        s
    };
    by.into_iter().map(one).collect()
}
/// What the writer, and every role that it makes, may never do, whatever else somebody allows them later.
fn never(o: &Options, n: &Names) -> Vec<Json> {
    let there = ["instance", "volume"].map(|w| format!("arn:aws:ec2:*:{}:{w}/*", n.account));
    let ours = json!({"StringNotEquals": {format!("aws:ResourceTag/{TAG}"): n.installation}});
    let rights = [
        "iam:Add*",
        "iam:Attach*",
        "iam:Create*",
        "iam:Delete*",
        "iam:Detach*",
        "iam:PassRole",
        "iam:Put*",
        "iam:Remove*",
        "iam:Set*",
        "iam:Tag*",
        "iam:Untag*",
        "iam:Update*",
        "sts:AssumeRole",
    ];
    let all = [REACHES_IN, &["ec2:CreateTags", "ec2:DeleteTags"]].concat();
    let mut out = vec![
        json!({"Sid": "OwnRights", "Effect": "Deny", "Resource": own(o, n), "Action": rights}),
        json!({"Sid": "MachinesOfOthers", "Effect": "Deny", "Resource": there, "Action": REACHES_IN, "Condition": ours}),
        // The members. This also counts while machines are taken over.
        json!({
            "Sid": "FirstMachines", "Effect": "Deny", "Resource": there,
            "Action": all,
            "Condition": {"Null": {format!("aws:ResourceTag/{FIRST}"): "false"}},
        }),
    ];
    if !o.take_over {
        // Otherwise the mark could be put on any machine, and then it would be ours.
        let mut when = ours;
        when["Null"] = json!({"ec2:CreateAction": "true"});
        let tags = ["ec2:CreateTags", "ec2:DeleteTags"];
        out.push(json!({"Sid": "NoMarkLater", "Effect": "Deny", "Resource": there, "Action": tags, "Condition": when}));
    }
    out
}
fn own(o: &Options, n: &Names) -> Vec<String> {
    let role = |r: String| n.iam(&format!("role/{r}"));
    let theirs = match &o.way {
        Way::Machine { role } if !role.is_empty() => {
            vec![role.clone(), role.replacen(":role/", ":instance-profile/", 1)]
        }
        _ => vec![],
    };
    let ours = vec![
        role(n.reader()),
        role(n.writer()),
        role(n.member()),
        n.iam(&format!("instance-profile/{}", n.member())),
        n.iam(&format!("policy/{}-*", n.stem())),
    ];
    ours.into_iter().chain(theirs).collect()
}
fn document(statements: Vec<Json>) -> Json {
    json!({"Version": "2012-10-17", "Statement": statements})
}
fn weight(j: &Json) -> usize {
    j.to_string().len()
}
/// Splits what is too long for one policy.
fn policies(statements: Vec<Json>) -> Vec<Json> {
    let mut parts = Vec::new();
    for s in statements {
        let actions = s["Action"].as_array().cloned().unwrap_or_default();
        let mut now = s;
        now["Action"] = json!([]);
        let bare = weight(&now);
        let (mut size, mut list) = (bare, Vec::new());
        for a in actions {
            let more = weight(&a) + 1;
            if size + more > POLICY - 100 {
                now["Action"] = Json::Array(std::mem::take(&mut list));
                parts.push(now.clone());
                size = bare;
            }
            size += more;
            list.push(a);
        }
        now["Action"] = Json::Array(list);
        parts.push(now);
    }
    let mut out: Vec<Vec<Json>> = vec![vec![]];
    for p in parts {
        let last = out.last().cloned().unwrap_or_default();
        if !last.is_empty() && weight(&document(last)) + weight(&p) + 1 > POLICY {
            out.push(vec![]);
        }
        if let Some(l) = out.last_mut() {
            l.push(p);
        }
    }
    out.into_iter().map(document).collect()
}

/// The file, and what the person has to know about it.
pub fn template(o: &Options) -> Result<(Json, Vec<String>), String> {
    let n = Names::new(&o.account, &o.installation);
    if o.account.len() != 12 || !o.account.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("`{}` is no account of AWS: it has 12 digits", o.account));
    }
    let plain = |s: &str| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if !plain(&o.installation) {
        return Err(format!("`{}` is no name of an installation", o.installation));
    }
    let given = |s: &str| limit(&format!("{s}:*")) != Limit::Never && !["cloudformation", "ssm"].contains(&s);
    if let Some(s) = o.also.iter().find(|s| !plain(s) || !given(s)) {
        return Err(format!("roles that kermanich makes cannot get the service `{s}`"));
    }
    let mut notes = Vec::new();
    let reads = needs(&o.kinds, false)?;
    let content: Vec<&str> = reads.actions.iter().filter(|a| reads_data(a)).map(String::as_str).collect();
    if !content.is_empty() {
        notes.push(format!("the reader sees content and not only settings with {}", content.join(", ")));
    }
    let mut all = Map::new();
    let trust = trust(o, &n, &mut all);
    add_role(&mut all, "Reader", &n.reader(), &trust, &n, allow(&n, &reads.actions))?;
    if o.write {
        let writes = needs(&o.kinds, true)?;
        notes.extend(writes.refused.iter().map(|(a, why)| format!("nobody gets {a}: {why}")));
        let mut s = allow(&n, &writes.actions);
        s.extend(never(o, &n));
        add_role(&mut all, "Writer", &n.writer(), &trust, &n, s)?;
        // The limit for every role that the writer makes: the services in use here, and never rights.
        let used = writes.actions.iter().filter_map(|a| a.split_once(':')).map(|a| a.0);
        let services: BTreeSet<&str> =
            used.chain(o.also.iter().map(String::as_str)).filter(|s| given(s)).collect();
        let services: Vec<String> = services.iter().map(|s| format!("{s}:*")).collect();
        let mut s = vec![json!({"Effect": "Allow", "Action": services, "Resource": "*"})];
        s.extend(never(o, &n));
        let text = "The most that a role made by kermanich can do";
        let p =
            json!({"ManagedPolicyName": n.boundary(), "Description": text, "PolicyDocument": document(s)});
        all.insert("Boundary".into(), json!({"Type": "AWS::IAM::ManagedPolicy", "Properties": p}));
        let boundary = n.iam(&format!("policy/{}", n.boundary()));
        notes.push(format!(
            "a role that kermanich makes needs `Path: {}` and `PermissionsBoundary: {boundary}`",
            n.path()
        ));
        if o.take_over {
            notes.push(
                "the writer can take over every machine and every disk of the account. When all are taken over, print the file again without this".into(),
            );
        }
    }
    let does = if o.write { "read and write" } else { "read only" };
    let text = format!("Rights of the kermanich installation {}: {does}", o.installation);
    let file = json!({"AWSTemplateFormatVersion": "2010-09-09", "Description": text, "Resources": all});
    Ok((file, notes))
}
fn tags(n: &Names) -> Json {
    json!([{"Key": TAG, "Value": n.installation}])
}
fn add_role(
    all: &mut Map<String, Json>,
    word: &str,
    name: &str,
    trust: &Json,
    n: &Names,
    statements: Vec<Json>,
) -> Result<(), String> {
    let list = policies(statements);
    if list.len() > POLICIES {
        let many = list.len();
        return Err(format!(
            "{name} needs {many} policies, and a role has at most {POLICIES}. Use fewer types"
        ));
    }
    let mut refs = Vec::new();
    for (i, p) in list.into_iter().enumerate() {
        let id = format!("{word}Policy{}", i + 1);
        let p = json!({"ManagedPolicyName": format!("{name}-{}", i + 1), "PolicyDocument": p});
        all.insert(id.clone(), json!({"Type": "AWS::IAM::ManagedPolicy", "Properties": p}));
        refs.push(json!({"Ref": id}));
    }
    let p = json!({
        "RoleName": name, "MaxSessionDuration": 3600, "AssumeRolePolicyDocument": trust,
        "ManagedPolicyArns": refs, "Tags": tags(n),
    });
    all.insert(word.into(), json!({"Type": "AWS::IAM::Role", "Properties": p}));
    Ok(())
}

/// Who may take on the two roles. Adds what this needs to the file.
fn trust(o: &Options, n: &Names, all: &mut Map<String, Json>) -> Json {
    let roles = if o.write {
        vec![("Reader", n.reader()), ("Writer", n.writer())]
    } else {
        vec![("Reader", n.reader())]
    };
    let by = |who: Json| json!({"Effect": "Allow", "Principal": who, "Action": "sts:AssumeRole"});
    match &o.way {
        Way::Machine { role } if !role.is_empty() => document(vec![by(json!({"AWS": role}))]),
        Way::Machine { .. } => {
            let arns: Vec<String> = roles.iter().map(|r| n.iam(&format!("role/{}", r.1))).collect();
            let may =
                document(vec![json!({"Effect": "Allow", "Action": "sts:AssumeRole", "Resource": arns})]);
            let p = json!({
                "RoleName": n.member(), "Tags": tags(n),
                "AssumeRolePolicyDocument": document(vec![by(json!({"Service": "ec2.amazonaws.com"}))]),
                "Policies": [{"PolicyName": "take-on-roles", "PolicyDocument": may}],
            });
            all.insert("Member".into(), json!({"Type": "AWS::IAM::Role", "Properties": p}));
            let p = json!({"InstanceProfileName": n.member(), "Roles": [{"Ref": "Member"}]});
            all.insert("MemberProfile".into(), json!({"Type": "AWS::IAM::InstanceProfile", "Properties": p}));
            document(vec![by(json!({"AWS": {"Fn::GetAtt": ["Member", "Arn"]}}))])
        }
        Way::Certificate { authority, name, uri } => {
            let p = json!({
                "Name": n.stem(), "AliasName": n.stem(), "Enabled": true, "Tags": tags(n),
                "Source": {"SourceType": "CERTIFICATE_BUNDLE", "SourceData": {"X509CertificateData": authority}},
            });
            all.insert("Anchor".into(), json!({"Type": "AWS::RolesAnywhere::TrustAnchor", "Properties": p}));
            let arns: Vec<Json> = roles.iter().map(|r| json!({"Fn::GetAtt": [r.0, "Arn"]})).collect();
            let p = json!({
                "Name": n.stem(), "AliasName": n.stem(), "Enabled": true, "Tags": tags(n), "RoleArns": arns,
                "DurationSeconds": 3600, "AcceptRoleSessionName": true,
            });
            all.insert("Profile".into(), json!({"Type": "AWS::RolesAnywhere::Profile", "Properties": p}));
            // Every workload has a certificate of this authority. Only one name counts here, and the courier gives
            // it to nobody but the broker.
            document(vec![json!({
                "Effect": "Allow", "Principal": {"Service": "rolesanywhere.amazonaws.com"},
                "Action": ["sts:AssumeRole", "sts:TagSession", "sts:SetSourceIdentity"],
                "Condition": {
                    "StringEquals": {"aws:PrincipalTag/x509Subject/CN": name, "aws:PrincipalTag/x509SAN/URI": uri},
                    "ArnEquals": {"aws:SourceArn": {"Fn::GetAtt": ["Anchor", "TrustAnchorArn"]}},
                },
            })])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OWN;

    fn options(write: bool, way: Way) -> Options {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let p = kermanich_aws_types::test_package().unwrap_or_else(|e| panic!("{e}"));
            kermanich_types::install(p).unwrap();
        });
        let more = [
            "AWS::IAM::Role",
            "AWS::IAM::ManagedPolicy",
            "AWS::IAM::InstanceProfile",
            "AWS::DynamoDB::Table",
        ];
        Options {
            account: "123456789012".into(),
            installation: "prod".into(),
            kinds: OWN.iter().chain(&more).map(|k| (*k).to_owned()).collect(),
            write,
            take_over: false,
            also: vec![],
            way,
        }
    }
    fn ways() -> [Way; 2] {
        let name = |s: &str| s.to_owned();
        [
            Way::Machine { role: String::new() },
            Way::Certificate {
                authority: name("PEM"),
                name: name("broker"),
                uri: name("spiffe://prod/w/broker"),
            },
        ]
    }
    /// Name in the file and its policies.
    fn all(file: &Json) -> BTreeMap<String, Json> {
        let r = file["Resources"].as_object().unwrap().iter();
        r.filter(|(_, r)| r["Type"] == "AWS::IAM::ManagedPolicy")
            .map(|(n, r)| (n.clone(), r["Properties"]["PolicyDocument"].clone()))
            .collect()
    }
    fn allowed(p: &Json) -> Vec<(String, Json)> {
        let s = p["Statement"].as_array().unwrap().iter().filter(|s| s["Effect"] == "Allow");
        s.flat_map(|s| {
            s["Action"].as_array().unwrap().iter().map(|a| (a.as_str().unwrap().to_owned(), s.clone()))
        })
        .collect()
    }
    #[test]
    fn aws_can_take_the_file() {
        for way in ways() {
            for write in [false, true] {
                let (f, _) = template(&options(write, way.clone())).unwrap();
                for (n, p) in all(&f) {
                    assert!(weight(&p) <= 6144, "{n}: {}", weight(&p));
                }
                assert!(format!("{f:#}").len() <= 51_200, "{}", format!("{f:#}").len());
                for (n, r) in f["Resources"].as_object().unwrap() {
                    let many = r["Properties"]["ManagedPolicyArns"].as_array().map_or(0, Vec::len);
                    assert!(many <= POLICIES, "{n} has {many}");
                }
                assert_eq!(f["Resources"].get("Writer").is_some(), write);
            }
        }
    }
    #[test]
    fn the_reader_changes_nothing() {
        let (f, _) = template(&options(true, ways()[0].clone())).unwrap();
        let reader = all(&f).into_iter().filter(|p| p.0.starts_with("Reader")).flat_map(|p| allowed(&p.1));
        let actions: Vec<String> = reader.map(|a| a.0).collect();
        assert!(actions.len() > 30, "{actions:?}");
        let changes =
            ["Create", "Put", "Delete", "Update", "Modify", "Run", "Terminate", "Attach", "Pass", "Assume"];
        for a in &actions {
            let verb = a.split_once(':').unwrap().1;
            assert!(!a.contains('*') && !changes.iter().any(|c| verb.starts_with(c)), "{a}");
        }
    }
    /// Whoever changes rights without a limit has all of them.
    #[test]
    fn rights_change_only_below_our_path() {
        let (f, notes) = template(&options(true, ways()[1].clone())).unwrap();
        let below = "arn:aws:iam::123456789012:";
        let mut seen = 0;
        for (n, p) in all(&f).into_iter().filter(|p| p.0.starts_with("Writer")) {
            for (a, s) in allowed(&p) {
                let (service, verb) = a.split_once(':').unwrap();
                let reads = ["Get", "List", "Simulate"].iter().any(|v| verb.starts_with(v));
                assert!(!["sts", "organizations", "rolesanywhere"].contains(&service) || reads, "{n}: {a}");
                if service != "iam" || reads {
                    continue;
                }
                seen += 1;
                for on in s["Resource"].as_array().unwrap().iter().filter_map(Json::as_str) {
                    let ours = on.strip_prefix(below).and_then(|r| r.split_once('/'));
                    let ours = ours.is_some_and(|r| r.1 == "kermanich/prod/*" || r.1 == "aws-service-role/*");
                    assert!(ours, "{n}: {a} on {on}");
                }
                let bound = &s["Condition"]["StringEquals"]["iam:PermissionsBoundary"];
                let gives = ["CreateRole", "PutRolePolicy", "AttachRolePolicy", "PutRolePermissionsBoundary"];
                assert!(
                    !gives.contains(&verb)
                        || bound == "arn:aws:iam::123456789012:policy/kermanich-prod-boundary",
                    "{a}"
                );
            }
        }
        assert!(seen > 10, "{seen}");
        assert!(notes.iter().any(|n| n.contains("ssm:CreateAssociation")), "{notes:?}");
        let services: Vec<String> = allowed(&all(&f)["Boundary"]).into_iter().map(|a| a.0).collect();
        assert!(
            services.contains(&"dynamodb:*".to_owned()) && !services.iter().any(|s| s.starts_with("iam")),
            "{services:?}"
        );
    }
    #[test]
    fn what_cannot_be_given() {
        for bad in ["iam", "sts", "ssm", "cloudformation", "organizations", "s3:*", "*", ""] {
            let o = Options { also: vec![bad.into()], ..options(true, ways()[0].clone()) };
            assert!(template(&o).is_err(), "{bad}");
        }
        let o = |f: fn(&mut Options)| {
            let mut o = options(false, ways()[0].clone());
            f(&mut o);
            template(&o)
        };
        assert!(o(|o| o.account = "12".into()).is_err());
        assert!(o(|o| o.installation = "a\"b".into()).is_err());
        assert!(o(|o| o.kinds = vec!["AWS::Not::There".into()]).unwrap_err().contains("AWS::Not::There"));
    }
}
