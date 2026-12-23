//! IAM Roles Anywhere: a certificate instead of a key. User guide, "The IAM Roles Anywhere trust model", "CreateSession
//! API" and "signing process". And the metadata service of a machine: EC2 user guide, "Use IMDSv2".
use crate::{Answer, Fail, World, fail, iam, policy::Ask, types};
use kermanich_aws_wire::{Request, Response, x509};
use ring::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
use serde_json::{Value as Json, json};
use x509_parser::{extensions::GeneralName, pem::parse_x509_pem, prelude::FromDer, prelude::X509Certificate};

pub(crate) const ANCHOR: &str = "AWS::RolesAnywhere::TrustAnchor";
pub(crate) const PROFILE: &str = "AWS::RolesAnywhere::Profile";

fn raw(status: u16, body: String) -> Answer {
    let headers = vec![("content-type".to_owned(), "application/json".to_owned())];
    Answer::Raw(Response { status, headers, body: body.into_bytes() })
}

pub(crate) fn session(w: &mut World, r: &Request, now: u64, log: &mut crate::Entry) -> Result<Answer, Fail> {
    (log.api, log.action) = ("rolesanywhere".into(), "CreateSession".into());
    let no = |t: &str| Fail { status: 403, code: "AccessDeniedException".into(), text: t.into() };
    let bad = |t: &str| Fail { status: 400, code: "ValidationException".into(), text: t.into() };
    if r.method != "POST" || r.path != "/sessions" {
        return fail(404, "UnknownOperationException", "");
    }
    let s = x509::shown(r).ok_or_else(|| no("Invalid signature"))?;
    log.region.clone_from(&s.region);
    if w.set.check_time && !iam::fresh(&s.time, now) {
        return Err(no("Signature expired"));
    }
    let j: Json = serde_json::from_slice(&r.body).map_err(|_| bad("the body is no JSON"))?;
    let text = |k: &str| j[k].as_str().unwrap_or_default().to_owned();
    let find = |kind: &str, field: &str, want: &str| {
        let all = w.of(&s.region, kind);
        let hit = |m: &Json| m[field] == want || !want.is_empty() && m["AliasArn"] == want;
        all.map(|o| o.model.clone()).find(|m| hit(m) && m["Enabled"] == true)
    };
    let anchor = find(ANCHOR, "TrustAnchorArn", &text("trustAnchorArn"));
    let anchor = anchor.ok_or_else(|| no("Trust anchor is not found or not enabled"))?;
    let profile = find(PROFILE, "ProfileArn", &text("profileArn"));
    let profile = profile.ok_or_else(|| no("Profile is not found or not enabled"))?;

    // The certificate: signed by the anchor, valid now, no authority itself, and with a subject.
    let untrusted = || no("Untrusted certificate. Insufficient certificate");
    let (_, c) = X509Certificate::from_der(&s.certificate).map_err(|_| untrusted())?;
    let ca = anchor["Source"]["SourceData"]["X509CertificateData"].as_str().unwrap_or_default();
    let (_, ca) = parse_x509_pem(ca.as_bytes()).map_err(|_| untrusted())?;
    let ca = ca.parse_x509().map_err(|_| untrusted())?;
    let at = x509_parser::time::ASN1Time::from_timestamp((now / 1000) as i64).map_err(|_| untrusted())?;
    let signs = c.key_usage().ok().flatten().is_some_and(|k| k.value.digital_signature());
    let good = c.issuer() == ca.subject()
        && c.verify_signature(Some(ca.public_key())).is_ok()
        && ca.is_ca()
        && !c.is_ca()
        && signs
        // With a clock that runs faster than the one of whoever signs, this says nothing.
        && (!w.set.check_time || c.validity().is_valid_at(at) && ca.validity().is_valid_at(at));
    if !good {
        return Err(untrusted());
    }
    let key = UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, &c.public_key().subject_public_key.data);
    key.verify(s.text.as_bytes(), &s.signature).map_err(|_| no("Invalid signature"))?;
    let common = |n: &x509_parser::x509::X509Name| {
        n.iter_common_name().next().and_then(|a| a.as_str().ok()).unwrap_or_default().to_owned()
    };
    let cn = common(c.subject());
    if cn.is_empty() {
        return Err(no("a certificate without a subject is not supported"));
    }

    // The profile names the role, and the role trusts this certificate.
    let arn = text("roleArn");
    let role = arn.rsplit('/').next().unwrap_or_default().to_owned();
    let listed = profile["RoleArns"].as_array().is_some_and(|a| a.iter().any(|x| *x == arn.as_str()));
    let model = w.real("global", types::ROLE, &role).map(|o| o.model.clone());
    let model = model.filter(|m| listed && m["Arn"] == arn.as_str());
    let model = model.ok_or_else(|| no("Unable to assume role: it is not in the profile"))?;
    let names = c.subject_alternative_name().ok().flatten();
    let names = names.iter().flat_map(|n| &n.value.general_names);
    let uri = names.filter_map(|n| if let GeneralName::URI(u) = n { Some(*u) } else { None }).next();
    let allowed = ["sts:AssumeRole", "sts:TagSession", "sts:SetSourceIdentity"].iter().all(|a| {
        let mut ask = Ask::new(a)
            .with("aws:PrincipalTag/x509Subject/CN", &cn)
            .with("aws:PrincipalTag/x509Issuer/CN", common(c.issuer()))
            .with("sts:SourceIdentity", &cn)
            .with("aws:SourceAccount", &w.set.account)
            .with("aws:SourceArn", anchor["TrustAnchorArn"].as_str().unwrap_or_default());
        if let Some(u) = uri {
            ask = ask.with("aws:PrincipalTag/x509SAN/URI", u);
        }
        iam::trusted(&model, "Service", &["rolesanywhere.amazonaws.com".into()], &ask)
    });
    if !allowed {
        return Err(no("Unable to assume role for the certificate"));
    }
    let longest = profile["DurationSeconds"].as_u64().unwrap_or(3600);
    let seconds = j["durationSeconds"].as_u64().unwrap_or(longest);
    if !(900..=43_200).contains(&seconds) {
        return Err(bad("durationSeconds is out of range"));
    }
    let seconds = seconds.min(longest);
    if seconds > model["MaxSessionDuration"].as_u64().unwrap_or(3600) {
        return Err(bad("The requested DurationSeconds exceeds the MaxSessionDuration set for this role."));
    }
    let name = match text("roleSessionName") {
        n if n.is_empty() => c.raw_serial().iter().map(|b| format!("{b:02x}")).collect(),
        n if profile["AcceptRoleSessionName"] == true && iam::plain_session(&n) => n,
        _ => return Err(no("the profile accepts no name for the session")),
    };
    log.who.clone_from(&name);
    let l = iam::lent(w, now, &role, &name, seconds);
    let a = json!({"credentialSet": [{
        "assumedRoleUser": {"arn": l.arn, "assumedRoleId": format!("AROA:{name}")},
        "credentials": {"accessKeyId": l.id, "secretAccessKey": l.secret, "sessionToken": l.session,
            "expiration": types::iso(l.expires)},
        "packedPolicySize": 10, "roleArn": arn, "sourceIdentity": cn}],
        "subjectArn": format!("arn:aws:rolesanywhere:{}:{}:subject/x", s.region, w.set.account)});
    Ok(raw(201, a.to_string()))
}

/// What a machine asks its host at 169.254.169.254, in the second version only.
pub(crate) fn metadata(w: &mut World, r: &Request, now: u64) -> Result<Answer, Fail> {
    const TOKEN: &str = "token-of-the-metadata-service";
    const ROLES: &str = "/latest/meta-data/iam/security-credentials/";
    let plain = |t: String| Ok(raw(200, t));
    if r.path == "/latest/api/token" {
        let ttl = r.header("x-aws-ec2-metadata-token-ttl-seconds").and_then(|t| t.parse::<u32>().ok());
        return match ttl {
            Some(1..=21_600) if r.method == "PUT" => plain(TOKEN.into()),
            _ => fail(400, "BadRequest", ""),
        };
    }
    if r.header("x-aws-ec2-metadata-token") != Some(TOKEN) {
        return fail(401, "Unauthorized", "");
    }
    match (r.path.strip_prefix(ROLES), w.set.machine_role.clone()) {
        (Some(""), Some(role)) => plain(role),
        (Some(name), Some(role)) if name == role && w.real("global", types::ROLE, &role).is_some() => {
            let l = iam::lent(w, now, &role, "i-0123456789abcdef0", 6 * 3600);
            let j = json!({"Code": "Success", "Type": "AWS-HMAC", "AccessKeyId": l.id, "SecretAccessKey": l.secret,
                "Token": l.session, "Expiration": types::iso(l.expires)});
            plain(j.to_string())
        }
        _ => fail(404, "NotFound", ""),
    }
}
