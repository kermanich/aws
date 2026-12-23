//! An AWS account that exists only in memory.
//!
//! It follows AWS's public documentation, API models and type schemas, and not what our engine
//! expects. `SOURCES.md` names the source of each behaviour, and says where there was none and we
//! had to choose. Nothing here uses the type package or the engine.
mod anywhere;
mod asks;
mod control;
mod ec2;
mod elb;
pub mod http;
mod iam;
mod kms;
mod patch;
mod policy;
mod price;
mod rds;
mod s3;
mod schema;
mod stack;
mod tags;
mod types;

use fastrand::Rng;
use kermanich_aws_wire::{CallError, Request, Response, Transport, sign, xml::Xml};
use kermanich_proto::BoxFuture;
pub use patch::apply as apply_patch;
use serde_json::{Value as Json, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Arc, Mutex, OnceLock},
};

pub const SECOND: u64 = 1000;
pub const HOUR: u64 = 3600 * SECOND;

/// How the account behaves. All chances are between 0 and 1.
#[derive(Clone, Debug)]
pub struct Settings {
    pub account: String,
    pub seed: u64,
    /// Longest time in ms until a reading shows a change, and until a list does.
    pub read_lag: u64,
    pub list_lag: u64,
    /// Time until a new role can be used by other services.
    pub role_lag: u64,
    /// Calls a second for each API group and region before "slower".
    pub rate: f64,
    /// Factor on the time that operations take.
    pub slow: f64,
    /// The request took effect, but the answer is lost.
    pub lose_answer: f64,
    /// The request never arrived.
    pub lose_request: f64,
    /// An error 500 or 503 without any effect.
    pub server_error: f64,
    /// A create makes the object and then reports a failure.
    pub partial: f64,
    /// Open databases in one account. AWS's own default is 40.
    pub databases: usize,
    /// Refuse signatures that are more than 15 minutes off. Not possible with a fast clock.
    pub check_time: bool,
    /// Role of the machine that asks the metadata service.
    pub machine_role: Option<String>,
    /// So many of the last calls are remembered.
    pub log: usize,
}
impl Default for Settings {
    fn default() -> Self {
        Settings {
            account: "123456789012".into(),
            seed: 1,
            read_lag: 2 * SECOND,
            list_lag: 10 * SECOND,
            role_lag: 8 * SECOND,
            rate: 20.0,
            slow: 1.0,
            lose_answer: 0.0,
            lose_request: 0.0,
            server_error: 0.0,
            partial: 0.0,
            databases: 40,
            machine_role: None,
            check_time: false,
            log: 1_000_000,
        }
    }
}

/// One thing in the account.
#[derive(Clone, Debug)]
pub struct Object {
    pub kind: String,
    /// `global` for IAM and Route 53.
    pub region: String,
    pub id: String,
    /// Everything that was ever set, also what nobody can read back.
    pub model: Json,
    /// What readers still see, and until when.
    before: Option<(Option<Json>, u64)>,
    /// Lists do not show it earlier.
    listed_from: u64,
    pub made: u64,
    /// Set by AWS, such as the default security group of a VPC.
    pub by_aws: bool,
}
/// Something that is gone, but that lists may still show.
struct Gone {
    object: Object,
    read_until: u64,
    list_until: u64,
}
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Who {
    User { name: String, policies: Vec<Json> },
    Session { role: String, name: String, expires: u64 },
}
#[derive(Clone)]
struct Key {
    secret: String,
    session: String,
    who: Who,
}
/// What was called, as the account's own log shows it.
#[derive(Clone, Debug)]
pub struct Entry {
    pub at: u64,
    pub region: String,
    pub api: String,
    pub action: String,
    /// User or session name.
    pub who: String,
    pub status: u16,
    pub kind: String,
    pub identifier: String,
}

pub(crate) struct World {
    pub set: Settings,
    pub rng: Rng,
    pub objects: BTreeMap<(String, String, String), Object>,
    gone: Vec<Gone>,
    requests: BTreeMap<String, control::Progress>,
    tokens: HashMap<(String, String), control::Token>,
    keys: HashMap<String, Key>,
    buckets: BTreeMap<String, s3::Content>,
    backups: Vec<rds::Backup>,
    rows: BTreeMap<String, Json>,
    queue_gone: HashMap<(String, String), u64>,
    buckets_tokens: HashMap<(String, String), (f64, u64)>,
    stacks: BTreeMap<String, stack::Stack>,
    pub log: VecDeque<Entry>,
}

type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;
/// The account. Cloning gives another handle to the same one.
#[derive(Clone)]
pub struct Aws {
    world: Arc<Mutex<World>>,
    pub clock: Clock,
}

/// An error as AWS words it.
#[derive(Clone, Debug)]
pub(crate) struct Fail {
    pub status: u16,
    pub code: String,
    pub text: String,
}
pub(crate) fn fail<T>(status: u16, code: &str, text: impl Into<String>) -> Result<T, Fail> {
    Err(Fail { status, code: code.into(), text: text.into() })
}
/// Everything that a service needs to know about one call.
pub(crate) struct Call<'a> {
    pub now: u64,
    pub region: String,
    pub who: Who,
    pub request: &'a Request,
    pub form: BTreeMap<String, String>,
    pub json: Json,
}
pub(crate) enum Answer {
    Json(&'static str, Json),
    /// Action and namespace, for the `…Response` around it.
    Query(String, &'static str, Vec<Xml>),
    Raw(Response),
}

fn schemas() -> &'static BTreeMap<String, Json> {
    static S: OnceLock<BTreeMap<String, Json>> = OnceLock::new();
    S.get_or_init(|| {
        let from = kermanich_aws_types::default_schemas();
        kermanich_aws_types::schemas(&from).unwrap_or_else(|e| panic!("{e}"))
    })
}
pub(crate) fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        let hex = b.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        match (b[i], hex) {
            (b'%', Some(x)) => {
                out.push(x);
                i += 2;
            }
            (b'+', _) => out.push(b' '),
            (c, _) => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Aws {
    pub fn new(set: Settings, clock: impl Fn() -> u64 + Send + Sync + 'static) -> Aws {
        let world = World {
            rng: Rng::with_seed(set.seed),
            set,
            objects: BTreeMap::new(),
            gone: vec![],
            requests: BTreeMap::new(),
            tokens: HashMap::new(),
            keys: HashMap::new(),
            buckets: BTreeMap::new(),
            backups: vec![],
            rows: BTreeMap::new(),
            queue_gone: HashMap::new(),
            buckets_tokens: HashMap::new(),
            stacks: BTreeMap::new(),
            log: VecDeque::new(),
        };
        Aws { world: Arc::new(Mutex::new(world)), clock: Arc::new(clock) }
    }
    fn with<T>(&self, f: impl FnOnce(&mut World, u64) -> T) -> T {
        let now = (self.clock)();
        let mut w = self.world.lock().unwrap_or_else(|e| e.into_inner());
        w.advance(now);
        f(&mut w, now)
    }

    // ---- what a person with the console does; the tests use it ----

    /// A long-lived key of a user with these policies.
    pub fn add_user(&self, name: &str, key_id: &str, secret: &str, policies: Vec<Json>) {
        let who = Who::User { name: name.into(), policies };
        let key = Key { secret: secret.into(), session: String::new(), who };
        self.with(|w, _| w.keys.insert(key_id.into(), key));
    }
    /// Users and roles as `CUT3.md` tells a person to make them. Their keys are no secrets.
    pub fn add_roles(&self) -> Result<(), String> {
        let account = self.world.lock().unwrap().set.account.clone();
        let all = json!({"Statement": [{"Effect": "Allow", "Action": "*"}]});
        self.add_user("hand", "AKIAHAND", "hand", vec![all.clone()]);
        let assume = json!({"Statement": [{"Effect": "Allow", "Action": "sts:AssumeRole"}]});
        self.add_user("broker", "AKIABROKER", "broker", vec![assume]);
        let trust = json!({"Statement": [{"Effect": "Allow", "Principal": {"AWS": format!("arn:aws:iam::{account}:user/broker")}, "Action": "sts:AssumeRole"}]});
        let reads = json!({"Statement": [{"Effect": "Allow", "Action": ["*:Get*", "*:List*", "*:Describe*", "iam:Simulate*", "tag:Get*"]}]});
        for (name, policy) in [("kermanich-reader", reads), ("kermanich-writer", all)] {
            let m = json!({"RoleName": name, "AssumeRolePolicyDocument": trust, "Policies": [{"PolicyName": "all", "PolicyDocument": policy}]});
            self.make("global", types::ROLE, m)?;
        }
        Ok(())
    }
    /// The keys of its role that this instance gets from its metadata service: ID, secret and session token.
    pub fn login_of(&self, instance: &str, role: &str) -> (String, String, String) {
        self.with(|w, now| {
            let l = iam::lent(w, now, role, instance, 6 * 3600);
            (l.id, l.secret, l.session)
        })
    }
    pub fn settings(&self, f: impl FnOnce(&mut Settings)) {
        self.with(|w, _| f(&mut w.set));
    }
    /// Makes an object at once, without rights, lag or failures.
    pub fn make(&self, region: &str, kind: &str, model: Json) -> Result<String, String> {
        self.with(|w, now| {
            let id = w.create(region, kind, model, now).map_err(|e| format!("{}: {}", e.code, e.text))?;
            let key = (types::place(kind, region), kind.to_owned(), id.clone());
            if let Some(o) = w.objects.get_mut(&key) {
                (o.before, o.listed_from) = (None, now);
            }
            types::settled(w, &types::place(kind, region), kind, &id, "CREATE");
            Ok(id)
        })
    }
    /// Changes an object directly. Everybody sees it at once.
    pub fn edit(&self, region: &str, kind: &str, id: &str, f: impl FnOnce(&mut Json)) -> bool {
        self.with(|w, _| {
            let o = w.objects.get_mut(&(types::place(kind, region), kind.to_owned(), id.to_owned()));
            o.map(|o| f(&mut o.model)).is_some()
        })
    }
    /// Deletes an object directly, whatever depends on it.
    pub fn erase(&self, region: &str, kind: &str, id: &str) -> bool {
        self.with(|w, _| {
            w.objects.remove(&(types::place(kind, region), kind.to_owned(), id.to_owned())).is_some()
        })
    }
    /// The truth, without lag.
    pub fn objects(&self) -> Vec<Object> {
        self.with(|w, _| w.objects.values().cloned().collect())
    }
    pub fn log(&self) -> Vec<Entry> {
        self.with(|w, _| w.log.iter().cloned().collect())
    }
    /// Puts a row into a database, and a file into a bucket.
    pub fn put_row(&self, database: &str, row: Json) {
        self.with(|w, _| w.rows.insert(database.into(), row));
    }
    pub fn row(&self, database: &str) -> Option<Json> {
        self.with(|w, _| w.rows.get(database).cloned())
    }
    pub fn put_file(&self, bucket: &str, key: &str, body: &[u8]) {
        self.with(|w, now| s3::put(w, bucket, key, body.to_vec(), now));
    }
    /// Files, versions and delete markers in a bucket.
    pub fn files(&self, bucket: &str) -> usize {
        self.with(|w, _| w.buckets.get(bucket).map_or(0, s3::Content::len))
    }
    pub fn automated_backups(&self) -> usize {
        self.with(|w, _| w.backups.len())
    }

    /// One request, from the signature to the answer. `Err`: nothing comes back.
    pub fn handle(&self, r: &Request) -> Result<Response, CallError> {
        self.with(|w, now| w.handle(r, now))
    }
}

impl World {
    /// Brings everything up to now: requests that are done, things that lag no longer.
    fn advance(&mut self, now: u64) {
        control::finish(self, now);
        rds::due(self, now);
        ec2::due(self, now);
        self.gone.retain(|g| g.list_until > now || g.read_until > now);
    }
    pub(crate) fn chance(&mut self, p: f64) -> bool {
        p > 0.0 && self.rng.f64() < p
    }
    pub(crate) fn lag(&mut self, longest: u64) -> u64 {
        if longest == 0 { 0 } else { self.rng.u64(0..=longest) }
    }
    fn handle(&mut self, r: &Request, now: u64) -> Result<Response, CallError> {
        if self.chance(self.set.lose_request) {
            return Err(CallError::NoAnswer("the connection was closed".into()));
        }
        let claim = sign::claim(r);
        let api = claim.as_ref().map_or_else(String::new, |c| c.service.clone());
        let mut entry = Entry {
            at: now,
            region: claim.as_ref().map_or_else(String::new, |c| c.region.clone()),
            api: api.clone(),
            action: String::new(),
            who: String::new(),
            status: 200,
            kind: String::new(),
            identifier: String::new(),
        };
        let (answer, body) = match self.call(r, claim, now, &mut entry) {
            Ok(a) => (a, None),
            Err(f) => {
                entry.status = f.status;
                (Answer::Json("", Json::Null), Some(f))
            }
        };
        self.log.push_back(entry);
        // Simulated time costs nothing, so a program that never ends would fill the memory with this.
        if self.log.len() > self.set.log {
            self.log.pop_front();
        }
        let id = format!("{:032x}", self.rng.u128(..));
        let response = match body {
            Some(f) => write_error(&api, r, &f, &id),
            None => write(answer, &id),
        };
        if self.chance(self.set.lose_answer) {
            return Err(CallError::NoAnswer("the connection was closed".into()));
        }
        Ok(response)
    }

    fn call(
        &mut self,
        r: &Request,
        claim: Option<sign::Claim>,
        now: u64,
        log: &mut Entry,
    ) -> Result<Answer, Fail> {
        if r.path.starts_with("/latest/") {
            return anywhere::metadata(self, r, now);
        }
        if r.header("authorization").is_some_and(|a| a.starts_with("AWS4-X509-")) {
            return anywhere::session(self, r, now, log);
        }
        let text = String::from_utf8_lossy(&r.body).into_owned();
        let is_form =
            r.header("content-type").is_some_and(|c| c.starts_with("application/x-www-form-urlencoded"));
        let form: BTreeMap<String, String> = text
            .split('&')
            .filter(|_| is_form)
            .filter_map(|p| p.split_once('=').map(|(k, v)| (decode(k), decode(v))))
            .collect();
        let target =
            r.header("x-amz-target").and_then(|t| t.split('.').nth(1)).unwrap_or_default().to_owned();
        log.action = form.get("Action").cloned().unwrap_or(target);
        // The only call that needs no signature: the identity is in the token.
        if log.action == "AssumeRoleWithWebIdentity" {
            let who = Who::User { name: String::new(), policies: vec![] };
            return iam::sts(
                self,
                &Call { now, region: "us-east-1".into(), who, request: r, form, json: Json::Null },
            );
        }
        let claim = match claim {
            Some(c) => c,
            None => {
                return fail(403, "MissingAuthenticationToken", "Request is missing Authentication Token");
            }
        };
        let Some(key) = self.keys.get(&claim.key_id).cloned() else {
            let code =
                if claim.service == "s3" { "InvalidAccessKeyId" } else { "UnrecognizedClientException" };
            return fail(403, code, "The security token included in the request is invalid");
        };
        if let Who::Session { expires, name, .. } = &key.who {
            log.who = name.clone();
            if *expires <= now {
                let code = if claim.service == "s3" { "ExpiredToken" } else { "ExpiredTokenException" };
                return fail(403, code, "The security token included in the request is expired");
            }
        } else if let Who::User { name, .. } = &key.who {
            log.who = name.clone();
        }
        if claim.session != key.session {
            return fail(
                403,
                "UnrecognizedClientException",
                "The security token included in the request is invalid",
            );
        }
        if !sign::fits(r, &claim, key.secret.as_bytes()) {
            return fail(
                403,
                "SignatureDoesNotMatch",
                "The request signature we calculated does not match the signature you provided",
            );
        }
        if self.set.check_time && !iam::fresh(&claim.time, now) {
            return fail(403, "RequestExpired", "Request has expired.");
        }
        if self.slower(&claim.service, &claim.region, now) {
            let (status, code) = match claim.service.as_str() {
                "s3" => (503, "SlowDown"),
                "cloudcontrolapi" | "kms" | "tagging" | "pricing" | "ce" => (400, "ThrottlingException"),
                "ec2" => (503, "RequestLimitExceeded"),
                _ => (400, "Throttling"),
            };
            return fail(status, code, "Rate exceeded");
        }
        if self.chance(self.set.server_error) {
            let code = if claim.service == "s3" { "InternalError" } else { "InternalFailure" };
            return fail(
                *self.rng.choice(&[500, 503]).unwrap_or(&500),
                code,
                "We encountered an internal error",
            );
        }
        let json = if is_form { Json::Null } else { serde_json::from_str(&text).unwrap_or(Json::Null) };
        log.kind = json["TypeName"].as_str().unwrap_or_default().into();
        log.identifier = json["Identifier"].as_str().unwrap_or_default().into();
        let c = Call { now, region: claim.region.clone(), who: key.who, request: r, form, json };
        match claim.service.as_str() {
            "cloudcontrolapi" => control::call(self, &c, &log.action.clone()),
            "sts" => iam::sts(self, &c),
            "iam" => iam::iam(self, &c),
            "ec2" => ec2::call(self, &c, log),
            "rds" => rds::call(self, &c),
            "kms" => kms::call(self, &c, &log.action.clone()),
            "tagging" => tags::call(self, &c, &log.action.clone()),
            "pricing" => price::list(self, &c, &log.action.clone()),
            "ce" => price::costs(self, &c, &log.action.clone()),
            "lambda" => rds::invoke(self, &c),
            "secretsmanager" => rds::secret(self, &c),
            "s3" => {
                log.action = s3::action(r);
                s3::call(self, &c)
            }
            s => fail(404, "UnknownService", format!("the simulation has no service `{s}`")),
        }
    }
    /// A bucket of calls for each API group and region. AWS does not publish the sizes.
    fn slower(&mut self, api: &str, region: &str, now: u64) -> bool {
        let rate = self.set.rate;
        let b = self.buckets_tokens.entry((api.into(), region.into())).or_insert((rate * 2.0, now));
        b.0 = (b.0 + now.saturating_sub(b.1) as f64 / 1000.0 * rate).min(rate * 2.0);
        b.1 = now;
        if b.0 < 1.0 {
            return true;
        }
        b.0 -= 1.0;
        false
    }
}

fn write(a: Answer, id: &str) -> Response {
    let head = |kind: &str| {
        vec![("content-type".to_owned(), kind.to_owned()), ("x-amzn-requestid".into(), id.into())]
    };
    match a {
        Answer::Json(version, j) => Response {
            status: 200,
            headers: head(&format!("application/x-amz-json-{version}")),
            body: j.to_string().into_bytes(),
        },
        Answer::Query(action, space, body) => {
            let x = Xml::new(&format!("{action}Response xmlns=\"{space}\"")).with([
                Xml::new(&format!("{action}Result")).with(body),
                Xml::new("ResponseMetadata").with([Xml::leaf("RequestId", id)]),
            ]);
            Response { status: 200, headers: head("text/xml"), body: x.write().into_bytes() }
        }
        Answer::Raw(r) => r,
    }
}
fn write_error(api: &str, r: &Request, f: &Fail, id: &str) -> Response {
    let query = r.header("content-type").is_some_and(|c| c.starts_with("application/x-www-form-urlencoded"));
    let inner = |kind: &str| Xml::new(kind).with([Xml::leaf("Code", &f.code), Xml::leaf("Message", &f.text)]);
    let (kind, body) = if api == "s3" {
        let e = inner("Error").with([Xml::leaf("RequestId", id)]);
        ("application/xml", if r.method == "HEAD" { String::new() } else { e.write() })
    } else if api == "ec2" {
        ("text/xml;charset=UTF-8", ec2::error(f, id))
    } else if query {
        let e = inner("Error").with([Xml::leaf("Type", if f.status < 500 { "Sender" } else { "Receiver" })]);
        ("text/xml", Xml::new("ErrorResponse").with([e, Xml::leaf("RequestId", id)]).write())
    } else {
        let space = if api == "cloudcontrolapi" { "com.amazonaws.cloudapiservice#" } else { "" };
        let e = json!({"__type": format!("{space}{}", f.code), "message": f.text});
        ("application/x-amz-json-1.0", e.to_string())
    };
    Response {
        status: f.status,
        headers: vec![("content-type".into(), kind.into()), ("x-amzn-requestid".into(), id.into())],
        body: body.into_bytes(),
    }
}

/// In the same program, without a network.
impl Transport for Aws {
    fn send(&self, _host: String, r: Request) -> BoxFuture<'_, Result<Response, CallError>> {
        Box::pin(async move {
            // Others get a turn, as with a real connection.
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            self.handle(&r)
        })
    }
    fn is_simulation(&self) -> bool {
        true
    }
}
