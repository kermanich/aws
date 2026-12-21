//! Questions about a whole account: what is there, what carries our mark, which rights are missing,
//! and one object as a spec. Nothing here changes anything.
use crate::{
    Aws,
    act::fault,
    client::{denied, throttled},
    compare::{MARK, tags},
    decide::{definition, handle, owner},
    depth,
};
use kermanich_aws_wire::CallError;
use kermanich_model::{Compare, Definition, Field, Type, Value, cloud::same, value::Map};
use kermanich_proto::{
    Fault,
    cloud::{AdoptRequest, AdoptResult, InCloud, Inventory, Look, MissingRight, Outside},
    engine::Found,
};
use serde_json::json;
use std::{collections::BTreeSet, time::Duration};

/// Rights that are needed for every type.
const READER: &[&str] = &[
    "cloudformation:GetResource",
    "cloudformation:ListResources",
    "cloudformation:GetResourceRequestStatus",
    "iam:SimulatePrincipalPolicy",
    "rds:DescribeDBInstances",
    "rds:DescribeDBSnapshots",
    "tag:GetResources",
];
const WRITER: &[&str] =
    &["cloudformation:CreateResource", "cloudformation:UpdateResource", "cloudformation:DeleteResource"];
/// Rights for what Cloud Control does not offer.
fn own_calls(kind: &str) -> &'static [&'static str] {
    match kind {
        depth::DATABASE => {
            &["rds:DeleteDBInstance", "rds:CreateDBSnapshot", "rds:AddTagsToResource", "rds:RebootDBInstance"]
        }
        depth::BUCKET => &[
            "s3:ListBucketVersions",
            "s3:DeleteObjectVersion",
            "s3:DeleteObject",
            "s3:ListBucketMultipartUploads",
            "s3:AbortMultipartUpload",
        ],
        // For a disk that follows its copy away from a machine that nobody reaches.
        depth::ATTACHMENT => &["ec2:DescribeInstances", "ec2:StopInstances"],
        depth::KEY => {
            &["kms:RotateKeyOnDemand", "kms:ScheduleKeyDeletion", "kms:CancelKeyDeletion", "kms:EnableKey"]
        }
        _ => &[],
    }
}
/// The end of a full name and an identifier mean the same thing.
pub fn same_thing(arn: &str, id: &str) -> bool {
    if arn == id {
        return true;
    }
    let tail = arn.splitn(6, ':').nth(5).unwrap_or(arn);
    let names =
        [tail, tail.split_once('/').map_or(tail, |x| x.1), tail.split_once(':').map_or(tail, |x| x.1)];
    // A queue is known by its address, which ends with account and name.
    names.contains(&id) || id.starts_with("https://") && id.rsplit('/').next() == Some(tail)
}

impl Aws {
    /// Patience with "slower": this is never an error for the user.
    pub async fn patient<T, F: Future<Output = Result<T, CallError>>>(
        &self,
        f: impl Fn() -> F,
    ) -> Result<T, CallError> {
        let mut pause = 1;
        loop {
            match f().await {
                Err(e) if throttled(&e) && pause <= 64 => {
                    tokio::time::sleep(Duration::from_secs(pause)).await
                }
                r => return r,
            }
            pause *= 2;
        }
    }

    pub async fn inventory(&self, l: &Look) -> Result<Inventory, Fault> {
        let mut out = Inventory { found: vec![], not_listed: vec![] };
        let all: Vec<String> = match &l.kinds[..] {
            [] => kermanich_types::package("aws")
                .map(|p| p.kinds().map(str::to_owned).collect())
                .unwrap_or_default(),
            k => k.to_vec(),
        };
        for kind in all {
            let (_, c) = definition(&kind)?;
            if c.list.is_none() || c.read.is_none() {
                out.not_listed.push((kind, Fault::new("NoList", "AWS offers no list of this type")));
            } else if let Some((parent, property)) = depth::parent(&kind) {
                let all = async {
                    let mut ids = Vec::new();
                    for p in self.patient(|| self.ids(&l.cloud, parent)).await? {
                        ids.extend(
                            self.patient(|| self.ids_in(&l.cloud, &kind, json!({property: p}))).await?,
                        );
                    }
                    Ok::<_, CallError>(ids)
                };
                match all.await {
                    Ok(ids) => out.found.extend(ids.into_iter().map(|id| Outside {
                        kind: kind.clone(),
                        handle: handle(&l.cloud, &id),
                        identifier: id,
                    })),
                    Err(e) => out.not_listed.push((kind, fault(&e))),
                }
            } else if !c.list_needs.is_empty() {
                let f = Fault::new(
                    "NeedsParent",
                    format!("AWS lists this type only for a given {}", c.list_needs.join(", ")),
                );
                out.not_listed.push((kind, f));
            } else {
                match self.patient(|| self.ids(&l.cloud, &kind)).await {
                    Ok(ids) => out.found.extend(ids.into_iter().map(|id| Outside {
                        kind: kind.clone(),
                        handle: handle(&l.cloud, &id),
                        identifier: id,
                    })),
                    Err(e @ CallError::NotSent(_)) => return Err(fault(&e)), // It will not be better for the next type.
                    Err(e) => out.not_listed.push((kind, fault(&e))),
                }
            }
        }
        Ok(out)
    }

    /// Everything with the mark of this installation. IAM roles are missing in AWS's list of tagged
    /// things, and so are keys that wait for their deletion.
    pub async fn marked(&self, l: &Look) -> Result<Vec<Found>, Fault> {
        let c = &l.cloud;
        let mut out = Vec::new();
        let mut regions = vec![c.clone()];
        if c.place.region != "us-east-1" {
            // Things without a region, such as hosted zones, are listed there.
            let mut g = c.clone();
            g.place.region = "us-east-1".into();
            regions.push(g);
        }
        for (i, r) in regions.iter().enumerate() {
            let mut next = String::new();
            loop {
                let filter = json!([{"Key": format!("{MARK}installation"), "Values": [l.installation]}]);
                let body = json!({"TagFilters": filter, "ResourcesPerPage": 100, "PaginationToken": next});
                let j = self.patient(|| self.client.tagged(r, body.clone())).await.map_err(|e| fault(&e))?;
                let all = j["ResourceTagMappingList"]
                    .as_array()
                    .ok_or_else(|| Fault::new("CallFailed", "the list is missing"))?;
                for x in all {
                    let arn = x["ResourceARN"].as_str().unwrap_or_default();
                    let global = arn.split(':').nth(3) == Some("") && !arn.starts_with("arn:aws:s3:");
                    if i == 1 && !global {
                        continue; // Another region of the same installation is another target.
                    }
                    let t = tags(&Value::from_json(&x["Tags"]));
                    let of =
                        |k: &str| t.get(&format!("{MARK}{k}")).and_then(Value::as_text).map(str::to_owned);
                    out.push(Found {
                        handle: handle(c, arn),
                        object: of("object").and_then(|o| kermanich_model::Id::parse(&o)),
                        installation: of("installation"),
                        summary: arn.into(),
                    });
                }
                match j["PaginationToken"].as_str() {
                    Some(t) if !t.is_empty() && t != next => next = t.into(),
                    _ => break,
                }
            }
        }
        let (_, role) = definition(depth::ROLE)?;
        for id in self.patient(|| self.ids(c, depth::ROLE)).await.map_err(|e| fault(&e))? {
            if let Some(v) = self.patient(|| self.get(c, depth::ROLE, &id)).await.map_err(|e| fault(&e))? {
                let f = self.found(c, role, &id, &v);
                if f.installation.as_deref() == Some(l.installation.as_str()) {
                    out.push(f);
                }
            }
        }
        Ok(out)
    }

    pub async fn adopt(&self, a: &AdoptRequest) -> Result<AdoptResult, Fault> {
        let (d, c) = definition(&a.what.kind)?;
        let id = &a.what.identifier;
        let real = self.patient(|| self.get(&a.cloud, &a.what.kind, id)).await;
        let real = real.map_err(|e| fault(&e))?.ok_or_else(|| {
            Fault::new("NotFound", format!("{id} is in the list, but AWS does not find it"))
        })?;
        let mut out = AdoptResult {
            spec: Value::Null,
            status: Value::Null,
            name: None,
            cannot_check: vec![],
            left_out: vec![],
            made_by_cloud: depth::made_by_aws(&a.what.kind, id, &real),
            owner: owner(c, &real).0,
        };
        // Every zone starts with these two, and neither can be deleted.
        let text = |k: &str| {
            real.get(k).and_then(Value::as_text).unwrap_or_default().trim_end_matches('.').to_owned()
        };
        if a.what.kind == "AWS::Route53::RecordSet" && ["NS", "SOA"].contains(&text("Type").as_str()) {
            let zone = text("HostedZoneId");
            let zone = self.patient(|| self.get(&a.cloud, "AWS::Route53::HostedZone", &zone)).await;
            let zone = zone.map_err(|e| fault(&e))?.unwrap_or_default();
            if zone.get("Name").and_then(Value::as_text).map(|n| n.trim_end_matches('.'))
                == Some(text("Name").as_str())
            {
                out.made_by_cloud = Some("a record that every zone has".into());
            }
        }
        let mut status = Map::from([("identifier".to_owned(), Value::text(id))]);
        let mut spec = Map::new();
        for (k, v) in real.as_map().into_iter().flatten().filter(|(_, v)| **v != Value::Null) {
            if c.given.contains(k) || c.identifier.contains(k) {
                status.insert(k.clone(), v.clone());
            }
            let Some(f) = d.spec.at(k).filter(|_| !c.given.contains(k)) else { continue };
            if *k == c.tags.property {
                let t = tags(v);
                out.name = t.get("Name").and_then(Value::as_text).map(str::to_owned);
                if let Some(t) = user_tags(v, c.tags.as_map) {
                    spec.insert(k.clone(), t);
                }
                continue;
            }
            if let Some(v) = clean(f, v, k, &mut out.left_out) {
                spec.insert(k.clone(), v);
            }
        }
        for k in &c.identifier {
            if let (None, Some(n), [_]) = (&out.name, spec.get(k).and_then(Value::as_text), &c.identifier[..])
            {
                out.name = Some(n.into());
            }
        }
        if let Type::Object(fields) = d.spec.shape() {
            out.cannot_check =
                fields.iter().filter(|(_, f)| !f.readable && f.required).map(|(k, _)| k.clone()).collect();
        }
        out.spec = Value::Map(spec);
        out.status = Value::Map(status);
        // The proof that the file says the same as the account.
        let left = crate::compare::diffs(d, &out.spec, &real, &Default::default());
        if let Some(x) = left.first() {
            return Err(Fault::new(
                "NotEmpty",
                format!("{}: the file would say {:?} and AWS says {:?}", x.path, x.wanted, x.found),
            ));
        }
        out.cannot_check.extend(valid(d, &out.spec));
        Ok(out)
    }

    /// Asks AWS itself which rights a role has. Which role is meant follows from the credential.
    pub async fn rights(&self, l: &Look) -> Result<Vec<MissingRight>, Fault> {
        let c = &l.cloud;
        let me = self
            .patient(|| self.client.query(c, "sts", "GetCallerIdentity", &[]))
            .await
            .map_err(|e| fault(&e))?;
        let arn = me.find("Arn").map(|x| x.value.clone()).unwrap_or_default();
        let name = arn.split('/').nth(1).unwrap_or_default().to_owned();
        if !arn.contains(":assumed-role/") || name.is_empty() {
            return Err(Fault::new("NoRole", format!("{arn} is no role")));
        }
        let writer = c.manage;
        let mut want: BTreeSet<String> = READER.iter().map(|s| (*s).to_owned()).collect();
        if writer {
            want.extend(WRITER.iter().map(|s| (*s).to_owned()));
        }
        for kind in &l.kinds {
            let (_, t) = definition(kind)?;
            let all = if writer {
                vec![&t.create, &t.read, &t.update, &t.delete, &t.list]
            } else {
                vec![&t.read, &t.list]
            };
            want.extend(all.into_iter().flatten().flat_map(|h| h.permissions.iter().cloned()));
            if writer {
                want.extend(own_calls(kind).iter().map(|s| (*s).to_owned()));
            }
        }
        let role = format!("arn:aws:iam::{}:role/{name}", c.place.account);
        let mut out = Vec::new();
        let want: Vec<String> = want.into_iter().collect();
        for part in want.chunks(50) {
            let mut f = vec![("PolicySourceArn".to_owned(), role.clone())];
            f.extend(
                part.iter().enumerate().map(|(i, a)| (format!("ActionNames.member.{}", i + 1), a.clone())),
            );
            let f: Vec<(&str, &str)> = f.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
            let x = self.patient(|| self.client.query(c, "iam", "SimulatePrincipalPolicy", &f)).await;
            let x = match x {
                // Without the right to ask, this is the first one that is missing.
                Err(e) if denied(&e) => {
                    return Ok(vec![MissingRight {
                        role: if writer { "writer" } else { "reader" }.into(),
                        action: "iam:SimulatePrincipalPolicy".into(),
                    }]);
                }
                x => x.map_err(|e| fault(&e))?,
            };
            for r in x.list("EvaluationResults", "member") {
                if r.text("EvalDecision") != "allowed" {
                    out.push(MissingRight {
                        role: if writer { "writer" } else { "reader" }.into(),
                        action: r.text("EvalActionName"),
                    });
                }
            }
        }
        Ok(out)
    }
    /// Everything of one target, for callers outside this crate.
    pub async fn list_ids(&self, c: &InCloud, kind: &str) -> Result<Vec<String>, Fault> {
        self.patient(|| self.ids(c, kind)).await.map_err(|e| fault(&e))
    }
}

/// Tags that a person set, or `None` if there are none.
fn user_tags(v: &Value, as_map: bool) -> Option<Value> {
    let t: Vec<(String, Value)> =
        tags(v).into_iter().filter(|(k, _)| !k.starts_with(MARK) && !k.starts_with("aws:")).collect();
    if t.is_empty() {
        return None;
    }
    Some(if as_map {
        Value::map(t)
    } else {
        Value::List(t.into_iter().map(|(k, v)| Value::map([("Key", Value::text(k)), ("Value", v)])).collect())
    })
}
/// The value as a person would write it: without what AWS takes anyway, and without what cannot be set.
fn clean(f: &Field, v: &Value, at: &str, left: &mut Vec<String>) -> Option<Value> {
    if f.usual
        .as_ref()
        .is_some_and(|u| same(f.compare, u, v) == Some(true) || same(Compare::Document, u, v) == Some(true))
    {
        left.push(at.into());
        return None;
    }
    Some(match (f.shape(), v) {
        (Type::Object(fields), Value::Map(m)) => Value::Map(
            m.iter()
                .filter(|(_, x)| **x != Value::Null)
                .filter_map(|(k, x)| Some((k.clone(), clean(fields.get(k)?, x, &format!("{at}.{k}"), left)?)))
                .collect(),
        ),
        (Type::Map(i), Value::Map(m)) => Value::Map(
            m.iter()
                .filter_map(|(k, x)| Some((k.clone(), clean(i, x, &format!("{at}.{k}"), left)?)))
                .collect(),
        ),
        (Type::List(_), Value::List(l)) if l.is_empty() => return None,
        (Type::List(i), Value::List(l)) => {
            // A default inside a list element stays visible, because the element is compared whole.
            Value::List(
                l.iter()
                    .filter_map(|x| clean(&Field { usual: None, ..(**i).clone() }, x, at, &mut vec![]))
                    .collect(),
            )
        }
        // Numbers and truth values sometimes come back as text.
        (Type::Text { .. }, Value::Int(n)) => Value::text(n.to_string()),
        (Type::Int { .. } | Type::Number, Value::Text(t)) => t.parse().map_or_else(|_| v.clone(), Value::Int),
        (Type::Bool, Value::Text(t)) if t == "true" || t == "false" => Value::Bool(t == "true"),
        _ => v.clone(),
    })
}
/// Required fields that AWS does not give back. The person has to add them, or leave the object alone.
fn valid(d: &Definition, spec: &Value) -> Vec<String> {
    d.check(spec).err().into_iter().flatten().map(|p| p.to_string()).collect()
}
