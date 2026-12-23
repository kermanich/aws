//! Who may do what: IAM policies of roles and users, STS, and the simulator of policies.
//! Models: `sts/service/2011-06-15`, `iam/service/2010-05-08`. How a
//! statement is read is in `policy.rs`.
pub(crate) use crate::policy::document;
use crate::{Answer, Call, Fail, HOUR, Key, Who, World, fail, policy, policy::Ask, types};
use kermanich_aws_wire::{sign, xml::Xml};
use serde_json::Value as Json;

const STS: &str = "https://sts.amazonaws.com/doc/2011-06-15/";
const IAM: &str = "https://iam.amazonaws.com/doc/2010-05-08/";

/// A policy that a role names: one of the account, or one of the two of AWS that we use, of which the first is a
/// rough copy.
fn managed(w: &World, arn: &str) -> Json {
    if let Some(o) = w.real("global", "AWS::IAM::ManagedPolicy", arn) {
        return o.model["PolicyDocument"].clone();
    }
    let verbs = ["*:Get*", "*:List*", "*:Describe*", "*:BatchGet*", "*:Lookup*", "tag:*"];
    match arn.strip_prefix("arn:aws:iam::aws:policy/") {
        Some("ReadOnlyAccess") => serde_json::json!({"Statement": [{"Effect": "Allow", "Action": verbs}]}),
        Some("AdministratorAccess") => serde_json::json!({"Statement": [{"Effect": "Allow", "Action": "*"}]}),
        _ => Json::Null,
    }
}
/// What the caller's own policies say, and the most that its boundary allows.
fn policies(w: &World, who: &Who) -> (Vec<Json>, Option<Json>) {
    match who {
        Who::User { policies, .. } => (policies.clone(), None),
        Who::Session { role, .. } => {
            let Some(o) = w.real("global", types::ROLE, role) else { return (vec![], None) };
            let own =
                o.model["Policies"].as_array().into_iter().flatten().map(|p| p["PolicyDocument"].clone());
            let named = o.model["ManagedPolicyArns"].as_array().into_iter().flatten();
            let all = own.chain(named.filter_map(Json::as_str).map(|a| managed(w, a))).collect();
            (all, o.model["PermissionsBoundary"].as_str().map(|a| managed(w, a)))
        }
    }
}
pub(crate) fn may_ask(w: &World, who: &Who, ask: &Ask) -> bool {
    let (own, boundary) = policies(w, who);
    policy::decide(&own, ask) && boundary.is_none_or(|b| policy::decide(&[b], ask))
}
/// Does the role trust this caller?
pub(crate) fn trusted(role: &Json, kind: &str, callers: &[String], ask: &Ask) -> bool {
    policy::trusts(&role["AssumeRolePolicyDocument"], kind, callers, ask)
}
/// How a trust policy can name the caller.
fn callers(w: &World, who: &Who) -> Vec<String> {
    let account = &w.set.account;
    let own = match who {
        Who::User { name, .. } => vec![format!("arn:aws:iam::{account}:user/{name}")],
        Who::Session { role, .. } => {
            vec![w.role_arn(role), format!("arn:aws:sts::{account}:{}", name(who))]
        }
    };
    own.into_iter().chain([account.clone(), format!("arn:aws:iam::{account}:root")]).collect()
}
pub(crate) fn name(who: &Who) -> String {
    match who {
        Who::User { name, .. } => format!("user/{name}"),
        Who::Session { role, name, .. } => format!("assumed-role/{role}/{name}"),
    }
}
pub(crate) fn allow(w: &World, c: &Call, action: &str, code: &str) -> Result<(), Fail> {
    allow_on(w, c, &Ask::new(action), code)
}
pub(crate) fn allow_on(w: &World, c: &Call, ask: &Ask, code: &str) -> Result<(), Fail> {
    if may_ask(w, &c.who, ask) {
        return Ok(());
    }
    fail(if code == "AccessDeniedException" { 400 } else { 403 }, code, refusal(&c.who, ask))
}
pub(crate) fn refusal(who: &Who, ask: &Ask) -> String {
    let on = if ask.resource == "*" { String::new() } else { format!(" on resource: {}", ask.resource) };
    format!("User: {} is not authorized to perform: {}{on}", name(who), ask.action)
}
/// Not more than 15 minutes off.
pub(crate) fn fresh(time: &str, now: u64) -> bool {
    (0..=15).any(|m| {
        let at = |ms: u64| sign::timestamp(ms)[..13].to_owned();
        time.get(..13).is_some_and(|t| t == at(now + m * 60_000) || t == at(now.saturating_sub(m * 60_000)))
    })
}

pub(crate) struct Lent {
    pub id: String,
    pub secret: String,
    pub session: String,
    pub expires: u64,
    pub arn: String,
}
pub(crate) fn lent(w: &mut World, now: u64, role: &str, name: &str, seconds: u64) -> Lent {
    let expires = now + seconds * 1000;
    let mut text = |n: usize| -> String { (0..n).map(|_| w.rng.alphanumeric()).collect() };
    let (id, secret, session) = (format!("ASIA{}", text(16).to_uppercase()), text(40), text(200));
    let who = Who::Session { role: role.into(), name: name.into(), expires };
    w.keys.insert(id.clone(), Key { secret: secret.clone(), session: session.clone(), who });
    let arn = format!("arn:aws:sts::{}:assumed-role/{role}/{name}", w.set.account);
    Lent { id, secret, session, expires, arn }
}
pub(crate) fn plain_session(s: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_+=,.@-".contains(c);
    (2..=64).contains(&s.len()) && s.chars().all(plain)
}
fn lend(w: &mut World, c: &Call, role: &str) -> Vec<Xml> {
    let name = c.form.get("RoleSessionName").cloned().unwrap_or_default();
    let seconds = c.form.get("DurationSeconds").and_then(|s| s.parse().ok()).unwrap_or(3600u64);
    let Lent { id, secret, session, expires, arn } = lent(w, c.now, role, &name, seconds);
    vec![
        Xml::new("AssumedRoleUser")
            .with([Xml::leaf("AssumedRoleId", format!("AROA:{name}")), Xml::leaf("Arn", arn)]),
        Xml::new("Credentials").with([
            Xml::leaf("AccessKeyId", id),
            Xml::leaf("SecretAccessKey", secret),
            Xml::leaf("SessionToken", session),
            Xml::leaf("Expiration", types::iso(expires)),
        ]),
    ]
}
pub(crate) fn sts(w: &mut World, c: &Call) -> Result<Answer, Fail> {
    let action = c.form.get("Action").cloned().unwrap_or_default();
    let get = |k: &str| c.form.get(k).cloned().unwrap_or_default();
    let answer = |x| Ok(Answer::Query(action.clone(), STS, x));
    let role = get("RoleArn").rsplit('/').next().unwrap_or_default().to_owned();
    match action.as_str() {
        "GetCallerIdentity" => answer(vec![
            Xml::leaf("Arn", format!("arn:aws:sts::{}:{}", w.set.account, name(&c.who))),
            Xml::leaf("UserId", "AIDA"),
            Xml::leaf("Account", &w.set.account),
        ]),
        "AssumeRole" | "AssumeRoleWithWebIdentity" => {
            if !plain_session(&get("RoleSessionName")) {
                return fail(
                    400,
                    "ValidationError",
                    "1 validation error detected: Value at 'roleSessionName' failed to satisfy constraint",
                );
            }
            let seconds = get("DurationSeconds").parse::<u64>().unwrap_or(3600);
            let found = w.real("global", "AWS::IAM::Role", &role).map(|o| o.model.clone());
            let longest = found.as_ref().and_then(|m| m["MaxSessionDuration"].as_u64()).unwrap_or(3600);
            if !(900..=43200).contains(&seconds) || found.is_some() && seconds > longest {
                return fail(
                    400,
                    "ValidationError",
                    "The requested DurationSeconds exceeds the MaxSessionDuration set for this role.",
                );
            }
            let web = action == "AssumeRoleWithWebIdentity";
            // The token of the simulation says whose it is; its signature is not checked.
            let ok = if web {
                let ask = Ask::new("sts:AssumeRoleWithWebIdentity");
                let by = found.as_ref().map(|m| document(&m["AssumeRolePolicyDocument"])).unwrap_or_default();
                let by: Vec<String> = by["Statement"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|s| s["Principal"]["Federated"].as_str().map(str::to_owned))
                    .collect();
                found.as_ref().is_some_and(|m| trusted(m, "Federated", &by, &ask))
                    && get("WebIdentityToken").split('.').count() == 3
            } else {
                let ask = Ask::new("sts:AssumeRole").on(get("RoleArn"));
                found.as_ref().is_some_and(|m| trusted(m, "AWS", &callers(w, &c.who), &ask))
                    && may_ask(w, &c.who, &ask)
            };
            if !ok {
                return fail(
                    403,
                    "AccessDenied",
                    format!(
                        "User: {} is not authorized to perform: sts:{action} on resource: {}",
                        name(&c.who),
                        get("RoleArn")
                    ),
                );
            }
            let x = lend(w, c, &role);
            answer(x)
        }
        a => fail(400, "InvalidAction", format!("Could not find operation {a} for version 2011-06-15")),
    }
}
pub(crate) fn iam(w: &mut World, c: &Call) -> Result<Answer, Fail> {
    let action = c.form.get("Action").cloned().unwrap_or_default();
    allow(w, c, &format!("iam:{action}"), "AccessDenied")?;
    let get = |k: &str| c.form.get(k).cloned().unwrap_or_default();
    match action.as_str() {
        "SimulatePrincipalPolicy" => {
            let role = get("PolicySourceArn").rsplit('/').next().unwrap_or_default().to_owned();
            if w.real("global", "AWS::IAM::Role", &role).is_none() {
                return fail(404, "NoSuchEntity", format!("The role with name {role} cannot be found."));
            }
            let who = Who::Session { role, name: String::new(), expires: c.now + HOUR };
            let list = |k: &str| -> Vec<String> {
                let begin = format!("{k}.member.");
                c.form.iter().filter(|(n, _)| n.starts_with(&begin)).map(|(_, v)| v.clone()).collect()
            };
            let mut on = list("ResourceArns");
            if on.is_empty() {
                on.push("*".into());
            }
            let fact = |i: usize| {
                let get = |k: &str| c.form.get(&format!("ContextEntries.member.{i}.{k}")).cloned();
                Some((get("ContextKeyName")?, get("ContextKeyValues.member.1")?))
            };
            let facts: Vec<_> = (1..).map_while(fact).collect();
            let mut results = Vec::new();
            for a in list("ActionNames") {
                for r in &on {
                    let ask = Ask { action: &a, resource: r.clone(), facts: facts.clone() };
                    let d = if may_ask(w, &who, &ask) { "allowed" } else { "implicitDeny" };
                    results.push(Xml::new("member").with([
                        Xml::leaf("EvalActionName", &a),
                        Xml::leaf("EvalResourceName", r),
                        Xml::leaf("EvalDecision", d),
                    ]));
                }
            }
            let x = vec![Xml::new("EvaluationResults").with(results), Xml::leaf("IsTruncated", false)];
            Ok(Answer::Query(action, IAM, x))
        }
        "PutRolePolicy" | "DeleteRolePolicy" => {
            let key = ("global".to_owned(), "AWS::IAM::Role".to_owned(), get("RoleName"));
            let Some(o) = w.objects.get_mut(&key) else {
                return fail(404, "NoSuchEntity", "The role cannot be found.");
            };
            let mut all = o.model["Policies"].as_array().cloned().unwrap_or_default();
            all.retain(|p| p["PolicyName"] != get("PolicyName"));
            if action == "PutRolePolicy" {
                let d: Json = serde_json::from_str(&get("PolicyDocument")).unwrap_or_default();
                all.push(serde_json::json!({"PolicyName": get("PolicyName"), "PolicyDocument": d}));
            }
            o.model["Policies"] = Json::Array(all);
            Ok(Answer::Query(action, IAM, vec![]))
        }
        a => fail(400, "InvalidAction", format!("the simulation has no iam:{a}")),
    }
}
