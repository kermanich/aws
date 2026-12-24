//! Calls that read or change one object.
use crate::{
    Aws,
    client::{denied, refused, throttled},
    decide::{self, definition, handle, here, identifier, name_property, owner},
    depth,
};
use kermanich_aws_wire::CallError;
use kermanich_model::{Compare, Type, Value};
use kermanich_proto::{
    Fault,
    cloud::InCloud,
    engine::{Found, Outcome, Perform, Reading, Subject},
};
use serde_json::{Value as Json, json};
use std::time::Duration;

/// How long one `perform` follows the progress before it gives the turn back.
const FOLLOW: Duration = Duration::from_secs(40);

/// After this time a list shows everything that was made.
const SHOWN_MS: u64 = 300_000;

/// What helps against a refusal. The policy of the writer lets it touch marked machines only, so a machine without the
/// mark looks like a missing right.
fn advice(text: &str) -> &'static str {
    let disk = ["ec2:AttachVolume", "ec2:DetachVolume"].iter().any(|a| text.contains(a));
    if disk && text.contains(":instance/") {
        return "look at the tags of this machine in EC2. The role may touch only machines with the tag \
                `kermanich:installation` and the name of this installation, and none with the tag `kermanich:start`. \
                Machines of a NodeGroup are right by themselves. If the tags are right, the role lacks this right: \
                `kermanich doctor aws` prints a policy";
    }
    "give the role this right. `kermanich doctor aws` prints a policy with all that are missing"
}
pub fn fault(e: &CallError) -> Fault {
    if denied(e) {
        let text = e.to_string();
        let fix = advice(&text);
        return Fault::new("AccessDenied", text).fix(fix);
    }
    Fault::new(if throttled(e) { "Throttled" } else { "CallFailed" }, e.to_string())
}
fn cannot_tell(why: impl ToString) -> Reading {
    Reading::CannotTell { why: why.to_string() }
}

impl Aws {
    /// Properties of one object. `None`: AWS says that it does not exist.
    pub async fn get(&self, c: &InCloud, kind: &str, id: &str) -> Result<Option<Value>, CallError> {
        let body = json!({"TypeName": kind, "Identifier": id});
        match self.client.control(c, "GetResource", body).await {
            Ok(j) => {
                let text = j["ResourceDescription"]["Properties"].as_str().unwrap_or_default();
                let p: Json = serde_json::from_str(text)
                    .map_err(|e| CallError::NoAnswer(format!("the properties are no JSON: {e}")))?;
                // Nothing at all is an answer that we do not believe.
                if p.as_object().is_none_or(serde_json::Map::is_empty) {
                    return Err(CallError::NoAnswer("AWS sent an object without properties".into()));
                }
                Ok(Some(Value::from_json(&p)))
            }
            // Only this one code. An unknown type or an unknown error also comes with status 404.
            Err(e) if e.code() == "ResourceNotFoundException" => Ok(None),
            Err(e) => Err(e),
        }
    }
    pub async fn reading(&self, s: &Subject) -> Reading {
        let Some(c) = &s.cloud else { return cannot_tell("the target names no account") };
        let Some(h) = &s.handle else { return Reading::NotFound };
        if !here(c, h) {
            return cannot_tell(format!("it is in {h}, and this request is about {}", c.place));
        }
        match self.patient(|| self.get(c, &s.object.kind, identifier(h))).await {
            Ok(Some(mut values)) => {
                let retiring = s.object.state == kermanich_model::State::Retiring;
                if let (true, decide::INSTANCE, Value::Map(m)) =
                    (retiring, s.object.kind.as_str(), &mut values)
                {
                    // Missing when it cannot be read: then the gate asks for a signature.
                    if let Ok(Some(n)) = self.extra_disks(c, identifier(h)).await {
                        m.insert(decide::ATTACHED_DISKS.into(), Value::from(n as i64));
                    }
                }
                let leaves = retiring && s.machine.is_some() && s.object.kind == "AWS::EC2::VolumeAttachment";
                if let (true, Value::Map(m), Some((_, i))) = (leaves, &mut values, h.rsplit_once('|')) {
                    match self.machine_state(c, i).await {
                        Ok(x) => m.insert(decide::MACHINE_STATE.into(), Value::text(x)),
                        Err(e) => return cannot_tell(fault(&e).text),
                    };
                }
                Reading::Found { handle: h.clone(), values }
            }
            Ok(None) if s.object.kind == depth::KEY => self.waiting_key(c, h).await,
            Ok(None) => Reading::NotFound,
            Err(e) => cannot_tell(fault(&e).text),
        }
    }
    /// `running`, `stopped` and so on. Empty: AWS does not know it, which says nothing about whether it runs.
    async fn machine_state(&self, c: &InCloud, id: &str) -> Result<String, CallError> {
        let ask = [("InstanceId.1", id)];
        let r = self.patient(|| self.client.query(c, "ec2", "DescribeInstances", &ask)).await;
        match r {
            Ok(x) => {
                let mut all = x.find("instancesSet").into_iter().flat_map(|s| s.all("item"));
                let one = all.find(|i| i.text("instanceId") == id);
                Ok(one.and_then(|i| i.get("instanceState")).map(|s| s.text("name")).unwrap_or_default())
            }
            Err(e) if e.code() == "InvalidInstanceID.NotFound" => Ok(String::new()),
            Err(e) => Err(e),
        }
    }
    /// Disks attached to an instance besides the one it starts from. `None`: AWS does not know it.
    async fn extra_disks(&self, c: &InCloud, id: &str) -> Result<Option<usize>, CallError> {
        let ask = [("InstanceId.1", id)];
        let r = self.patient(|| self.client.query(c, "ec2", "DescribeInstances", &ask)).await;
        match r {
            Ok(x) => {
                let mut all = x.find("instancesSet").into_iter().flat_map(|s| s.all("item"));
                let Some(one) = all.find(|i| i.text("instanceId") == id) else { return Ok(None) };
                let root = one.text("rootDeviceName");
                let disks = one.get("blockDeviceMapping").into_iter().flat_map(|m| m.all("item"));
                Ok(Some(disks.filter(|d| d.text("deviceName") != root).count()))
            }
            Err(e) if e.code() == "InvalidInstanceID.NotFound" => Ok(None),
            Err(e) => Err(e),
        }
    }
    /// The last look before a machine of a group goes without a signature: does it still hold no disk?
    async fn holds_disks(&self, p: &Perform, c: &InCloud, id: &str) -> Option<Outcome> {
        if p.subject.object.kind != decide::INSTANCE || !p.subject.machine.as_ref().is_some_and(|m| m.free) {
            return None;
        }
        let f = |text: String| {
            let f = Fault::new("NeedsSignature", text)
                .fix("sign the delete of the machine, or detach the disk first");
            Some(Outcome::Refused { fault: f, permanent: false })
        };
        match self.extra_disks(c, id).await {
            Ok(Some(0)) => None,
            Ok(Some(n)) => {
                f(format!("{n} disks are attached to {id}, so it is not deleted without a signature"))
            }
            Ok(None) => f(format!("AWS does not show {id}, so its disks cannot be counted")),
            Err(e) => Some(self.failed_read(&e)),
        }
    }
    /// The last look before a disk leaves its machine: is the proof still good? `None`: it is.
    async fn may_still_write(&self, p: &Perform, c: &InCloud, id: &str) -> Option<Outcome> {
        let m =
            p.subject.machine.as_ref().filter(|_| p.subject.object.kind == "AWS::EC2::VolumeAttachment")?;
        if m.released {
            return None;
        }
        let instance = id.split_once('|').map_or("", |x| x.1);
        match self.machine_state(c, instance).await {
            Ok(s) if s == "stopped" || s == "terminated" => None,
            Ok(s) => {
                let s = if s.is_empty() { "unknown to AWS" } else { &s };
                let f = Fault::new("MayStillWrite", format!("the machine {} ({instance}) is {s}", m.name));
                Some(Outcome::Refused { fault: f, permanent: false })
            }
            Err(e) => Some(self.failed_read(&e)),
        }
    }
    /// Stops a machine that may still write, and waits until AWS says that it is stopped.
    async fn stop_machine(&self, p: &Perform, c: &InCloud, id: &str) -> Outcome {
        let instance = id.split_once('|').map_or("", |x| x.1);
        if p.subject.machine.as_ref().is_none_or(|m| m.instance != instance || instance.is_empty()) {
            let text = format!("nobody has told kermanich that the machine {instance} belongs to it");
            return Outcome::Refused { fault: Fault::new("NotOurMachine", text), permanent: true };
        }
        if let Some(why) = self.client.locked_for(&p.subject.object.kind) {
            return not_sent(&CallError::NotSent(why));
        }
        let going =
            |s: &str| Outcome::Working { why: format!("the machine {instance} is {s}"), after_seconds: 10 };
        match self.machine_state(c, instance).await {
            Ok(s) if s == "stopped" || s == "terminated" => {
                Outcome::Done { handle: p.call.target.clone(), reading: None }
            }
            Ok(s) if s == "running" || s == "pending" => {
                // Without `Force`: it gets the time to write what it still holds.
                match self.client.query(c, "ec2", "StopInstances", &[("InstanceId.1", instance)]).await {
                    Ok(_) => going("stopping"),
                    Err(e) if e.code() == "IncorrectInstanceState" => going("changing its state"),
                    Err(e) => self.failed_own(&e),
                }
            }
            Ok(s) if s.is_empty() => {
                let f = Fault::new("NoSuchMachine", format!("AWS does not know the machine {instance}"));
                Outcome::Refused { fault: f, permanent: false }
            }
            Ok(s) => going(&s),
            Err(e) => self.failed_read(&e),
        }
    }
    /// Cloud Control hides a key that waits for its deletion, although it can still be brought back.
    async fn waiting_key(&self, c: &InCloud, h: &str) -> Reading {
        match self.client.kms(c, "DescribeKey", json!({"KeyId": identifier(h)})).await {
            Ok(j) if j["KeyMetadata"]["KeyState"] == "PendingDeletion" => {
                let j = json!({"KeyState": "PendingDeletion", "Arn": j["KeyMetadata"]["Arn"], "KeyId": identifier(h)});
                Reading::Found { handle: h.to_owned(), values: Value::from_json(&j) }
            }
            // Cloud Control lags behind.
            Ok(_) => cannot_tell("KMS knows this key, and Cloud Control does not"),
            Err(e) if e.code() == "NotFoundException" => Reading::NotFound,
            Err(e) => cannot_tell(fault(&e).text),
        }
    }

    pub async fn act(&self, p: &Perform) -> Outcome {
        let Some(c) = &p.subject.cloud else {
            return Outcome::Refused {
                fault: Fault::new("NoAccount", "the target names no account"),
                permanent: false,
            };
        };
        if !c.manage {
            return Outcome::Refused {
                fault: Fault::new("ObserveOnly", "this target is only observed"),
                permanent: false,
            };
        }
        if let Some(h) = p.call.target.as_ref().filter(|h| !here(c, h)) {
            let f = Fault::new("OtherAccount", format!("{h} is not in {}", c.place));
            return Outcome::Refused { fault: f, permanent: true };
        }
        let r = &p.call.request;
        let target = p.call.target.as_deref().map(identifier).unwrap_or_default();
        if r.get("desired").is_some() {
            self.create(p, c).await
        } else if let Some(patch) = r.get("patch") {
            let Ok(patch) = patch.to_json() else { return unclear("the patch cannot be written as JSON") };
            let body = json!({"TypeName": p.subject.object.kind, "Identifier": target, "PatchDocument": patch.to_string()});
            self.write(p, c, "UpdateResource", body).await
        } else if r.get("delete").is_some() && p.subject.object.kind == depth::DATABASE {
            self.delete_database(p, c, target).await
        } else if r.get("delete").is_some() {
            if let Some(no) = self.may_still_write(p, c, target).await {
                return no;
            }
            if let Some(no) = self.holds_disks(p, c, target).await {
                return no;
            }
            let body = json!({"TypeName": p.subject.object.kind, "Identifier": target});
            self.write(p, c, "DeleteResource", body).await
        } else {
            self.operate(p, c, target).await
        }
    }

    /// The request as it is sent: with a name of our own if nobody wrote one.
    fn desired(p: &Perform) -> Result<(Json, Option<String>), Fault> {
        let (d, cloud) = definition(&p.subject.object.kind)?;
        let bad = |e: &dyn std::fmt::Display| Fault::new("CannotSend", e.to_string());
        let mut j = p.call.request.get("desired").unwrap_or(&Value::Null).to_json().map_err(|e| bad(&e))?;
        if let Some(k) = p.call.request.get("name").and_then(Value::as_text) {
            let f = d.spec.at(k).ok_or_else(|| bad(&"the name has no field"))?;
            let max = match f.shape() {
                Type::Text { max } => *max,
                _ => 63,
            };
            let fifo = p.call.request.get("desired.FifoQueue").and_then(Value::as_bool) == Some(true);
            let name =
                fitting(&p.fresh_name, d.name_max.min(max), f.compare, if fifo { ".fifo" } else { "" });
            j[k] = json!(name);
        }
        let name = name_property(d, cloud).and_then(|k| j[k].as_str().map(str::to_owned));
        Ok((j, name))
    }
    async fn create(&self, p: &Perform, c: &InCloud) -> Outcome {
        let kind = p.subject.object.kind.as_str();
        let (desired, name) = match Self::desired(p) {
            Ok(x) => x,
            Err(fault) => return Outcome::Refused { fault, permanent: true },
        };
        // One at a time, so that two creates cannot both see the last free place.
        let _turn = if depth::COUNTED.contains(&kind) { Some(self.places.lock().await) } else { None };
        if _turn.is_some() && !self.known.lock().unwrap().contains(&p.token) {
            match self.ids(c, kind).await {
                Err(e) => return not_sent(&e),
                Ok(all) => {
                    let mine = name.as_ref().is_some_and(|n| all.iter().any(|i| i.eq_ignore_ascii_case(n)));
                    let sent = {
                        let mut r = self.recent.lock().unwrap();
                        let now = (self.client.clock)();
                        r.retain(|x| now < x.2 + SHOWN_MS);
                        r.iter().filter(|(k, n, _)| k == kind && !all.contains(n)).count()
                    };
                    if !mine && all.len() + sent >= self.most {
                        let text = format!(
                            "{} of at most {} {kind} exist in this account, and each costs money",
                            all.len() + sent,
                            self.most
                        );
                        let f = Fault::new("CostLimit", text)
                            .fix("remove one, or raise KERMANICH_AWS_MOST for the engine");
                        return Outcome::Refused { fault: f, permanent: false };
                    }
                }
            }
        }
        let body = json!({"TypeName": kind, "DesiredState": desired.to_string()});
        let out = self.write(p, c, "CreateResource", body).await;
        if _turn.is_some() && !matches!(out, Outcome::Refused { .. } | Outcome::Throttled { .. }) {
            self.known.lock().unwrap().insert(p.token.clone());
            if let Some(n) = name {
                let mut r = self.recent.lock().unwrap();
                r.retain(|x| x.1 != n);
                r.push((kind.into(), n, (self.client.clock)()));
            }
        }
        out
    }

    /// Sends one write through Cloud Control and follows it. The same token always means the same
    /// request, so a second try finds the first one.
    async fn write(&self, p: &Perform, c: &InCloud, action: &str, body: Json) -> Outcome {
        if let Some(why) = self.client.locked_for(&p.subject.object.kind) {
            return self.failed_call(&CallError::NotSent(why), action);
        }
        let start = tokio::time::Instant::now();
        let mut round = self.rounds.lock().unwrap().get(&p.token).copied().unwrap_or(0);
        let mut e = loop {
            let mut b = body.clone();
            // A token whose request has failed gives that failure back for 36 hours, so the next try
            // needs another one. They follow from the first in a fixed order: after a kill the same
            // ones are asked again, and a request that still runs is always found.
            b["ClientToken"] = json!(format!("{}-{round}", p.token));
            match self.client.control(c, action, b).await {
                Err(e) => return self.failed_call(&e, action),
                Ok(j) => {
                    let e = j["ProgressEvent"].clone();
                    if e["OperationStatus"] != "FAILED" {
                        break e;
                    }
                    if round >= 20 {
                        return self.ended(p, c, action, &e).await;
                    }
                    // An old failure. Did that try leave something behind?
                    if action == "CreateResource" && !clean(&e) {
                        match self.left_behind(p, &e).await {
                            Ok(None) => {}
                            Ok(Some(o)) => return o,
                            Err(f) => return unclear(f.text),
                        }
                    }
                    round += 1;
                    self.rounds.lock().unwrap().insert(p.token.clone(), round);
                }
            }
        };
        let mut pause = Duration::from_secs(1);
        loop {
            let status = e["OperationStatus"].as_str().unwrap_or_default().to_owned();
            match status.as_str() {
                "PENDING" | "IN_PROGRESS" | "CANCEL_IN_PROGRESS" => {}
                _ => return self.ended(p, c, action, &e).await,
            }
            if start.elapsed() + pause > FOLLOW {
                let what = e["StatusMessage"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("AWS is working on it")
                    .to_owned();
                return Outcome::Working { why: what, after_seconds: 10 };
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(Duration::from_secs(8));
            let token = e["RequestToken"].as_str().unwrap_or_default().to_owned();
            match self.client.control(c, "GetResourceRequestStatus", json!({"RequestToken": token})).await {
                Ok(j) => e = j["ProgressEvent"].clone(),
                Err(x) if x.code() == "RequestTokenNotFoundException" => {
                    return unclear("AWS no longer knows this request");
                }
                // The request goes on without us. Asking again finds it.
                Err(x) => {
                    return Outcome::Working {
                        why: format!("it was accepted, but its progress cannot be read: {x}"),
                        after_seconds: 10,
                    };
                }
            }
        }
    }
    /// The request itself was not accepted.
    fn failed_call(&self, e: &CallError, action: &str) -> Outcome {
        let refuse = |permanent| Outcome::Refused { fault: fault(e), permanent };
        match e.code() {
            _ if matches!(e, CallError::NotSent(_)) => not_sent(e),
            _ if throttled(e) => Outcome::Throttled { after_seconds: 5 },
            // Somebody works on the object, perhaps an earlier request of ours.
            "ConcurrentOperationException" | "ConcurrentModificationException" => Outcome::Working {
                why: "another operation on this object is running".into(),
                after_seconds: 10,
            },
            "ResourceNotFoundException" if action == "DeleteResource" => {
                Outcome::Done { handle: None, reading: Some(Reading::NotFound) }
            }
            "NotUpdatableException" => Outcome::NeedsReplacement { why: e.to_string() },
            "ValidationException"
            | "InvalidRequestException"
            | "UnsupportedActionException"
            | "TypeNotFoundException" => refuse(true),
            _ if denied(e) && refused(e) => refuse(false),
            _ => unclear(e),
        }
    }
    /// The request has ended, well or badly.
    async fn ended(&self, p: &Perform, c: &InCloud, action: &str, e: &Json) -> Outcome {
        let id = e["Identifier"].as_str().filter(|i| !i.is_empty());
        let (code, text) =
            (e["ErrorCode"].as_str().unwrap_or_default(), e["StatusMessage"].as_str().unwrap_or_default());
        let create = action == "CreateResource";
        if e["OperationStatus"] == "SUCCESS" {
            return match id {
                Some(id) if create => Outcome::Done { handle: Some(handle(c, id)), reading: None },
                None if create => unclear("AWS reports success and names no object"),
                _ => Outcome::Done { handle: None, reading: None },
            };
        }
        let refuse = |permanent| {
            let f = Fault::new(if code.is_empty() { "Failed" } else { code }, text);
            let f = if code == "AccessDenied" { f.fix(advice(text)) } else { f };
            Outcome::Refused { fault: f, permanent }
        };
        if action == "DeleteResource" && code == "NotFound" {
            return Outcome::Done { handle: None, reading: Some(Reading::NotFound) };
        }
        if create {
            // IAM needs a while until others can use a new role.
            let young =
                p.subject.used.values().any(|u| u.kind == depth::ROLE && p.subject.now < u.created + 300_000);
            if young && ["assume", "Assume", "trust"].iter().any(|w| text.contains(w)) {
                return Outcome::Working {
                    why: "AWS does not know the new role everywhere yet".into(),
                    after_seconds: 10,
                };
            }
            // The same for machines, whose template names the role: "Invalid IAM Instance Profile name".
            if text.contains("Invalid IAM Instance Profile") || text.contains("has no associated IAM Roles") {
                if p.subject.used.values().any(|u| p.subject.now < u.created + 300_000) {
                    return Outcome::Working {
                        why: "EC2 does not know the new role of the machines yet".into(),
                        after_seconds: 10,
                    };
                }
                // Somebody may have deleted it, and it is made again. So never for good.
                return refuse(false);
            }
            if code == "AlreadyExists" {
                return match self.mine(p).await {
                    Ok(Some(h)) => Outcome::Done { handle: Some(h), reading: None },
                    Ok(None) => {
                        let f = Fault::new("NameTaken", format!("{text} It does not carry our mark"))
                            .fix("choose another name, or adopt the existing one with `adopt:`");
                        Outcome::Refused { fault: f, permanent: true }
                    }
                    Err(f) => unclear(format!("{code}: {text}. Whose it is cannot be read: {}", f.text)),
                };
            }
            if !clean(e) {
                // The next try meets this failure again, and then looks for what it left.
                let why = format!("AWS reports {code}: {text}. Looking whether it exists in spite of that");
                return Outcome::Working { why, after_seconds: 20 };
            }
        }
        match code {
            "Throttling" => Outcome::Throttled { after_seconds: 10 },
            "NotUpdatable" => Outcome::NeedsReplacement { why: text.into() },
            "AccessDenied" | "InvalidCredentials" | "ServiceLimitExceeded" | "ResourceConflict" => {
                refuse(false)
            }
            // ModifyVolume: four changes in 24 hours, one after the other.
            _ if text.contains("ModificationRateExceeded") || text.contains("maximum modification rate") => {
                let why = "AWS allows four changes of one disk in 24 hours, and this one has had them";
                let f = Fault::new("ChangeLimit", why).fix(
                    "nothing to do: it is tried again until AWS allows it. The disk works as it is meanwhile",
                );
                Outcome::Refused { fault: f, permanent: false }
            }
            _ if text.contains("IncorrectModificationState") || text.contains("currently being modified") => {
                let why =
                    "AWS is still busy with the last change of this disk, and allows one at a time".into();
                Outcome::Working { why, after_seconds: 60 }
            }
            // The disk is still attached elsewhere, still being made, or still mounted.
            _ if text.contains("VolumeInUse")
                || text.contains("IncorrectState")
                || action == "DeleteResource" && code == "NotStabilized" =>
            {
                refuse(false)
            }
            // Somebody still uses it. That ends when they are gone.
            _ if text.contains("DependencyViolation") || text.contains("dependent object") => refuse(false),
            _ if text.contains("BucketNotEmpty") => {
                // The operation means the bucket that the object stands for now. After a replacement that
                // is the new one, with the data that was just moved there.
                let fix = match still(p) {
                    Some(_) => format!("kermanich run {} empty", p.subject.object.label()),
                    None => format!(
                        "the OLD bucket {} still holds objects. Look at them and delete them in AWS. `empty` would hit the new one",
                        p.call.target.as_deref().and_then(|t| t.rsplit('/').next()).unwrap_or("")
                    ),
                };
                let f = Fault::new("NotEmpty", text).fix(fix);
                Outcome::Refused { fault: f, permanent: false }
            }
            "InvalidRequest" | "AlreadyExists" => refuse(true),
            "NotFound" if create => refuse(false),
            // Includes every code that we do not know.
            _ => unclear(format!("{code}: {text}")),
        }
    }

    /// The object that a failed create has made after all. `None`: there is none, for sure.
    async fn left_behind(&self, p: &Perform, e: &Json) -> Result<Option<Outcome>, Fault> {
        let done = |h| Ok(Some(Outcome::Done { handle: Some(h), reading: None }));
        // Lists and tags lag behind. Only after that their silence says something.
        let sure = e["EventTime"].as_f64().unwrap_or(0.0) * 1000.0 + 75_000.0;
        if ((self.client.clock)() as f64) < sure {
            let why = "the last try failed, and it is not certain yet that it left nothing".into();
            return Ok(Some(Outcome::Working { why, after_seconds: 20 }));
        }
        if let Some(h) = self.mine(p).await? {
            return done(h);
        }
        Ok(None)
    }
    async fn mine(&self, p: &Perform) -> Result<Option<String>, Fault> {
        let (me, installation) = (&p.subject.object.id, p.subject.installation.as_str());
        let found = self.find(p).await?;
        let ours =
            |f: &Found| f.object.as_ref() == Some(me) && f.installation.as_deref() == Some(installation);
        Ok(found.into_iter().find(ours).map(|f| f.handle))
    }

    /// Everything with the mark of this object, or with its name.
    pub async fn find(&self, p: &Perform) -> Result<Vec<Found>, Fault> {
        let o = &p.subject.object;
        let c =
            p.subject.cloud.as_ref().ok_or_else(|| Fault::new("NoAccount", "the target names no account"))?;
        let (_, cloud) = definition(&o.kind)?;
        if p.call.request.get("desired").is_none() {
            // Snapshots carry their name, so nobody has to be found.
            return Ok(vec![]);
        }
        let (_, name) = Self::desired(p)?;
        if let Some(n) = &name {
            let n = if definition(&o.kind)?
                .0
                .spec
                .at(&cloud.identifier[0])
                .is_some_and(|f| f.compare == Compare::Lower)
            {
                n.to_lowercase()
            } else {
                n.clone()
            };
            let Some(v) = self.get(c, &o.kind, &n).await.map_err(|e| fault(&e))? else { return Ok(vec![]) };
            let f = self.found(c, cloud, &n, &v);
            // Without any mark it was there before us, unless this type cannot carry one.
            let foreign = f.object.is_none() && cloud.tags.on_create && !cloud.tags.property.is_empty();
            return Ok(if foreign { vec![] } else { vec![f] });
        }
        if cloud.tags.property.is_empty() || !cloud.tags.on_create {
            if cloud.we_name_it {
                // The identifier has several parts, and all of them were written.
                let parts: Vec<String> = cloud
                    .identifier
                    .iter()
                    .filter_map(|k| p.call.request.get("desired")?.get(k)?.as_text().map(str::to_lowercase))
                    .collect();
                let mut parent = serde_json::Map::new();
                for k in &cloud.list_needs {
                    let v =
                        p.call.request.get("desired").and_then(|d| d.get(k)).and_then(|v| v.to_json().ok());
                    parent.insert(k.clone(), v.unwrap_or_default());
                }
                let parent = if parent.is_empty() { Json::Null } else { Json::Object(parent) };
                let all = self.ids_in(c, &o.kind, parent).await.map_err(|e| fault(&e))?;
                let fits = |i: &&String| {
                    parts.iter().all(|p| i.to_lowercase().split('|').any(|x| x == p.trim_end_matches('.')))
                };
                return Ok(all
                    .iter()
                    .filter(fits)
                    .map(|i| Found {
                        handle: handle(c, i),
                        object: None,
                        installation: None,
                        summary: i.clone(),
                    })
                    .collect());
            }
            return Err(Fault::new(
                "CannotFind",
                format!(
                    "{} has neither a name nor tags, so nobody can tell whether the last try made one",
                    o.kind
                ),
            )
            .fix("look into the account, and adopt or remove what is there"));
        }
        let mut out = Vec::new();
        let passed = |id: &String| self.foreign.lock().unwrap().get(&p.token).is_some_and(|s| s.contains(id));
        for id in self.patient(|| self.ids(c, &o.kind)).await.map_err(|e| fault(&e))? {
            if passed(&id) {
                continue;
            }
            if let Some(v) = self.patient(|| self.get(c, &o.kind, &id)).await.map_err(|e| fault(&e))? {
                let f = self.found(c, cloud, &id, &v);
                if f.object.as_ref() == Some(&o.id)
                    && f.installation.as_deref() == Some(p.subject.installation.as_str())
                {
                    // The one that this object already had is not the new one.
                    let old = p.call.step == "replace-create" && p.subject.handle.as_ref() == Some(&f.handle);
                    if !old {
                        out.push(f);
                    }
                } else {
                    let mut all = self.foreign.lock().unwrap();
                    if all.len() > 64 && !all.contains_key(&p.token) {
                        all.clear(); // Only a longer search.
                    }
                    all.entry(p.token.clone()).or_default().insert(id);
                }
            }
        }
        Ok(out)
    }
    pub fn found(&self, c: &InCloud, cloud: &kermanich_model::cloud::Cloud, id: &str, v: &Value) -> Found {
        let (installation, object) = owner(cloud, v);
        Found {
            handle: handle(c, id),
            object: object.and_then(|o| kermanich_model::Id::parse(&o)),
            installation,
            summary: id.into(),
        }
    }
    /// Identifiers of everything of one kind.
    pub async fn ids(&self, c: &InCloud, kind: &str) -> Result<Vec<String>, CallError> {
        self.ids_in(c, kind, Json::Null).await
    }
    /// Some types can only be listed within a parent, such as the records of one zone.
    pub async fn ids_in(&self, c: &InCloud, kind: &str, parent: Json) -> Result<Vec<String>, CallError> {
        let mut out = Vec::new();
        let mut next = String::new();
        loop {
            let mut b = json!({"TypeName": kind, "MaxResults": 100});
            if !parent.is_null() {
                b["ResourceModel"] = json!(parent.to_string());
            }
            if !next.is_empty() {
                b["NextToken"] = json!(next);
            }
            let j = self.client.control(c, "ListResources", b).await?;
            let all = j["ResourceDescriptions"]
                .as_array()
                .ok_or_else(|| CallError::NoAnswer("the list is missing".into()))?;
            out.extend(all.iter().filter_map(|r| r["Identifier"].as_str().map(str::to_owned)));
            match j["NextToken"].as_str() {
                Some(t) if !t.is_empty() && t != next => next = t.into(),
                _ => return Ok(out),
            }
        }
    }

    // ---- what Cloud Control does not offer ----

    /// Through RDS itself, because Cloud Control would delete without a last snapshot.
    async fn delete_database(&self, p: &Perform, c: &InCloud, id: &str) -> Outcome {
        let last = p.call.request.get("snapshot").and_then(Value::as_text).unwrap_or_default();
        let copy = p.call.request.get("copy").and_then(Value::as_bool) == Some(true);
        if last.is_empty() != copy {
            return unclear("the request names no last snapshot");
        }
        match self.client.query(c, "rds", "DescribeDBInstances", &[("DBInstanceIdentifier", id)]).await {
            Err(e) if e.code() == "DBInstanceNotFound" => {
                return Outcome::Done { handle: None, reading: Some(Reading::NotFound) };
            }
            Err(e) => return self.failed_read(&e),
            Ok(x) if x.find("DBInstanceStatus").is_some_and(|s| s.value == "deleting") => {
                return Outcome::Done { handle: still(p), reading: None };
            }
            // What RDS says now counts, not what a file says: a replica can have been promoted, and then
            // this is the only place where its data is.
            Ok(x) => {
                let told = |k: &str| x.find(k).is_some_and(|v| !v.value.is_empty());
                let really = told("ReadReplicaSourceDBInstanceIdentifier") || told("DBClusterIdentifier");
                if copy && !really {
                    let f = Fault::new("NotACopy", "its file says that the data also lives elsewhere, and RDS says that it does not")
                        .fix("remove SourceDBInstanceIdentifier or DBClusterIdentifier from its file. Then it is deleted with a last snapshot");
                    return Outcome::Refused { fault: f, permanent: true };
                }
            }
        }
        let mut f = vec![("DBInstanceIdentifier", id)];
        if copy {
            f.push(("SkipFinalSnapshot", "true"));
        } else {
            f.extend([
                ("FinalDBSnapshotIdentifier", last),
                ("SkipFinalSnapshot", "false"),
                ("DeleteAutomatedBackups", "true"),
            ]);
        }
        match self.client.query(c, "rds", "DeleteDBInstance", &f).await {
            // It takes minutes. The object keeps its handle, and readings show when it is gone.
            Ok(_) => Outcome::Done { handle: still(p), reading: None },
            Err(e) if e.code() == "DBInstanceNotFound" => {
                Outcome::Done { handle: None, reading: Some(Reading::NotFound) }
            }
            Err(e) if e.code() == "InvalidDBInstanceState" => {
                Outcome::Working { why: e.to_string(), after_seconds: 15 }
            }
            Err(e) => self.failed_own(&e),
        }
    }
    fn failed_read(&self, e: &CallError) -> Outcome {
        if throttled(e) {
            Outcome::Throttled { after_seconds: 5 }
        } else {
            Outcome::Refused { fault: fault(e), permanent: false }
        }
    }
    fn failed_own(&self, e: &CallError) -> Outcome {
        match e {
            CallError::NotSent(_) => not_sent(e),
            _ if throttled(e) => Outcome::Throttled { after_seconds: 5 },
            CallError::Aws { status, .. } if (400..500).contains(status) => {
                Outcome::Refused { fault: fault(e), permanent: false }
            }
            _ => unclear(e),
        }
    }
    async fn operate(&self, p: &Perform, c: &InCloud, id: &str) -> Outcome {
        let op = p.call.request.get("operation").and_then(Value::as_text).unwrap_or_default();
        let done = Outcome::Done { handle: p.call.target.clone(), reading: None };
        if op == decide::STOP {
            return self.stop_machine(p, c, id).await;
        }
        let r = match (p.subject.object.kind.as_str(), op) {
            (depth::DATABASE, "snapshot") => {
                // The token makes the name, so a second try finds the first one.
                let name = format!("{id}-{}", &Value::text(&p.token).digest()[..8]);
                let mut f = vec![
                    ("DBInstanceIdentifier".to_owned(), id.to_owned()),
                    ("DBSnapshotIdentifier".into(), name),
                ];
                for (i, (k, v)) in crate::decide::marks(&p.subject).into_iter().enumerate() {
                    f.push((format!("Tags.Tag.{}.Key", i + 1), k));
                    f.push((format!("Tags.Tag.{}.Value", i + 1), v));
                }
                let f: Vec<(&str, &str)> = f.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
                match self.client.query(c, "rds", "CreateDBSnapshot", &f).await {
                    Err(e) if e.code() == "DBSnapshotAlreadyExists" => return done,
                    r => r.map(drop),
                }
            }
            (depth::DATABASE, "reboot" | "failover") => {
                let force = if op == "failover" { "true" } else { "false" };
                self.client
                    .query(
                        c,
                        "rds",
                        "RebootDBInstance",
                        &[("DBInstanceIdentifier", id), ("ForceFailover", force)],
                    )
                    .await
                    .map(drop)
            }
            (depth::KEY, "rotate") => {
                self.client.kms(c, "RotateKeyOnDemand", json!({"KeyId": id})).await.map(drop)
            }
            (depth::KEY, "schedule-deletion") => match self
                .client
                .kms(c, "ScheduleKeyDeletion", json!({"KeyId": id, "PendingWindowInDays": 30}))
                .await
            {
                Err(e) if e.code() == "KMSInvalidStateException" => return done,
                r => r.map(drop),
            },
            (depth::KEY, "cancel-deletion") => {
                match self.client.kms(c, "CancelKeyDeletion", json!({"KeyId": id})).await {
                    // After that AWS leaves the key switched off.
                    Ok(_) => self.client.kms(c, "EnableKey", json!({"KeyId": id})).await.map(drop),
                    Err(e) if e.code() == "KMSInvalidStateException" => {
                        self.client.kms(c, "EnableKey", json!({"KeyId": id})).await.map(drop)
                    }
                    Err(e) => Err(e),
                }
            }
            (depth::BUCKET, "empty") => match self.empty(c, id).await {
                Ok(true) => Ok(()),
                Ok(false) => {
                    return Outcome::Working { why: "more objects are left".into(), after_seconds: 1 };
                }
                Err(e) => Err(e),
            },
            (k, o) => {
                return Outcome::Refused {
                    fault: Fault::new("UnknownOperation", format!("{k} has no operation `{o}`")),
                    permanent: true,
                };
            }
        };
        match r {
            Ok(()) => done,
            Err(e) if e.code().starts_with("InvalidDB") => {
                Outcome::Working { why: e.to_string(), after_seconds: 15 }
            }
            Err(e) => self.failed_own(&e),
        }
    }
    /// Deletes up to 20,000 versions, delete markers and unfinished uploads. True: nothing is left.
    pub async fn empty(&self, c: &InCloud, bucket: &str) -> Result<bool, CallError> {
        use kermanich_aws_wire::xml::Xml;
        let path = format!("/{bucket}");
        for _ in 0..20 {
            let x = self
                .client
                .s3(
                    c,
                    "ListBucketVersions",
                    "GET",
                    &path,
                    &[("versions", ""), ("max-keys", "1000")],
                    String::new(),
                )
                .await?;
            let all: Vec<Xml> = x
                .children
                .iter()
                .filter(|v| v.name == "Version" || v.name == "DeleteMarker")
                .map(|v| {
                    Xml::new("Object")
                        .with([Xml::leaf("Key", v.text("Key")), Xml::leaf("VersionId", v.text("VersionId"))])
                })
                .collect();
            if all.is_empty() {
                let u = self
                    .client
                    .s3(c, "ListMultipartUploads", "GET", &path, &[("uploads", "")], String::new())
                    .await?;
                for u in u.all("Upload") {
                    let (k, i) = (u.text("Key"), u.text("UploadId"));
                    self.client
                        .s3(
                            c,
                            "AbortMultipartUpload",
                            "DELETE",
                            &format!("{path}/{k}"),
                            &[("uploadId", &i)],
                            String::new(),
                        )
                        .await?;
                }
                return Ok(true);
            }
            let body = Xml::new("Delete xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"")
                .with([Xml::leaf("Quiet", true)])
                .with(all)
                .write();
            let a = self.client.s3(c, "DeleteObjects", "POST", &path, &[("delete", "")], body).await?;
            if let Some(e) = a.get("Error") {
                return Err(CallError::Aws {
                    status: 400,
                    code: e.text("Code"),
                    text: format!("{}: {}", e.text("Key"), e.text("Message")),
                });
            }
        }
        Ok(false)
    }
}
/// A failed create that cannot have made anything: refused for a reason that comes first, and AWS
/// names no object.
fn clean(e: &Json) -> bool {
    let code = e["ErrorCode"].as_str().unwrap_or_default();
    let first = [
        "InvalidRequest",
        "AccessDenied",
        "InvalidCredentials",
        "ServiceLimitExceeded",
        "Throttling",
        "AlreadyExists",
        "NotFound",
    ];
    code == "AlreadyExists" || first.contains(&code) && e["Identifier"].as_str().is_none_or(str::is_empty)
}
fn unclear(why: impl ToString) -> Outcome {
    Outcome::Unclear { why: why.to_string() }
}
/// Nothing left this machine.
fn not_sent(e: &CallError) -> Outcome {
    match e {
        CallError::NoAnswer(_) => unclear(e),
        _ if throttled(e) => Outcome::Throttled { after_seconds: 5 },
        _ => Outcome::Refused { fault: fault(e), permanent: false },
    }
}

/// A name that the type allows: short enough, and with the random end complete.
pub fn fitting(fresh: &str, max: usize, rule: Compare, end: &str) -> String {
    let (head, tail) = fresh.rsplit_once('-').unwrap_or(("k", fresh));
    let room = max.saturating_sub(tail.len() + 1 + end.len());
    let mut head: String = head
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .take(room)
        .collect();
    while head.ends_with('-') {
        head.pop();
    }
    if !head.starts_with(|c: char| c.is_ascii_alphabetic()) {
        head = format!("k{head}").chars().take(room).collect();
    }
    let n = format!("{head}-{tail}{end}");
    if rule == Compare::Upper { n.to_uppercase() } else { n.to_lowercase() }
}

/// The handle that a slow delete leaves behind. Only if it was the object itself: when the old one of a
/// replacement goes, the object stands for the new one already.
fn still(p: &Perform) -> Option<String> {
    p.call.target.clone().filter(|t| Some(t) == p.subject.handle.as_ref())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_machine_without_the_mark_is_not_called_a_missing_right() {
        let on = |action: &str, what: &str| {
            let arn = format!("arn:aws:ec2:eu-central-1:123456789012:{what}");
            super::advice(&format!("User: x is not authorized to perform: {action} on resource: {arn}"))
        };
        assert!(on("ec2:AttachVolume", "instance/i-1").contains("kermanich:installation"));
        assert!(on("ec2:DetachVolume", "instance/i-1").contains("kermanich:installation"));
        for (action, what) in [("ec2:AttachVolume", "volume/vol-1"), ("ec2:RunInstances", "instance/*")] {
            assert!(on(action, what).starts_with("give the role this right"), "{action} {what}");
        }
    }
}
