//! Signature Version 4 with a certificate instead of a secret, as IAM Roles Anywhere wants it: user guide, "The IAM
//! Roles Anywhere authentication signing process". Compared with aws/rolesanywhere-credential-helper
//! de6e086c9c08, `aws_signing_helper/signer.go` (`signRequest`, `BuildAuthorizationHeader`).
use crate::{Request, sign};
use base64::{Engine, engine::general_purpose::STANDARD};

const METHOD: &str = "AWS4-X509-ECDSA-SHA256";
pub const SERVICE: &str = "rolesanywhere";

/// The serial number of a certificate as a decimal number.
pub fn serial(der: &[u8]) -> Option<String> {
    let all = item(der, 0x30)?.0;
    let mut inside = item(all, 0x30)?.0;
    // The version, which every certificate of version 3 has.
    if inside.first() == Some(&0xa0) {
        inside = item(inside, 0xa0)?.1;
    }
    let number = item(inside, 0x02)?.0;
    if number.is_empty() || number[0] >= 0x80 {
        return None;
    }
    // Lowest digit first.
    let mut digits = vec![0u8];
    for b in number {
        let mut carry = u32::from(*b);
        for d in &mut digits {
            carry += u32::from(*d) * 256;
            *d = (carry % 10) as u8;
            carry /= 10;
        }
        while carry > 0 {
            digits.push((carry % 10) as u8);
            carry /= 10;
        }
    }
    Some(digits.iter().rev().map(|d| char::from(b'0' + d)).collect())
}
/// Content of the first item, which must have this tag, and what follows it.
fn item(b: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (&t, b) = b.split_first()?;
    let (&l, mut b) = b.split_first()?;
    let mut size = usize::from(l);
    if l >= 0x80 {
        let (long, rest) =
            b.split_at_checked(usize::from(l & 0x7f)).filter(|x| (1..=3).contains(&x.0.len()))?;
        size = long.iter().fold(0, |n, x| n << 8 | usize::from(*x));
        b = rest;
    }
    (t == tag).then(|| b.split_at_checked(size))?
}

/// Adds the date, the certificate and `Authorization`. `Host` must be there already. `key` gives an ECDSA signature
/// over SHA-256 in DER.
pub fn sign<E>(
    r: &mut Request,
    certificate: &[u8],
    region: &str,
    now_ms: u64,
    key: impl FnOnce(&[u8]) -> Result<Vec<u8>, E>,
) -> Result<(), Option<E>> {
    let serial = serial(certificate).ok_or(None)?;
    let time = sign::timestamp(now_ms);
    r.headers.push(("x-amz-date".into(), time.clone()));
    r.headers.push(("x-amz-x509".into(), STANDARD.encode(certificate)));
    let names = sign::names(r);
    let scope = format!("{}/{region}/{SERVICE}/aws4_request", &time[..8]);
    let text = to_sign(r, &names, &time, &scope);
    let signature: String = key(text.as_bytes()).map_err(Some)?.iter().map(|b| format!("{b:02x}")).collect();
    let names = names.join(";");
    r.headers.push((
        "authorization".into(),
        format!("{METHOD} Credential={serial}/{scope}, SignedHeaders={names}, Signature={signature}"),
    ));
    Ok(())
}
fn to_sign(r: &Request, names: &[String], time: &str, scope: &str) -> String {
    let body = sign::sha256(&r.body);
    format!(
        "{METHOD}\n{time}\n{scope}\n{}",
        sign::sha256(sign::canonical(r, names, SERVICE, &body).as_bytes())
    )
}

/// What a request says that was signed with a certificate. Nothing of it is proven.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub certificate: Vec<u8>,
    pub region: String,
    pub time: String,
    /// The text that was signed, and the signature in DER.
    pub text: String,
    pub signature: Vec<u8>,
}
pub fn shown(r: &Request) -> Option<Shown> {
    let a = r.header("authorization")?.strip_prefix(METHOD)?.trim_start();
    let part = |k: &str| a.split(',').find_map(|p| p.trim().strip_prefix(k)?.strip_prefix('='));
    let (id, scope) = part("Credential")?.split_once('/')?;
    let [_, region, SERVICE, "aws4_request"] = scope.split('/').collect::<Vec<_>>()[..] else { return None };
    let certificate = STANDARD.decode(r.header("x-amz-x509")?).ok()?;
    let names: Vec<String> = part("SignedHeaders")?.split(';').map(str::to_owned).collect();
    if serial(&certificate)? != id
        || !["host", "x-amz-date", "x-amz-x509"].iter().all(|n| names.iter().any(|m| m == n))
    {
        return None;
    }
    let time = r.header("x-amz-date")?.to_owned();
    let hex = part("Signature")?;
    let byte = |i: usize| hex.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok());
    let signature = (0..hex.len()).step_by(2).map(byte).collect::<Option<_>>()?;
    let text = to_sign(r, &names, &time, scope);
    Some(Shown { certificate, region: region.into(), time, text, signature })
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A certificate, as far as the serial number.
    fn with(serial: &[u8]) -> Vec<u8> {
        let wrap = |tag: u8, b: &[u8]| [&[tag, b.len() as u8], b].concat();
        wrap(0x30, &wrap(0x30, &[wrap(0xa0, &wrap(2, &[2])), wrap(2, serial)].concat()))
    }
    #[test]
    fn a_serial_number_is_decimal() {
        assert_eq!(serial(&with(&[0])).unwrap(), "0");
        assert_eq!(serial(&with(&[1, 0])).unwrap(), "256");
        assert_eq!(serial(&with(&[0, 0xff, 0xff, 0xff, 0xff])).unwrap(), "4294967295");
        assert_eq!(serial(&with(&[1, 0, 0, 0, 0, 0, 0, 0, 0])).unwrap(), "18446744073709551616");
        assert_eq!(serial(&with(&[0x80])), None);
        let whole = with(&[5]);
        assert!((0..whole.len()).all(|n| serial(&whole[..n]).is_none()));
    }
    #[test]
    fn a_changed_request_has_another_text() {
        let mut r = Request {
            method: "POST".into(),
            path: "/sessions".into(),
            body: b"{}".to_vec(),
            ..Default::default()
        };
        r.headers.push(("host".into(), "rolesanywhere.eu-central-1.amazonaws.com".into()));
        let mut signed = String::new();
        let key = |t: &[u8]| {
            signed = String::from_utf8_lossy(t).into_owned();
            Ok::<_, ()>(vec![1, 0xab])
        };
        sign(&mut r, &with(&[7]), "eu-central-1", 1_770_000_000_000, key).unwrap();
        let s = shown(&r).unwrap();
        assert!(s.text == signed && s.signature == [1, 0xab] && s.region == "eu-central-1");
        assert!(
            r.header("authorization")
                .unwrap()
                .starts_with("AWS4-X509-ECDSA-SHA256 Credential=7/20260202/eu-central-1/")
        );
        r.body = b"{ }".to_vec();
        assert_ne!(shown(&r).unwrap().text, signed);
    }
}
