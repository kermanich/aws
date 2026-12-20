//! RDS: databases, snapshots and backups. Model: `rds/service/2014-10-31`; waiting times, states and
//! the rules of deletion from the RDS user guide. Also the one Lambda call that the final test uses,
//! which reads and writes a row of a database.
use crate::{
    Answer, Call, Fail, Object, SECOND, World, fail, iam, types,
    types::{DATABASE, GROUP, SNAPSHOT, SUBNET, SUBNETS, VPC},
};
use kermanich_aws_wire::{Response, xml::Xml};
use serde_json::{Map, Value as Json, json};

const SPACE: &str = "http://rds.amazonaws.com/doc/2014-10-31/";
pub(crate) struct Backup {
    pub arn: String,
    pub database: String,
    pub resource: String,
    pub region: String,
    pub tags: Json,
    pub retained: bool,
}

fn or(m: &mut Map<String, Json>, k: &str, v: Json) {
    if m.get(k).is_none_or(Json::is_null) {
        m.insert(k.into(), v);
    }
}
/// `16` becomes the newest that we know of.
fn version(engine: &str, v: &str) -> String {
    let full = match (engine, v) {
        ("postgres", "" | "17") => "17.6",
        ("postgres", "16") => "16.10",
        ("mysql", "" | "8" | "8.0") => "8.0.43",
        (_, "") => "1.0",
        (_, v) => v,
    };
    full.into()
}
pub(crate) fn fill(
    w: &mut World,
    at: &str,
    m: &mut Map<String, Json>,
    _now: u64,
    new: bool,
) -> Result<(), Fail> {
    let bad = |t: &str| fail::<()>(400, "InvalidRequest", t);
    let get = |m: &Map<String, Json>, k: &str| m.get(k).and_then(Json::as_str).unwrap_or_default().to_owned();
    let account = w.set.account.clone();
    if new {
        let name = format!("cloudcontrol-{}", types::hex(&mut w.rng, 12));
        or(m, "DBInstanceIdentifier", json!(name));
        let id = get(m, "DBInstanceIdentifier").to_lowercase();
        let plain = id.len() <= 63
            && id.starts_with(|c: char| c.is_ascii_lowercase())
            && !id.ends_with('-')
            && !id.contains("--");
        if !plain || !id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            return bad(
                "The parameter DBInstanceIdentifier is not a valid identifier. Identifiers must begin with a letter; must contain only ASCII letters, digits, and hyphens; and must not end with a hyphen or contain two consecutive hyphens.",
            );
        }
        m.insert("DBInstanceIdentifier".into(), json!(id));
        if w.of(at, DATABASE).count() >= w.set.databases {
            return fail(400, "ServiceLimitExceeded", "Instance quota exceeded");
        }
        let from = get(m, "DBSnapshotIdentifier").to_lowercase();
        if !from.is_empty() {
            let snap = w
                .of(at, SNAPSHOT)
                .find(|o| o.id == from || o.model["DBSnapshotIdentifier"] == from.as_str())
                .cloned();
            let Some(snap) = snap else {
                return fail(400, "NotFound", format!("DBSnapshot not found: {from}"));
            };
            for k in ["Engine", "EngineVersion", "AllocatedStorage", "MasterUsername", "StorageType"] {
                or(m, k, snap.model[k].clone());
            }
            if let Some(row) = w.rows.get(&snap.id).cloned() {
                w.rows.insert(id.clone(), row);
            }
        } else {
            if get(m, "Engine").is_empty() {
                return bad("The parameter Engine must be provided");
            }
            if get(m, "MasterUsername").is_empty() {
                return bad("The parameter MasterUsername must be provided");
            }
            let managed = m.get("ManageMasterUserPassword") == Some(&json!(true));
            if !managed && get(m, "MasterUserPassword").len() < 8 {
                return bad(
                    "The parameter MasterUserPassword is not a valid password because it is shorter than 8 characters.",
                );
            }
        }
        if get(m, "DBInstanceClass").is_empty() {
            return bad("The parameter DBInstanceClass must be provided");
        }
        let resource: String = (0..26).map(|_| w.rng.alphanumeric().to_ascii_uppercase()).collect();
        m.insert("DbiResourceId".into(), json!(format!("db-{resource}")));
        m.insert("DBInstanceArn".into(), json!(format!("arn:aws:rds:{at}:{account}:db:{id}")));
        m.insert("DBInstanceStatus".into(), json!("creating"));
        if m.get("ManageMasterUserPassword") == Some(&json!(true)) {
            let tail: String = (0..6).map(|_| w.rng.alphanumeric()).collect();
            let secret = format!(
                "arn:aws:secretsmanager:{at}:{account}:secret:rds!{}-{tail}",
                crate::types::uuid(&mut w.rng)
            );
            m.insert("MasterUserSecret".into(), json!({"SecretArn": secret}));
        }
        let (h, d) = (
            w.rng.u32(0..23),
            w.rng.choice(&["mon", "tue", "wed", "thu", "fri", "sat", "sun"]).copied().unwrap_or("mon"),
        );
        or(m, "PreferredBackupWindow", json!(format!("{h:02}:10-{h:02}:40")));
        or(m, "PreferredMaintenanceWindow", json!(format!("{d}:{h:02}:45-{d}:{:02}:15", h + 1)));
    }
    let group = get(m, "DBSubnetGroupName").to_lowercase();
    let mut vpc = w.of(at, VPC).find(|o| o.by_aws).map(|o| o.id.clone());
    if group.is_empty() {
        if vpc.is_none() {
            return bad("No default VPC. Specify a DB subnet group");
        }
        m.insert("DBSubnetGroupName".into(), json!("default"));
    } else if group != "default" {
        let Some(g) = w.real(at, SUBNETS, &group) else {
            return fail(400, "NotFound", format!("DB Subnet group '{group}' does not exist."));
        };
        let first = g.model["SubnetIds"][0].as_str().and_then(|i| w.real(at, SUBNET, i));
        vpc = first.and_then(|o| o.model["VpcId"].as_str().map(str::to_owned));
        m.insert("DBSubnetGroupName".into(), json!(group));
    }
    for g in
        m.get("VPCSecurityGroups").and_then(Json::as_array).into_iter().flatten().filter_map(Json::as_str)
    {
        if w.real(at, GROUP, g).is_none() {
            return bad(&format!("Invalid security group , groupId= {g}, groupName=."));
        }
    }
    if m.get("VPCSecurityGroups").and_then(Json::as_array).is_none_or(Vec::is_empty) {
        let g = vpc.and_then(|v| w.real(at, VPC, &v)).map(|o| o.model["DefaultSecurityGroup"].clone());
        m.insert("VPCSecurityGroups".into(), json!([g]));
    }
    let engine = get(m, "Engine").to_lowercase();
    let full = version(&engine, &get(m, "EngineVersion"));
    let major = full.split('.').next().unwrap_or_default().to_owned();
    m.insert("Engine".into(), json!(engine));
    m.insert("EngineVersion".into(), json!(full));
    if m.get("KmsKeyId").and_then(Json::as_str).is_some_and(|k| !k.starts_with("arn:")) {
        let k = get(m, "KmsKeyId");
        m.insert("KmsKeyId".into(), json!(format!("arn:aws:kms:{at}:{account}:key/{k}")));
    }
    let port = if engine == "postgres" { "5432" } else { "3306" };
    let family = if engine == "postgres" { format!("{engine}{major}") } else { format!("{engine}{full}") };
    for (k, v) in [
        ("AllocatedStorage", json!("20")),
        ("AutoMinorVersionUpgrade", json!(true)),
        ("AvailabilityZone", json!(format!("{at}b"))),
        ("BackupRetentionPeriod", json!(1)),
        ("BackupTarget", json!("region")),
        ("CACertificateIdentifier", json!("rds-ca-rsa2048-g1")),
        ("CopyTagsToSnapshot", json!(false)),
        ("DatabaseInsightsMode", json!("standard")),
        ("DBParameterGroupName", json!(format!("default.{family}"))),
        ("DedicatedLogVolume", json!(false)),
        ("DeletionProtection", json!(false)),
        ("EnableIAMDatabaseAuthentication", json!(false)),
        ("EnablePerformanceInsights", json!(false)),
        ("EngineLifecycleSupport", json!("open-source-rds-extended-support")),
        (
            "LicenseModel",
            json!(if engine == "postgres" { "postgresql-license" } else { "general-public-license" }),
        ),
        ("ManageMasterUserPassword", json!(false)),
        ("MonitoringInterval", json!(0)),
        ("MultiAZ", json!(false)),
        ("NetworkType", json!("IPV4")),
        ("OptionGroupName", json!(format!("default:{engine}-{major}"))),
        ("Port", json!(port)),
        ("PubliclyAccessible", json!(false)),
        ("StorageEncrypted", json!(m.contains_key("KmsKeyId"))),
        ("StorageType", json!("gp2")),
    ] {
        or(m, k, v);
    }
    if get(m, "AllocatedStorage").parse::<u64>().is_ok_and(|n| n < 20) {
        return bad("Invalid storage size for engine name postgres and storage type gp2: 5");
    }
    Ok(())
}
pub(crate) fn may_change(old: &Json, new: &Json) -> Result<(), Fail> {
    let n = |j: &Json| j["AllocatedStorage"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
    if n(new) < n(old) {
        return fail(
            400,
            "InvalidRequest",
            "Requested storage size may not be less than the current storage size.",
        );
    }
    Ok(())
}
/// The database answers now.
pub(crate) fn ready(w: &mut World, region: &str, id: &str) {
    let zone = types::hex(&mut w.rng, 12);
    let Some(o) = w.real_mut(region, DATABASE, id) else { return };
    let port = o.model["Port"].as_str().unwrap_or("5432").to_owned();
    o.model["Endpoint"] = json!({"Address": format!("{id}.c{zone}.{region}.rds.amazonaws.com"), "Port": port, "HostedZoneId": "Z1TTGA775OQIYB"});
    o.model["DBInstanceStatus"] = json!("available");
    o.before = None;
    let o = o.clone();
    if o.model["BackupRetentionPeriod"].as_u64().unwrap_or(0) > 0 {
        w.backups.push(Backup {
            arn: format!("arn:aws:rds:{region}:{}:auto-backup:ab-{zone}", w.set.account),
            database: id.into(),
            resource: o.model["DbiResourceId"].as_str().unwrap_or_default().into(),
            region: region.into(),
            tags: o.model["Tags"].clone(),
            retained: false,
        });
    }
}
pub(crate) fn gone(w: &mut World, o: &Object) {
    let keep = o.model["DeleteAutomatedBackups"] == false;
    w.backups.retain_mut(|b| {
        let mine = b.resource == o.model["DbiResourceId"];
        b.retained |= mine;
        !mine || keep
    });
    w.rows.remove(&o.id);
}
pub(crate) fn snapshot(
    w: &mut World,
    at: &str,
    m: &mut Map<String, Json>,
    now: u64,
    kind: &str,
) -> Result<(), Fail> {
    let get = |k: &str| m.get(k).and_then(Json::as_str).unwrap_or_default().to_lowercase();
    let (id, db) = (get("DBSnapshotIdentifier"), get("DBInstanceIdentifier"));
    let Some(o) = w.real(at, DATABASE, &db).cloned() else {
        return fail(404, "NotFound", format!("DBInstance {db} not found."));
    };
    let arn = format!("arn:aws:rds:{at}:{}:snapshot:{id}", w.set.account);
    if w.real(at, SNAPSHOT, &arn).is_some() {
        return fail(
            400,
            "AlreadyExists",
            format!("Cannot create the snapshot because a snapshot with the identifier {id} already exists."),
        );
    }
    let took = (w.rng.u64(60 * SECOND..240 * SECOND) as f64 * w.set.slow) as u64;
    for (k, v) in [
        ("DBSnapshotIdentifier", json!(id)),
        ("DBInstanceIdentifier", json!(db)),
        ("DBSnapshotArn", json!(arn)),
        ("SnapshotType", json!(kind)),
        ("SnapshotCreateTime", json!(types::iso(now))),
        ("_ready_at", json!(now + took)),
    ] {
        m.insert(k.into(), v);
    }
    for k in [
        "Engine",
        "EngineVersion",
        "AllocatedStorage",
        "MasterUsername",
        "StorageType",
        "Port",
        "AvailabilityZone",
        "DbiResourceId",
        "LicenseModel",
    ] {
        m.insert(k.into(), o.model[k].clone());
    }
    if let Some(row) = w.rows.get(&db).cloned() {
        w.rows.insert(arn, row);
    }
    Ok(())
}
/// State now. A snapshot needs minutes, and a database is busy meanwhile.
fn status(w: &World, o: &Object, now: u64) -> &'static str {
    if o.kind == SNAPSHOT {
        return if o.model["_ready_at"].as_u64().unwrap_or(0) > now { "creating" } else { "available" };
    }
    if !o.model["_gone_at"].is_null() {
        return "deleting";
    }
    if o.model["DBInstanceStatus"] == "creating" {
        return "creating";
    }
    if o.model["_busy_until"].as_u64().unwrap_or(0) > now {
        return "rebooting";
    }
    let saving = w
        .of(&o.region, SNAPSHOT)
        .any(|s| s.model["DBInstanceIdentifier"] == o.id.as_str() && status(w, s, now) == "creating");
    if saving { "backing-up" } else { "available" }
}

fn tags(list: &str, t: &Json) -> Xml {
    Xml::new(list).with(t.as_array().into_iter().flatten().map(|t| {
        let x = |k: &str| Xml::leaf(k, t[k].as_str().unwrap_or_default());
        Xml::new("Tag").with([x("Key"), x("Value")])
    }))
}
fn show(v: &Json) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}
fn instance(w: &World, o: &Object, now: u64) -> Xml {
    let m = &o.model;
    let mut x = Xml::new("DBInstance");
    for k in [
        "DBInstanceIdentifier",
        "DBInstanceClass",
        "Engine",
        "EngineVersion",
        "MasterUsername",
        "AllocatedStorage",
        "DbiResourceId",
        "DBInstanceArn",
        "DeletionProtection",
        "MultiAZ",
        "BackupRetentionPeriod",
        "AvailabilityZone",
        "StorageEncrypted",
        "PubliclyAccessible",
        "DBClusterIdentifier",
    ] {
        if !m[k].is_null() {
            x.children.push(Xml::leaf(k, show(&m[k])));
        }
    }
    if !m["SourceDBInstanceIdentifier"].is_null() {
        let of = show(&m["SourceDBInstanceIdentifier"]);
        x.children.push(Xml::leaf("ReadReplicaSourceDBInstanceIdentifier", of));
    }
    x.children.push(Xml::leaf("DBInstanceStatus", status(w, o, now)));
    if m["Endpoint"].is_object() {
        let e = |k: &str| Xml::leaf(k, show(&m["Endpoint"][k]));
        x.children.push(Xml::new("Endpoint").with([e("Address"), e("Port"), e("HostedZoneId")]));
    }
    x.with([tags("TagList", &m["Tags"])])
}
fn snapshot_xml(w: &World, o: &Object, now: u64) -> Xml {
    let m = &o.model;
    let mut x = Xml::new("DBSnapshot");
    for k in [
        "DBSnapshotIdentifier",
        "DBInstanceIdentifier",
        "SnapshotCreateTime",
        "Engine",
        "EngineVersion",
        "AllocatedStorage",
        "MasterUsername",
        "SnapshotType",
        "DBSnapshotArn",
        "DbiResourceId",
    ] {
        x.children.push(Xml::leaf(k, show(&m[k])));
    }
    x.with([Xml::leaf("Status", status(w, o, now)), tags("TagList", &m["Tags"])])
}

pub(crate) fn call(w: &mut World, c: &Call) -> Result<Answer, Fail> {
    let action = c.form.get("Action").cloned().unwrap_or_default();
    iam::allow(w, c, &format!("rds:{action}"), "AccessDenied")?;
    let get = |k: &str| c.form.get(k).cloned().unwrap_or_default();
    let yes = |k: &str| get(k) == "true";
    let (at, now) = (c.region.as_str(), c.now);
    let id = get("DBInstanceIdentifier").to_lowercase();
    let no_db = |id: &str| Fail {
        status: 404,
        code: "DBInstanceNotFound".into(),
        text: format!("DBInstance {id} not found."),
    };
    let answer = |x| Ok(Answer::Query(action.clone(), SPACE, x));
    let given_tags = || -> Json {
        let one = |i: usize, k: &str| {
            c.form.get(&format!("Tags.Tag.{i}.{k}")).or_else(|| c.form.get(&format!("Tags.member.{i}.{k}")))
        };
        Json::Array(
            (1..=50)
                .map_while(|i| {
                    Some(
                        json!({"Key": one(i, "Key")?, "Value": one(i, "Value").cloned().unwrap_or_default()}),
                    )
                })
                .collect(),
        )
    };
    // Names that lists ask for, such as `ResourceName`.
    let named = |w: &World, arn: &str| {
        w.objects.iter().find(|(_, o)| o.model["DBInstanceArn"] == arn || o.id == arn).map(|(k, _)| k.clone())
    };
    match action.as_str() {
        "DescribeDBInstances" => {
            let found: Vec<Xml> = w
                .of(at, DATABASE)
                .filter(|o| id.is_empty() || o.id == id)
                .map(|o| instance(w, o, now))
                .collect();
            if found.is_empty() && !id.is_empty() {
                return Err(no_db(&id));
            }
            answer(vec![Xml::new("DBInstances").with(found)])
        }
        "DescribeDBSnapshots" => {
            let name = get("DBSnapshotIdentifier").to_lowercase();
            let found: Vec<Xml> = w
                .of(at, SNAPSHOT)
                .filter(|o| {
                    name.is_empty() || o.model["DBSnapshotIdentifier"] == name.as_str() || o.id == name
                })
                .filter(|o| id.is_empty() || o.model["DBInstanceIdentifier"] == id.as_str())
                .map(|o| snapshot_xml(w, o, now))
                .collect();
            if found.is_empty() && !name.is_empty() {
                return fail(404, "DBSnapshotNotFound", format!("DBSnapshot {name} not found."));
            }
            answer(vec![Xml::new("DBSnapshots").with(found)])
        }
        "CreateDBSnapshot" | "RebootDBInstance" | "ModifyDBInstance" | "DeleteDBInstance" => {
            let o = w.real(at, DATABASE, &id).cloned().ok_or_else(|| no_db(&id))?;
            let state = status(w, &o, now);
            if state != "available" {
                return fail(
                    400,
                    "InvalidDBInstanceState",
                    format!("DB instance {id} is not in the available state. It is {state}."),
                );
            }
            match action.as_str() {
                "CreateDBSnapshot" => {
                    let key = make_snapshot(w, at, &get("DBSnapshotIdentifier"), &id, given_tags(), now)?;
                    let x = w.objects.get(&key).map(|o| snapshot_xml(w, o, now));
                    return answer(x.into_iter().collect());
                }
                "RebootDBInstance" => {
                    if yes("ForceFailover") && o.model["MultiAZ"] != true {
                        return fail(
                            400,
                            "InvalidParameterCombination",
                            "Reboot with failover isn't supported for a single-AZ DB instance.",
                        );
                    }
                    let took = (90.0 * SECOND as f64 * w.set.slow) as u64;
                    let o = w.real_mut(at, DATABASE, &id).ok_or_else(|| no_db(&id))?;
                    o.model["_busy_until"] = json!(now + took);
                    o.model["_reboots"] = json!(o.model["_reboots"].as_u64().unwrap_or(0) + 1);
                    if yes("ForceFailover") {
                        let z = if o.model["AvailabilityZone"] == format!("{at}a") { "b" } else { "a" };
                        o.model["AvailabilityZone"] = json!(format!("{at}{z}"));
                    }
                }
                "ModifyDBInstance" => {
                    let o = w.real_mut(at, DATABASE, &id).ok_or_else(|| no_db(&id))?;
                    if c.form.contains_key("DeletionProtection") {
                        o.model["DeletionProtection"] = json!(yes("DeletionProtection"));
                    }
                }
                _ => {
                    if o.model["DeletionProtection"] == true {
                        return fail(
                            400,
                            "InvalidParameterCombination",
                            "Cannot delete protected DB Instance, please disable deletion protection and try again.",
                        );
                    }
                    let last = get("FinalDBSnapshotIdentifier");
                    if last.is_empty() != yes("SkipFinalSnapshot") {
                        return fail(
                            400,
                            "InvalidParameterCombination",
                            "FinalDBSnapshotIdentifier is required unless SkipFinalSnapshot is specified.",
                        );
                    }
                    // DeleteDBInstance: "If you delete a read replica or an RDS Custom instance, you must enable
                    // this setting." The same holds for members of a cluster.
                    let copy = !o.model["SourceDBInstanceIdentifier"].is_null()
                        || !o.model["DBClusterIdentifier"].is_null();
                    if copy && !last.is_empty() {
                        return fail(
                            400,
                            "InvalidParameterCombination",
                            "FinalDBSnapshotIdentifier can not be specified when deleting a replica instance",
                        );
                    }
                    let mut saved = 0;
                    if !last.is_empty() {
                        let t = if o.model["CopyTagsToSnapshot"] == true {
                            o.model["Tags"].clone()
                        } else {
                            json!([])
                        };
                        let key = make_snapshot(w, at, &last, &id, t, now)?;
                        saved = w.objects.get(&key).and_then(|o| o.model["_ready_at"].as_u64()).unwrap_or(0);
                    }
                    let took = types::duration(w, DATABASE, "delete");
                    let keep =
                        c.form.contains_key("DeleteAutomatedBackups") && !yes("DeleteAutomatedBackups");
                    let o = w.real_mut(at, DATABASE, &id).ok_or_else(|| no_db(&id))?;
                    // DeleteDBInstance: "The DB instance status is `deleting` while the DB snapshot is being created."
                    o.model["_gone_at"] = json!(saved.max(now) + took);
                    o.model["DeleteAutomatedBackups"] = json!(!keep);
                }
            }
            let x = w.real(at, DATABASE, &id).map(|o| instance(w, o, now));
            answer(x.into_iter().collect())
        }
        "DeleteDBSnapshot" => {
            let name = get("DBSnapshotIdentifier").to_lowercase();
            let Some(o) =
                w.of(at, SNAPSHOT).find(|o| o.model["DBSnapshotIdentifier"] == name.as_str()).cloned()
            else {
                return fail(404, "DBSnapshotNotFound", format!("DBSnapshot {name} not found."));
            };
            if status(w, &o, now) != "available" {
                return fail(
                    400,
                    "InvalidDBSnapshotState",
                    "The state of the snapshot doesn't allow deletion.",
                );
            }
            let x = snapshot_xml(w, &o, now);
            w.drop_object(at, SNAPSHOT, &o.id, now);
            w.rows.remove(&o.id);
            answer(vec![x])
        }
        "DescribeDBInstanceAutomatedBackups" => {
            let all = w.backups.iter().filter(|b| b.region == at).map(|b| {
                Xml::new("DBInstanceAutomatedBackup").with([
                    Xml::leaf("DBInstanceIdentifier", &b.database),
                    Xml::leaf("DbiResourceId", &b.resource),
                    Xml::leaf("DBInstanceAutomatedBackupsArn", &b.arn),
                    Xml::leaf("Status", if b.retained { "retained" } else { "active" }),
                    tags("TagList", &b.tags),
                ])
            });
            answer(vec![Xml::new("DBInstanceAutomatedBackups").with(all)])
        }
        "DeleteDBInstanceAutomatedBackup" => {
            let (r, a) = (get("DbiResourceId"), get("DBInstanceAutomatedBackupsArn"));
            let Some(i) = w.backups.iter().position(|b| b.resource == r || b.arn == a) else {
                return fail(404, "DBInstanceAutomatedBackupNotFound", "Not found");
            };
            if !w.backups[i].retained {
                return fail(
                    400,
                    "InvalidDBInstanceAutomatedBackupState",
                    "The backup belongs to an active instance",
                );
            }
            w.backups.remove(i);
            answer(vec![])
        }
        "ListTagsForResource" => {
            let key = named(w, &get("ResourceName"));
            let t = key.and_then(|k| w.objects.get(&k)).map(|o| o.model["Tags"].clone()).unwrap_or_default();
            answer(vec![tags("TagList", &t)])
        }
        "AddTagsToResource" => {
            let Some(key) = named(w, &get("ResourceName")) else { return Err(no_db(&get("ResourceName"))) };
            if let Some(o) = w.objects.get_mut(&key) {
                let mut all: Vec<Json> = o.model["Tags"].as_array().cloned().unwrap_or_default();
                for t in given_tags().as_array().into_iter().flatten() {
                    all.retain(|x| x["Key"] != t["Key"]);
                    all.push(t.clone());
                }
                o.model["Tags"] = Json::Array(all);
            }
            answer(vec![])
        }
        a => fail(400, "InvalidAction", format!("the simulation has no rds:{a}")),
    }
}
fn make_snapshot(
    w: &mut World,
    at: &str,
    name: &str,
    db: &str,
    tags: Json,
    now: u64,
) -> Result<(String, String, String), Fail> {
    let arn = format!("arn:aws:rds:{at}:{}:snapshot:{}", w.set.account, name.to_lowercase());
    if w.real(at, SNAPSHOT, &arn).is_some() {
        return fail(
            400,
            "DBSnapshotAlreadyExists",
            format!(
                "Cannot create the snapshot because a snapshot with the identifier {name} already exists."
            ),
        );
    }
    let m = json!({"DBSnapshotIdentifier": name, "DBInstanceIdentifier": db, "Tags": tags});
    w.create(at, SNAPSHOT, m, now)?;
    let key = (at.to_owned(), SNAPSHOT.to_owned(), arn);
    if let Some(o) = w.objects.get_mut(&key) {
        o.before = None;
    }
    Ok(key)
}

/// `lambda:InvokeFunction` of the helper of the final test: `{"op": "write", "value": …}` or
/// `{"op": "read"}` against the database in its environment. The code of the function is not run.
pub(crate) fn invoke(w: &mut World, c: &Call) -> Result<Answer, Fail> {
    iam::allow(w, c, "lambda:InvokeFunction", "AccessDeniedException")?;
    let parts: Vec<&str> = c.request.path.trim_matches('/').split('/').collect();
    let ["2015-03-31", "functions", name, "invocations"] = parts[..] else {
        return fail(404, "UnknownOperationException", "");
    };
    let Some(f) = w.real(&c.region, "AWS::Lambda::Function", name) else {
        return fail(404, "ResourceNotFoundException", format!("Function not found: {name}"));
    };
    let host = f.model["Environment"]["Variables"]["DB_HOST"].as_str().unwrap_or_default();
    let db = host.split('.').next().unwrap_or_default().to_owned();
    let found = w.real(&c.region, DATABASE, &db);
    let up = found.is_some_and(|o| status(w, o, c.now) == "available");
    let good = found.is_some_and(|o| password(o).as_deref() == c.json["password"].as_str());
    let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
    let body = if !up {
        headers.push(("x-amz-function-error".into(), "Unhandled".into()));
        json!({"errorMessage": format!("could not connect to {host}")})
    } else if !good {
        headers.push(("x-amz-function-error".into(), "Unhandled".into()));
        json!({"errorMessage": "password authentication failed"})
    } else if c.json["op"] == "write" {
        w.rows.insert(db, c.json["value"].clone());
        json!({"ok": true})
    } else {
        json!({"value": w.rows.get(&db)})
    };
    Ok(Answer::Raw(Response { status: 200, headers, body: body.to_string().into_bytes() }))
}

fn password(o: &Object) -> Option<String> {
    match o.model["MasterUserSecret"]["SecretArn"].as_str() {
        Some(arn) => Some(format!("pw-{}", &kermanich_aws_wire::sign::sha256(arn.as_bytes())[..16])),
        None => o.model["MasterUserPassword"].as_str().map(str::to_owned),
    }
}
/// `secretsmanager:GetSecretValue` for the passwords that RDS manages.
pub(crate) fn secret(w: &mut World, c: &Call) -> Result<Answer, Fail> {
    iam::allow(w, c, "secretsmanager:GetSecretValue", "AccessDeniedException")?;
    let want = c.json["SecretId"].as_str().unwrap_or_default();
    let found =
        w.objects.values().find(|o| !want.is_empty() && o.model["MasterUserSecret"]["SecretArn"] == want);
    let Some(o) = found else {
        return fail(400, "ResourceNotFoundException", "Secrets Manager can't find the specified secret.");
    };
    let text = json!({"username": o.model["MasterUsername"], "password": password(o)}).to_string();
    Ok(Answer::Json("1.1", json!({"ARN": want, "SecretString": text})))
}

/// Databases and keys whose time has come.
pub(crate) fn due(w: &mut World, now: u64) {
    let mut all = vec![];
    // Region by region and only these kinds, because this runs at every call and there can be 100,000
    // other things.
    let mut region = w.objects.keys().next().map(|k| k.0.clone());
    while let Some(r) = region {
        for kind in [DATABASE, types::KEY] {
            let due = w.of(&r, kind).filter(|o| o.model["_gone_at"].as_u64().is_some_and(|t| t <= now));
            all.extend(due.map(|o| (r.clone(), kind.to_owned(), o.id.clone())));
        }
        let next = (r + "\0", String::new(), String::new());
        region = w.objects.range(next..).next().map(|(k, _)| k.0.clone());
    }
    for (r, k, id) in all {
        w.drop_object(&r, &k, &id, now);
    }
}
