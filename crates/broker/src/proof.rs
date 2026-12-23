//! Proofs that lie on no disk: the role of a machine in AWS, and a certificate of our own courier.
use crate::Clock;
use kermanich_aws_wire::{Request, Transport};
use kermanich_proto::{BoxFuture, Fault, secrets::Certificate, secrets::Hidden};
use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256, SigningKey};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use serde_json::Value as Json;
use std::sync::{Arc, Mutex};

/// Asks the courier for a certificate with the broker's own name, for this PKCS #10 request.
pub type Courier = Arc<dyn Fn(Vec<u8>) -> BoxFuture<'static, Result<Certificate, Fault>> + Send + Sync>;

/// Keys of the machine's role.
pub struct Lent {
    pub id: String,
    pub secret: Hidden,
    pub session: Hidden,
}

const HOST: &str = "169.254.169.254";
const ROLES: &str = "/latest/meta-data/iam/security-credentials/";

fn no(e: String) -> Fault {
    Fault::new("NoProof", format!("this machine cannot say which role it has: {e}"))
}
/// Asks the metadata service of the machine.
async fn ask(t: &dyn Transport, method: &str, path: String, header: (&str, &str)) -> Result<Hidden, Fault> {
    let headers = vec![("host".to_owned(), HOST.to_owned()), (header.0.into(), header.1.into())];
    let r = Request { method: method.into(), path, headers, ..Default::default() };
    let a = t.send(HOST.into(), r).await.map_err(|e| no(e.to_string()).fix("is this a machine in AWS?"))?;
    match a.status {
        200 => Ok(Hidden::new(a.body)),
        404 => Err(Fault::new("NoRole", "this machine has no role in AWS")
            .fix("attach the instance profile that `kermanich cloud connect aws` named")),
        s => Err(no(format!("status {s}"))),
    }
}
fn text(h: &Hidden) -> String {
    String::from_utf8_lossy(h.reveal()).trim().to_owned()
}
/// The name of the role of this machine, and a token for the metadata service. That one is asked in its second
/// version, which wants a token first. A page or a program that can be brought to fetch an address does not get past
/// that.
pub async fn role(t: &dyn Transport) -> Result<(String, String), Fault> {
    let ttl = ("x-aws-ec2-metadata-token-ttl-seconds", "60");
    let token = text(&ask(t, "PUT", "/latest/api/token".into(), ttl).await?);
    let role = text(&ask(t, "GET", ROLES.into(), ("x-aws-ec2-metadata-token", &token)).await?);
    let role = role.lines().next().unwrap_or_default().trim().to_owned();
    let plain = |c: char| c.is_ascii_alphanumeric() || "+=,.@_-".contains(c);
    if role.is_empty() || !role.chars().all(plain) {
        return Err(no("no name of a role came back".into()));
    }
    Ok((role, token))
}
pub async fn machine(t: &dyn Transport) -> Result<Lent, Fault> {
    keys(t).await.map_err(|f| if f.code == "NoRole" { no(f.text).fix(f.fix) } else { f })
}
async fn keys(t: &dyn Transport) -> Result<Lent, Fault> {
    let (role, token) = role(t).await?;
    let keys = ask(t, "GET", format!("{ROLES}{role}"), ("x-aws-ec2-metadata-token", &token)).await?;
    let keys: Json =
        serde_json::from_slice(keys.reveal()).map_err(|_| no("an answer that cannot be read".into()))?;
    let get = |k: &str| {
        let t = keys[k].as_str().filter(|t| !t.is_empty());
        t.map(str::to_owned).ok_or_else(|| no(format!("the answer has no {k}")))
    };
    let hidden = |t: String| Hidden::new(t.into_bytes());
    Ok(Lent {
        id: get("AccessKeyId")?,
        secret: hidden(get("SecretAccessKey")?),
        session: hidden(get("Token")?),
    })
}

/// A key that was made in this process and never leaves it, and the certificate for it.
pub struct Papers {
    key: KeyPair,
    pub certificate: Vec<u8>,
    renew: u64,
}
impl Papers {
    pub fn sign(&self, text: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        self.key.sign(text)
    }
}
/// The newest papers. A certificate counts for an hour and is replaced after half of that.
pub struct Office {
    courier: Courier,
    clock: Clock,
    now: Mutex<Option<Arc<Papers>>>,
}
impl Office {
    pub fn new(courier: Courier, clock: Clock) -> Office {
        Office { courier, clock, now: Mutex::new(None) }
    }
    pub async fn papers(&self) -> Result<Arc<Papers>, Fault> {
        let now = (self.clock)();
        if let Some(p) = self.now.lock().unwrap().as_ref().filter(|p| now < p.renew) {
            return Ok(p.clone());
        }
        let bad =
            |e: &dyn std::fmt::Display| Fault::new("NoProof", format!("no key for the certificate: {e}"));
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| bad(&e))?;
        let csr = CertificateParams::default().serialize_request(&key).map_err(|e| bad(&e))?;
        let c = (self.courier)(csr.der().to_vec()).await?;
        let certificate = CertificateDer::from_pem_slice(c.chain.as_bytes()).map_err(|e| bad(&e))?.to_vec();
        let p = Arc::new(Papers { key, certificate, renew: c.from + c.until.saturating_sub(c.from) / 2 });
        *self.now.lock().unwrap() = Some(p.clone());
        Ok(p)
    }
}
