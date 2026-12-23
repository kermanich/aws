//! The account as an HTTP server, and a few addresses below `/_sim/` for test scripts.
use crate::{Aws, HOUR};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use kermanich_aws_wire::{Request, Response};
use serde_json::{Value as Json, json};
use std::{convert::Infallible, net::SocketAddr};
use tokio::net::TcpListener;

/// Serves until the task is dropped. Gives the address that it listens on.
pub async fn serve(aws: Aws, at: SocketAddr) -> std::io::Result<SocketAddr> {
    let l = TcpListener::bind(at).await?;
    let at = l.local_addr()?;
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = l.accept().await else { continue };
            let aws = aws.clone();
            tokio::spawn(async move {
                let one = service_fn(move |q| answer(aws.clone(), q));
                // An error here is a connection that the simulation cut off on purpose.
                let _ = http1::Builder::new().serve_connection(TokioIo::new(s), one).await;
            });
        }
    });
    Ok(at)
}
async fn answer(aws: Aws, q: hyper::Request<Incoming>) -> Result<hyper::Response<Full<Bytes>>, Cut> {
    let (head, body) = q.into_parts();
    let body = body.collect().await.map_err(|_| Cut)?.to_bytes().to_vec();
    let query = head.uri.query().unwrap_or_default();
    let query = query.split('&').filter(|p| !p.is_empty()).map(|p| p.split_once('=').unwrap_or((p, "")));
    let r = Request {
        method: head.method.to_string(),
        path: head.uri.path().into(),
        query: query.map(|(k, v)| (crate::decode(k), crate::decode(v))).collect(),
        headers: head
            .headers
            .iter()
            .map(|(k, v)| (k.to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
            .collect(),
        body,
    };
    let a = match r.path.strip_prefix("/_sim/") {
        Some(what) => Response {
            status: 200,
            headers: vec![],
            body: control(&aws, what, &r.body).to_string().into_bytes(),
        },
        None => aws.handle(&r).map_err(|_| Cut)?,
    };
    let mut out = hyper::Response::builder().status(a.status);
    for (k, v) in &a.headers {
        out = out.header(k, v);
    }
    out.body(Full::new(a.body.into())).map_err(|_| Cut)
}
/// The connection ends without an answer.
#[derive(Debug)]
struct Cut;
impl std::fmt::Display for Cut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cut off")
    }
}
impl std::error::Error for Cut {}
impl From<Infallible> for Cut {
    fn from(_: Infallible) -> Cut {
        Cut
    }
}

/// What a person at the console would do.
fn control(aws: &Aws, what: &str, body: &[u8]) -> Json {
    let j: Json = serde_json::from_slice(body).unwrap_or_default();
    let t = |k: &str| j[k].as_str().unwrap_or_default().to_owned();
    match what {
        "make" => match aws.make(&t("region"), &t("kind"), j["model"].clone()) {
            Ok(id) => json!({"id": id}),
            Err(e) => json!({"error": e}),
        },
        "edit" => {
            let done = aws.edit(&t("region"), &t("kind"), &t("id"), |m| {
                if let Ok(new) = crate::apply_patch(m, &j["patch"]) {
                    *m = new;
                }
            });
            json!({"done": done})
        }
        "objects" => {
            let all = aws.objects();
            Json::Array(all.iter().map(|o| json!({"kind": o.kind, "region": o.region, "id": o.id, "model": o.model, "by_aws": o.by_aws})).collect())
        }
        "log" => {
            let all = aws.log();
            Json::Array(all.iter().map(|e| json!({"at": e.at, "region": e.region, "api": e.api, "action": e.action, "who": e.who, "status": e.status, "kind": e.kind, "identifier": e.identifier})).collect())
        }
        "backups" => json!(aws.automated_backups()),
        // As a person who applies a file of CloudFormation, or deletes the stack.
        "stack" => match aws.apply_stack(&t("region"), &t("name"), &j["file"]) {
            Ok(()) => json!({}),
            Err(e) => json!({"error": e}),
        },
        "delete-stack" => json!({"done": aws.delete_stack(&t("name"))}),
        "files" => json!(aws.files(&t("bucket"))),
        "put" => {
            aws.put_file(&t("bucket"), &t("key"), t("body").as_bytes());
            json!({})
        }
        "settings" => {
            aws.settings(|s| {
                let f = |k: &str, to: &mut f64| *to = j[k].as_f64().unwrap_or(*to);
                f("lose_answer", &mut s.lose_answer);
                f("lose_request", &mut s.lose_request);
                f("server_error", &mut s.server_error);
                f("partial", &mut s.partial);
                f("rate", &mut s.rate);
                f("slow", &mut s.slow);
            });
            json!({})
        }
        "now" => json!({"now": (aws.clock)(), "hour": HOUR}),
        _ => json!({"error": "unknown"}),
    }
}
