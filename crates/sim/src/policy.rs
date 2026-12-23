//! How IAM decides: action, resource and condition of each statement. IAM user guide, "Policy evaluation logic" and
//! "IAM JSON policy elements: Condition operators".
use serde_json::Value as Json;

/// What somebody wants to do.
#[derive(Clone, Debug)]
pub(crate) struct Ask<'a> {
    pub action: &'a str,
    /// `*`: not said, so only a statement for everything fits.
    pub resource: String,
    /// Names of condition keys and their values.
    pub facts: Vec<(String, String)>,
}
impl<'a> Ask<'a> {
    pub fn new(action: &'a str) -> Ask<'a> {
        Ask { action, resource: "*".into(), facts: vec![] }
    }
    pub fn on(mut self, resource: String) -> Ask<'a> {
        self.resource = resource;
        self
    }
    pub fn with(mut self, key: &str, value: impl Into<String>) -> Ask<'a> {
        self.facts.push((key.into(), value.into()));
        self
    }
}

/// `*` and `?` as in IAM.
pub(crate) fn like(pattern: &str, s: &str) -> bool {
    let (p, s) = (pattern.as_bytes(), s.as_bytes());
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
        Json::Array(a) => a.iter().flat_map(many).collect(),
        Json::Bool(_) | Json::Number(_) => vec![j.to_string()],
        _ => vec![],
    }
}
/// Policies can be a text or the data itself.
pub(crate) fn document(j: &Json) -> Json {
    j.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_else(|| j.clone())
}
fn statements(p: &Json) -> Vec<Json> {
    match &document(p)["Statement"] {
        Json::Array(a) => a.clone(),
        Json::Null => vec![],
        s => vec![s.clone()],
    }
}

/// All operators and all keys have to hold, and of several values one. `None`: an operator that is not known here.
fn holds(condition: &Json, facts: &[(String, String)]) -> Option<bool> {
    let mut all = true;
    for (operator, keys) in condition.as_object().into_iter().flatten() {
        let (operator, if_there) = match operator.strip_suffix("IfExists") {
            Some(o) => (o, true),
            None => (operator.as_str(), false),
        };
        for (key, values) in keys.as_object().into_iter().flatten() {
            let values = many(values);
            let fact = facts.iter().find(|f| f.0.eq_ignore_ascii_case(key)).map(|f| f.1.as_str());
            if operator == "Null" {
                all &= values.iter().any(|v| (v == "true") == fact.is_none());
                continue;
            }
            let (same, not): (fn(&str, &str) -> bool, bool) = match operator {
                "StringEquals" => (|a, b| a == b, false),
                "StringNotEquals" => (|a, b| a == b, true),
                "StringEqualsIgnoreCase" | "Bool" => (|a, b| a.eq_ignore_ascii_case(b), false),
                "StringLike" | "ArnLike" | "ArnEquals" => (like, false),
                "StringNotLike" | "ArnNotLike" | "ArnNotEquals" => (like, true),
                _ => return None,
            };
            // A key that is not there equals nothing, so a "not equal" holds.
            all &= match fact {
                None => if_there || not,
                Some(f) => values.iter().any(|v| same(v, f)) != not,
            };
        }
    }
    Some(all)
}
fn hits(s: &Json, ask: &Ask) -> Option<bool> {
    let action = ask.action.to_lowercase();
    let named = |k: &str| many(&s[k]).iter().any(|a| like(&a.to_lowercase(), &action));
    let action = if s["NotAction"].is_null() { named("Action") } else { !named("NotAction") };
    let on = |k: &str| many(&s[k]).iter().any(|r| like(r, &ask.resource));
    let resource = match (&s["Resource"], &s["NotResource"]) {
        // Trust policies have none, and those that tests write by hand may leave it out.
        (Json::Null, Json::Null) => true,
        (Json::Null, _) => !on("NotResource"),
        _ => on("Resource"),
    };
    if !(action && resource) {
        return Some(false);
    }
    holds(&s["Condition"], &ask.facts)
}
/// One "deny" is stronger than every "allow". What cannot be understood denies.
pub(crate) fn decide(policies: &[Json], ask: &Ask) -> bool {
    let mut allowed = false;
    for s in policies.iter().flat_map(statements) {
        let hit = hits(&s, ask);
        match s["Effect"].as_str() {
            Some("Deny") if hit != Some(false) => return false,
            Some("Allow") if hit == Some(true) => allowed = true,
            _ => {}
        }
    }
    allowed
}
/// A trust policy: is this caller one of its principals? `kind` is `AWS`, `Service` or `Federated`.
pub(crate) fn trusts(trust: &Json, kind: &str, callers: &[String], ask: &Ask) -> bool {
    let mine = statements(trust).into_iter().filter(|s| {
        s["Principal"] == "*" || many(&s["Principal"][kind]).iter().any(|p| p == "*" || callers.contains(p))
    });
    let mine: Vec<Json> = mine.collect();
    decide(&[serde_json::json!({"Statement": mine})], ask)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn asks(action: &str) -> Ask<'_> {
        Ask::new(action)
    }
    #[test]
    fn actions() {
        let allow =
            json!({"Statement": {"Effect": "Allow", "Action": ["s3:Get*", "ec2:*"], "Resource": "*"}});
        let deny = json!({"Statement": [{"Effect": "Deny", "Action": "s3:GetObject*"}]}).to_string();
        let p = [allow, Json::String(deny)];
        assert!(decide(&p, &asks("s3:GetBucketTagging")) && decide(&p, &asks("EC2:RunInstances")));
        assert!(!decide(&p, &asks("s3:GetObjectVersion")) && !decide(&p, &asks("s3:PutObject")));
        assert!(!decide(&[], &asks("a:b")));
        assert!(like("a*c?e", "abbcde") && !like("a*c?e", "abce") && like("*", ""));
    }
    #[test]
    fn resources_and_conditions() {
        let p = [json!({"Statement": [
            {"Effect": "Allow", "Action": "ec2:*", "Resource": "*"},
            {"Effect": "Allow", "Action": "iam:CreateRole", "Resource": "arn:aws:iam::1:role/k/*",
                "Condition": {"StringEquals": {"iam:PermissionsBoundary": "b"}}},
            {"Effect": "Deny", "Action": "ec2:StopInstances", "Resource": "arn:aws:ec2:*:1:instance/*",
                "Condition": {"StringNotEquals": {"aws:ResourceTag/k:i": "prod"}}},
            {"Effect": "Deny", "Action": "ec2:CreateTags", "Resource": "*", "Condition": {"Null": {"ec2:CreateAction": "true"}}},
            {"Effect": "Allow", "Action": "sqs:*", "Resource": "*", "Condition": {"DateLessThan": {"aws:CurrentTime": "x"}}},
        ]})];
        let role = |r: &str| asks("iam:CreateRole").on(r.into());
        let bound = |r: &str| role(r).with("iam:permissionsboundary", "b");
        assert!(decide(&p, &bound("arn:aws:iam::1:role/k/x")));
        assert!(
            !decide(&p, &role("arn:aws:iam::1:role/k/x")) && !decide(&p, &bound("arn:aws:iam::1:role/x"))
        );
        assert!(!decide(&p, &bound("*")), "a resource that nobody named is not one of ours");
        let stop = || asks("ec2:StopInstances").on("arn:aws:ec2:eu:1:instance/i-1".into());
        assert!(!decide(&p, &stop()) && !decide(&p, &stop().with("aws:ResourceTag/k:i", "test")));
        assert!(decide(&p, &stop().with("aws:ResourceTag/k:i", "prod")));
        assert!(!decide(&p, &asks("ec2:CreateTags")));
        assert!(decide(&p, &asks("ec2:CreateTags").with("ec2:CreateAction", "RunInstances")));
        assert!(!decide(&p, &asks("sqs:SendMessage")), "an unknown operator allows nothing");
    }
    #[test]
    fn trust() {
        let t = json!({"Statement": [{"Effect": "Allow", "Principal": {"AWS": "arn:x"}, "Action": "sts:AssumeRole"}]});
        let ask = asks("sts:AssumeRole");
        assert!(trusts(&t, "AWS", &["arn:x".into()], &ask));
        assert!(
            !trusts(&t, "AWS", &["arn:y".into()], &ask) && !trusts(&t, "Service", &["arn:x".into()], &ask)
        );
    }
}
