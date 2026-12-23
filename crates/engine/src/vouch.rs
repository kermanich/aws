//! Who is the machine that wants to join? It has signed a call of STS and not sent it. We send it, unchanged and only
//! to the address that belongs to the region, and AWS answers whose keys they are. `core/spec4.md`, section 21.
//!
//! What the machine says about itself is never repeated here: account, role and instance come from the answer of STS,
//! the rest from `DescribeInstances`.
use crate::{Aws, client::throttled};
use kermanich_aws_wire::{CallError, Request, failure, xml, xml::Xml};
use kermanich_proto::proof::{BODY, FORM, Instance, Vouch, Vouched, host};
use std::{collections::BTreeSet, net::IpAddr};

/// AWS itself says that these keys or this signature are not good.
const NO: &[&str] = &[
    "InvalidClientTokenId",
    "UnrecognizedClientException",
    "SignatureDoesNotMatch",
    "IncompleteSignature",
    "MissingAuthenticationToken",
];

fn no(e: &CallError) -> Vouched {
    let CallError::Aws { code, text, .. } = e else { return Vouched::Unclear(e.to_string()) };
    // "Signature expired: … is now earlier than …" and "not yet current" come with the same code.
    let clock = ["expired", "not yet"].iter().any(|w| text.contains(w));
    match NO.contains(&code.as_str()) && !clock && !throttled(e) {
        true => Vouched::Refused(e.to_string()),
        false => Vouched::Unclear(e.to_string()),
    }
}
/// `arn:aws:sts::123456789012:assumed-role/<role>/<session>`. A machine's session has the name of its instance.
fn who(x: &Xml) -> Option<(String, String, String)> {
    let r = x.find("GetCallerIdentityResult")?;
    let (account, arn) = (r.text("Account"), r.text("Arn"));
    let mut p = arn.splitn(6, ':');
    let head: Vec<&str> = p.by_ref().take(5).collect();
    let mut rest = p.next()?.split('/');
    let (kind, role, session, end) = (rest.next()?, rest.next()?, rest.next()?, rest.next());
    let id = session.strip_prefix("i-")?;
    let good = ["arn", "sts", "assumed-role"] == [head[0], *head.get(2)?, kind]
        && head.get(4) == Some(&account.as_str())
        && account.len() == 12
        && (8..=17).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_hexdigit())
        && !role.is_empty()
        && end.is_none();
    good.then(|| (account, role.to_owned(), session.to_owned()))
}
/// Of all its interfaces, private and public.
fn addresses(x: &Xml, out: &mut BTreeSet<IpAddr>) {
    if ["privateIpAddress", "ipAddress", "publicIp", "ipv6Address"].contains(&x.name.as_str()) {
        out.extend(x.value.trim().parse::<IpAddr>());
    }
    x.children.iter().for_each(|c| addresses(c, out));
}

impl Aws {
    pub(crate) async fn vouch(&self, v: &Vouch) -> Vouched {
        let (c, p) = (&v.cloud, &v.proof);
        if let Err(why) = p.shape() {
            return Vouched::Refused(why.into());
        }
        let Some(host) = host(&p.region).filter(|_| p.region == c.place.region) else {
            return Vouched::Refused("it is for another region".into());
        };
        let mut headers = vec![("content-type".to_owned(), FORM.to_owned()), ("host".into(), host.clone())];
        headers.extend(p.headers.iter().cloned());
        let r = Request {
            method: "POST".into(),
            path: "/".into(),
            query: vec![],
            headers,
            body: BODY.as_bytes().to_vec(),
        };
        let a = match self.client.pass_on(c, "sts", host, r).await {
            Ok(a) if a.status == 200 => a,
            Ok(a) => return no(&failure(&a)),
            Err(e) => return Vouched::Unclear(e.to_string()),
        };
        let Some((account, role, instance)) =
            xml::parse(&String::from_utf8_lossy(&a.body)).ok().as_ref().and_then(who)
        else {
            return Vouched::Refused("the keys are not those of a machine".into());
        };
        if account != c.place.account {
            // Nothing that we may ask about.
            return Vouched::Refused("the machine is in another account".into());
        }
        let ask = [("InstanceId.1", instance.as_str())];
        let x = match self.client.query(c, "ec2", "DescribeInstances", &ask).await {
            Ok(x) => x,
            Err(e) => return Vouched::Unclear(e.to_string()),
        };
        let mut all = x.find("instancesSet").into_iter().flat_map(|s| s.all("item"));
        let Some(i) = all.find(|i| i.text("instanceId") == instance) else {
            return Vouched::Unclear(format!("AWS does not show {instance} yet"));
        };
        let mut found = BTreeSet::new();
        addresses(i, &mut found);
        Vouched::By(Box::new(Instance {
            account,
            role,
            running: i.get("instanceState").is_some_and(|s| s.text("name") == "running"),
            zone: i.get("placement").map(|p| p.text("availabilityZone")).unwrap_or_default(),
            addresses: found.into_iter().collect(),
            instance,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn said(arn: &str) -> Option<(String, String, String)> {
        let r = Xml::new("GetCallerIdentityResult")
            .with([Xml::leaf("Arn", arn), Xml::leaf("Account", "123456789012")]);
        who(&Xml::new("GetCallerIdentityResponse").with([r]))
    }
    #[test]
    fn only_a_machine_with_a_role_is_somebody() {
        let good = "arn:aws:sts::123456789012:assumed-role/web/i-0123456789abcdef0";
        assert_eq!(said(good), Some(("123456789012".into(), "web".into(), "i-0123456789abcdef0".into())));
        for bad in [
            "arn:aws:iam::123456789012:user/i-0123456789abcdef0",
            "arn:aws:sts::123456789012:assumed-role/web/somebody",
            "arn:aws:sts::123456789012:assumed-role/web/i-0123456789abcdef0/x",
            "arn:aws:sts::210987654321:assumed-role/web/i-0123456789abcdef0",
            "arn:aws:sts::123456789012:federated-user/web/i-0123456789abcdef0",
            "",
        ] {
            assert_eq!(said(bad), None, "{bad}");
        }
    }
    #[test]
    fn only_a_clear_no_is_a_no() {
        let e = |status, code: &str, text: &str| {
            no(&CallError::Aws { status, code: code.into(), text: text.into() })
        };
        assert!(matches!(e(403, "SignatureDoesNotMatch", "does not match"), Vouched::Refused(_)));
        assert!(matches!(e(403, "InvalidClientTokenId", "is invalid"), Vouched::Refused(_)));
        for unclear in [
            e(403, "SignatureDoesNotMatch", "Signature expired: 20261222T000000Z is now earlier than"),
            e(403, "SignatureDoesNotMatch", "Signature not yet current"),
            e(403, "ExpiredToken", "The security token included in the request is expired"),
            e(400, "Throttling", "Rate exceeded"),
            e(500, "", ""),
            no(&CallError::NoAnswer("closed".into())),
        ] {
            assert!(matches!(unclear, Vouched::Unclear(_)), "{unclear:?}");
        }
    }
}
