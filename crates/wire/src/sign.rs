//! AWS Signature Version 4, as described in the IAM user guide, "Create a signed AWS API request".
//! Tested against AWS's own examples, and against botocore (see `tests/boto` of the simulation).
use crate::Request;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

/// Keys as they were lent. Never printed.
pub struct Keys<'a> {
    pub id: &'a str,
    pub secret: &'a [u8],
    pub session: &'a [u8],
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}
pub fn sha256(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}
fn mac(key: &[u8], text: &str) -> Vec<u8> {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes keys of any length");
    m.update(text.as_bytes());
    m.finalize().into_bytes().to_vec()
}
/// `20261220T003000Z`
pub fn timestamp(now_ms: u64) -> String {
    let t = jiff::Timestamp::from_millisecond(now_ms as i64).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    t.strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// Everything except letters, digits and `-._~` as `%XX`.
pub fn encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            b'/' if keep_slash => out.push('/'),
            _ => out += &format!("%{b:02X}"),
        }
    }
    out
}

/// What is signed: method, path, query, the named headers and the hash of the body.
pub(crate) fn canonical(r: &Request, names: &[String], service: &str, body_hash: &str) -> String {
    // S3 signs the path as it is sent, all others encode it once more.
    let path = if service == "s3" { r.path.clone() } else { encode(&r.path, true) };
    let mut query: Vec<(String, String)> =
        r.query.iter().map(|(k, v)| (encode(k, false), encode(v, false))).collect();
    query.sort();
    let query: Vec<String> = query.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
    let headers: String = names
        .iter()
        .map(|n| {
            let all: Vec<String> = r
                .headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(n))
                .map(|(_, v)| v.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect();
            format!("{n}:{}\n", all.join(","))
        })
        .collect();
    format!("{}\n{path}\n{}\n{headers}\n{}\n{body_hash}", r.method, query.join("&"), names.join(";"))
}
fn signature(secret: &[u8], canonical: &str, time: &str, region: &str, service: &str) -> String {
    let day = &time[..8];
    let text = format!(
        "AWS4-HMAC-SHA256\n{time}\n{day}/{region}/{service}/aws4_request\n{}",
        sha256(canonical.as_bytes())
    );
    let key = [b"AWS4", secret].concat();
    let key = mac(&mac(&mac(&mac(&key, day), region), service), "aws4_request");
    hex(&mac(&key, &text))
}

/// All headers, as they are signed.
pub(crate) fn names(r: &Request) -> Vec<String> {
    let mut names: Vec<String> = r.headers.iter().map(|(k, _)| k.to_lowercase()).collect();
    names.sort();
    names.dedup();
    names
}

/// Adds the date, the session token and `Authorization`. `Host` must be there already.
pub fn sign(r: &mut Request, keys: &Keys, region: &str, service: &str, now_ms: u64) {
    let time = timestamp(now_ms);
    let hash = sha256(&r.body);
    r.headers.push(("x-amz-date".into(), time.clone()));
    if service == "s3" {
        r.headers.push(("x-amz-content-sha256".into(), hash.clone()));
    }
    if !keys.session.is_empty() {
        r.headers.push(("x-amz-security-token".into(), String::from_utf8_lossy(keys.session).into()));
    }
    let names = names(r);
    let sig = signature(keys.secret, &canonical(r, &names, service, &hash), &time, region, service);
    let scope = format!("{}/{region}/{service}/aws4_request", &time[..8]);
    let names = names.join(";");
    r.headers.push((
        "authorization".into(),
        format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={sig}", keys.id),
    ));
}

/// What a signed request says about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    pub key_id: String,
    pub region: String,
    pub service: String,
    pub time: String,
    pub session: String,
    names: Vec<String>,
    signature: String,
}
/// Reads the claim. Only `fits` proves it.
pub fn claim(r: &Request) -> Option<Claim> {
    let a = r.header("authorization")?.strip_prefix("AWS4-HMAC-SHA256 ")?;
    let part = |k: &str| a.split(',').find_map(|p| p.trim().strip_prefix(k)?.strip_prefix('='));
    let scope: Vec<&str> = part("Credential")?.split('/').collect();
    let [id, _day, region, service, "aws4_request"] = scope[..] else { return None };
    Some(Claim {
        key_id: id.into(),
        region: region.into(),
        service: service.into(),
        time: r.header("x-amz-date")?.into(),
        session: r.header("x-amz-security-token").unwrap_or_default().into(),
        names: part("SignedHeaders")?.split(';').map(str::to_owned).collect(),
        signature: part("Signature")?.into(),
    })
}
pub fn fits(r: &Request, c: &Claim, secret: &[u8]) -> bool {
    let hash = r.header("x-amz-content-sha256").map_or_else(|| sha256(&r.body), str::to_owned);
    // A body that does not fit its own hash is refused as well.
    let body = !hash.bytes().all(|b| b.is_ascii_hexdigit()) || hash == sha256(&r.body);
    let time = c.time.len() == 16 && c.time.is_ascii();
    body && time
        && signature(secret, &canonical(r, &c.names, &c.service, &hash), &c.time, &c.region, &c.service)
            == c.signature
}

#[cfg(test)]
mod tests {
    use super::*;
    const SECRET: &[u8] = b"wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
    fn request(method: &str, host: &str, headers: &[(&str, &str)]) -> Request {
        let mut all = vec![("host".to_owned(), host.to_owned())];
        all.extend(headers.iter().map(|(a, b)| ((*a).into(), (*b).into())));
        Request { method: method.into(), path: "/".into(), query: vec![], headers: all, body: vec![] }
    }
    /// "get-vanilla" and others of the test suite that AWS published for version 4.
    #[test]
    fn examples_of_aws() {
        let now = jiff::civil::datetime(2015, 8, 30, 12, 36, 0, 0)
            .to_zoned(jiff::tz::TimeZone::UTC)
            .unwrap()
            .timestamp()
            .as_millisecond() as u64;
        let keys = Keys { id: "AKIDEXAMPLE", secret: SECRET, session: b"" };
        let mut r = request("GET", "example.amazonaws.com", &[]);
        sign(&mut r, &keys, "us-east-1", "service", now);
        let a = r.header("authorization").unwrap();
        assert!(
            a.ends_with("Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"),
            "{a}"
        );
        let mut r = request("GET", "example.amazonaws.com", &[]);
        r.query = vec![("Param2".into(), "value2".into()), ("Param1".into(), "value1".into())];
        sign(&mut r, &keys, "us-east-1", "service", now);
        let a = r.header("authorization").unwrap();
        assert!(
            a.ends_with("Signature=b97d918cfa904a5beff61c982a1b6f458b799221646efd99d3219ec94cdf2500"),
            "{a}"
        );
    }
    #[test]
    fn a_changed_request_does_not_fit() {
        let keys = Keys { id: "K", secret: b"s", session: b"t" };
        for service in ["s3", "rds"] {
            let mut r = request("POST", "h", &[("content-type", "x  y")]);
            (r.path, r.body) = ("/a%20b/c".into(), b"body".to_vec());
            sign(&mut r, &keys, "eu-north-1", service, 1_770_000_000_000);
            let c = claim(&r).unwrap();
            assert!(
                fits(&r, &c, b"s") && c.service == service && c.region == "eu-north-1" && c.session == "t"
            );
            assert!(!fits(&r, &c, b"other"));
            let mut x = r.clone();
            x.body = b"other".to_vec();
            assert!(!fits(&x, &c, b"s"));
            let mut x = r.clone();
            x.path = "/a".into();
            assert!(!fits(&x, &c, b"s"));
        }
    }
}
