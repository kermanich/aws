//! The real transport: HTTP/1.1, TLS to AWS, plain text only to this machine.
use crate::{CallError, Request, Response, Transport};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1::{self, SendRequest};
use hyper_util::rt::TokioIo;
use kermanich_proto::BoxFuture;
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::net::TcpStream;

const CONNECT: Duration = Duration::from_secs(10);
const ANSWER: Duration = Duration::from_secs(60);
const LARGEST: usize = 64 << 20;
/// AWS closes idle connections itself, some services after 20 seconds.
const IDLE: Duration = Duration::from_secs(8);

type Sender = SendRequest<Full<Bytes>>;
pub struct Http {
    /// Plain text goes to this one address, whatever host is named. `None`: TLS to AWS.
    plain: Option<(String, u16)>,
    simulated: bool,
    tls: Option<tokio_rustls::TlsConnector>,
    idle: Mutex<HashMap<String, Vec<(Sender, Instant)>>>,
}
impl Http {
    /// Talks to AWS itself.
    pub fn real() -> Result<Http, String> {
        let mut roots = rustls::RootCertStore::empty();
        for c in rustls_native_certs::load_native_certs().certs {
            let _ = roots.add(c); // One damaged certificate does not spoil the others.
        }
        if roots.is_empty() {
            return Err("this system has no root certificates. Install the package ca-certificates".into());
        }
        // The other provider has post-quantum key exchange but needs a C build. AWS accepts both.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Http { plain: None, simulated: false, tls: Some(Arc::new(config).into()), idle: Mutex::default() })
    }
    /// Talks to the metadata service that each machine in AWS has, and to nothing else.
    pub fn metadata() -> Http {
        let plain = Some(("169.254.169.254".into(), 80));
        Http { plain, simulated: false, tls: None, idle: Mutex::default() }
    }
    /// Talks to a simulation. Only an address of this machine counts as one, so a setting cannot
    /// make a real account look like a simulation.
    pub fn simulation(url: &str) -> Result<Http, String> {
        let bad = || {
            format!(
                "`{url}` is no simulation: it must be http:// and an address of this machine, such as http://127.0.0.1:7700"
            )
        };
        let rest = url.strip_prefix("http://").ok_or_else(bad)?.trim_end_matches('/');
        let (ip, port) = rest.rsplit_once(':').ok_or_else(bad)?;
        let local = ip.trim_matches(['[', ']']).parse::<IpAddr>().is_ok_and(|i| i.is_loopback());
        let port = port.parse().ok().filter(|_| local).ok_or_else(bad)?;
        Ok(Http { plain: Some((ip.into(), port)), simulated: true, tls: None, idle: Mutex::default() })
    }

    async fn connect(&self, host: &str) -> Result<Sender, CallError> {
        let not = |e: &dyn std::fmt::Display| CallError::NotSent(format!("{host}: {e}"));
        let (to, port) = self.plain.clone().unwrap_or_else(|| (host.into(), 443));
        let tcp = tokio::time::timeout(CONNECT, TcpStream::connect((to.trim_matches(['[', ']']), port)))
            .await
            .map_err(|_| not(&"no connection within 10 s"))?
            .map_err(|e| not(&e))?;
        let _ = tcp.set_nodelay(true);
        let Some(tls) = &self.tls else { return Self::shake(TokioIo::new(tcp)).await.map_err(|e| not(&e)) };
        let name = rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(|e| not(&e))?;
        let s = tokio::time::timeout(CONNECT, tls.connect(name, tcp))
            .await
            .map_err(|_| not(&"no TLS within 10 s"))?
            .map_err(|e| not(&e))?;
        Self::shake(TokioIo::new(s)).await.map_err(|e| not(&e))
    }
    async fn shake<S>(io: S) -> hyper::Result<Sender>
    where
        S: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
    {
        let (sender, connection) = http1::handshake(io).await?;
        tokio::spawn(connection);
        Ok(sender)
    }
    fn waiting(&self, host: &str) -> Option<Sender> {
        let mut all = self.idle.lock().unwrap();
        let list = all.get_mut(host)?;
        while let Some((s, at)) = list.pop() {
            if at.elapsed() < IDLE && s.is_ready() {
                return Some(s);
            }
        }
        None
    }
}
impl Transport for Http {
    fn send(&self, host: String, r: Request) -> BoxFuture<'_, Result<Response, CallError>> {
        Box::pin(async move {
            let mut q = hyper::Request::builder().method(r.method.as_str()).uri(r.target());
            for (k, v) in &r.headers {
                q = q.header(k, v);
            }
            let body = Full::new(Bytes::from(r.body));
            let q = q.body(body).map_err(|e| CallError::NotSent(e.to_string()))?;
            let mut waiting = self.waiting(&host);
            let mut q = Some(q);
            let (mut sender, answer) = loop {
                let old = waiting.is_some();
                let mut s = match waiting.take() {
                    Some(s) => s,
                    None => self.connect(&host).await?,
                };
                let q_now = q.take().expect("it is put back before each turn");
                match tokio::time::timeout(ANSWER, s.try_send_request(q_now)).await {
                    Err(_) => return Err(CallError::NoAnswer("nothing within 60 s".into())),
                    Ok(Ok(a)) => break (s, a),
                    // The request comes back only if not one byte of it was written.
                    Ok(Err(mut e)) => match e.take_message() {
                        Some(back) if old => q = Some(back),
                        Some(_) => return Err(CallError::NotSent(e.into_error().to_string())),
                        None => return Err(CallError::NoAnswer(e.into_error().to_string())),
                    },
                }
            };
            let status = answer.status().as_u16();
            let text = |v: &hyper::header::HeaderValue| String::from_utf8_lossy(v.as_bytes()).into_owned();
            let headers = answer.headers().iter().map(|(k, v)| (k.to_string(), text(v))).collect();
            let body = tokio::time::timeout(ANSWER, Limited::new(answer.into_body(), LARGEST).collect())
                .await
                .map_err(|_| CallError::NoAnswer("the answer did not end within 60 s".into()))?
                .map_err(|e| CallError::NoAnswer(e.to_string()))?;
            if sender.ready().await.is_ok() {
                self.idle.lock().unwrap().entry(host).or_default().push((sender, Instant::now()));
            }
            Ok(Response { status, headers, body: body.to_bytes().to_vec() })
        })
    }
    fn is_simulation(&self) -> bool {
        self.simulated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A fresh key for each connection and a cipher that proves that nothing was changed: ECDHE with AES-GCM or
    /// ChaCha20-Poly1305 for TLS 1.2, and the ones of TLS 1.3, which has no others.
    #[test]
    fn only_sound_ciphers_are_offered() {
        const SOUND: [u16; 9] = [0xc02b, 0xc02c, 0xc02f, 0xc030, 0xcca8, 0xcca9, 0x1301, 0x1302, 0x1303];
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        assert!(!provider.cipher_suites.is_empty());
        for s in &provider.cipher_suites {
            assert!(SOUND.contains(&u16::from(s.suite())), "{:?}", s.suite());
        }
    }
    #[test]
    fn only_this_machine_is_a_simulation() {
        for ok in ["http://127.0.0.1:7700", "http://127.0.0.1:7700/", "http://[::1]:80"] {
            assert!(Http::simulation(ok).is_ok_and(|h| h.is_simulation()), "{ok}");
        }
        for no in [
            "https://127.0.0.1:443",
            "http://cloudcontrolapi.eu-north-1.amazonaws.com:80",
            "http://localhost:80",
            "http://10.0.0.1:80",
            "http://127.0.0.1.example.com:80",
            "http://127.0.0.1",
            "http://user@127.0.0.1:80",
        ] {
            assert!(Http::simulation(no).is_err(), "{no}");
        }
    }
    #[tokio::test]
    async fn knows_whether_a_request_was_sent() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let h = Http::simulation(&url).unwrap();
        let r = || Request {
            method: "GET".into(),
            path: "/".into(),
            headers: vec![("host".into(), "x".into())],
            ..Default::default()
        };
        // Takes the request and hangs up.
        let t = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let (mut s, _) = l.accept().await.unwrap();
            let _ = s.read(&mut [0; 100]).await;
        });
        assert!(matches!(h.send("x".into(), r()).await, Err(CallError::NoAnswer(_))));
        t.await.unwrap();
        assert!(matches!(h.send("x".into(), r()).await, Err(CallError::NotSent(_))));
    }
}
