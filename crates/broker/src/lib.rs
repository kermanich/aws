//! Lends short-lived credentials: one role that can only read, one that can write. It holds the only
//! long-lived secret there is, and that one can do nothing but take on these two roles.
use kermanich_aws_wire::{Body, CallError, Transport, failure, host, request, sign, xml};
use kermanich_model::Value;
use kermanich_proto::{
    Fault,
    cloud::{BrokerReply, BrokerRequest, Credential, Place, Role},
    secrets::Hidden,
};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// How the broker proves to AWS who it is.
#[derive(Clone, Debug, PartialEq)]
pub enum Proof {
    /// A file with `<key id> <secret>`: an access key that may only take on the two roles.
    Key(PathBuf),
    /// A file with a token of an identity provider that AWS trusts. It is read again for each use.
    Token(PathBuf),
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
    let all = docs.first().and_then(|d| d.value.get("aws")).and_then(Value::as_map);
    let all = all.ok_or(format!("{file} has no `aws`"))?;
    let mut out = BTreeMap::new();
    for (id, a) in all {
        if id.len() != 12 || !id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("{file}: `{id}` is no account. It is a number of 12 digits in quotes"));
        }
        let m =
            a.as_map().ok_or(format!("{file}: the account {id} needs reader, writer and key or token"))?;
        if let Some(k) = m.keys().find(|k| !["reader", "writer", "key", "token"].contains(&k.as_str())) {
            return Err(format!("{file}: `{k}` is not known here"));
        }
        let text = |k: &str| m.get(k).and_then(Value::as_text).filter(|t| !t.is_empty());
        let role =
            |k: &str| text(k).map(str::to_owned).ok_or(format!("{file}: the account {id} has no `{k}`"));
        let proof = match (text("key"), text("token")) {
            (Some(k), None) => Proof::Key(k.into()),
            (None, Some(t)) => Proof::Token(t.into()),
            _ => return Err(format!("{file}: the account {id} needs either `key` or `token`")),
        };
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
    pub clock: Clock,
}
const SECONDS: &str = "3600";

impl Broker {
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
        let mut fields = vec![
            ("RoleArn".to_owned(), arn),
            ("RoleSessionName".into(), session.clone()),
            ("DurationSeconds".into(), SECONDS.into()),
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
            Proof::Key(p) => ("AssumeRole", Some(read(p)?)),
            Proof::Held(k) => ("AssumeRole", Some(k.clone())),
        };
        let (host, region) = host("sts", &place.region);
        let mut r = request(Body::Form { action, version: "2011-06-15", fields });
        r.headers.push(("host".into(), host.clone()));
        if let Some(k) = &key {
            let text = std::str::from_utf8(k.reveal()).unwrap_or_default();
            let Some((id, secret)) = text.split_once(char::is_whitespace) else {
                return Err(Fault::new(
                    "NoProof",
                    "the key file has to contain the key ID, a space and the secret",
                ));
            };
            let keys = sign::Keys { id, secret: secret.trim().as_bytes(), session: b"" };
            sign::sign(&mut r, &keys, &region, "sts", (self.clock)());
        }
        let refuse = |e: CallError| {
            Fault::new(
                if e.code().starts_with("AccessDenied") { "RoleRefused" } else { "NoCredential" },
                format!("cannot take on the role {name} in {}: {e}", place.account),
            )
            .fix("kermanich doctor aws")
        };
        let mut sent = self.transport.send(host.clone(), r.clone()).await;
        // Asking again for a credential has no effect but a second credential.
        for pause in [200, 800] {
            if matches!(&sent, Err(CallError::NoAnswer(_))) || sent.as_ref().is_ok_and(|a| a.status >= 500) {
                tokio::time::sleep(std::time::Duration::from_millis(pause)).await;
                sent = self.transport.send(host.clone(), r.clone()).await;
            }
        }
        let a = sent.map_err(refuse)?;
        if a.status != 200 {
            return Err(refuse(failure(&a)));
        }
        let strange = || Fault::new("BadAnswer", "AWS sent no complete credential");
        let x = xml::parse(&String::from_utf8_lossy(&a.body)).map_err(|_| strange())?;
        let text = |k: &str| x.find(k).map(|x| x.value.clone()).filter(|v| !v.is_empty()).ok_or_else(strange);
        let until: jiff::Timestamp = text("Expiration")?.parse().map_err(|_| strange())?;
        // Otherwise a wrong role name in the settings would change somebody else's account.
        let who = text("Arn")?;
        if who.split(':').nth(4) != Some(place.account.as_str()) {
            return Err(Fault::new(
                "OtherAccount",
                format!("the role leads to {who}, and {} was asked for", place.account),
            )
            .fix("correct accounts.yaml"));
        }
        Ok(Credential {
            key_id: text("AccessKeyId")?,
            secret: Hidden::new(text("SecretAccessKey")?.into_bytes()),
            session: Hidden::new(text("SessionToken")?.into_bytes()),
            expires: until.as_millisecond().max(0) as u64,
            name: session,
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
