//! The next step of an object, from what is wanted and what is there. Pure: no calls, no clock.
use crate::{
    compare::{Diff, MARK, Memory, diffs, digest, open, resolve, tags},
    depth,
};
use kermanich_model::{
    Compare, Definition, HoldsData, Loss, Object, OnChange, State, Type, Value, cloud::Cloud, value::Map,
};
use kermanich_proto::{
    Fault,
    cloud::{Drift, InCloud},
    engine::{Again, Call, Connection, Effect, Machine, Next, Reading, Step, Subject},
};

/// Every object is read at least once a day. The core moves this by up to 20% in both directions.
const RECHECK: u32 = 71_000;
/// Longest time until a reading shows a change. AWS names no limit; nothing we read about takes longer.
const LAG_MS: u64 = 60_000;
fn lag_ms<'a>(mut changed: impl Iterator<Item = &'a str>) -> u64 {
    // SetQueueAttributes: "up to 60 seconds for most of the attributes", and up to 15 minutes for this.
    if changed.any(|k| k == "MessageRetentionPeriod") { 900_000 } else { LAG_MS }
}

/// `123456789012/eu-north-1/vpc-1`
pub fn handle(c: &InCloud, identifier: &str) -> String {
    format!("{}/{}/{identifier}", c.place.account, c.place.region)
}
pub fn identifier(handle: &str) -> &str {
    handle.splitn(3, '/').nth(2).unwrap_or_default()
}
/// The handle belongs to the account and region of this request.
pub fn here(c: &InCloud, handle: &str) -> bool {
    handle.starts_with(&format!("{}/{}/", c.place.account, c.place.region))
}

pub fn definition(kind: &str) -> Result<(&'static Definition, &'static Cloud), Fault> {
    let d = kermanich_types::get(kind);
    d.and_then(|d| Some((d, d.cloud.as_deref()?))).ok_or_else(|| {
        Fault::new("UnknownType", format!("{kind} is in no installed type package"))
            .fix("install a newer package of types")
    })
}

/// Things that can be said without asking AWS.
pub fn check(o: &Object) -> Vec<Fault> {
    let (d, c) = match definition(&o.kind) {
        Ok(x) => x,
        Err(f) => return vec![f],
    };
    let mut out = Vec::new();
    if c.create.is_none() || c.read.is_none() || c.delete.is_none() {
        out.push(Fault::new(
            "CannotManage",
            format!("AWS offers no way to create, read and delete {} through Cloud Control", o.kind),
        ));
    }
    let Type::Object(fields) = d.spec.shape() else { return out };
    for (k, _) in fields.iter().filter(|(_, f)| !f.readable) {
        let secret = ["Password", "Secret", "AuthToken", "PrivateKey"].iter().any(|w| k.ends_with(w));
        if secret && o.spec.get(k).is_some_and(|v| v.as_text().is_some()) {
            let mut x = Fault::new(
                "SecretInFile",
                format!(
                    "{k} is a secret, and files are readable for everybody with access to the repository"
                ),
            );
            if o.kind == depth::DATABASE && k == "MasterUserPassword" {
                x = x.fix(
                    "write `ManageMasterUserPassword: true`. AWS then keeps the password in Secrets Manager",
                );
            }
            out.push(x);
        }
    }
    for (k, v) in o.spec.as_map().into_iter().flatten().filter(|(k, _)| **k == c.tags.property) {
        if let Some(t) = tags(v).keys().find(|t| t.starts_with(MARK) || t.starts_with("aws:")) {
            out.push(Fault::new(
                "ReservedTag",
                format!(
                    "{k}: `{t}` is set by {} and cannot be written",
                    if t.starts_with(MARK) { "kermanich" } else { "AWS" }
                ),
            ));
        }
    }
    out
}

/// The spec with the values of other objects in place of links.
pub fn wanted(s: &Subject) -> Result<Value, String> {
    resolve(&s.object.spec, &|from, field| {
        let o = s.used.get(from).ok_or_else(|| format!("waits for {from}, which does not exist"))?;
        let of = if field.is_empty() { "identifier" } else { field };
        let v = o.status.get(of).or_else(|| o.spec.get(of)).filter(|v| v.is_known() && **v != Value::Null);
        v.cloned().ok_or_else(|| format!("waits for {from}, which has no `{of}` yet"))
    })
}

/// Our marks, as tags.
pub fn marks(s: &Subject) -> Vec<(String, String)> {
    let target = s.cloud.as_ref().map(|c| c.target.clone()).unwrap_or_default();
    let m =
        [("installation", s.installation.clone()), ("object", s.object.id.to_string()), ("target", target)];
    m.into_iter().map(|(k, v)| (format!("{MARK}{k}"), v)).collect()
}
/// Tags of the user and ours, in the form of this type.
pub fn with_marks(c: &Cloud, spec: &Value, marks: &[(String, String)]) -> Option<Value> {
    if c.tags.property.is_empty() {
        return None;
    }
    let mut all = spec.get(&c.tags.property).map(tags).unwrap_or_default();
    all.extend(marks.iter().map(|(k, v)| (k.clone(), Value::text(v))));
    Some(if c.tags.as_map {
        Value::map(all)
    } else {
        Value::List(
            all.into_iter().map(|(k, v)| Value::map([("Key", Value::text(k)), ("Value", v)])).collect(),
        )
    })
}
/// Whose it is: installation and object in the tags of a reading.
pub fn owner(c: &Cloud, real: &Value) -> (Option<String>, Option<String>) {
    let t = real.get(&c.tags.property).map(tags).unwrap_or_default();
    let of = |k: &str| t.get(&format!("{MARK}{k}")).and_then(Value::as_text).map(str::to_owned);
    (of("installation"), of("object"))
}
/// The one property that names the object, if we may choose it.
pub fn name_property(d: &'static Definition, c: &'static Cloud) -> Option<&'static str> {
    let [one] = &c.identifier[..] else { return None };
    let f = d.spec.at(one)?;
    (c.we_name_it && matches!(f.shape(), Type::Text { .. })).then_some(one.as_str())
}

/// What other objects and people see.
fn status(d: &Definition, c: &Cloud, real: &Value, handle: &str, m: &Memory) -> Value {
    let mut out = Map::new();
    out.insert("identifier".into(), Value::text(identifier(handle)));
    for k in c.given.iter().chain(&c.identifier) {
        if let Some(v) = real.get(k).filter(|v| v.to_json().is_ok_and(|j| j.to_string().len() < 4096)) {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("rules".into(), Value::text(c.maturity.words()));
    if c.tags.property.is_empty() {
        out.insert("owner".into(), Value::text("known only to kermanich, because this type has no tags"));
    }
    let rewritten: Vec<Value> = m.pairs.keys().map(Value::text).collect();
    if !rewritten.is_empty() {
        out.insert("rewritten".into(), Value::List(rewritten));
    }
    if let Type::Object(f) = d.spec.shape() {
        let blind: Vec<Value> = f
            .iter()
            .filter(|(_, f)| !f.readable)
            .map(|(k, _)| k)
            .filter(|k| m.applied.contains_key(*k))
            .map(Value::text)
            .collect();
        if !blind.is_empty() {
            out.insert("cannotCheck".into(), Value::List(blind));
        }
    }
    Value::Map(out)
}

fn call(
    step: &str,
    effect: Effect,
    again: Again,
    target: Option<&str>,
    loss: Loss,
    seconds: u32,
    request: Value,
) -> Step {
    Step::Call(Call {
        step: step.into(),
        effect,
        again,
        target: target.map(str::to_owned),
        loss,
        longest_seconds: seconds,
        request,
    })
}
fn wait(seconds: u32, why: impl Into<String>) -> Step {
    Step::Wait { seconds, why: why.into() }
}

/// A property as it was asked for, whole.
struct Changed {
    name: String,
    /// `None`: no longer written.
    value: Option<Value>,
}

pub fn next(s: &Subject) -> Next {
    let mut m = Memory::of(&s.object.engine_state);
    let mut n = Next::new(Step::Settled { recheck_seconds: RECHECK });
    n.status = s.object.status.clone();
    let step = decide(s, &mut m, &mut n);
    n.step = step.unwrap_or_else(Step::Failed);
    n.engine_state = m.value();
    n
}
fn decide(s: &Subject, m: &mut Memory, n: &mut Next) -> Result<Step, Fault> {
    let (d, c) = definition(&s.object.kind)?;
    let Some(cloud) = &s.cloud else {
        return Err(Fault::new("NoAccount", "this target does not say which account it belongs to")
            .fix("add `aws: {account: \"…\", region: …}` to its target.yaml"));
    };
    let o = &s.object;
    let seconds = |h: &Option<kermanich_model::cloud::Handler>| {
        depth::times(&o.kind, h.as_ref().map_or(0, |h| h.minutes)).0
    };
    let found = match &s.reading {
        Some(Reading::CannotTell { why }) => {
            return Ok(wait(60, format!("cannot find out how it is: {why}")));
        }
        Some(Reading::Found { handle, values }) => Some((handle.as_str(), values)),
        _ => None,
    };
    if let Some((h, _)) = found.filter(|(h, _)| !here(cloud, h)) {
        return Err(Fault::new(
            "OtherAccount",
            format!("it is in {h}, but its target now names {}", cloud.place),
        )
        .fix("bring the account and region back. Objects never move between accounts"));
    }
    if let Some((_, real)) = found {
        let (installation, object) = owner(c, real);
        let others = installation.as_ref().is_some_and(|i| *i != s.installation)
            || object.as_ref().is_some_and(|x| *x != o.id.to_string());
        if others {
            let who = format!("{}/{}", installation.unwrap_or_default(), object.unwrap_or_default());
            if o.state == State::Retiring {
                return Ok(Step::Gone); // It was never ours, so we only forget it.
            }
            return Err(Fault::new(
                "OwnedByOthers",
                format!("it carries the mark of {who} and is never touched"),
            )
            .fix("remove it from this target, or remove the mark in the other installation first"));
        }
    }
    // What a machine group needs for the exception of the gate: our mark as AWS shows it, and the disks.
    if o.kind == INSTANCE && !matches!(n.status, Value::Map(_)) {
        n.status = Value::Map(Default::default());
    }
    if let (INSTANCE, Some((_, real)), Value::Map(st)) = (o.kind.as_str(), found, &mut n.status) {
        let mine = owner(c, real) == (Some(s.installation.clone()), Some(o.id.to_string()));
        st.insert("marked".into(), Value::Bool(mine));
        match real.get(ATTACHED_DISKS) {
            Some(x) => st.insert("attachedDisks".into(), x.clone()),
            None => st.remove("attachedDisks"),
        };
    }
    if let Some((h, real)) =
        found.filter(|(_, r)| o.kind.starts_with("AWS::KMS::") && r.get("KeyState").is_some())
    {
        n.connection = None;
        return match &s.operation {
            // This is what deleting a key means. The rest is done by AWS.
            None if o.state == State::Retiring => Ok(Step::Gone),
            Some(op) if op == "cancel-deletion" => operation(s, cloud, op, h, real),
            _ => Err(Fault::new("WaitsForDeletion", "AWS deletes this key when its waiting time is over")
                .fix("bring it back with the operation `cancel-deletion`, or remove it from the files")),
        };
    }
    if o.state == State::Retiring {
        return retire(s, d, cloud, found, m, seconds(&c.delete));
    }
    // First of all, so that things that need each other can be found while they wait.
    if let Some((handle, real)) = found {
        n.status = status(d, c, real, handle, m);
    }
    let want = match wanted(s) {
        Ok(w) => w,
        Err(why) => return Ok(wait(30, why)),
    };
    let Some((handle, real)) = found else {
        if !cloud.manage {
            return Err(Fault::new("ObserveOnly", "it does not exist, and this target only observes")
                .fix("write `manage: true` in its target.yaml, or remove the object"));
        }
        m.pairs.clear();
        m.open.clear();
        m.applied = applied(d, &want);
        return create(s, d, c, &want, "create", seconds(&c.create));
    };

    if let Some(op) = &s.operation {
        if let Some(old) = m.old.as_ref().filter(|old| op == "empty" && old.as_str() != handle) {
            return Err(Fault::new(
                "BeingReplaced",
                format!("it is {handle} now, and {old} has not gone yet"),
            )
            .fix("delete the objects of the old one in AWS. When it has gone, `empty` is clear again"));
        }
        return operation(s, cloud, op, handle, real);
    }
    // A busy object refuses everything, so there is no point in asking.
    if let Some(why) = busy(&o.kind, real) {
        n.connection = None;
        return Ok(wait(15, why));
    }

    // The new one exists. The old one goes as soon as nobody uses it any more.
    if let Some(new) = m.new.take()
        && m.old.as_deref() != Some(handle)
    {
        m.pairs.clear();
        m.open.clear();
        m.applied = new;
    }
    if let Some(old) = m.old.clone() {
        if old == handle || s.done.iter().any(|x| x.step == "remove-old") {
            m.old = None;
        } else {
            n.connection = Some(Connection::default());
            return Ok(remove_old(s, d, m, &old, seconds(&c.delete)));
        }
    }

    let all = diffs(d, &want, real, m);
    let now = applied(d, &want);
    // Ordered: somebody wrote something else than what was applied last.
    let ordered: Vec<Changed> = {
        let w = now
            .iter()
            .filter(|(k, v)| m.applied.get(*k) != Some(*v))
            .map(|(k, _)| Changed { name: k.clone(), value: want.get(k).cloned() });
        let gone = m
            .applied
            .keys()
            .filter(|k| !now.contains_key(*k))
            .map(|k| Changed { name: k.clone(), value: None });
        w.chain(gone).collect()
    };
    let is_ordered = |x: &Diff| ordered.iter().any(|c| c.name == x.top());
    let mine: Vec<&Diff> = all.iter().filter(|x| is_ordered(x)).collect();
    let others: Vec<&Diff> = all.iter().filter(|x| !is_ordered(x)).collect();

    if !cloud.manage {
        // At the first look nobody can say whether a rewritten value means the same. From then on a
        // change of it is seen.
        for x in all.iter().filter(|x| !x.certain) {
            remember(d, m, x);
        }
        n.drift = all.iter().filter(|x| x.certain).map(|x| drift(x, false)).collect();
        n.drift.extend(opened(d, &want, real, m));
        if m.open.is_empty() && m.applied.is_empty() {
            m.open = open(d, &want, real);
        }
        return Ok(Step::Settled { recheck_seconds: RECHECK });
    }
    if let Some(why) = mine.iter().find_map(|x| depth::never(&o.kind, x)) {
        return Err(Fault::new("Impossible", why).fix("take the change back"));
    }

    // 1. What can only be done with a new object.
    let rule = |p: &str| top_rule(d, p);
    let changed: Vec<&str> = ordered.iter().map(|c| c.name.as_str()).collect();
    let new: Vec<&str> =
        mine.iter().filter(|x| rule(&x.path) == OnChange::Replace).map(|x| x.top()).collect();
    if !new.is_empty() {
        let named = name_property(d, c).is_some_and(|k| want.get(k).is_some())
            && !changed.iter().any(|k| c.identifier.iter().any(|i| i == k));
        let several = c.we_name_it
            && c.identifier.len() > 1
            && !changed.iter().any(|k| c.identifier.iter().any(|i| i == k));
        if s.machine.is_some() {
            let why = "a disk of a Volume moves only after its old machine has let go of it";
            return Err(Fault::new("Impossible", why));
        }
        if named || several || depth::blocks(&o.kind, &want, &changed) {
            let first = guarded(s, handle, real);
            return Ok(first.unwrap_or_else(|| remove(s, d, "replace-remove", handle, seconds(&c.delete))));
        }
        m.guard = guard(real).map(str::to_owned);
        m.old = Some(handle.into());
        m.new = Some(now);
        return create(s, d, c, &want, "replace-create", seconds(&c.create));
    }

    // 2. What was ordered and can be changed in place. The whole property is sent, because a nested
    // value that is no longer written does not show up as a difference.
    let visible = |c: &&Changed| {
        c.value.is_none()
            || mine.iter().any(|x| x.top() == c.name)
            || d.spec.at(&c.name).is_some_and(|f| !f.readable)
            || m.applied.contains_key(&c.name)
    };
    let unmarked = owner(c, real) != (Some(s.installation.clone()), Some(o.id.to_string()));
    let mark = unmarked && c.tags.updatable && !c.tags.property.is_empty();
    let send: Vec<&Changed> = ordered.iter().filter(visible).collect();
    // 3. What somebody else changed, if the core agrees to put it right.
    let fixable: Vec<&&Diff> = others.iter().filter(|x| correctable(d, &o.kind, x)).collect();
    let fix = cloud.correct && !fixable.is_empty();
    let mut props: Vec<(String, Option<Value>)> =
        send.iter().map(|c| (c.name.clone(), c.value.clone())).collect();
    if fix {
        for x in &fixable {
            if !props.iter().any(|(k, _)| k == x.top()) {
                props.push((x.top().into(), want.get(x.top()).cloned()));
            }
        }
    }
    if mark && !props.iter().any(|(k, _)| *k == c.tags.property) {
        props.push((c.tags.property.clone(), None));
    }
    if !props.is_empty() {
        let patch = patch(s, c, &want, real, &props);
        let step = format!("change-{}", &Value::List(patch.clone()).digest()[..12]);
        let done = s.done.iter().rev().find(|x| x.step == step).map(|x| x.at);
        match done {
            // AWS agreed, and the reading may be older than that.
            Some(at)
                if (!mine.is_empty() || fix)
                    && s.now < at + lag_ms(props.iter().map(|(k, _)| k.as_str())) =>
            {
                return Ok(wait(5, "AWS has accepted the change, and readings do not show it yet"));
            }
            // Once is enough for what was ordered. Somebody can undo the rest at any time, and the core
            // counts how often it is put right. A lost mark that AWS does not keep is tried now and then.
            Some(at) if !(mine.is_empty() && (fix || mark && s.now > at + 3_600_000)) => {}
            _ => {
                // The whole value is sent, so a nested line that was taken out of the file takes effect
                // without any visible difference. A lifecycle rule without its prefix hits everything.
                let whole = send.iter().find_map(|c| {
                    let found = real.get(&c.name).cloned().unwrap_or_default();
                    let wanted = c.value.clone()?;
                    let x = Diff { path: c.name.clone(), wanted, found, certain: true };
                    let same = x.wanted == x.found || !m.applied.contains_key(&c.name);
                    (!same).then(|| depth::loses(&o.kind, &x)).filter(Loss::is_loss)
                });
                let sent = |x: &&&Diff| props.iter().any(|(k, _)| k == x.top());
                let loss = mine
                    .iter()
                    .filter(sent)
                    .chain(others.iter().filter(sent))
                    .map(|x| depth::loses(&o.kind, x))
                    .find(Loss::is_loss);
                // Giving up a rule that was written can lose as much as writing another one.
                let dropped =
                    props.iter().filter(|(k, v)| v.is_none() && *k != c.tags.property).find_map(|(k, _)| {
                        let x = Diff {
                            path: k.clone(),
                            wanted: Value::Null,
                            found: real.get(k).cloned().unwrap_or_default(),
                            certain: true,
                        };
                        Some(depth::loses(&o.kind, &x)).filter(Loss::is_loss)
                    });
                if c.update.is_none() {
                    return Err(Fault::new(
                        "CannotChange",
                        format!("AWS offers no way to change {} in place", o.kind),
                    ));
                }
                // From here on nobody knows which of the two values AWS has, until this has been seen to work.
                // If the file goes back to the old one meanwhile, that is a change as well.
                for c in &send {
                    m.applied.insert(c.name.clone(), String::new());
                }
                if send.iter().any(|c| c.name == "LaunchTemplateData") {
                    m.before = real.get(NEWEST).cloned();
                }
                let request = Value::map([("patch", Value::List(patch))]);
                let loss = loss.or(whole).or(dropped).unwrap_or(Loss::Nothing);
                n.drift = others.iter().map(|x| drift(x, correctable(d, &o.kind, x))).collect();
                return Ok(call(
                    &step,
                    Effect::Change,
                    Again::Token,
                    Some(handle),
                    loss,
                    seconds(&c.update),
                    request,
                ));
            }
        }
    }

    // EC2 shows a new version some seconds late, and machines are made with the number that stands in the status.
    // Not for ever: the same data can be no new version.
    let last = s.done.iter().map(|x| x.at).max().unwrap_or(0);
    if m.before.is_some() && m.before.as_ref() == real.get(NEWEST) && s.now < last + 120_000 {
        return Ok(wait(5, "AWS has accepted the change, and does not show the new version yet"));
    }
    m.before = None;

    // Everything that was ordered has happened. What still looks different is AWS's way to write it.
    for x in mine.iter().copied().chain(others.iter().copied().filter(|x| !x.certain)) {
        remember(d, m, x);
    }
    let others: Vec<&Diff> = others.into_iter().filter(|x| x.certain).collect();
    let late =
        s.done.iter().map(|x| x.at).max().is_some_and(|at| s.now < at + lag_ms(all.iter().map(|x| x.top())))
            && m.applied != now;
    m.applied = now;
    n.drift = others.iter().map(|x| drift(x, correctable(d, &o.kind, x))).collect();
    n.drift.extend(opened(d, &want, real, m));
    if m.open.is_empty() && !late {
        m.open = open(d, &want, real);
    }
    n.status = status(d, c, real, handle, m);
    Ok(Step::Settled { recheck_seconds: RECHECK })
}

fn remember(d: &Definition, m: &mut Memory, x: &Diff) {
    if let Some(f) = d.spec.at(&x.path) {
        m.pairs.insert(x.path.clone(), (digest(f.compare, &x.wanted), digest(f.compare, &x.found)));
    }
}
/// Of a launch template.
const NEWEST: &str = "LatestVersionNumber";
/// Digests of all properties that somebody wrote.
fn applied(d: &Definition, want: &Value) -> std::collections::BTreeMap<String, String> {
    let all = want.as_map().into_iter().flatten().filter(|(_, v)| **v != Value::Null);
    all.map(|(k, v)| (k.clone(), digest(d.spec.at(k).map_or(Compare::Exact, |f| f.compare), v))).collect()
}
/// The strictest rule on the way to a path.
pub fn top_rule(d: &Definition, path: &str) -> OnChange {
    let mut rule = d.spec.on_change.unwrap_or(OnChange::InPlace);
    let mut at = String::new();
    for p in path.split('.') {
        at = if at.is_empty() { p.into() } else { format!("{at}.{p}") };
        if let Some(r) = d.spec.at(&at).and_then(|f| f.on_change) {
            rule = r;
        }
    }
    rule
}
fn correctable(d: &Definition, kind: &str, x: &Diff) -> bool {
    x.certain && top_rule(d, &x.path) == OnChange::InPlace && !depth::loses(kind, x).is_loss()
}
fn drift(x: &Diff, correctable: bool) -> Drift {
    Drift {
        path: format!("spec.{}", x.path),
        wanted: x.wanted.clone(),
        found: x.found.clone(),
        since: 0,
        by: None,
        correctable,
    }
}
/// Changes of properties that nobody wrote. They are only reported.
fn opened(d: &Definition, want: &Value, real: &Value, m: &Memory) -> Vec<Drift> {
    if m.open.is_empty() {
        return vec![];
    }
    let now = open(d, want, real);
    let mut out = Vec::new();
    for k in m.open.keys().chain(now.keys().filter(|k| !m.open.contains_key(*k))) {
        if want.get(k).is_some() || now.get(k) == m.open.get(k) {
            continue;
        }
        let path = format!("spec.{k}");
        let found = real.get(k).cloned().unwrap_or(Value::Null);
        out.push(Drift {
            path,
            wanted: m.open.get(k).cloned().unwrap_or(Value::Null),
            found,
            since: 0,
            by: None,
            correctable: false,
        });
    }
    out
}

fn create(
    s: &Subject,
    d: &'static Definition,
    c: &'static Cloud,
    want: &Value,
    step: &str,
    seconds: u32,
) -> Result<Step, Fault> {
    if let Some(f) = check(&s.object).into_iter().next() {
        return Err(f);
    }
    if let Some(why) = &c.read_only {
        return Err(Fault::new(
            "ReadOnlyType",
            format!("we do not fully understand the schema of {}: {why}", s.object.kind),
        ));
    }
    let mut desired = want.as_map().cloned().unwrap_or_default();
    desired.retain(|_, v| *v != Value::Null);
    if let Some(t) = with_marks(c, want, &marks(s)).filter(|_| c.tags.on_create) {
        desired.insert(c.tags.property.clone(), t);
    }
    let mut r = vec![("desired", Value::Map(desired))];
    if let Some(k) = name_property(d, c).filter(|k| want.get(k).is_none_or(|v| *v == Value::Null)) {
        r.push(("name", Value::text(k)));
    }
    Ok(call(step, Effect::Create, Again::Token, None, Loss::Nothing, seconds, Value::map(r)))
}
/// `add` replaces a property that exists and needs none to exist, so the patch does the same thing
/// however often it is applied.
fn patch(
    s: &Subject,
    c: &Cloud,
    want: &Value,
    real: &Value,
    props: &[(String, Option<Value>)],
) -> Vec<Value> {
    let mut out = Vec::new();
    for (k, v) in props {
        let path = Value::text(format!("/{}", k.replace('~', "~0").replace('/', "~1")));
        let v = if *k == c.tags.property { with_marks(c, want, &marks(s)) } else { v.clone() };
        match v {
            Some(v) => out.push(Value::map([("op", Value::text("add")), ("path", path), ("value", v)])),
            // Removing what is not there is an error of the whole patch.
            None if real.get(k).is_some_and(|v| *v != Value::Null) => {
                out.push(Value::map([("op", Value::text("remove")), ("path", path)]))
            }
            None => {}
        }
    }
    out
}

fn busy(kind: &str, real: &Value) -> Option<String> {
    if kind != depth::DATABASE && kind != "AWS::RDS::DBCluster" {
        return None;
    }
    let state = real.get("DBInstanceStatus").or_else(|| real.get("Status")).and_then(Value::as_text)?;
    let fine = [
        "available",
        "storage-optimization",
        "stopped",
        "storage-full",
        "incompatible-parameters",
        "incompatible-restore",
        "failed",
    ];
    (!fine.contains(&state)).then(|| format!("the database is {state}"))
}

fn retire(
    s: &Subject,
    d: &Definition,
    cloud: &InCloud,
    found: Option<(&str, &Value)>,
    m: &mut Memory,
    seconds: u32,
) -> Result<Step, Fault> {
    let o = &s.object;
    if !cloud.manage {
        return Ok(Step::Gone); // Observed things are forgotten and never deleted.
    }
    let Some((handle, real)) = found else {
        return Ok(match m.old.clone().filter(|_| !s.done.iter().any(|x| x.step == "remove-old")) {
            Some(old) => remove_old(s, d, m, &old, seconds),
            None => Step::Gone,
        });
    };
    if real.get("DBInstanceStatus").and_then(Value::as_text) == Some("deleting") {
        return Ok(wait(30, "AWS is deleting it"));
    }
    if let Some(why) = busy(&o.kind, real) {
        return Ok(wait(15, why));
    }
    if let Some(step) = guarded(s, handle, real) {
        return Ok(step);
    }
    if s.done.iter().any(|x| x.step == "delete" && s.now < x.at + LAG_MS) {
        return Ok(wait(5, "AWS has accepted the delete"));
    }
    if let Some(machine) = s.machine.as_ref().filter(|_| o.kind == "AWS::EC2::VolumeAttachment") {
        return detach(s, machine, handle, real, seconds);
    }
    Ok(remove(s, d, "delete", handle, seconds))
}
/// A disk leaves a machine only when that machine cannot write to it any more. There are two proofs: its
/// agent says that it has let go, or AWS says that the machine is stopped. Silence, time and "not found"
/// prove nothing. Without a proof the next step is to stop the machine, and somebody has to sign that.
fn detach(s: &Subject, m: &Machine, handle: &str, real: &Value, seconds: u32) -> Result<Step, Fault> {
    let id = identifier(handle);
    let instance = id.split_once('|').map_or("", |x| x.1);
    if instance != m.instance {
        let text = format!("{id} names a machine that kermanich does not know as one of its own");
        return Err(Fault::new("NotOurMachine", text)
            .fix("detach the disk in AWS yourself, after its machine has unmounted it"));
    }
    let away = |proof: &str| {
        let r = Value::map([("delete", Value::text(id)), ("proof", Value::text(proof))]);
        call("delete", Effect::Delete, Again::Token, Some(handle), Loss::Nothing, seconds, r)
    };
    let state = real.get(MACHINE_STATE).and_then(Value::as_text).unwrap_or_default();
    Ok(match state {
        _ if m.released => away("released"),
        "stopped" | "terminated" => away("stopped"),
        "stopping" | "shutting-down" => wait(10, format!("the machine {} ({instance}) is {state}", m.name)),
        "running" | "pending" if s.done.iter().any(|x| x.step == STOP && s.now < x.at + LAG_MS) => {
            wait(5, "the machine was stopped, and readings do not show it yet")
        }
        "running" | "pending" => {
            let loss = Loss::Named(format!(
                "everything that still runs on the machine {} ({instance}), because it is stopped. It may still write to a disk that another machine needs, and it does not answer",
                m.name
            ));
            let r = Value::map([("operation", Value::text(STOP))]);
            call(STOP, Effect::Run, Again::Harmless, Some(handle), loss, 3600, r)
        }
        _ => wait(30, format!("cannot find out whether the machine {} ({instance}) still runs", m.name)),
    })
}
/// Added to the reading of an attachment that is to go.
pub const MACHINE_STATE: &str = "InstanceState";
/// Added to the reading of an instance that is to go: disks attached besides its own.
pub const ATTACHED_DISKS: &str = "AttachedDisks";
pub const INSTANCE: &str = "AWS::EC2::Instance";
/// The step that stops a machine which may still write.
pub const STOP: &str = "stop-machine";

/// What protects this one against being deleted, if that is switched on.
fn guard(real: &Value) -> Option<&'static str> {
    let on = |k: &&str| real.get(k).and_then(Value::as_bool) == Some(true);
    ["DeletionProtection", "DeletionProtectionEnabled"].into_iter().find(on)
}
/// The step before the delete, as long as the protection is on.
fn guarded(s: &Subject, handle: &str, real: &Value) -> Option<Step> {
    let k = guard(real)?;
    if s.done.iter().any(|x| x.step == "unprotect" && s.now < x.at + LAG_MS) {
        return Some(wait(5, "the protection was switched off, and readings do not show it yet"));
    }
    Some(unprotect("unprotect", handle, k))
}
fn unprotect(step: &str, handle: &str, k: &str) -> Step {
    let p = Value::map([
        ("op", Value::text("add")),
        ("path", Value::text(format!("/{k}"))),
        ("value", Value::Bool(false)),
    ]);
    let id = identifier(handle);
    let loss = Loss::Named(format!(
        "the protection of {id} against being deleted. The delete itself is asked for separately"
    ));
    let request = Value::map([("patch", Value::List(vec![p]))]);
    call(step, Effect::Change, Again::Token, Some(handle), loss, 900, request)
}
/// The old one of a replacement goes: first its protection, then itself.
fn remove_old(s: &Subject, d: &Definition, m: &mut Memory, old: &str, seconds: u32) -> Step {
    if s.done.iter().any(|x| x.step == "unprotect-old") {
        m.guard = None;
    }
    match &m.guard {
        Some(k) => unprotect("unprotect-old", old, k),
        None => remove(s, d, "remove-old", old, seconds),
    }
}
/// Deletes one real object.
fn remove(s: &Subject, d: &Definition, step: &str, handle: &str, seconds: u32) -> Step {
    let kind = s.object.kind.as_str();
    let id = identifier(handle);
    let mut request = vec![("delete", Value::text(id))];
    let loss = match kind {
        depth::DATABASE if let Some(what) = depth::copy_of(&s.object.spec) => {
            request.push(("copy", Value::Bool(true)));
            Loss::Named(format!("the database {id}: {what}. AWS makes no last snapshot of it"))
        }
        depth::DATABASE => {
            // The name follows from the object and the spec, so a second try names the same snapshot.
            let last = final_snapshot(id, &format!("{}{}", s.object.id, s.object.spec_version));
            let w = format!(
                "the database {id}. Its automatic backups go too. Its last state is kept as the snapshot {last}"
            );
            request.push(("snapshot", Value::text(last)));
            Loss::Named(w)
        }
        depth::KEY => Loss::Named(format!("everything that was encrypted with the key {id}, after 30 days")),
        _ if !d.holds_data => Loss::Nothing,
        _ => {
            let c = d.cloud.as_ref();
            let why = c.map_or("", |c| c.data_why.as_str());
            match c.map(|c| c.data) {
                Some(HoldsData::Yes) => Loss::Named(format!("{id}: {why}")),
                _ => Loss::Named(format!("possibly data in {id}: {why}")),
            }
        }
    };
    call(step, Effect::Delete, Again::Token, Some(handle), loss, seconds, Value::map(request))
}
pub fn final_snapshot(database: &str, salt: &str) -> String {
    let tail = Value::text(salt).digest();
    let mut head: String = database.chars().take(200).collect();
    while head.ends_with('-') {
        head.pop();
    }
    format!("{head}-final-{}", &tail[..8])
}

fn operation(s: &Subject, cloud: &InCloud, op: &str, handle: &str, real: &Value) -> Result<Step, Fault> {
    if !cloud.manage {
        return Err(Fault::new(
            "ObserveOnly",
            format!("`{op}` would change it, and this target only observes"),
        ));
    }
    let o = &s.object;
    if s.done.iter().any(|x| x.step == op && s.now < x.at + 5_000) {
        return Ok(wait(5, format!("`{op}` was done a moment ago")));
    }
    if let Some(why) = busy(&o.kind, real) {
        return Ok(wait(15, why));
    }
    let d = definition(&o.kind)?.0;
    let Some(known) = d.operations.get(op) else {
        return Err(Fault::new("UnknownOperation", format!("{} has no operation `{op}`", o.kind)));
    };
    let (effect, again) = match (o.kind.as_str(), op) {
        // Deleting what is already gone is nothing.
        (_, "empty") => (Effect::Delete, Again::Harmless),
        (_, "schedule-deletion" | "cancel-deletion") => (Effect::Change, Again::Harmless),
        (_, "snapshot") => (Effect::Run, Again::Name),
        // Nobody can see afterwards whether one reboot or rotation more has happened, and one more
        // does no harm that the person has not agreed to.
        _ => (Effect::Run, Again::Never),
    };
    Ok(call(
        op,
        effect,
        again,
        Some(handle),
        match &known.loss {
            // Whoever signs sees what is really meant, and not only the name in the files.
            Loss::Named(what) => Loss::Named(format!("{what}, in {handle}")),
            l => l.clone(),
        },
        3600,
        Value::map([("operation", Value::text(op))]),
    ))
}

/// Lines that only the engine can add to a plan.
pub fn plan(
    before: Option<&Subject>,
    after: Option<&Object>,
) -> Result<Vec<kermanich_model::PlanLine>, Fault> {
    use kermanich_model::{Action, Certainty, PlanLine};
    let Some(o) = after.or(before.map(|b| &b.object)) else { return Ok(vec![]) };
    let (d, c) = definition(&o.kind)?;
    let words = c.maturity.words();
    let line = |action| {
        let mut l = PlanLine::new(o.label(), action);
        l.why = words.into();
        l
    };
    let Some(b) = before else {
        let mut l = line(Action::Create);
        if c.tags.property.is_empty() {
            l.why += ". It has no tags, so only kermanich knows that it is ours";
        }
        return Ok(vec![l]);
    };
    let manage = b.cloud.as_ref().is_some_and(|c| c.manage);
    let Some(after) = after else {
        let mut l = line(Action::Delete);
        if !manage {
            l.why = "only observed: it is forgotten and stays in the account".into();
        }
        return Ok(vec![l]);
    };
    if !manage {
        let mut l = line(Action::None);
        l.why = "this target only observes, so nothing is changed in the account".into();
        return Ok(vec![l]);
    }
    let Some(Reading::Found { values: real, .. }) = &b.reading else {
        return Err(Fault::new(
            "CannotTell",
            "the real object could not be read, so the plan comes from the files alone",
        ));
    };
    let mut s = b.clone();
    s.object.spec = after.spec.clone();
    let want = match wanted(&s) {
        Ok(w) => w,
        Err(why) => {
            let mut l = line(Action::Change);
            l.certainty = Certainty::UnknownUntil(why);
            return Ok(vec![l]);
        }
    };
    let m = Memory::of(&b.object.engine_state);
    let all = diffs(d, &want, real, &m);
    let mut out = Vec::new();
    for x in &all {
        let rule = top_rule(d, &x.path);
        let mut l = line(match rule {
            OnChange::Replace => Action::Replace,
            _ => Action::Change,
        });
        l.path = format!("spec.{}", x.path);
        (l.before, l.after) = (x.found.clone(), x.wanted.clone());
        l.loss = depth::loses(&o.kind, x);
        if let Some(why) = depth::never(&o.kind, x) {
            return Err(Fault::new("Impossible", why));
        }
        match rule {
            OnChange::Replace => {
                let top = x.top();
                let named = name_property(d, c).is_some_and(|k| want.get(k).is_some() && k != top);
                l.why = if named || depth::blocks(&o.kind, &want, &[top]) {
                    format!("{words}. The name is fixed, so the old one goes first and there is a gap")
                } else {
                    format!("{words}. The new one is made first, then its users move, then the old one goes")
                };
                if let Some(k) = guard(real) {
                    l.why +=
                        &format!(". `{k}` is on, and somebody must agree to switch it off for the old one");
                }
                if d.holds_data {
                    l.loss = Loss::Named(format!("{}: {}", o.label(), c.data_why));
                }
            }
            OnChange::TryInPlace => {
                l.certainty = Certainty::Estimated;
                l.why =
                    format!("{words}. AWS may refuse this in place. Then it stops and nothing is changed");
            }
            _ if !x.certain => {
                l.certainty = Certainty::CannotCheck("AWS writes this value in its own way".into());
            }
            _ => {}
        }
        out.push(l);
    }
    let blind =
        kermanich_types::get(&o.kind).map(|d| d.changes(&b.object.spec, &after.spec)).unwrap_or_default();
    // Taken out of the file, so the real object shows no difference to what is still written.
    for x in blind.iter().filter(|x| x.readable) {
        let path = x.path.strip_prefix("spec.").unwrap_or(&x.path);
        let top = path.split('.').next().unwrap_or_default();
        if all.iter().any(|a| a.top() == top) || out.iter().any(|l| l.path == format!("spec.{top}")) {
            continue;
        }
        let value = |o: &Object| o.spec.get(top).cloned().unwrap_or_default();
        let diff = Diff {
            path: top.into(),
            wanted: value(after),
            found: real.get(top).cloned().unwrap_or_default(),
            certain: true,
        };
        if diff.wanted == diff.found {
            continue;
        }
        let mut l = line(Action::Change);
        l.path = format!("spec.{top}");
        (l.before, l.after) = (value(&b.object), diff.wanted.clone());
        l.loss = depth::loses(&o.kind, &diff);
        out.push(l);
    }
    for x in blind.iter().filter(|x| !x.readable) {
        let mut l = line(Action::Change);
        (l.path, l.after) = (x.path.clone(), x.after.clone());
        l.certainty = Certainty::CannotCheck("AWS never shows this value".into());
        out.push(l);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kermanich_model::{Id, Object, Origin, State};
    use kermanich_proto::engine::DoneStep;

    fn subject(done: &[(&str, u64)], now: u64) -> Subject {
        let object = Object {
            id: Id::from_parts(1, 1),
            kind: "AWS::EC2::VolumeAttachment".into(),
            definition: String::new(),
            namespace: Id::from_parts(1, 2),
            name: "data".into(),
            owner: None,
            origin: Origin::default(),
            spec: Value::Null,
            spec_version: 1,
            status: Value::Null,
            engine_state: Value::Null,
            state: State::Retiring,
            conditions: vec![],
            revision: 1,
            created: 0,
        };
        let done = done.iter().map(|(step, at)| DoneStep { step: (*step).into(), at: *at });
        Subject {
            object,
            installation: "i".into(),
            namespace_path: "/".into(),
            handle: None,
            reading: None,
            children: vec![],
            used: Default::default(),
            done: done.collect(),
            answers: Default::default(),
            operation: None,
            now,
            cloud: None,
            machine: None,
            copied_from: None,
        }
    }
    const HANDLE: &str = "123456789012/eu-central-1/vol-0a|i-0b";
    fn machine(instance: &str, released: bool) -> Machine {
        Machine { name: "m1".into(), instance: instance.into(), released, free: false }
    }
    fn state(s: &str) -> Value {
        Value::map([(MACHINE_STATE, Value::text(s))])
    }
    /// What the step is, and what it loses.
    fn what(r: Result<Step, Fault>) -> String {
        match r {
            Ok(Step::Call(c)) => format!("{} {:?}", c.step, c.loss != Loss::Nothing),
            Ok(Step::Wait { .. }) => "wait".into(),
            Ok(x) => format!("{x:?}"),
            Err(f) => f.code,
        }
    }

    /// Only the word of the agent, or a machine that AWS says is off, lets a disk go without a signature.
    #[test]
    fn a_disk_leaves_its_machine_only_with_proof() {
        let s = subject(&[], 1_000_000);
        for (released, aws, want) in [
            (true, "running", "delete false"),
            (true, "", "delete false"),
            (false, "stopped", "delete false"),
            (false, "terminated", "delete false"),
            (false, "stopping", "wait"),
            (false, "shutting-down", "wait"),
            // A person has to sign that it is stopped.
            (false, "running", "stop-machine true"),
            (false, "pending", "stop-machine true"),
            // Not found, or an answer that says nothing: no proof, and nothing to stop.
            (false, "", "wait"),
            (false, "rebooting", "wait"),
        ] {
            let got = what(detach(&s, &machine("i-0b", released), HANDLE, &state(aws), 60));
            assert_eq!(got, want, "{released} {aws}");
        }
        // A machine that kermanich was not told about is never stopped, and its disk not taken.
        for m in [machine("i-0c", true), machine("", false)] {
            assert_eq!(what(detach(&s, &m, HANDLE, &state("stopped"), 60)), "NotOurMachine", "{m:?}");
        }
        // Right after the stop, a reading that is behind is no reason to stop it again.
        let s = subject(&[(STOP, 990_000)], 1_000_000);
        assert_eq!(what(detach(&s, &machine("i-0b", false), HANDLE, &state("running"), 60)), "wait");
    }
}
