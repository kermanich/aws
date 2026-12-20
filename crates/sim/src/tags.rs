//! Resource Groups Tagging API, `GetResources`. Model: `resource-groups-tagging-api/service/2017-01-26`.
//! Its guide lists the types that it knows; IAM roles are not among them, and record sets have no tags.
use crate::{
    Answer, Call, Fail, World, fail, iam, schema, schemas,
    types::{KEY, RECORD, ROLE},
};
use serde_json::{Value as Json, json};

pub(crate) fn call(w: &mut World, c: &Call, action: &str) -> Result<Answer, Fail> {
    iam::allow(w, c, &format!("tag:{action}"), "AccessDeniedException")?;
    if action != "GetResources" {
        return fail(400, "UnknownOperationException", action);
    }
    let filters = c.json["TagFilters"].as_array().cloned().unwrap_or_default();
    let kinds = c.json["ResourceTypeFilters"].as_array().cloned().unwrap_or_default();
    let mut all = Vec::new();
    for o in w.objects.values() {
        let here = o.region == c.region || o.region == "global" && c.region == "us-east-1";
        if !here
            || o.listed_from > c.now
            || o.kind == ROLE
            || o.kind == RECORD
            || o.kind == KEY && !o.model["_gone_at"].is_null()
        {
            continue;
        }
        let Some(s) = schemas().get(&o.kind) else { continue };
        let tags = s["tagging"]["tagProperty"]
            .as_str()
            .unwrap_or("/properties/Tags")
            .trim_start_matches("/properties/");
        let tags: Vec<Json> = match &o.model[tags] {
            Json::Array(a) => a.clone(),
            Json::Object(m) => m.iter().map(|(k, v)| json!({"Key": k, "Value": v})).collect(),
            _ => continue,
        };
        let fits = filters.iter().all(|f| {
            let values = f["Values"].as_array().cloned().unwrap_or_default();
            tags.iter().any(|t| t["Key"] == f["Key"] && (values.is_empty() || values.contains(&t["Value"])))
        });
        let mut parts = o.kind.split("::").skip(1).map(str::to_lowercase);
        let (service, kind) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        let arn = schema::top(s, "readOnlyProperties").into_iter().find(|k| k.ends_with("Arn"));
        let arn = match arn.and_then(|k| o.model[k.as_str()].as_str().map(str::to_owned)) {
            Some(a) => a,
            None => {
                let kind = if kind == "securitygroup" { "security-group".into() } else { kind.clone() };
                match kind.as_str() {
                    "loggroup" => format!("arn:aws:logs:{}:{}:log-group:{}", c.region, w.set.account, o.id),
                    // Service authorization reference: zones have neither region nor account.
                    "hostedzone" => format!("arn:aws:route53:::hostedzone/{}", o.id),
                    _ => format!("arn:aws:{service}:{}:{}:{kind}/{}", c.region, w.set.account, o.id),
                }
            }
        };
        let known = kinds.is_empty()
            || kinds.iter().filter_map(Json::as_str).any(|k| arn.split(':').nth(2) == k.split(':').next());
        if fits && known {
            all.push(json!({"ResourceARN": arn, "Tags": tags}));
        }
    }
    let size = c.json["ResourcesPerPage"].as_u64().unwrap_or(50).clamp(1, 100) as usize;
    let from = c.json["PaginationToken"].as_str().and_then(|t| t.parse::<usize>().ok()).unwrap_or(0);
    let next = if from + size < all.len() { (from + size).to_string() } else { String::new() };
    let part: Vec<Json> = all.into_iter().skip(from).take(size).collect();
    Ok(Answer::Json("1.1", json!({"ResourceTagMappingList": part, "PaginationToken": next})))
}
