//! KMS. Model: `kms/service/2014-11-01`. A key is never deleted at once: it waits 7 to 30 days, and
//! after a cancelled deletion it is disabled ("CancelKeyDeletion").
use crate::{Answer, Call, Fail, HOUR, World, fail, iam, types::KEY};
use serde_json::{Value as Json, json};

pub(crate) fn schedule(w: &mut World, region: &str, id: &str, days: u64, now: u64) -> Result<(), Fail> {
    if !(7..=30).contains(&days) {
        return fail(400, "ValidationException", "PendingWindowInDays must be between 7 and 30");
    }
    let Some(o) = w.real_mut(region, KEY, id) else { return fail(400, "NotFoundException", "no such key") };
    if !o.model["_gone_at"].is_null() {
        return fail(400, "KMSInvalidStateException", format!("{id} is pending deletion."));
    }
    o.model["_gone_at"] = json!(now + days * 24 * HOUR);
    o.model["Enabled"] = json!(false);
    Ok(())
}
pub(crate) fn call(w: &mut World, c: &Call, action: &str) -> Result<Answer, Fail> {
    iam::allow(w, c, &format!("kms:{action}"), "AccessDeniedException")?;
    let name = c.json["KeyId"].as_str().unwrap_or_default();
    let id = name.rsplit('/').next().unwrap_or_default().to_owned();
    let Some(o) = w.real(&c.region, KEY, &id).cloned() else {
        return fail(400, "NotFoundException", format!("Key '{name}' does not exist"));
    };
    let waits = !o.model["_gone_at"].is_null();
    let ok = |j: Json| Ok(Answer::Json("1.1", j));
    let state = if waits {
        "PendingDeletion"
    } else if o.model["Enabled"] == false {
        "Disabled"
    } else {
        "Enabled"
    };
    let time = |v: &Json| v.as_f64().unwrap_or(0.0) / 1000.0;
    match action {
        "DescribeKey" => {
            let mut k = json!({"KeyId": id, "Arn": o.model["Arn"], "KeyState": state, "Enabled": state == "Enabled", "AWSAccountId": w.set.account, "KeyManager": "CUSTOMER", "Description": o.model["Description"]});
            if waits {
                k["DeletionDate"] = json!(time(&o.model["_gone_at"]));
            }
            ok(json!({"KeyMetadata": k}))
        }
        "ScheduleKeyDeletion" => {
            let days = c.json["PendingWindowInDays"].as_u64().unwrap_or(30);
            schedule(w, &c.region, &id, days, c.now)?;
            let at = time(&json!(c.now + days * 24 * HOUR));
            ok(
                json!({"KeyId": o.model["Arn"], "DeletionDate": at, "KeyState": "PendingDeletion", "PendingWindowInDays": days}),
            )
        }
        "CancelKeyDeletion" => {
            if !waits {
                return fail(400, "KMSInvalidStateException", format!("{id} is not pending deletion."));
            }
            if let Some(m) = w.real_mut(&c.region, KEY, &id).and_then(|o| o.model.as_object_mut()) {
                m.remove("_gone_at");
            }
            ok(json!({"KeyId": o.model["Arn"]}))
        }
        "EnableKey" | "DisableKey" => {
            if waits {
                return fail(400, "KMSInvalidStateException", format!("{id} is pending deletion."));
            }
            if let Some(o) = w.real_mut(&c.region, KEY, &id) {
                o.model["Enabled"] = json!(action == "EnableKey");
            }
            ok(json!({}))
        }
        "RotateKeyOnDemand" => {
            if state != "Enabled" {
                return fail(400, "DisabledException", format!("{id} is disabled."));
            }
            let n = o.model["_rotations"].as_array().cloned().unwrap_or_default();
            if n.len() >= 10 {
                return fail(400, "LimitExceededException", "The limit of on-demand rotations is reached");
            }
            if let Some(o) = w.real_mut(&c.region, KEY, &id) {
                let mut n = n;
                n.push(json!(c.now));
                o.model["_rotations"] = Json::Array(n);
            }
            ok(json!({"KeyId": o.model["Arn"]}))
        }
        "ListKeyRotations" => {
            let all = o.model["_rotations"].as_array().cloned().unwrap_or_default();
            let all: Vec<Json> = all.iter().map(|t| json!({"KeyId": o.model["Arn"], "RotationDate": time(t), "RotationType": "ON_DEMAND"})).collect();
            ok(json!({"Rotations": all, "Truncated": false}))
        }
        a => fail(400, "UnknownOperationException", format!("the simulation has no kms:{a}")),
    }
}
