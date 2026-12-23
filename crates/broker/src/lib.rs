//! Lends short-lived credentials: one role that can only read, one that can write. What it shows to AWS for that is
//! the role of its machine or a certificate for an hour, and can do nothing but take on these two roles. A key that
//! lives long is the last choice.
mod proof;

use kermanich_aws_wire::{Body, CallError, Response, Transport, failure, host, request, sign, x509, xml};
use kermanich_file::known;
use kermanich_model::Value;
use kermanich_proto::{
    Fault,
    cloud::{BrokerReply, BrokerRequest, Credential, Place, Role},
    secrets::Hidden,
};
pub use proof::{Courier, Lent, Office, machine, role};
use serde_json::{Value as Json, json};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// How the broker proves to AWS who it is.
#[derive(Clone, Debug, PartialEq)]
pub enum Proof {
    /// A file with `<key id> <secret>`: an access key that may only take on the two roles.
    Key(PathBuf),
    /// A file with a token of an identity provider that AWS trusts. It is read again for each use.
    Token(PathBuf),
    /// The role of the machine in AWS on which this runs.
    Machine,
    /// IAM Roles Anywhere, with a certificate that the courier gives for an hour. The trust anchor and the profile
    /// are in this region and have this alias.
    Certificate { region: String, alias: String },
    /// The same as in `Key`, held by a program that got it another way. No file can ask for it.
    Held(Hidden),
}
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub reader: String,
    pub writer: String,
    pub proof: Proof,
}

/// Reads `accounts.yaml`:
/// `aws: {"123456789012": {reader: kermanich-reader, writer: kermanich-writer, key: /path}}`
pub fn accounts(file: &str, text: &[u8]) -> Result<BTreeMap<String, Account>, String> {
    let docs = kermanich_file::parse(file, text).map_err(|e| e.to_string())?;
    docs.first().map_or(Ok(()), |d| known::refuse(file, d, known::ACCOUNTS))?;
    let all = docs.first().and_then(|d| d.value.get("aws")).and_then(Value::as_map);
    let all = all.ok_or(format!("{file} has no `aws`"))?;
    let mut out = BTreeMap::new();
    for (id, a) in all {
        if id.len() != 12 || !id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("{file}: `{id}` is no account. It is a number of 12 digits in quotes"));
        }
        let m = a.as_map().ok_or(format!("{file}: the account {id} needs reader, writer and a proof"))?;
        let text = |k: &str| m.get(k).and_then(Value::as_text).filter(|t| !t.is_empty());
        let role =
            |k: &str| text(k).map(str::to_owned).ok_or(format!("{file}: the account {id} has no `{k}`"));
        let mut proofs = Vec::new();
        proofs.extend(text("key").map(|k| Proof::Key(k.into())));
        proofs.extend(text("token").map(|t| Proof::Token(t.into())));
        if m.get("machine").and_then(Value::as_bool) == Some(true) {
            proofs.push(Proof::Machine);
        }
        if let Some(c) = m.get("certificate") {
            let c = c.as_map().filter(|c| c.len() == 2);
            // Both become part of a host name or an ARN.
            let word = |k: &str| {
                let t = c?.get(k)?.as_text()?;
                let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
                (!t.is_empty() && t.bytes().all(plain)).then(|| t.to_owned())
            };
            let (Some(region), Some(alias)) = (word("region"), word("alias")) else {
                return Err(format!("{file}: `certificate` of {id} needs a `region` and an `alias`"));
            };
            proofs.push(Proof::Certificate { region, alias });
        }
        // A word that says nothing, such as `machine: false`, counts as a mistake too.
        let words = m.keys().filter(|k| !["reader", "writer"].contains(&k.as_str())).count();
        let proof = proofs.pop().filter(|_| proofs.is_empty() && words == 1).ok_or(format!(
            "{file}: the account {id} needs exactly one of `machine: true`, `certificate`, `token` and `key`"
        ))?;
        let (reader, writer) = (role("reader")?, role("writer")?);
        if reader == writer {
            return Err(format!(
                "{file}: reader and writer of {id} are the same role. Then planning could write"
            ));
        }
        out.insert(id.clone(), Account { reader, writer, proof });
    }
    Ok(out)
}

pub struct Broker {
    pub accounts: BTreeMap<String, Account>,
    pub transport: Arc<dyn Transport>,
    /// The way to the metadata service of this machine.
    pub metadata: Arc<dyn Transport>,
    pub office: Office,
    pub clock: Clock,
}
const SECONDS: u32 = 3600;

impl Broker {
    /// For accounts whose proof is a key or a token: it asks neither a courier nor the machine.
    pub fn with_keys(
        accounts: BTreeMap<String, Account>,
        transport: Arc<dyn Transport>,
        clock: Clock,
    ) -> Broker {
        let none: Courier =
            Arc::new(|_| Box::pin(async { Err(Fault::new("NoProof", "there is no courier here")) }));
        Broker {
            accounts,
            metadata: transport.clone(),
            transport,
            office: Office::new(none, clock.clone()),
            clock,
        }
    }
    pub async fn answer(&self, r: BrokerRequest) -> Result<BrokerReply, Fault> {
        match r {
            BrokerRequest::Lend { place, role, reason } => {
                self.lend(&place, role, &reason).await.map(BrokerReply::Credential)
            }
            BrokerRequest::Health => {
                let mut out = Vec::new();
                for id in self.accounts.keys() {
                    let place =
                        Place { cloud: "aws".into(), account: id.clone(), region: "us-east-1".into() };
                    let r = self.lend(&place, Role::Reader, "health").await;
                    out.push((id.clone(), r.map(|c| c.name)));
                }
                Ok(BrokerReply::Health(out))
            }
        }
    }
    async fn lend(&self, place: &Place, role: Role, reason: &str) -> Result<Credential, Fault> {
        let known = self.accounts.get(&place.account).filter(|_| place.cloud == "aws");
        let a = known.ok_or_else(|| {
            Fault::new("UnknownAccount", format!("the broker has no roles for {}", place.account))
                .fix("add the account to accounts.yaml")
        })?;
        let name = match role {
            Role::Reader => &a.reader,
            Role::Writer => &a.writer,
        };
        let arn = if name.starts_with("arn:") {
            name.clone()
        } else {
            format!("arn:aws:iam::{}:role/{name}", place.account)
        };
        let session = session_name(role, reason);
        let r = Wanted { place, name, arn, session };
        if let Proof::Certificate { region, alias } = &a.proof {
            return self.with_certificate(r, region, alias).await;
        }
        let mut fields = vec![
            ("RoleArn".to_owned(), r.arn.clone()),
            ("RoleSessionName".into(), r.session.clone()),
            ("DurationSeconds".into(), SECONDS.to_string()),
        ];
        let read = |p: &PathBuf| {
            let text = std::fs::read_to_string(p)
                .map_err(|e| Fault::new("NoProof", format!("cannot read {}: {e}", p.display())))?;
            Ok::<_, Fault>(Hidden::new(text.trim().as_bytes().to_vec()))
        };
        let (action, key) = match &a.proof {
            Proof::Token(p) => {
                fields.push((
                    "WebIdentityToken".into(),
                    String::from_utf8_lossy(read(p)?.reveal()).into_owned(),
                ));
                ("AssumeRoleWithWebIdentity", None)
            }
            Proof::Key(p) => ("AssumeRole", Some(pair(&read(p)?)?)),
            Proof::Held(k) => ("AssumeRole", Some(pair(k)?)),
            Proof::Machine | Proof::Certificate { .. } => {
                ("AssumeRole", Some(machine(&*self.metadata).await?))
            }
        };
        let (host, region) = host("sts", &place.region);
        let mut q = request(Body::Form { action, version: "2011-06-15", fields });
        q.headers.push(("host".into(), host.clone()));
        if let Some(k) = &key {
            let keys = sign::Keys { id: &k.id, secret: k.secret.reveal(), session: k.session.reveal() };
            sign::sign(&mut q, &keys, &region, "sts", (self.clock)());
        }
        let a = self.send(&r, host, q).await?;
        let x = xml::parse(&String::from_utf8_lossy(&a.body)).map_err(|_| strange())?;
        let text = |k: &str| x.find(k).map(|x| x.value.clone());
        let keys = ["Arn", "AccessKeyId", "SecretAccessKey", "SessionToken", "Expiration"].map(text);
        r.credential(keys)
    }
    /// `CreateSession` of IAM Roles Anywhere: the user guide, "CreateSession API". An alias in place of the ARN saves
    /// the person from copying two ARNs.
    async fn with_certificate(&self, r: Wanted<'_>, region: &str, alias: &str) -> Result<Credential, Fault> {
        let papers = self.office.papers().await?;
        let (host, region) = host(x509::SERVICE, region);
        let named =
            |what: &str| format!("arn:aws:rolesanywhere:{region}:{}:alias/{what}/{alias}", r.place.account);
        let body = json!({
            "durationSeconds": SECONDS, "profileArn": named("profile"), "roleArn": r.arn,
            "roleSessionName": r.session, "trustAnchorArn": named("trust-anchor"),
        });
        let mut q = kermanich_aws_wire::Request {
            method: "POST".into(),
            path: "/sessions".into(),
            headers: vec![("content-type".into(), "application/json".into()), ("host".into(), host.clone())],
            body: body.to_string().into_bytes(),
            ..Default::default()
        };
        x509::sign(&mut q, &papers.certificate, &region, (self.clock)(), |t| papers.sign(t))
            .map_err(|_| Fault::new("NoProof", "the certificate of the courier cannot be used to sign"))?;
        let a = self.send(&r, host, q).await?;
        let j: Json = serde_json::from_slice(&a.body).map_err(|_| strange())?;
        let c = &j["credentialSet"][0];
        let text = |j: &Json| j.as_str().map(str::to_owned);
        let k = &c["credentials"];
        r.credential([
            text(&c["assumedRoleUser"]["arn"]),
            text(&k["accessKeyId"]),
            text(&k["secretAccessKey"]),
            text(&k["sessionToken"]),
            text(&k["expiration"]),
        ])
    }
    async fn send(
        &self,
        r: &Wanted<'_>,
        host: String,
        q: kermanich_aws_wire::Request,
    ) -> Result<Response, Fault> {
        let refuse = |e: CallError| {
            Fault::new(
                if e.code().starts_with("AccessDenied") { "RoleRefused" } else { "NoCredential" },
                format!("cannot take on the role {} in {}: {e}", r.name, r.place.account),
            )
            .fix("kermanich doctor aws")
        };
        let mut sent = self.transport.send(host.clone(), q.clone()).await;
        // Asking again for a credential has no effect but a second credential.
        for pause in [200, 800] {
            if matches!(&sent, Err(CallError::NoAnswer(_))) || sent.as_ref().is_ok_and(|a| a.status >= 500) {
                tokio::time::sleep(std::time::Duration::from_millis(pause)).await;
                sent = self.transport.send(host.clone(), q.clone()).await;
            }
        }
        let a = sent.map_err(refuse)?;
        if a.status / 100 != 2 {
            return Err(refuse(failure(&a)));
        }
        Ok(a)
    }
}
/// The role that somebody asked for.
struct Wanted<'a> {
    place: &'a Place,
    name: &'a str,
    arn: String,
    session: String,
}
fn strange() -> Fault {
    Fault::new("BadAnswer", "AWS sent no complete credential")
}
/// `<key id> <secret>`
fn pair(k: &Hidden) -> Result<Lent, Fault> {
    let text = std::str::from_utf8(k.reveal()).unwrap_or_default();
    let (id, secret) = text.split_once(char::is_whitespace).ok_or_else(|| {
        Fault::new("NoProof", "the key file has to contain the key ID, a space and the secret")
    })?;
    let secret = Hidden::new(secret.trim().as_bytes().to_vec());
    Ok(Lent { id: id.into(), secret, session: Hidden::new(vec![]) })
}
impl Wanted<'_> {
    /// From ARN, key ID, secret, session and end.
    fn credential(self, all: [Option<String>; 5]) -> Result<Credential, Fault> {
        if all.iter().any(|v| v.as_deref().is_none_or(str::is_empty)) {
            return Err(strange());
        }
        let [who, key_id, secret, session, until] = all.map(Option::unwrap_or_default);
        let until: jiff::Timestamp = until.parse().map_err(|_| strange())?;
        // Otherwise a wrong role name in the settings would change somebody else's account.
        if who.split(':').nth(4) != Some(self.place.account.as_str()) {
            return Err(Fault::new(
                "OtherAccount",
                format!("the role leads to {who}, and {} was asked for", self.place.account),
            )
            .fix("correct accounts.yaml"));
        }
        Ok(Credential {
            key_id,
            secret: Hidden::new(secret.into_bytes()),
            session: Hidden::new(session.into_bytes()),
            expires: until.as_millisecond().max(0) as u64,
            name: self.session,
        })
    }
}
/// What CloudTrail shows: who, and for which operation.
fn session_name(role: Role, reason: &str) -> String {
    let head = if role == Role::Reader { "kermanich-r-" } else { "kermanich-w-" };
    let plain = |c: char| c.is_ascii_alphanumeric() || "_+=,.@-".contains(c);
    let tail: String = reason.chars().map(|c| if plain(c) { c } else { '-' }).take(64 - head.len()).collect();
    format!("{head}{tail}")
}

#[cfg(test)]
mod docs {
    /// The core lies beside this repository, with the docs of all of them.
    #[test]
    fn docs_show_a_file_that_can_be_read() {
        let page = include_str!("../../../../core/docs/reference/settings.md");
        let part = page.split_once("\n## /etc/kermanich/accounts.yaml\n").unwrap().1;
        let yaml = part.split_once("```yaml part\n").unwrap().1.split_once("```").unwrap().0;
        assert_eq!(super::accounts("accounts.yaml", yaml.as_bytes()).unwrap().len(), 1);
    }
}
