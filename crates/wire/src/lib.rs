//! How to talk to AWS: signatures, three wire formats, and a transport that knows whether a request
//! was sent at all. No retries: repeating is the core's decision.
pub mod http;
pub mod sign;
pub mod x509;
pub mod xml;

use kermanich_proto::BoxFuture;
use serde_json::Value as Json;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Request {
    pub method: String,
    /// Encoded, without the query.
    pub path: String,
    /// Not encoded.
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}
impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    /// Path and query as they are sent.
    pub fn target(&self) -> String {
        let q: Vec<String> = self
            .query
            .iter()
            .map(|(k, v)| format!("{}={}", sign::encode(k, false), sign::encode(v, false)))
            .collect();
        if q.is_empty() { self.path.clone() } else { format!("{}?{}", self.path, q.join("&")) }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}
impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CallError {
    /// Nothing has left this machine, so nothing can have happened.
    #[error("not sent: {0}")]
    NotSent(String),
    /// It may have taken effect.
    #[error("no answer: {0}")]
    NoAnswer(String),
    #[error("{code}: {text}")]
    Aws { status: u16, code: String, text: String },
}
impl CallError {
    pub fn code(&self) -> &str {
        match self {
            CallError::Aws { code, .. } => code,
            _ => "",
        }
    }
}

/// Sends one request to a host and gives what came back, whatever its status.
pub trait Transport: Send + Sync {
    /// `host` is the name that was signed, such as `sts.eu-north-1.amazonaws.com`.
    fn send(&self, host: String, r: Request) -> BoxFuture<'_, Result<Response, CallError>>;
    /// True if nothing that is sent can reach AWS.
    fn is_simulation(&self) -> bool;
}

/// Host name and the region that a service signs with. From the endpoint rules in AWS's public API
/// models; IAM and Route 53 have one address for the whole world.
pub fn host(service: &str, region: &str) -> (String, String) {
    match service {
        "iam" | "route53" => (format!("{service}.amazonaws.com"), "us-east-1".into()),
        "ce" => ("ce.us-east-1.amazonaws.com".into(), "us-east-1".into()),
        // Three regions answer for all of them (Billing user guide, "Price List Query API endpoints").
        "pricing" => {
            let near = match region.split('-').next() {
                Some("eu" | "il" | "me" | "af") => "eu-central-1",
                Some("ap") => "ap-south-1",
                _ => "us-east-1",
            };
            (format!("api.pricing.{near}.amazonaws.com"), near.into())
        }
        // `rolesanywhere` as well: endpoints and quotas in the AWS General Reference.
        s => (format!("{s}.{region}.amazonaws.com"), region.into()),
    }
}

/// Which wire format a call uses.
#[derive(Clone)]
pub enum Body<'a> {
    /// `X-Amz-Target` and JSON. `version` is 1.0 or 1.1.
    Json { target: &'a str, version: &'a str, body: Json },
    /// `Action=…&Version=…`, answers in XML.
    Form { action: &'a str, version: &'a str, fields: Vec<(String, String)> },
    /// Path and query, XML or nothing as the body.
    Rest {
        method: &'a str,
        path: String,
        query: Vec<(String, String)>,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
}

pub fn request(b: Body) -> Request {
    let post = |kind: String, more: Vec<(String, String)>, body: Vec<u8>| {
        let mut headers = vec![("content-type".to_owned(), kind)];
        headers.extend(more);
        Request { method: "POST".into(), path: "/".into(), query: vec![], headers, body }
    };
    match b {
        Body::Json { target, version, body } => post(
            format!("application/x-amz-json-{version}"),
            vec![("x-amz-target".into(), target.into())],
            body.to_string().into_bytes(),
        ),
        Body::Form { action, version, fields } => {
            let mut all = vec![("Action".to_owned(), action.to_owned()), ("Version".into(), version.into())];
            all.extend(fields);
            let all: Vec<String> = all
                .iter()
                .map(|(k, v)| format!("{}={}", sign::encode(k, false), sign::encode(v, false)))
                .collect();
            post(
                "application/x-www-form-urlencoded; charset=utf-8".into(),
                vec![],
                all.join("&").into_bytes(),
            )
        }
        Body::Rest { method, path, query, headers, body } => {
            Request { method: method.into(), path, query, headers, body }
        }
    }
}

/// The error in an answer, in any of the formats. An answer that cannot be read is an error without
/// a code, and nobody may conclude anything from it.
pub fn failure(r: &Response) -> CallError {
    let text = String::from_utf8_lossy(&r.body);
    let short = |s: &str| s.rsplit('#').next().unwrap_or(s).split(':').next().unwrap_or(s).to_owned();
    let (code, message) = if text.trim_start().starts_with('<') {
        match xml::parse(&text) {
            Ok(x) => {
                let e = x.find("Error").unwrap_or(&x);
                (e.text("Code"), e.text("Message"))
            }
            Err(_) => Default::default(),
        }
    } else {
        let j: Json = serde_json::from_str(&text).unwrap_or(Json::Null);
        let get = |k: &[&str]| k.iter().find_map(|k| j[*k].as_str()).unwrap_or_default().to_owned();
        let code = r.header("x-amzn-errortype").map_or_else(|| get(&["__type", "code"]), str::to_owned);
        // SQS names the code that its older format had.
        let code =
            r.header("x-amzn-query-error").and_then(|q| q.split(';').next()).map_or(code, str::to_owned);
        (short(&code), get(&["message", "Message"]))
    };
    CallError::Aws { status: r.status, code, text: message }
}
