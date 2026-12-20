//! Who may do what: IAM policies of roles and users, STS, and the simulator of policies.
//! Models: `sts/service/2011-06-15`, `iam/service/2010-05-08`. Conditions and resources in policies
//! are not looked at; a statement counts for everything.
use crate::{Answer, Call, Fail, HOUR, Key, Who, World, fail, types};
use kermanich_aws_wire::{sign, xml::Xml};
use serde_json::Value as Json;

const STS: &str = "https://sts.amazonaws.com/doc/2011-06-15/";
const IAM: &str = "https://iam.amazonaws.com/doc/2010-05-08/";

/// `*` and `?` as in IAM, without regard to upper and lower case.
fn fits(pattern: &str, s: &str) -> bool {
    let (p, s) = (pattern.to_lowercase(), s.to_lowercase());
    let (p, s) = (p.as_bytes(), s.as_bytes());
    let (mut i, mut k, mut star) = (0, 0, None);
    while k < s.len() {
        if i < p.len() && (p[i] == b'?' || p[i] == s[k]) && p[i] != b'*' {
            (i, k) = (i + 1, k + 1);
        } else if i < p.len() && p[i] == b'*' {
            star = Some((i, k));
            i += 1;
        } else if let Some((a, b)) = star {
            (i, k) = (a + 1, b + 1);
            star = Some((a, b + 1));
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == b'*')
}
fn many(j: &Json) -> Vec<String> {
    match j {
        Json::String(s) => vec![s.clone()],
        Json::Array(a) => a.iter().filter_map(Json::as_str).map(str::to_owned).collect(),
        _ => vec![],
    }
}
/// Policies can be a text or the data itself.
pub(crate) fn document(j: &Json) -> Json {
    j.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_else(|| j.clone())
}
fn decide(policies: &[Json], action: &str) -> bool {
    let mut allowed = false;
    for p in policies {
        let p = document(p);
        let list = match &p["Statement"] {
            Json::Array(a) => a.clone(),
            s => vec![s.clone()],
        };
        for s in list {
            let hit = if s["NotAction"].is_null() {
                many(&s["Action"]).iter().any(|a| fits(a, action))
            } else {
                !many(&s["NotAction"]).iter().any(|a| fits(a, action))
            };
            match s["Effect"].as_str() {
                Some("Deny") if hit => return false,
                Some("Allow") if hit => allowed = true,
                _ => {}
            }
        }
    }
    allowed
}
/// Policies of AWS that roles can name. Only the two that we use; the first is a rough copy.
fn managed(arn: &str) -> Json {
    let verbs = ["*:Get*", "*:List*", "*:Describe*", "*:BatchGet*", "*:Lookup*", "tag:*"];
    match arn.rsplit('/').next() {
        Some("ReadOnlyAccess") => serde_json::json!({"Statement": [{"Effect": "Allow", "Action": verbs}]}),
        Some("AdministratorAccess") => serde_json::json!({"Statement": [{"Effect": "Allow", "Action": "*"}]}),
        _ => Json::Null,
    }
}
fn policies(w: &World, who: &Who) -> Vec<Json> {
    match who {
        Who::User { policies, .. } => policies.clone(),
        Who::Session { role, .. } => {
            let Some(o) = w.real("global", "AWS::IAM::Role", role) else { return vec![] };
            let own =
                o.model["Policies"].as_array().into_iter().flatten().map(|p| p["PolicyDocument"].clone());
            let named = o.model["ManagedPolicyArns"].as_array().into_iter().flatten();
            own.chain(named.filter_map(Json::as_str).map(managed)).collect()
        }
    }
}
pub(crate) fn may(w: &World, who: &Who, action: &str) -> bool {
    decide(&policies(w, who), action)
}
pub(crate) fn name(who: &Who) -> String {
    match who {
        Who::User { name, .. } => format!("user/{name}"),
        Who::Session { role, name, .. } => format!("assumed-role/{role}/{name}"),
    }
}
pub(crate) fn allow(w: &World, c: &Call, action: &str, code: &str) -> Result<(), Fail> {
    if may(w, &c.who, action) {
        return Ok(());
    }
    let text = format!("User: {} is not authorized to perform: {action}", name(&c.who));
    fail(if code == "AccessDeniedException" { 400 } else { 403 }, code, text)
}
/// Not more than 15 minutes off.
pub(crate) fn fresh(time: &str, now: u64) -> bool {
    (0..=15).any(|m| {
        let at = |ms: u64| sign::timestamp(ms)[..13].to_owned();
        time.get(..13).is_some_and(|t| t == at(now + m * 60_000) || t == at(now.saturating_sub(m * 60_000)))
    })
}

fn lend(w: &mut World, c: &Call, role: &str) -> Vec<Xml> {
    let name = c.form.get("RoleSessionName").cloned().unwrap_or_default();
    let seconds = c.form.get("DurationSeconds").and_then(|s| s.parse().ok()).unwrap_or(3600u64);
    let expires = c.now + seconds * 1000;
    let mut text = |n: usize| -> String { (0..n).map(|_| w.rng.alphanumeric()).collect() };
    let (id, secret, session) = (format!("ASIA{}", text(16).to_uppercase()), text(40), text(200));
    let who = Who::Session { role: role.into(), name: name.clone(), expires };
    w.keys.insert(id.clone(), Key { secret: secret.clone(), session: session.clone(), who });
    let arn = format!("arn:aws:sts::{}:assumed-role/{role}/{name}", w.set.account);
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
            let session = get("RoleSessionName");
            let plain = |c: char| c.is_ascii_alphanumeric() || "_+=,.@-".contains(c);
            if !(2..=64).contains(&session.len()) || !session.chars().all(plain) {
                return fail(
                    400,
                    "ValidationError",
                    "1 validation error detected: Value at 'roleSessionName' failed to satisfy constraint",
                );
            }
            let seconds = get("DurationSeconds").parse::<u64>().unwrap_or(3600);
            let found = w.real("global", "AWS::IAM::Role", &role).map(|o| o.model.clone());
            let trust = found
                .as_ref()
                .map(|m| document(&m["AssumeRolePolicyDocument"]))
                .unwrap_or_default()
                .to_string();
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
            let trusted = if web {
                trust.contains("sts:AssumeRoleWithWebIdentity")
                    && get("WebIdentityToken").split('.').count() == 3
            } else {
                trust.contains("\"sts:AssumeRole\"") && may(w, &c.who, "sts:AssumeRole")
            };
            if !trusted {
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
            let names = c.form.iter().filter(|(k, _)| k.starts_with("ActionNames.member."));
            let results: Vec<Xml> = names
                .map(|(_, a)| {
                    let d = if may(w, &who, a) { "allowed" } else { "implicitDeny" };
                    Xml::new("member").with([
                        Xml::leaf("EvalActionName", a),
                        Xml::leaf("EvalResourceName", "*"),
                        Xml::leaf("EvalDecision", d),
                    ])
                })
                .collect();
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn policies() {
        let allow = json!({"Statement": {"Effect": "Allow", "Action": ["s3:Get*", "ec2:*"]}});
        let deny = json!({"Statement": [{"Effect": "Deny", "Action": "s3:GetObject*"}]}).to_string();
        let p = [allow, Json::String(deny)];
        assert!(decide(&p, "s3:GetBucketTagging") && decide(&p, "EC2:RunInstances"));
        assert!(!decide(&p, "s3:GetObjectVersion") && !decide(&p, "s3:PutObject") && !decide(&[], "a:b"));
        assert!(fits("a*c?e", "abbcde") && !fits("a*c?e", "abce") && fits("*", ""));
    }
}
