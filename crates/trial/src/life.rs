//! A whole core inside this program: store, planner, driver, budgets, sweep, broker and engine. It can
//! be killed at any moment and started again on the same store.
use kermanich_aws_broker::{Account, Broker};
use kermanich_aws_wire::Transport;
use kermanich_control::{
    api::Api,
    builtin::{self, Context},
    cloud::{budget::Budgets, lend::Lender},
    courier::{Courier, PlacementFile},
    db::{Db, View},
    driver::Driver,
    engines::Engines,
    link::Nodes,
    plan::Planner,
    sources::{Applied, Look, Sources},
    sync::Syncer,
    world::World,
};
use kermanich_engine_aws::{Aws, client::Budget};
use kermanich_model::{Id, Object};
use kermanich_proto::{
    BoxFuture, Fault,
    approval::{self, Approver},
    client::{Operation, Plan, Reply, Request},
    cloud::{BrokerReply, BrokerRequest, Place},
    secrets,
};
use kermanich_store::MemoryStore;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::{sync::mpsc, task::JoinSet};

/// Build 3 has no secrets of its own objects here.
pub struct NoCourier;
impl Courier for NoCourier {
    fn ask(&self, r: secrets::Request) -> BoxFuture<'_, Result<secrets::Reply, Fault>> {
        // Keys of volumes are only made and forgotten here. Nobody opens anything with them.
        let volume = matches!(r, secrets::Request::Generate { .. } | secrets::Request::Forget { .. });
        Box::pin(async move {
            if volume {
                return Ok(secrets::Reply::Ok);
            }
            if matches!(r, secrets::Request::Exists { .. }) {
                return Ok(secrets::Reply::Exists(true));
            }
            Err(Fault::new("NotHere", "the final test has no courier"))
        })
    }
}
struct NoSources;
impl Sources for NoSources {
    fn look<'a>(&'a self, _: &'a [Applied]) -> BoxFuture<'a, Vec<Look>> {
        Box::pin(async { vec![] })
    }
}
struct NoReader;
impl kermanich_control::issuer::Reader for NoReader {
    fn read<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(async { Err("the final test reads no public address".into()) })
    }
}
struct InHere(Arc<Broker>);
impl Lender for InHere {
    fn ask(&self, r: BrokerRequest) -> BoxFuture<'_, Result<BrokerReply, Fault>> {
        Box::pin(self.0.answer(r))
    }
}

/// What survives a kill.
#[derive(Clone)]
pub struct Machine {
    pub store: MemoryStore,
    pub world: World,
    pub transport: Arc<dyn Transport>,
    pub accounts: BTreeMap<String, Account>,
    pub place: Place,
    pub installation: String,
    /// At most this many databases.
    pub most: usize,
    pub courier: Arc<dyn Courier>,
    pub authorities: builtin::certificate::Authorities,
}
pub struct Life {
    pub api: Arc<Api>,
    pub db: Db,
    pub engines: Arc<Engines>,
    /// Ends with this value, at whatever place each task is.
    _tasks: JoinSet<()>,
}
pub type Files = Vec<(String, Vec<u8>)>;

impl Machine {
    pub fn start(&self) -> Life {
        let db = Db::new(Arc::new(self.store.clone()), self.world.clone());
        let (nodes, wakes) = Nodes::new();
        let c = Context {
            db: db.clone(),
            installation: self.installation.clone(),
            nodes,
            courier: self.courier.clone(),
            authorities: self.authorities.clone(),
            up_since: self.world.now(),
        };
        let budgets = Budgets::new(self.world.clone());
        let asks = budgets.clone();
        let budget: Budget = Arc::new(move |r| {
            let b = asks.clone();
            Box::pin(async move { b.ask(r).await })
        });
        let w = self.world.clone();
        let clock = Arc::new(move || w.now());
        let engine = Aws::new(self.transport.clone(), clock.clone(), budget, self.most);
        let broker = Broker::with_keys(self.accounts.clone(), self.transport.clone(), clock);
        let mut engines = Engines::default();
        builtin::install(&mut engines, &c);
        engines.add("aws", Arc::new(engine));
        engines.lend.from(Arc::new(InHere(Arc::new(broker))), self.world.clone());
        engines.set_budgets(budgets);
        let engines = Arc::new(engines);
        let planner = Arc::new(Planner::new(db.clone(), engines.clone(), &self.installation));
        let syncer = Arc::new(Syncer::new(db.clone(), planner.clone(), Arc::new(NoSources)));
        let placements = Arc::new(PlacementFile::new(None));
        let driver = Arc::new(Driver::new(db.clone(), engines.clone(), &self.installation, placements));
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let why = driver.run(wakes).await;
            panic!("the driver stopped: {why}");
        });
        tasks.spawn(kermanich_control::cloud::sweep::run(
            db.clone(),
            engines.clone(),
            self.installation.clone(),
        ));
        Life {
            api: Arc::new(Api {
                alerts: kermanich_control::alerts::Alerts::new(c.clone(), Arc::new(NoWayOut)),
                signin: kermanich_control::signin::SignIn::new(c.clone(), Arc::new(NoWayOut)),
                power: kermanich_control::power::Power::new(c.clone(), Arc::new(NoWayOut)),
                upkeep: kermanich_control::upkeep::Upkeep::new(c.clone(), Arc::new(NoWayOut)),
                c,
                planner,
                syncer,
                promoter: None,
                archive: None,
                reader: Arc::new(NoReader),
            }),
            db,
            engines,
            _tasks: tasks,
        }
    }
}
impl Life {
    pub fn view(&self) -> View {
        self.db.view()
    }
    pub async fn ask(&self, r: Request) -> Result<Reply, String> {
        let (tx, _rx) = mpsc::channel(100);
        self.api.answer("trial", r, &tx).await.map_err(|f| format!("{}: {} {}", f.code, f.text, f.fix))
    }
    pub async fn plan(&self, files: &Files, target: &str) -> Result<Plan, String> {
        match self.ask(Request::Plan { files: files.clone(), target: target.into() }).await? {
            Reply::Plan(p) => Ok(p),
            x => Err(format!("{x:?}")),
        }
    }
    pub async fn apply(&self, files: &Files, target: &str) -> Result<Plan, String> {
        match self.ask(Request::Apply { files: files.clone(), target: target.into(), expect: None }).await? {
            Reply::Plan(p) => Ok(p),
            x => Err(format!("{x:?}")),
        }
    }
    pub fn object(&self, label: &str) -> Option<Object> {
        self.view().all_objects().into_iter().find(|o| o.label() == label)
    }
    /// Namespace of the first object of a target.
    pub fn object_namespace(&self, target: &Id) -> Id {
        self.of(target)[0].namespace.clone()
    }
    pub fn of(&self, target: &Id) -> Vec<Object> {
        self.view().of_target(target)
    }
    /// Waits until this is true, and says what was seen last if it never is.
    pub async fn until(
        &self,
        what: &str,
        limit: Duration,
        f: impl Fn(&View) -> Result<(), String>,
    ) -> Result<Duration, String> {
        let start = tokio::time::Instant::now();
        loop {
            match f(&self.view()) {
                Ok(()) => return Ok(start.elapsed()),
                Err(why) if start.elapsed() > limit => {
                    return Err(format!("{what}: not after {} s. {why}", limit.as_secs()));
                }
                Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
            }
        }
    }
    /// All objects of this target are as described.
    pub async fn settled(&self, target: &Id, limit: Duration) -> Result<Duration, String> {
        self.until("settling", limit, |v| {
            let all = v.of_target(target);
            let open: Vec<String> = all
                .iter()
                .filter(|o| !o.is_ready())
                .map(|o| {
                    format!(
                        "{}: {}",
                        o.label(),
                        o.condition("Ready").map_or("new".into(), |c| c.text.clone())
                    )
                })
                .collect();
            if open.is_empty() {
                Ok(())
            } else {
                Err(format!("{} of {} are not ready, such as {}", open.len(), all.len(), open[0]))
            }
        })
        .await
    }
    /// Permits every step that waits for a person, and says which ones those were.
    /// Signs what the core shows, as `kermanich approve` does. The key is worth nothing outside this
    /// test: it is the same in every run, and no other installation knows it.
    pub async fn sign(&self, id: &str) -> Result<(), String> {
        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        if self.view().rows::<kermanich_control::db::ApproverRow>("").is_empty() {
            let a = Approver {
                name: "tester".into(),
                key: kermanich_sign::Public::from_key(&key).line(),
                namespaces: vec!["/".into()],
                hardware: false,
            };
            self.api.add_approver("root", a).await.map_err(|f| f.to_string())?;
        }
        let Reply::Approval(content) = self.ask(Request::Approval { id: id.into() }).await? else {
            return Err("nothing to sign".into());
        };
        let signature = kermanich_sign::sign(&content, approval::NAMESPACE, &key);
        self.ask(Request::Approve { content, signature }).await.map(drop)
    }
    pub async fn permit(&self, only: &str) -> Result<Vec<Operation>, String> {
        let mut out = Vec::new();
        for op in self.view().rows::<kermanich_control::db::OpRow>("") {
            if op.label != only || !matches!(op.kind, kermanich_control::db::OpKind::Permit { at: None }) {
                continue;
            }
            let Reply::Operation(o) = self.ask(Request::Operation { id: op.id.clone() }).await? else {
                return Err("no operation".into());
            };
            self.sign(&op.id).await?;
            out.push(*o);
        }
        Ok(out)
    }
}

/// The bench sends no alert anywhere: a call or a mail is refused, so a test sees it fail and nothing leaves.
struct NoWayOut;
impl kermanich_control::upkeep::Crew for NoWayOut {
    fn members(&self) -> Vec<kermanich_control::upkeep::Member> {
        vec![]
    }
    fn hand_over(&self) -> kermanich_proto::BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}
impl kermanich_control::alerts::Outward for NoWayOut {
    fn call<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: Vec<u8>,
    ) -> kermanich_proto::BoxFuture<'a, Result<u16, String>> {
        Box::pin(async { Err("the bench sends no alerts".to_owned()) })
    }
    fn mail<'a>(
        &'a self,
        _: &'a kermanich_github::mail::Mail,
    ) -> kermanich_proto::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Err("the bench sends no mail".to_owned()) })
    }
    fn silent(&self) -> Vec<kermanich_control::alerts::Silent> {
        vec![]
    }
}
impl kermanich_control::power::Outward for NoWayOut {
    fn call<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: Option<&'a str>,
        _: Vec<(&'static str, kermanich_proto::secrets::Hidden)>,
        _: Vec<u8>,
    ) -> kermanich_proto::BoxFuture<'a, Result<(u16, Vec<u8>), String>> {
        Box::pin(async { Err("the bench has no controllers".to_owned()) })
    }
    fn certificate<'a>(&'a self, _: &'a str) -> kermanich_proto::BoxFuture<'a, Result<String, String>> {
        Box::pin(async { Err("the bench has no controllers".to_owned()) })
    }
    fn members(&self) -> Vec<kermanich_control::power::Member> {
        vec![]
    }
    fn boot(&self) -> String {
        String::new()
    }
}
impl kermanich_control::signin::Outward for NoWayOut {
    fn call<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: Vec<(&'static str, kermanich_proto::secrets::Hidden)>,
        _: kermanich_proto::secrets::Hidden,
    ) -> kermanich_proto::BoxFuture<'a, Result<(u16, Vec<u8>), String>> {
        Box::pin(async { Err("the bench has no sign-in provider".to_owned()) })
    }
}
