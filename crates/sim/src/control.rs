//! AWS Cloud Control API, version 2021-09-30. Model: `cloudcontrol/service/2021-09-30`, behaviour:
//! user guide, pages "resource-operations-*".
use crate::{
    Answer, Call, Fail, HOUR, SECOND, World, asks, ec2, elb, fail, iam, patch, schema, schemas, types,
};
use serde_json::{Value as Json, json};

#[derive(Clone, Debug)]
pub struct Progress {
    token: String,
    operation: &'static str,
    kind: String,
    region: String,
    id: Option<String>,
    started: u64,
    done: u64,
    /// `Err`: how it ends badly.
    result: Result<(), (String, String)>,
    /// New state of an update. It becomes true at the end.
    wanted: Option<Json>,
    finished: bool,
    cancelled: bool,
}
pub struct Token {
    parameters: String,
    request: String,
    until: u64,
}

fn time(ms: u64) -> f64 {
    ms as f64 / 1000.0
}
impl Progress {
    fn event(&self, now: u64) -> Json {
        let status = match (&self.result, self.finished) {
            _ if self.cancelled => "CANCEL_COMPLETE",
            (_, false) if now < self.started + 300 => "PENDING",
            (_, false) => "IN_PROGRESS",
            (Ok(()), true) => "SUCCESS",
            (Err(_), true) => "FAILED",
        };
        let mut e = json!({
            "TypeName": self.kind, "RequestToken": self.token, "Operation": self.operation,
            "OperationStatus": status, "EventTime": time(if self.finished { self.done } else { now }),
        });
        if let Some(id) = &self.id {
            e["Identifier"] = json!(id);
        }
        if let (Err((code, text)), true) = (&self.result, self.finished) {
            e["ErrorCode"] = json!(code);
            e["StatusMessage"] = json!(text);
        } else if !self.finished && self.done > now + 60 * SECOND {
            e["RetryAfter"] = json!(time(now + 5 * SECOND));
        }
        e
    }
}

/// Ends all requests whose time has come.
pub(crate) fn finish(w: &mut World, now: u64) {
    let mut due: Vec<(u64, String)> = w
        .requests
        .iter()
        .filter(|(_, p)| !p.finished && p.done <= now)
        .map(|(t, p)| (p.done, t.clone()))
        .collect();
    due.sort();
    for (at, token) in due {
        let Some(mut p) = w.requests.remove(&token) else { continue };
        if p.result.is_ok() {
            let id = p.id.clone().unwrap_or_default();
            if p.operation == "DELETE" && ec2::detaching(w, &p.region, &p.kind, &id, p.started, now) {
                p.done = now + 5 * SECOND;
                w.requests.insert(token, p);
                continue;
            }
            let end = match p.operation {
                "UPDATE" => w.change(&p.region, &p.kind, &id, p.wanted.take().unwrap_or(Json::Null), at),
                "DELETE" => w.delete(&p.region, &p.kind, &id, at),
                _ => Ok(()),
            };
            p.result = end.map_err(|f| (f.code, f.text));
        }
        types::settled(w, &p.region, &p.kind, p.id.as_deref().unwrap_or_default(), p.operation);
        p.finished = true;
        w.requests.insert(token, p);
    }
    w.requests.retain(|_, p| now < p.started + 7 * 24 * HOUR);
    w.tokens.retain(|_, t| t.until > now);
}

pub(crate) fn call(w: &mut World, c: &Call, action: &str) -> Result<Answer, Fail> {
    iam::allow(w, c, &format!("cloudformation:{action}"), "AccessDeniedException")?;
    let j = &c.json;
    let text = |k: &str| j[k].as_str().unwrap_or_default().to_owned();
    let ok = |j: Json| Ok(Answer::Json("1.0", j));
    if let "GetResourceRequestStatus" | "CancelResourceRequest" = action {
        let Some(p) = w.requests.get_mut(&text("RequestToken")) else {
            return fail(404, "RequestTokenNotFoundException", "Request token is not found");
        };
        if action == "CancelResourceRequest" && !p.finished {
            (p.cancelled, p.finished) = (true, true);
        }
        return ok(json!({"ProgressEvent": p.event(c.now)}));
    }
    if action == "ListResourceRequests" {
        let all: Vec<Json> = w.requests.values().map(|p| p.event(c.now)).collect();
        return ok(json!({"ResourceRequestStatusSummaries": all}));
    }
    let kind = text("TypeName");
    let Some(schema) = schemas().get(&kind) else {
        return fail(404, "TypeNotFoundException", format!("The type '{kind}' cannot be found."));
    };
    let handler = match action {
        "CreateResource" => "create",
        "GetResource" => "read",
        "UpdateResource" => "update",
        "DeleteResource" => "delete",
        "ListResources" => "list",
        a => return fail(400, "UnknownOperationException", a),
    };
    if !schema["handlers"][handler].is_object() {
        let text = format!("Resource type {kind} does not support {} action", handler.to_uppercase());
        return fail(405, "UnsupportedActionException", text);
    }
    let permissions = schema["handlers"][handler]["permissions"].as_array().cloned().unwrap_or_default();
    let place = types::place(&kind, &c.region);
    // The call is made in the name of the caller. Not every named right is always needed, but which
    // ones are is mostly not published; so one that is missing is enough to fail.
    let old = match handler {
        "create" | "list" => Json::Null,
        _ => w.real(&place, &kind, &text("Identifier")).map(|o| o.model.clone()).unwrap_or_default(),
    };
    let sent = |k: &str| serde_json::from_str::<Json>(&text(k)).unwrap_or_default();
    let new = match handler {
        "create" => sent("DesiredState"),
        "update" => patch::apply(&old, &sent("PatchDocument")).unwrap_or_default(),
        _ => Json::Null,
    };
    let work = asks::Work { kind: &kind, region: &c.region, handler, old: &old, new: &new };
    let all = permissions.iter().filter_map(Json::as_str).flat_map(|p| w.asks(p, &work));
    let denied = all.into_iter().find(|a| !iam::may_ask(w, &c.who, a)).map(|a| iam::refusal(&c.who, &a));
    match handler {
        "read" => {
            if let Some(d) = denied {
                return fail(400, "GeneralServiceException", format!("AccessDenied. {d}"));
            }
            let id = text("Identifier");
            match w.seen(&place, &kind, &id, c.now) {
                Some(m) => {
                    let m = types::readable(schema, &elb::read(m, c.now));
                    ok(
                        json!({"TypeName": kind, "ResourceDescription": {"Identifier": id, "Properties": m.to_string()}}),
                    )
                }
                None => fail(
                    404,
                    "ResourceNotFoundException",
                    format!("Resource of type '{kind}' with identifier '{id}' was not found."),
                ),
            }
        }
        "list" => {
            if let Some(d) = denied {
                return fail(400, "GeneralServiceException", format!("AccessDenied. {d}"));
            }
            let given: Json =
                j["ResourceModel"].as_str().and_then(|m| serde_json::from_str(m).ok()).unwrap_or(Json::Null);
            let h = &schema["handlers"]["list"]["handlerSchema"];
            let needs = [&h["required"], &h["oneOf"][0]["required"], &h["anyOf"][0]["required"]];
            let needs = needs.into_iter().find_map(Json::as_array).cloned().unwrap_or_default();
            for n in needs.iter().filter_map(Json::as_str) {
                if given[n].is_null() {
                    let text = format!(
                        "Missing or invalid ResourceModel property in {kind} list handler request input. Required property:  [{n}]"
                    );
                    return fail(400, "InvalidRequestException", text);
                }
            }
            let filter: Vec<(String, Json)> =
                given.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.clone())).collect();
            let all: Vec<(String, Json)> = w
                .listed(&place, &kind, c.now)
                .into_iter()
                .filter(|(_, m)| filter.iter().all(|(k, v)| m.get(k).is_none_or(|x| x == v)))
                .collect();
            let size = j["MaxResults"].as_u64().unwrap_or(100).clamp(1, 100) as usize;
            let from = text("NextToken").parse::<usize>().unwrap_or(0);
            let part: Vec<Json> = all
                .iter()
                .skip(from)
                .take(size)
                .map(|(id, m)| json!({"Identifier": id, "Properties": types::listed(schema, m).to_string()}))
                .collect();
            let mut out = json!({"TypeName": kind, "ResourceDescriptions": part});
            if from + size < all.len() {
                out["NextToken"] = json!((from + size).to_string());
            }
            ok(out)
        }
        _ => write(w, c, handler, schema, &kind, &place, denied),
    }
}

fn write(
    w: &mut World,
    c: &Call,
    handler: &str,
    schema: &Json,
    kind: &str,
    place: &str,
    denied: Option<String>,
) -> Result<Answer, Fail> {
    let j = &c.json;
    let text = |k: &str| j[k].as_str().unwrap_or_default().to_owned();
    let client = text("ClientToken");
    let mut plain = j.clone();
    plain.as_object_mut().map(|m| m.remove("ClientToken"));
    let parameters = format!("{handler} {plain}");
    if !client.is_empty()
        && let Some(t) = w.tokens.get(&(c.region.clone(), client.clone()))
    {
        if t.parameters != parameters {
            return fail(
                409,
                "ClientTokenConflictException",
                "The client token is already in use with other parameters",
            );
        }
        if let Some(p) = w.requests.get(&t.request) {
            return Ok(Answer::Json("1.0", json!({"ProgressEvent": p.event(c.now)})));
        }
    }
    let id = text("Identifier");
    let busy = w
        .requests
        .values()
        .any(|p| !p.finished && p.kind == kind && p.region == place && p.id.as_deref() == Some(&id));
    if handler != "create" && busy {
        return fail(
            409,
            "ConcurrentOperationException",
            format!("Another operation is in progress on {kind} {id}"),
        );
    }
    let mut p = Progress {
        token: types::uuid(&mut w.rng),
        operation: match handler {
            "create" => "CREATE",
            "update" => "UPDATE",
            _ => "DELETE",
        },
        kind: kind.into(),
        region: place.into(),
        id: (handler != "create").then(|| id.clone()),
        started: c.now,
        done: c.now + 300 + w.lag(700),
        result: Ok(()),
        wanted: None,
        finished: false,
        cancelled: false,
    };
    let long = types::duration(w, kind, handler);
    let model = |k: &str| serde_json::from_str::<Json>(&text(k)).map_err(|e| e.to_string());
    let bad = |e: String| Fail {
        status: 400,
        code: "ValidationException".into(),
        text: format!("Model validation failed ({e})"),
    };
    let given = schema::top(schema, "readOnlyProperties");
    let write_only = schema::top(schema, "writeOnlyProperties");
    match handler {
        _ if denied.is_some() => p.result = Err(("AccessDenied".into(), denied.unwrap_or_default())),
        "create" => {
            let m = model("DesiredState").map_err(bad)?;
            if let Some(k) = given.iter().find(|k| !m[k.as_str()].is_null() && !write_only.contains(k)) {
                return Err(bad(format!(
                    "Encountered unsupported property in desired state: {k} is read-only"
                )));
            }
            schema::check(schema, schema, &m, "").map_err(bad)?;
            match w.create(&c.region, kind, m, c.now) {
                Ok(id) => {
                    p.id = Some(id);
                    p.done += long;
                    if w.chance(w.set.partial) {
                        let text = "Exceeded attempts to wait. The resource may exist";
                        p.result = Err(("NotStabilized".into(), text.into()));
                    }
                }
                Err(f) => {
                    // The name is taken: Cloud Control says by whom only through the identifier.
                    p.result = Err((f.code, f.text));
                }
            }
        }
        "update" => match w.seen(place, kind, &id, c.now) {
            None => p.result = Err(("NotFound".into(), format!("{kind} {id} was not found"))),
            Some(now) => {
                let now = types::readable(schema, now);
                let patch = model("PatchDocument").map_err(bad)?;
                let new = patch::apply(&now, &patch);
                let new =
                    new.map_err(|e| Fail { status: 400, code: "InvalidRequestException".into(), text: e })?;
                let only: Vec<&String> =
                    given.iter().filter(|k| new[k.as_str()] != now[k.as_str()]).collect();
                let mut plain = new.clone();
                given.iter().for_each(|k| drop(plain.as_object_mut().map(|m| m.remove(k))));
                schema::check(schema, schema, &plain, "").map_err(bad)?;
                let mut fixed = schema::paths(schema, "createOnlyProperties");
                if kind == "AWS::KMS::Key" {
                    // Not marked in the schema, but its text: "the update request fails".
                    let more = ["KeySpec", "KeyUsage", "MultiRegion", "Origin"];
                    fixed.extend(more.map(|k| vec![k.to_owned()]));
                }
                let fixed = fixed.iter().find(|f| !types::same_fixed(schema, f, &now, &new));
                if let Some(k) = only.first() {
                    p.result = Err(("InvalidRequest".into(), format!("{k} is read-only")));
                } else if let Some(f) = fixed {
                    let text = format!(
                        "Invalid patch update: createOnlyProperties [/properties/{}] cannot be updated",
                        f.join("/")
                    );
                    return fail(400, "NotUpdatableException", text);
                } else {
                    p.done += long;
                    p.wanted = Some(new);
                }
            }
        },
        _ => {
            p.done += long;
            if w.real(place, kind, &id).is_none() {
                p.result = Err(("NotFound".into(), format!("{kind} {id} was not found")));
            } else if let Err(f) = types::may_delete(w, place, kind, &id, true) {
                p.result = Err((f.code, f.text));
            }
        }
    }
    if p.result.is_err() && p.id.is_none() {
        p.done = c.now + 300 + w.lag(2000);
    }
    if !client.is_empty() {
        let until = c.now + 36 * HOUR;
        w.tokens.insert((c.region.clone(), client), Token { parameters, request: p.token.clone(), until });
    }
    let event = p.event(c.now);
    w.requests.insert(p.token.clone(), p);
    Ok(Answer::Json("1.0", json!({"ProgressEvent": event})))
}
