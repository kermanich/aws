//! Empties a test account by the mark of a test run, and shares no decision with the engine: what is
//! deleted follows only from the marks that AWS itself shows right before the delete.
use kermanich_aws_wire::{CallError, xml::Xml};
use kermanich_engine_aws::{Aws, client::throttled, compare::tags, depth};
use kermanich_model::Value;
use kermanich_proto::{cloud::InCloud, secrets::Hidden};
use serde_json::{Value as Json, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

/// Mark on everything that a test made beside the core.
pub const HAND: &str = "kermanich-trial";
const CORE: &str = "kermanich:installation";
pub const SNAPSHOT: &str = "AWS::RDS::DBSnapshot";
/// Automated backups that outlive their database.
const BACKUP: &str = "retained automated backup";
const ZONE: &str = "AWS::Route53::HostedZone";
const RECORD: &str = "AWS::Route53::RecordSet";
/// These cost money as long as they exist, so they are named even if they are not ours.
const COSTLY: &[&str] = &[
    "AWS::RDS::DBInstance",
    "AWS::RDS::DBCluster",
    "AWS::EC2::Instance",
    "AWS::EC2::NatGateway",
    "AWS::EC2::EIP",
    "AWS::EC2::Volume",
    "AWS::ElasticLoadBalancingV2::LoadBalancer",
    "AWS::EKS::Cluster",
    "AWS::Config::ConfigurationRecorder",
    "AWS::KMS::Key",
    ZONE,
];

/// Key ID, secret and, if there is one, session token.
pub fn key_file(p: &std::path::Path) -> Result<(String, Hidden, Hidden), String> {
    let t = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
    let mut w = t.split_whitespace();
    let mut next = || w.next().unwrap_or_default().to_owned();
    let (id, secret, session) = (next(), next(), next());
    if secret.is_empty() {
        return Err(format!("{}: expected the key ID, a space and the secret", p.display()));
    }
    Ok((id, Hidden::new(secret.into_bytes()), Hidden::new(session.into_bytes())))
}

/// Which test runs. Their names are `trial-<seconds since 1970>`.
#[derive(Clone, Debug)]
pub enum Runs {
    One(String),
    /// Every run that started before this time in seconds.
    Before(u64),
}
impl Runs {
    fn has(&self, run: &str) -> bool {
        match self {
            // The same tag names the installation on everything that a real one owns.
            Runs::One(r) => r == run && Runs::number(run).is_some(),
            Runs::Before(t) => Runs::number(run).is_some_and(|n| n < *t),
        }
    }
    /// Only a test run has such a name.
    pub fn number(run: &str) -> Option<u64> {
        run.strip_prefix("trial-")?.parse().ok()
    }
    fn marks(&self, all: &BTreeMap<String, Value>) -> bool {
        [HAND, CORE].iter().filter_map(|k| all.get(*k)?.as_text()).any(|v| self.has(v))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// Kind and identifier.
    pub deleted: Vec<(String, String)>,
    /// Keys that AWS deletes by itself after the waiting time. They cost nothing any more.
    pub waiting: Vec<String>,
    /// What is left, and why.
    pub left: Vec<(String, String)>,
    /// Costs money and does not carry the mark. Never touched.
    pub others: Vec<(String, String)>,
}

/// Removes everything of these runs. `pretend`: only finds it.
pub async fn empty(
    a: &Aws,
    c: &InCloud,
    runs: &Runs,
    pretend: bool,
    limit: Duration,
) -> Result<Report, CallError> {
    let start = tokio::time::Instant::now();
    let mut out = Report::default();
    let mut why: BTreeMap<(String, String), String> = BTreeMap::new();
    // Lists lag behind, so an account counts as empty only after it looked empty for a while.
    let mut quiet = 0;
    loop {
        let found = patient(|| find(a, c, runs)).await?;
        out.waiting = found.waiting;
        why.retain(|k, _| found.all.contains(k));
        if pretend {
            out.left =
                found.all.into_iter().map(|(k, i)| (format!("{k} {i}"), "would be deleted".into())).collect();
            break;
        }
        if found.all.is_empty() {
            quiet += 1;
            if quiet == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        }
        quiet = 0;
        for (kind, id) in found.all {
            match remove(a, c, runs, &kind, &id).await {
                Ok(true) => {
                    if !out.deleted.contains(&(kind.clone(), id.clone())) {
                        out.deleted.push((kind, id));
                    }
                }
                Ok(false) => {}
                Err(e) => {
                    why.insert((kind, id), e.to_string());
                }
            }
        }
        if start.elapsed() > limit {
            let found = patient(|| find(a, c, runs)).await?;
            out.left = found
                .all
                .into_iter()
                .map(|k| {
                    (
                        format!("{} {}", k.0, k.1),
                        why.get(&k).cloned().unwrap_or("it is still being deleted".into()),
                    )
                })
                .collect();
            break;
        }
        tokio::time::sleep(Duration::from_secs(15)).await;
    }
    for (kind, id) in others(a, c, runs).await {
        let d = a.client.kms(c, "DescribeKey", json!({"KeyId": id})).await;
        if kind == depth::KEY && d.is_ok_and(|d| d["KeyMetadata"]["KeyState"] == "PendingDeletion") {
            if !out.waiting.contains(&id) {
                out.waiting.push(id);
            }
        } else {
            out.others.push((kind, id));
        }
    }
    Ok(out)
}

async fn patient<T, F: Future<Output = Result<T, CallError>>>(f: impl Fn() -> F) -> Result<T, CallError> {
    let mut n = 0;
    loop {
        match f().await {
            Err(e)
                if n < 8
                    && (throttled(&e)
                        || matches!(&e, CallError::NoAnswer(_))
                        || matches!(&e, CallError::Aws { status: 500.., .. })) =>
            {
                tokio::time::sleep(Duration::from_secs(1 << n)).await;
                n += 1;
            }
            r => return r,
        }
    }
}

struct Seen {
    /// In the order in which they can go.
    all: BTreeSet<(String, String)>,
    waiting: Vec<String>,
}
async fn find(a: &Aws, c: &InCloud, runs: &Runs) -> Result<Seen, CallError> {
    let mut s = Seen { all: BTreeSet::new(), waiting: vec![] };
    for key in [HAND, CORE] {
        for region in BTreeSet::from([c.place.region.as_str(), "us-east-1"]) {
            let mut r = c.clone();
            r.place.region = region.into();
            let mut next = String::new();
            loop {
                let body =
                    json!({"TagFilters": [{"Key": key}], "ResourcesPerPage": 100, "PaginationToken": next});
                let j = patient(|| a.client.tagged(&r, body.clone())).await?;
                for x in j["ResourceTagMappingList"].as_array().into_iter().flatten() {
                    let arn = x["ResourceARN"].as_str().unwrap_or_default();
                    let at = arn.split(':').nth(3).unwrap_or_default();
                    let here = at == c.place.region || at.is_empty();
                    if here && runs.marks(&tags(&Value::from_json(&x["Tags"]))) {
                        s.all.insert(name(arn));
                    }
                }
                next = j["PaginationToken"].as_str().unwrap_or_default().to_owned();
                if next.is_empty() {
                    break;
                }
            }
        }
    }
    // AWS's list of tagged things has no roles, and lags behind for others.
    for kind in [depth::ROLE, depth::KEY, depth::DATABASE, depth::BUCKET, ZONE] {
        for id in patient(|| a.ids(c, kind)).await? {
            let Some(v) = patient(|| a.get(c, kind, &id)).await? else { continue };
            if v.get("Tags").or_else(|| v.get("HostedZoneTags")).is_some_and(|t| runs.marks(&tags(t))) {
                s.all.insert((kind.into(), id));
            }
        }
    }
    let dead = a.client.query(c, "rds", "DescribeDBSnapshots", &[("SnapshotType", "manual")]).await?;
    for x in dead.list("DBSnapshots", "DBSnapshot") {
        if runs.marks(&xml_tags(x)) {
            s.all.insert((SNAPSHOT.into(), x.text("DBSnapshotIdentifier")));
        }
    }
    let kept = a.client.query(c, "rds", "DescribeDBInstanceAutomatedBackups", &[]).await?;
    for x in kept.list("DBInstanceAutomatedBackups", "DBInstanceAutomatedBackup") {
        if x.text("Status") == "retained" && runs.marks(&xml_tags(x)) {
            s.all.insert((BACKUP.into(), x.text("DbiResourceId")));
        }
    }
    // Keys that wait for their deletion are fine.
    for k in s.all.iter().filter(|k| k.0 == depth::KEY).cloned().collect::<Vec<_>>() {
        let d = patient(|| a.client.kms(c, "DescribeKey", json!({"KeyId": k.1}))).await;
        if d.is_ok_and(|d| d["KeyMetadata"]["KeyState"] == "PendingDeletion") {
            s.all.remove(&k);
            s.waiting.push(k.1);
        }
    }
    Ok(s)
}
fn xml_tags(x: &Xml) -> BTreeMap<String, Value> {
    x.list("TagList", "Tag").into_iter().map(|t| (t.text("Key"), Value::text(t.text("Value")))).collect()
}
/// Kind and identifier behind a full name. An empty kind: we do not know how to delete it.
fn name(arn: &str) -> (String, String) {
    let p: Vec<&str> = arn.splitn(6, ':').collect();
    let [_, _, service, region, account, rest] = p[..] else { return (String::new(), arn.into()) };
    let after = |sep: char| rest.split_once(sep).map_or(rest, |x| x.1).to_owned();
    let k = |kind: &str, id: String| (kind.to_owned(), id);
    match (service, rest.split([':', '/']).next().unwrap_or_default()) {
        ("ec2", "vpc") => k("AWS::EC2::VPC", after('/')),
        ("ec2", "subnet") => k("AWS::EC2::Subnet", after('/')),
        ("ec2", "security-group") => k("AWS::EC2::SecurityGroup", after('/')),
        ("s3", _) => k(depth::BUCKET, rest.into()),
        ("sqs", _) => k("AWS::SQS::Queue", format!("https://sqs.{region}.amazonaws.com/{account}/{rest}")),
        ("rds", "db") => k(depth::DATABASE, after(':')),
        ("rds", "subgrp") => k("AWS::RDS::DBSubnetGroup", after(':')),
        ("rds", "snapshot") => k(SNAPSHOT, after(':')),
        ("kms", "key") => k(depth::KEY, after('/')),
        ("route53", "hostedzone") => k(ZONE, after('/')),
        ("logs", "log-group") => k("AWS::Logs::LogGroup", after(':').trim_end_matches(":*").into()),
        ("lambda", "function") => k("AWS::Lambda::Function", after(':')),
        ("iam", "role") => k(depth::ROLE, rest.rsplit('/').next().unwrap_or_default().into()),
        _ => (String::new(), arn.into()),
    }
}

/// `Ok(true)`: gone, or on its way. `Ok(false)`: it was not ours after all, or already gone.
async fn remove(a: &Aws, c: &InCloud, runs: &Runs, kind: &str, id: &str) -> Result<bool, CallError> {
    let other = |text: &str| Err(CallError::Aws { status: 400, code: "NotNow".into(), text: text.into() });
    if kind.is_empty() {
        return other("this program does not know how to delete it");
    }
    if kind == SNAPSHOT {
        // Asked again right before the delete, like everything below.
        let x = match a.client.query(c, "rds", "DescribeDBSnapshots", &[("DBSnapshotIdentifier", id)]).await {
            Err(e) if e.code() == "DBSnapshotNotFound" => return Ok(false),
            x => x?,
        };
        if !x.list("DBSnapshots", "DBSnapshot").iter().any(|s| runs.marks(&xml_tags(s))) {
            return Ok(false);
        }
        a.client.query(c, "rds", "DeleteDBSnapshot", &[("DBSnapshotIdentifier", id)]).await?;
        return Ok(true);
    }
    if kind == BACKUP {
        a.client.query(c, "rds", "DeleteDBInstanceAutomatedBackup", &[("DbiResourceId", id)]).await?;
        return Ok(true);
    }
    let Some(v) = patient(|| a.get(c, kind, id)).await? else { return Ok(false) };
    if !v.get("Tags").or_else(|| v.get("HostedZoneTags")).is_some_and(|t| runs.marks(&tags(t))) {
        return Ok(false);
    }
    match kind {
        depth::DATABASE => {
            if v.get("DBInstanceStatus").and_then(Value::as_text) == Some("deleting") {
                return Ok(false);
            }
            if v.get("DeletionProtection") == Some(&Value::Bool(true)) {
                let f = [
                    ("DBInstanceIdentifier", id),
                    ("DeletionProtection", "false"),
                    ("ApplyImmediately", "true"),
                ];
                a.client.query(c, "rds", "ModifyDBInstance", &f).await?;
            }
            let f = [
                ("DBInstanceIdentifier", id),
                ("SkipFinalSnapshot", "true"),
                ("DeleteAutomatedBackups", "true"),
            ];
            a.client.query(c, "rds", "DeleteDBInstance", &f).await?;
            return Ok(true);
        }
        depth::KEY => {
            a.client.kms(c, "ScheduleKeyDeletion", json!({"KeyId": id, "PendingWindowInDays": 7})).await?;
            return Ok(true);
        }
        depth::BUCKET => while !a.empty(c, id).await? {},
        ZONE => {
            for r in patient(|| a.ids_in(c, RECORD, json!({"HostedZoneId": id}))).await? {
                let t = patient(|| a.get(c, RECORD, &r)).await?;
                let own =
                    t.and_then(|t| t.get("Type").and_then(Value::as_text).map(|t| t == "NS" || t == "SOA"));
                if own == Some(false) {
                    delete(a, c, RECORD, &r).await?;
                }
            }
        }
        _ => {}
    }
    let r = delete(a, c, kind, id).await;
    if r.is_err() && kind == "AWS::EC2::SecurityGroup" && v.get("SecurityGroupIngress").is_some() {
        // Two groups that name each other hold each other. Without rules both can go.
        let patch = json!([{"op": "remove", "path": "/SecurityGroupIngress"}]).to_string();
        let body = json!({"TypeName": kind, "Identifier": id, "PatchDocument": patch});
        follow(a, c, a.client.control(c, "UpdateResource", body).await?).await?;
    }
    r.map(|()| true)
}
async fn delete(a: &Aws, c: &InCloud, kind: &str, id: &str) -> Result<(), CallError> {
    follow(a, c, a.client.control(c, "DeleteResource", json!({"TypeName": kind, "Identifier": id})).await?)
        .await
}
pub async fn follow(a: &Aws, c: &InCloud, mut j: Json) -> Result<(), CallError> {
    for _ in 0..600 {
        let e = &j["ProgressEvent"];
        match e["OperationStatus"].as_str().unwrap_or_default() {
            "SUCCESS" => return Ok(()),
            "FAILED" | "CANCEL_COMPLETE" => {
                let of = |k: &str| e[k].as_str().unwrap_or_default().to_owned();
                if of("ErrorCode") == "NotFound" {
                    return Ok(());
                }
                return Err(CallError::Aws { status: 400, code: of("ErrorCode"), text: of("StatusMessage") });
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        let token = e["RequestToken"].clone();
        j = patient(|| a.client.control(c, "GetResourceRequestStatus", json!({"RequestToken": token})))
            .await?;
    }
    Err(CallError::NoAnswer("AWS was still working after 30 minutes".into()))
}

async fn others(a: &Aws, c: &InCloud, runs: &Runs) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for kind in COSTLY {
        match patient(|| a.ids(c, kind)).await {
            Ok(ids) => {
                for id in ids {
                    let v = patient(|| a.get(c, kind, &id)).await.ok().flatten().unwrap_or_default();
                    let t = v.get("Tags").or_else(|| v.get("HostedZoneTags")).map(tags).unwrap_or_default();
                    // Keys of AWS itself are free.
                    if !runs.marks(&t) && v.get("KeyPolicy").is_none_or(|_| !is_aws_key(&v)) {
                        out.push(((*kind).to_owned(), id));
                    }
                }
            }
            Err(e) => out.push(((*kind).to_owned(), format!("cannot be listed: {e}"))),
        }
    }
    match a.client.query(c, "rds", "DescribeDBSnapshots", &[("SnapshotType", "manual")]).await {
        Ok(x) => out.extend(
            x.list("DBSnapshots", "DBSnapshot")
                .iter()
                .filter(|s| !runs.marks(&xml_tags(s)))
                .map(|s| (SNAPSHOT.to_owned(), s.text("DBSnapshotIdentifier"))),
        ),
        Err(e) => out.push((SNAPSHOT.into(), format!("cannot be listed: {e}"))),
    }
    match a.client.query(c, "rds", "DescribeDBInstanceAutomatedBackups", &[]).await {
        Ok(x) => {
            let all = x.list("DBInstanceAutomatedBackups", "DBInstanceAutomatedBackup");
            out.extend(
                all.iter()
                    .filter(|b| b.text("Status") == "retained" && !runs.marks(&xml_tags(b)))
                    .map(|b| (BACKUP.into(), b.text("DBInstanceIdentifier"))),
            );
        }
        Err(e) => out.push(("automated backups".into(), format!("cannot be listed: {e}"))),
    }
    out
}
fn is_aws_key(v: &Value) -> bool {
    v.get("Description")
        .and_then(Value::as_text)
        .is_some_and(|d| d.starts_with("Default key that protects my"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_names_of_everything_that_the_test_makes() {
        for (arn, kind, id) in [
            ("arn:aws:ec2:eu-north-1:1:vpc/vpc-1", "AWS::EC2::VPC", "vpc-1"),
            ("arn:aws:s3:::b", "AWS::S3::Bucket", "b"),
            ("arn:aws:sqs:eu-north-1:1:q", "AWS::SQS::Queue", "https://sqs.eu-north-1.amazonaws.com/1/q"),
            ("arn:aws:rds:eu-north-1:1:snapshot:s", SNAPSHOT, "s"),
            ("arn:aws:logs:eu-north-1:1:log-group:/aws/x:*", "AWS::Logs::LogGroup", "/aws/x"),
            ("arn:aws:route53:::hostedzone/Z1", ZONE, "Z1"),
            ("arn:aws:foo:::x", "", "arn:aws:foo:::x"),
        ] {
            assert_eq!(name(arn), (kind.to_owned(), id.to_owned()));
        }
    }
    #[test]
    fn only_old_runs() {
        let r = Runs::Before(1000);
        assert!(r.has("trial-999") && !r.has("trial-1000") && !r.has("home") && !r.has("trial-x"));
    }
}
