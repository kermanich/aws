//! The final test of build 3: eight points against one account. The same code runs against the
//! simulation, where hours pass in seconds, and against a real account.
pub mod hand;
pub mod life;

use hand::Hand;
use kermanich_aws_broker::{Account, Proof};
use kermanich_aws_empty::{Runs, empty};
use kermanich_aws_sim::{Aws as Sim, Settings};
use kermanich_aws_wire::Transport;
use kermanich_control::{db::OpKind, world::World};
use kermanich_engine_aws::{Aws, depth};
use kermanich_model::{Action, Answer, Certainty, Id, PlanLine, Value, cloud::came_true, value::Map};
use kermanich_proto::{
    client::{Reply, Request},
    cloud::{CloudReply, CloudRequest, Credential, ImportReport, InCloud, Place, Urgency},
    secrets::Hidden,
};
use kermanich_store::MemoryStore;
use life::{Files, Life, Machine};
use serde_json::{Value as Json, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

type Res<T = ()> = Result<T, String>;
const VPC: &str = "AWS::EC2::VPC";
const SUBNET: &str = "AWS::EC2::Subnet";
const GROUP: &str = "AWS::EC2::SecurityGroup";
const QUEUE: &str = "AWS::SQS::Queue";
const LOGS: &str = "AWS::Logs::LogGroup";
const RECORD: &str = "AWS::Route53::RecordSet";
const ZONE: &str = "AWS::Route53::HostedZone";
const DBGROUP: &str = "AWS::RDS::DBSubnetGroup";
const LAMBDA: &str = "AWS::Lambda::Function";
const HOUR: Duration = Duration::from_secs(3600);

pub struct Real {
    pub account: String,
    pub accounts: BTreeMap<String, Account>,
    /// Key of the person who runs the test: ID, secret, session token or nothing.
    pub hand: (String, Hidden, Hidden),
}
pub struct Options {
    pub region: String,
    pub seed: u64,
    pub creates: usize,
    /// Pauses between kills in seconds are drawn from 1 to this.
    pub kill_within: u64,
    pub real: Option<Real>,
}
pub struct Trial {
    pub machine: Machine,
    pub hand: Hand,
    pub sim: Option<Sim>,
    pub options: Options,
    pub run: String,
    rng: std::sync::Mutex<fastrand::Rng>,
    pub said: std::sync::Mutex<Vec<String>>,
}

pub fn types() -> Res {
    if kermanich_types::package("aws").is_none() {
        kermanich_types::install(kermanich_aws_types::test_package()?).map_err(|e| e.to_string())?;
    }
    Ok(())
}

impl Trial {
    /// Nothing is made yet. In a simulation the roles and users come from here.
    pub fn new(options: Options, sim: Settings) -> Res<Trial> {
        types()?;
        let world = if options.real.is_some() {
            World::real()
        } else {
            World::simulated(1_790_000_000_000, options.seed)
        };
        let run = format!("trial-{}", world.now() / 1000);
        let account = options.real.as_ref().map_or(sim.account.clone(), |r| r.account.clone());
        let place = Place { cloud: "aws".into(), account: account.clone(), region: options.region.clone() };
        let (transport, accounts, hand, sim): (Arc<dyn Transport>, _, _, _) = match &options.real {
            Some(r) => {
                (Arc::new(kermanich_aws_wire::http::Http::real()?), r.accounts.clone(), r.hand.clone(), None)
            }
            None => {
                let w = world.clone();
                let s = Sim::new(Settings { seed: options.seed, ..sim }, move || w.now());
                (
                    Arc::new(s.clone()),
                    simulated_roles(&s, &account)?,
                    ("AKIAHAND".to_owned(), Hidden::new(b"hand".to_vec()), Hidden::new(vec![])),
                    Some(s),
                )
            }
        };
        let w = world.clone();
        let aws = Aws::new(transport.clone(), Arc::new(move || w.now()), Arc::new(|_| Box::pin(async {})), 4);
        if options.real.is_some()
            && let Some(why) = aws.client.locked()
        {
            return Err(why.into());
        }
        let cloud = InCloud {
            place: place.clone(),
            target: String::new(),
            manage: true,
            correct: false,
            credential: Some(Credential {
                key_id: hand.0,
                secret: hand.1,
                session: hand.2,
                expires: u64::MAX,
                name: "hand".into(),
            }),
            urgency: Urgency::PersonWaits,
        };
        let machine = Machine {
            store: MemoryStore::of_format(kermanich_proto::version::FORMAT),
            world,
            transport,
            accounts,
            place,
            installation: run.clone(),
            most: 4,
            courier: Arc::new(life::NoCourier),
            authorities: Default::default(),
        };
        let rng = std::sync::Mutex::new(fastrand::Rng::with_seed(options.seed));
        Ok(Trial {
            machine,
            hand: Hand { aws: Arc::new(aws), cloud, run: run.clone() },
            sim,
            options,
            run,
            rng,
            said: Default::default(),
        })
    }
    pub fn say(&self, text: impl Into<String>) {
        let text = text.into();
        println!("{text}");
        self.said.lock().unwrap().push(text);
    }
    fn id(&self) -> Id {
        self.machine.world.id()
    }
    fn target(&self, id: &Id, name: &str, manage: bool) -> (String, Vec<u8>) {
        let text = format!(
            "target: {id}\ninstallation: {}\nnamespace: /{name}\naws:\n  account: \"{}\"\n  region: {}\n  manage: {manage}\n",
            self.run, self.machine.place.account, self.machine.place.region
        );
        (format!("targets/{name}/target.yaml"), text.into_bytes())
    }

    /// All eight points. The account is emptied also when one of them fails.
    pub async fn all(&self) -> Res {
        self.say(format!(
            "run {} in {} seed {} region {}",
            self.run,
            if self.sim.is_some() { "the SIMULATION" } else { "a REAL account" },
            self.options.seed,
            self.options.region
        ));
        let who = self.hand.aws.client.account(&self.hand.cloud).await.map_err(|e| e.to_string())?;
        if who != self.machine.place.account {
            return Err(format!("the key belongs to account {who}, not to {}", self.machine.place.account));
        }
        let points = self.points().await;
        if let Err(e) = &points {
            self.say(format!("FAILED: {e}"));
        }
        let end = self.point8().await;
        points.and(end)
    }
    async fn points(&self) -> Res {
        self.point2(self.point1().await?).await?;
        let mut shop = Shop::new(self);
        self.point3(&mut shop).await?;
        self.point7(&mut shop).await?;
        let last = self.point5(&mut shop).await?;
        self.point6(&mut shop, &last).await?;
        self.point4().await
    }

    // ---- 1. import ----

    /// About 60 things that somebody else has made.
    async fn by_hand(&self) -> Res<Vec<String>> {
        let h = &self.hand;
        let mut all = Vec::new();
        let mut made = |r: Res<String>| {
            all.extend(r.clone());
            r
        };
        let vpc = made(h.make(VPC, json!({"CidrBlock": "10.40.0.0/16", "EnableDnsHostnames": true, "Tags": [{"Key": "Name", "Value": "Old network"}]})).await)?;
        let mut subnets = Vec::new();
        for i in 0..6 {
            let zone = format!("{}{}", self.options.region, ["a", "b", "c"][i % 3]);
            let m = json!({"VpcId": vpc, "CidrBlock": format!("10.40.{i}.0/24"), "AvailabilityZone": zone, "MapPublicIpOnLaunch": false});
            subnets.push(made(h.make(SUBNET, m).await)?);
        }
        let mut groups: Vec<String> = Vec::new();
        for i in 0..10 {
            let mut rules = vec![
                json!({"IpProtocol": "tcp", "FromPort": 8000 + i, "ToPort": 8000 + i, "CidrIp": "10.40.0.0/16"}),
            ];
            if let Some(g) = groups.last() {
                rules.push(
                    json!({"IpProtocol": "tcp", "FromPort": 22, "ToPort": 22, "SourceSecurityGroupId": g}),
                );
            }
            let m =
                json!({"GroupDescription": format!("old {i}"), "VpcId": vpc, "SecurityGroupIngress": rules});
            groups.push(made(h.make(GROUP, m).await)?);
        }
        for i in 0..8 {
            let trust = json!({"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": {"Service": "ec2.amazonaws.com"}, "Action": "sts:AssumeRole"}]});
            let mut m = json!({"AssumeRolePolicyDocument": trust, "Description": format!("old role {i}")});
            if i % 2 == 0 {
                m["ManagedPolicyArns"] = json!(["arn:aws:iam::aws:policy/ReadOnlyAccess"]);
            } else {
                let d = json!({"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Action": ["s3:GetObject"], "Resource": "*"}]});
                m["Policies"] = json!([{"PolicyName": "p", "PolicyDocument": d}]);
            }
            made(h.make(depth::ROLE, m).await)?;
        }
        let key =
            made(h.make(depth::KEY, json!({"Description": "old key", "PendingWindowInDays": 7})).await)?;
        for i in 0..8 {
            let mut m = json!({"BucketName": format!("{}-old-{i}", self.run)});
            match i % 4 {
                0 => m["VersioningConfiguration"] = json!({"Status": "Enabled"}),
                1 => {
                    m["LifecycleConfiguration"] =
                        json!({"Rules": [{"Id": "old", "Status": "Enabled", "ExpirationInDays": 30}]})
                }
                2 => {
                    m["BucketEncryption"] = json!({"ServerSideEncryptionConfiguration": [{"ServerSideEncryptionByDefault": {"SSEAlgorithm": "aws:kms", "KMSMasterKeyID": key}}]})
                }
                _ => {}
            }
            made(h.make(depth::BUCKET, m).await)?;
        }
        for i in 0..10 {
            let mut m = json!({"QueueName": format!("{}-old-{i}", self.run), "VisibilityTimeout": 30 + i});
            if i == 9 {
                m = json!({"QueueName": format!("{}-old.fifo", self.run), "FifoQueue": true, "ContentBasedDeduplication": true});
            }
            made(h.make(QUEUE, m).await)?;
        }
        for i in 0..6 {
            made(
                h.make(LOGS, json!({"LogGroupName": format!("/old/{}/{i}", self.run), "RetentionInDays": 7}))
                    .await,
            )?;
        }
        let zone = made(h.make(ZONE, json!({"Name": format!("{}.example.org", self.run)})).await)?;
        for i in 0..5 {
            let m = json!({"HostedZoneId": zone, "Name": format!("a{i}.{}.example.org.", self.run), "Type": "A", "TTL": "300", "ResourceRecords": [format!("192.0.2.{i}")]});
            made(h.make(RECORD, m).await)?;
        }
        made(h.make(DBGROUP, json!({"DBSubnetGroupDescription": "old", "SubnetIds": &subnets[..2]})).await)?;
        Ok(all)
    }
    /// Import. The files come back and change nothing.
    async fn point1(&self) -> Res<Life> {
        let made = self.by_hand().await?;
        tokio::time::sleep(Duration::from_secs(30)).await; // Lists lag behind.
        let life = self.machine.start();
        let writes = |s: &Sim| {
            s.log()
                .iter()
                .filter(|e| {
                    e.who.contains("kermanich-")
                        && (e.action.starts_with("Create")
                            || e.action.starts_with("Update")
                            || e.action.starts_with("Delete"))
                })
                .count()
        };
        let place = self.machine.place.clone();
        let r = match life
            .ask(Request::Cloud(CloudRequest::Import {
                place,
                folder: "targets/old".into(),
                kinds: vec![],
                only: vec![],
            }))
            .await?
        {
            Reply::Cloud(CloudReply::Import(r)) => *r,
            x => return Err(format!("{x:?}")),
        };
        self.say(format!(
            "1. import: {} things made by hand; {} found and written, {} made by AWS, {} unreadable, {} kinds without a list",
            made.len(), r.imported.len(), r.made_by_cloud.len(), r.unreadable.len(), r.not_listed.len()
        ));
        let lost: Vec<&String> =
            made.iter().filter(|m| !r.imported.iter().any(|i| i.identifier == **m)).collect();
        if !lost.is_empty() {
            return Err(format!("the import did not find {:?} and others of {}", first(&lost), lost.len()));
        }
        if !r.not_empty.is_empty() || !r.unreadable.is_empty() {
            return Err(format!(
                "import: {} differ {:?}; unreadable {:?}",
                r.not_empty.len(),
                first(&r.not_empty),
                first(&r.unreadable)
            ));
        }
        let links = r.files.iter().map(|f| f.1.matches("from: ").count()).sum::<usize>();
        let files: Files = r.files.iter().map(|(f, t)| (f.clone(), t.clone().into_bytes())).collect();
        let p = life.apply(&files, "targets/old").await?;
        no_changes(&p.lines)?;
        let t = old_target(&r)?;
        life.settled(&t, HOUR).await?;
        let p = life.plan(&files, "targets/old").await?;
        if !p.lines.is_empty() {
            return Err(format!("a second plan is not empty: {:?}", p.lines[0]));
        }
        let drift: Vec<String> = life
            .of(&t)
            .iter()
            .filter(|o| drifts(o))
            .map(|o| format!("{}: {}", o.label(), o.condition("Drift").unwrap().text))
            .collect();
        if !drift.is_empty() {
            return Err(format!("{} objects differ from what was just imported: {}", drift.len(), drift[0]));
        }
        if let Some(s) = &self.sim {
            let w = writes(s);
            if w > 0 {
                return Err(format!("the import wrote {w} times"));
            }
        }
        self.say(format!(
            "   files applied with {links} links between objects: zero planned changes, no drift"
        ));
        Ok(life)
    }

    // ---- 2. drift ----

    async fn point2(&self, life: Life) -> Res {
        let h = &self.hand;
        let find = |kind: &str, text: &str| {
            let all = life.view().of_kind(kind);
            all.into_iter()
                .find(|o| o.spec.to_json().is_ok_and(|j| j.to_string().contains(text)))
                .ok_or(format!("no {kind} with {text}"))
        };
        let (b, g) = (find(LOGS, "RetentionInDays")?, find(GROUP, "8003")?);
        let id = |o: &kermanich_model::Object| {
            life.view()
                .work(&o.id)
                .handle
                .and_then(|h| h.splitn(3, '/').nth(2).map(str::to_owned))
                .ok_or("no handle".to_owned())
        };
        let (bid, gid) = (id(&b)?, id(&g)?);
        let tag = json!([{"op": "add", "path": "/Tags", "value": [{"Key": kermanich_aws_empty::HAND, "Value": self.run}, {"Key": "by", "Value": "somebody"}]}]);
        h.edit(LOGS, &bid, tag).await?;
        let rules = json!([{"op": "add", "path": "/SecurityGroupIngress", "value": [{"IpProtocol": "tcp", "FromPort": 22, "ToPort": 22, "CidrIp": "0.0.0.0/0"}]}]);
        h.edit(GROUP, &gid, rules).await?;
        // A new start looks at everything. Without it the next daily look would see the same.
        // It must not come before readings show the change, or it sees the old state and is content.
        drop(life);
        tokio::time::sleep(Duration::from_secs(90)).await;
        let life = self.machine.start();
        let seen = life
            .until("drift", HOUR, |v| {
                let t = |o: &Id| {
                    v.object(o)
                        .and_then(|o| {
                            o.condition("Drift").filter(|c| c.answer == Answer::Yes).map(|c| c.text.clone())
                        })
                        .unwrap_or_default()
                };
                let (a, b) = (t(&b.id), t(&g.id));
                if a.contains("spec.Tags") && b.contains("spec.SecurityGroupIngress") {
                    Ok(())
                } else {
                    Err(format!("log group: {a}; security group: {b}"))
                }
            })
            .await?;
        let all = life.view().all_objects().iter().filter(|o| drifts(o)).count();
        if all != 2 {
            return Err(format!("{all} objects drifted, and 2 were changed"));
        }
        self.say(format!("2. drift: the tag and the rule were reported with their paths {} s after a new start, and nothing else", seen.as_secs()));
        Ok(())
    }

    // ---- 3. a shop from Git ----

    async fn point3(&self, shop: &mut Shop) -> Res {
        let zone = self.hand.make(ZONE, json!({"Name": format!("shop.{}.example.org", self.run)})).await?;
        let name = format!("www.shop.{}.example.org.", self.run);
        shop.add(&format!("{RECORD}/www"), json!({"HostedZoneId": zone, "Name": name, "Type": "A", "TTL": "300", "ResourceRecords": ["192.0.2.1"]}));
        let life = self.machine.start();
        life.apply(&shop.files(self), "targets/shop").await?;
        let took = life.settled(&shop.id, 2 * HOUR).await?;
        self.say(format!(
            "3. network, database, bucket, queue, key and role from files: {} objects settled in {} s",
            shop.specs.len(),
            took.as_secs()
        ));
        let (mut right, mut wrong, mut unsure) = (0, vec![], 0);
        let rounds = changes(self);
        for (i, round) in rounds.iter().enumerate() {
            for (label, path, value) in round {
                shop.set(label, path, value.clone());
            }
            let plan = life.apply(&shop.files(self), "targets/shop").await?;
            if plan.lines.is_empty() {
                return Err(format!("round {i} planned nothing"));
            }
            // Two changes here can lose data and need a person: rules that delete objects, and the queue
            // that messages move to. For anything else nobody signs, so the test would stop.
            tokio::time::sleep(Duration::from_secs(60)).await;
            let risky = [
                (format!("{}/files", depth::BUCKET), "rules delete"),
                (format!("{QUEUE}/orders"), "move to the other queue"),
            ];
            for (label, loss) in &risky {
                let asked = life.permit(label).await?;
                if asked.iter().any(|o| !o.loses.join(" ").contains(loss)) {
                    return Err(format!("round {i} asks for more than expected: {asked:?}"));
                }
            }
            life.settled(&shop.id, 3 * HOUR).await?;
            for l in plan.lines.iter().filter(|l| !l.path.is_empty() && l.action != Action::None) {
                if l.certainty != Certainty::Exact {
                    unsure += 1;
                    continue;
                }
                match self.truth(&life, l).await? {
                    Some(true) => right += 1,
                    Some(false) => wrong.push(format!("{} {}", l.object, l.path)),
                    None => unsure += 1,
                }
            }
            let bad: Vec<String> = life
                .of(&shop.id)
                .iter()
                .filter(|o| o.condition("PlanWasWrong").is_some() || drifts(o))
                .map(|o| {
                    let c =
                        ["PlanWasWrong", "Drift"].iter().filter_map(|c| Some(o.condition(c)?.text.clone()));
                    format!("{}: {}", o.label(), c.collect::<Vec<_>>().join("; "))
                })
                .collect();
            if !bad.is_empty() {
                // What was called since then, for whoever has to find out why.
                if let Some(s) = &self.sim {
                    for e in s.log().iter().rev().filter(|e| e.action != "GetResourceRequestStatus").take(250)
                    {
                        eprintln!("{} {} {} {} {}", e.at, e.action, e.status, e.kind, e.identifier);
                    }
                }
                return Err(format!("after round {i}: {bad:?} are not as planned"));
            }
        }
        let all = right + wrong.len();
        self.say(format!("   {} changes in {} rounds: {right} of {all} exact plan lines came true, {unsure} lines were not exact or cannot be checked. Wrong: {wrong:?}", rounds.iter().map(Vec::len).sum::<usize>(), rounds.len()));
        if right * 100 < all * 95 || all < 25 {
            return Err("less than 95% of the exact lines came true, or too few of them".into());
        }
        self.row(&life, "db", "write").await?;
        Ok(())
    }
    /// What the account says about a line, asked by somebody else.
    async fn truth(&self, life: &Life, l: &PlanLine) -> Res<Option<bool>> {
        let o = life.object(&l.object).ok_or(format!("{} is gone", l.object))?;
        let handle = life.view().work(&o.id).handle.ok_or("no handle")?;
        let id = handle.splitn(3, '/').nth(2).unwrap_or_default();
        let real = self.hand.get(&o.kind, id).await?.ok_or(format!("{} does not exist", l.object))?;
        let d = kermanich_types::get(&o.kind).ok_or("no type")?;
        Ok(came_true(d, l.path.strip_prefix("spec.").unwrap_or(&l.path), &l.before, &l.after, &real))
    }

    /// Writes or reads the test row, with a small function inside the private network. So the database
    /// needs no public address, and nothing here costs money while it waits.
    async fn row(&self, life: &Life, db: &str, op: &str) -> Res<String> {
        let h = &self.hand;
        let status = |label: String, k: &str| {
            life.object(&label).and_then(|o| o.status.get(k).cloned()).ok_or(format!("{label} has no {k}"))
        };
        let text = |v: Value| v.as_text().map(str::to_owned).unwrap_or_default();
        let id = text(status(format!("{}/{db}", depth::DATABASE), "identifier")?);
        let real = h.get(depth::DATABASE, &id).await?.ok_or("the database is gone")?;
        let of = |p: &str| {
            real.get(p).and_then(Value::as_text).map(str::to_owned).ok_or(format!("the database has no {p}"))
        };
        let secret = h
            .aws
            .client
            .secret(&h.cloud, &of("MasterUserSecret.SecretArn")?)
            .await
            .map_err(|e| e.to_string())?;
        let secret: Json = serde_json::from_str(secret["SecretString"].as_str().unwrap_or_default())
            .map_err(|_| "the secret is no JSON")?;
        let trust = json!({"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": {"Service": "lambda.amazonaws.com"}, "Action": "sts:AssumeRole"}]});
        let role = h.make(depth::ROLE, json!({"AssumeRolePolicyDocument": trust, "ManagedPolicyArns": ["arn:aws:iam::aws:policy/service-role/AWSLambdaVPCAccessExecutionRole"]})).await?;
        let subnets = [
            text(status(format!("{SUBNET}/a"), "identifier")?),
            text(status(format!("{SUBNET}/b"), "identifier")?),
        ];
        let group = text(status(format!("{GROUP}/db"), "identifier")?);
        tokio::time::sleep(Duration::from_secs(15)).await; // A new role is not known everywhere at once.
        let m = json!({
            "Runtime": "python3.13", "Handler": "index.handler", "Timeout": 30,
            "Role": format!("arn:aws:iam::{}:role/{role}", self.machine.place.account),
            "Code": {"ZipFile": include_str!("pg.py")},
            "VpcConfig": {"SubnetIds": subnets, "SecurityGroupIds": [group]},
            "Environment": {"Variables": {"DB_HOST": of("Endpoint.Address")?}},
        });
        let f = h.make(LAMBDA, m).await?;
        let body =
            json!({"op": op, "value": self.run, "user": secret["username"], "password": secret["password"]});
        let mut last = String::new();
        for _ in 0..10 {
            match h.aws.client.invoke(&h.cloud, &f, &body).await {
                Ok(j) => {
                    h.erase(LAMBDA, &f).await?;
                    return Ok(j["value"].as_str().unwrap_or_default().to_owned());
                }
                Err(e) => last = e.to_string(),
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
        Err(format!("the function could not {op} the row: {last}"))
    }

    // ---- 7. rights taken away ----

    async fn point7(&self, shop: &mut Shop) -> Res {
        let life = self.machine.start();
        let role = self.machine.accounts[&self.machine.place.account]
            .writer
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_owned();
        let deny = json!({"Version": "2012-10-17", "Statement": [{"Effect": "Deny", "Action": "*", "Resource": "*"}]}).to_string();
        let c = &self.hand;
        let name = [("RoleName", role.as_str()), ("PolicyName", "trial-deny")];
        c.rights("PutRolePolicy", &[name[0], name[1], ("PolicyDocument", &deny)]).await?;
        let r = async {
            tokio::time::sleep(Duration::from_secs(15)).await;
            shop.set("AWS::SQS::Queue/orders", "DelaySeconds", json!(17));
            shop.add("AWS::SQS::Queue/late", json!({}));
            life.apply(&shop.files(self), "targets/shop").await?;
            life.until("the reason", HOUR, |v| {
                let of = |l: &str| {
                    v.all_objects()
                        .into_iter()
                        .find(|o| o.label() == l)
                        .and_then(|o| o.condition("Ready").cloned())
                };
                let said = |l: &str| {
                    of(l)
                        .filter(|c| c.answer != Answer::Yes)
                        .map(|c| format!("{} {} {}", c.reason, c.text, c.fix))
                        .unwrap_or_default()
                };
                let (a, b) = (said("AWS::SQS::Queue/orders"), said("AWS::SQS::Queue/late"));
                let ok = |t: &str| t.contains("AccessDenied") && t.contains("doctor aws");
                if ok(&a) && ok(&b) { Ok(()) } else { Err(format!("orders: {a}; late: {b}")) }
            })
            .await
        }
        .await;
        let undo = c.rights("DeleteRolePolicy", &name).await;
        let (shown, _) = (r?, undo?);
        if life.of(&shop.id).len() != shop.specs.len() {
            return Err("objects were lost while the rights were missing".into());
        }
        let back = life.settled(&shop.id, 2 * HOUR).await?;
        self.say(format!("7. rights taken away: both reasons shown after {} s, nothing lost, all settled {} s after they came back", shown.as_secs(), back.as_secs()));
        Ok(())
    }

    // ---- 5 and 6. the database leaves and comes back ----

    async fn snapshots(&self) -> Res<Vec<(String, String)>> {
        let h = &self.hand;
        let x = h
            .aws
            .client
            .query(&h.cloud, "rds", "DescribeDBSnapshots", &[("SnapshotType", "manual")])
            .await
            .map_err(|e| e.to_string())?;
        Ok(x.list("DBSnapshots", "DBSnapshot")
            .iter()
            .map(|s| (s.text("DBSnapshotIdentifier"), s.text("Status")))
            .collect())
    }
    async fn point5(&self, shop: &mut Shop) -> Res<String> {
        let life = self.machine.start();
        let label = format!("{}/db", depth::DATABASE);
        let o = life.object(&label).ok_or("no database")?;
        let id = o.status.get("identifier").and_then(Value::as_text).ok_or("no identifier")?.to_owned();
        let before = self.snapshots().await?;
        shop.specs.remove(&label);
        let plan = life.apply(&shop.files(self), "targets/shop").await?;
        if plan.waits_for.is_empty() {
            return Err("the plan does not say that a person is needed".into());
        }
        tokio::time::sleep(Duration::from_secs(600)).await;
        let there = self.hand.get(depth::DATABASE, &id).await?.ok_or("it was deleted without a signature")?;
        if there.get("DBInstanceStatus").and_then(Value::as_text) != Some("available")
            || self.snapshots().await?.len() != before.len()
        {
            return Err("something happened without a signature".into());
        }
        let start = tokio::time::Instant::now();
        let mut signed = Vec::new();
        while life.object(&label).is_some() {
            for op in life.permit(&label).await? {
                signed.push(format!("{} ({})", op.step, op.loses.join("; ")));
            }
            if start.elapsed() > 2 * HOUR {
                return Err(format!(
                    "the database is still there: {:?}",
                    life.object(&label).and_then(|o| o.condition("Ready").cloned())
                ));
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        // Readings lag, so what is gone can still show up for a while. What is alive stays.
        let gone = tokio::time::Instant::now();
        while self.hand.get(depth::DATABASE, &id).await?.is_some() {
            if gone.elapsed() < Duration::from_secs(120) {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            return Err("the object is gone here, and the instance still exists".into());
        }
        let mut new: Vec<String> = vec![];
        for _ in 0..60 {
            let all = self.snapshots().await?;
            new =
                all.into_iter().filter(|s| !before.contains(s) && s.1 == "available").map(|s| s.0).collect();
            if !new.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        let [last] = &new[..] else {
            return Err(format!(
                "{} new snapshots instead of one. There are {:?}, and before {before:?}. Signed: {signed:?}",
                new.len(),
                self.snapshots().await?
            ));
        };
        self.say(format!("5. the database waited 600 s for a person. Signed: {}. The snapshot {last} exists, the instance is gone", signed.join(", ")));
        Ok(last.clone())
    }
    async fn point6(&self, shop: &mut Shop, last: &str) -> Res {
        let life = self.machine.start();
        let mut spec = shop.database.clone();
        for k in ["MasterUsername", "EngineVersion", "AllocatedStorage", "Engine"] {
            spec.as_object_mut().ok_or("no spec")?.remove(k);
        }
        spec["DBSnapshotIdentifier"] = json!(last);
        shop.add(&format!("{}/restored", depth::DATABASE), spec);
        life.apply(&shop.files(self), "targets/shop").await?;
        let took = life.settled(&shop.id, 3 * HOUR).await?;
        let row = self.row(&life, "restored", "read").await?;
        if row != self.run {
            return Err(format!("the restored database says {row:?} instead of {:?}", self.run));
        }
        self.say(format!(
            "6. restored into a new instance in {} s, and the test row is there",
            took.as_secs()
        ));
        Ok(())
    }

    // ---- 4. many creates and kills ----

    async fn point4(&self) -> Res {
        let kinds = [QUEUE, LOGS, depth::ROLE, GROUP, depth::BUCKET, SUBNET];
        let mut all: BTreeMap<String, Json> = BTreeMap::new();
        all.insert(format!("{VPC}/net"), json!({"CidrBlock": "10.50.0.0/16"}));
        let vpc = json!({"from": format!("{VPC}/net")});
        for i in 0..self.options.creates {
            let (kind, spec) = match i % 10 {
                0..=2 => (QUEUE, json!({"VisibilityTimeout": i % 100})),
                3 | 4 => (LOGS, json!({"RetentionInDays": 1})),
                5 | 6 => (
                    depth::ROLE,
                    json!({"AssumeRolePolicyDocument": {"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": {"Service": "ec2.amazonaws.com"}, "Action": "sts:AssumeRole"}]}}),
                ),
                7 => (GROUP, json!({"GroupDescription": "many", "VpcId": vpc})),
                8 => (depth::BUCKET, json!({})),
                _ => (SUBNET, json!({"VpcId": vpc, "CidrBlock": format!("10.50.{}.0/24", i / 10)})),
            };
            all.insert(format!("{kind}/n{i}"), spec);
        }
        let before = self.snapshot_of(&kinds).await?;
        if let Some(s) = &self.sim {
            s.settings(|s| {
                (s.lose_answer, s.lose_request, s.server_error, s.partial) = (0.05, 0.05, 0.05, 0.05)
            });
        }
        let many = Shop { id: self.id(), name: "many", specs: all, database: Json::Null };
        let files = many.files(self);
        let mut life = self.machine.start();
        life.apply(&files, "targets/many").await?;
        let (start, mut kills) = (tokio::time::Instant::now(), 0);
        loop {
            let ms = self.rng.lock().unwrap().u64(200..self.options.kill_within * 1000);
            let Err(left) = life.settled(&many.id, Duration::from_millis(ms)).await else { break };
            drop(life);
            kills += 1;
            if kills % 50 == 0 {
                self.say(format!("   {kills} kills in {} s, {left}", start.elapsed().as_secs()));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            life = self.machine.start();
            if start.elapsed() > 8 * HOUR {
                let why = life.settled(&many.id, Duration::from_secs(60)).await.err().unwrap_or_default();
                return Err(format!("{kills} kills and still not settled: {why}"));
            }
        }
        if let Some(s) = &self.sim {
            s.settings(|s| (s.lose_answer, s.lose_request, s.server_error, s.partial) = (0.0, 0.0, 0.0, 0.0));
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
        // The truth comes from listing the account, and not from anything that the core says.
        let objects: BTreeMap<String, String> = life
            .of(&many.id)
            .into_iter()
            .filter(|o| o.kind != VPC)
            .map(|o| (o.id.to_string(), o.label()))
            .collect();
        let marked = self.hand.marked(&kinds, &self.run).await?;
        let twice: Vec<_> = objects.keys().filter_map(|o| marked.get(o)).filter(|l| l.len() > 1).collect();
        let missing = objects.keys().filter(|o| !marked.contains_key(*o)).count();
        // Everything new in the account, whatever its mark says.
        let known: Vec<&String> = objects.keys().filter_map(|o| marked.get(o)).flatten().collect();
        let mut orphans = Vec::new();
        for new in
            self.snapshot_of(&kinds).await?.iter().filter(|i| !before.contains(i) && !known.contains(i))
        {
            let (kind, id) = new.split_once(' ').unwrap_or_default();
            let v = self.hand.get(kind, id).await?.unwrap_or_default();
            // Every network comes with a group of this name, which AWS makes and deletes.
            if kind != GROUP || v.get("GroupName").and_then(Value::as_text) != Some("default") {
                orphans.push(new.clone());
            }
        }
        self.say(format!("4. {} creates with {kills} kills in {} s: {} duplicates, {missing} missing, {} orphans by a full listing", objects.len(), start.elapsed().as_secs(), twice.len(), orphans.len()));
        if !twice.is_empty() || missing > 0 || !orphans.is_empty() || objects.len() != self.options.creates {
            return Err(format!("duplicates {twice:?}, orphans {orphans:?}"));
        }
        if kills < self.options.creates / 20 {
            return Err(format!("only {kills} kills: this proves too little"));
        }
        Ok(())
    }
    async fn snapshot_of(&self, kinds: &[&str]) -> Res<Vec<String>> {
        let mut out = Vec::new();
        for k in kinds {
            out.extend(self.hand.list(k).await?.into_iter().map(|i| format!("{k} {i}")));
        }
        Ok(out)
    }

    // ---- 8. empty ----

    async fn point8(&self) -> Res {
        let h = &self.hand;
        let r = empty(&h.aws, &h.cloud, &Runs::One(self.run.clone()), false, 2 * HOUR)
            .await
            .map_err(|e| e.to_string())?;
        self.say(format!("8. emptied: {} things deleted, {} keys wait for their deletion, {} left; {} others that cost money were not touched", r.deleted.len(), r.waiting.len(), r.left.len(), r.others.len()));
        for (what, why) in r.left.iter().chain(&r.others) {
            self.say(format!("   {what}: {why}"));
        }
        if !r.left.is_empty() || !r.others.is_empty() {
            return Err(format!("left {:?}; others {:?}", first(&r.left), first(&r.others)));
        }
        if let Some(s) = &self.sim {
            let rest: Vec<String> = s
                .objects()
                .iter()
                .filter(|o| !o.by_aws && o.model["_gone_at"].is_null() && !o.id.starts_with("kermanich-"))
                .map(|o| format!("{} {}", o.kind, o.id))
                .collect();
            if !rest.is_empty() || s.automated_backups() > 0 {
                return Err(format!(
                    "the emptying program did not see {} things: {:?}",
                    rest.len(),
                    first(&rest)
                ));
            }
        }
        Ok(())
    }
    /// Waiting questions of the core, for messages.
    pub fn questions(life: &Life) -> Vec<String> {
        let all = life.view().rows::<kermanich_control::db::OpRow>("");
        all.into_iter()
            .filter_map(
                |o| if let OpKind::Question { question, .. } = o.kind { Some(question) } else { None },
            )
            .collect()
    }
}

fn first<T: Clone>(l: &[T]) -> Vec<T> {
    l.iter().take(8).cloned().collect()
}
fn drifts(o: &kermanich_model::Object) -> bool {
    o.condition("Drift").is_some_and(|c| c.answer == Answer::Yes)
}
fn no_changes(lines: &[PlanLine]) -> Res {
    let real = |l: &&PlanLine| l.action != Action::None && !l.object.starts_with("Namespace");
    lines
        .iter()
        .find(real)
        .map_or(Ok(()), |l| Err(format!("the plan of the imported files would change {l:?}")))
}
fn old_target(r: &ImportReport) -> Res<Id> {
    let text = &r.files.iter().find(|f| f.0.ends_with("target.yaml")).ok_or("no target.yaml")?.1;
    let id = text.lines().find_map(|l| l.strip_prefix("target: ")).ok_or("no target")?;
    Id::parse(id.trim()).ok_or("bad target".into())
}
/// Users and roles as `CUT3.md` tells a person to make them.
fn simulated_roles(s: &Sim, account: &str) -> Res<BTreeMap<String, Account>> {
    s.add_roles()?;
    let key = std::env::temp_dir().join(format!(
        "kermanich-trial-{}-{:08x}",
        std::process::id(),
        fastrand::u32(..)
    ));
    std::fs::write(&key, "AKIABROKER broker").map_err(|e| e.to_string())?;
    let a = Account {
        reader: "kermanich-reader".into(),
        writer: "kermanich-writer".into(),
        proof: Proof::Key(key),
    };
    Ok(BTreeMap::from([(account.to_owned(), a)]))
}
/// Files of a target, as plain data that the test changes.
pub struct Shop {
    pub id: Id,
    pub name: &'static str,
    /// Label to spec.
    pub specs: BTreeMap<String, Json>,
    database: Json,
}
impl Shop {
    fn new(t: &Trial) -> Shop {
        let region = &t.options.region;
        let vpc = json!({"from": format!("{VPC}/main")});
        let subnet = |n: &str| json!({"from": format!("{SUBNET}/{n}")});
        let database = json!({
            "Engine": "postgres", "EngineVersion": "16", "DBInstanceClass": "db.t4g.micro", "AllocatedStorage": "20",
            "StorageType": "gp3", "MasterUsername": "main", "ManageMasterUserPassword": true, "BackupRetentionPeriod": 1,
            "CopyTagsToSnapshot": true, "PubliclyAccessible": false,
            "DBSubnetGroupName": {"from": format!("{DBGROUP}/db")}, "VPCSecurityGroups": [{"from": format!("{GROUP}/db")}],
        });
        let trust = json!({"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": {"Service": "ecs-tasks.amazonaws.com"}, "Action": "sts:AssumeRole"}]});
        let specs = BTreeMap::from([
            (format!("{VPC}/main"), json!({"CidrBlock": "10.60.0.0/16"})),
            (
                format!("{SUBNET}/a"),
                json!({"VpcId": vpc, "CidrBlock": "10.60.1.0/24", "AvailabilityZone": format!("{region}a")}),
            ),
            (
                format!("{SUBNET}/b"),
                json!({"VpcId": vpc, "CidrBlock": "10.60.2.0/24", "AvailabilityZone": format!("{region}b")}),
            ),
            (
                format!("{GROUP}/db"),
                json!({"GroupDescription": "database", "VpcId": vpc, "SecurityGroupIngress": [{"IpProtocol": "tcp", "FromPort": 5432, "ToPort": 5432, "CidrIp": "10.60.0.0/16"}]}),
            ),
            (format!("{GROUP}/web"), json!({"GroupDescription": "web", "VpcId": vpc})),
            (
                format!("{DBGROUP}/db"),
                json!({"DBSubnetGroupDescription": "shop", "SubnetIds": [subnet("a"), subnet("b")]}),
            ),
            (format!("{}/db", depth::DATABASE), database.clone()),
            (format!("{}/files", depth::BUCKET), json!({})),
            (format!("{QUEUE}/orders"), json!({"VisibilityTimeout": 60})),
            (format!("{QUEUE}/dead"), json!({})),
            (format!("{}/app", depth::ROLE), json!({"AssumeRolePolicyDocument": trust})),
            (format!("{}/data", depth::KEY), json!({"Description": "shop"})),
        ]);
        Shop { id: t.id(), name: "shop", specs, database }
    }
    fn add(&mut self, label: &str, spec: Json) {
        self.specs.insert(label.into(), spec);
    }
    fn set(&mut self, label: &str, path: &str, value: Json) {
        if let Some(s) = self.specs.get_mut(label) {
            s[path] = value;
        }
    }
    pub fn files(&self, t: &Trial) -> Files {
        let docs = self.specs.iter().map(|(l, s)| {
            let (kind, name) = l.split_once('/').unwrap_or((l, ""));
            let m = Map::from([
                ("kind".to_owned(), kind.into()),
                ("name".into(), name.into()),
                ("spec".into(), Value::from_json(s)),
            ]);
            kermanich_file::write(&Value::Map(m), kermanich_types::get(kind))
        });
        let all = docs.collect::<Vec<_>>().join("---\n");
        vec![
            t.target(&self.id, self.name, true),
            (format!("targets/{}/all.yaml", self.name), all.into_bytes()),
        ]
    }
}

/// Changes of the shop, several objects at once, each property once.
fn changes(t: &Trial) -> Vec<Vec<(String, &'static str, Json)>> {
    let (db, role, files, key) = (
        format!("{}/db", depth::DATABASE),
        format!("{}/app", depth::ROLE),
        format!("{}/files", depth::BUCKET),
        format!("{}/data", depth::KEY),
    );
    let l = |k: &str, n: &str| format!("{k}/{n}");
    let policy = |a: &str| json!({"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Action": [a], "Resource": "*"}]});
    let tag = |v: &str| json!([{"Key": "stage", "Value": v}]);
    let zone = format!("{}a", t.options.region);
    vec![
        vec![
            (l(VPC, "main"), "EnableDnsHostnames", json!(true)),
            (l(SUBNET, "a"), "MapPublicIpOnLaunch", json!(true)),
            (
                l(GROUP, "web"),
                "SecurityGroupIngress",
                json!([{"IpProtocol": "tcp", "FromPort": 443, "ToPort": 443, "CidrIp": "0.0.0.0/0"}]),
            ),
            (l(DBGROUP, "db"), "DBSubnetGroupDescription", json!("shop databases")),
            (files.clone(), "VersioningConfiguration", json!({"Status": "Enabled"})),
            (l(QUEUE, "orders"), "VisibilityTimeout", json!(90)),
            (role.clone(), "Description", json!("the app")),
            (key.clone(), "EnableKeyRotation", json!(true)),
            (l(RECORD, "www"), "TTL", json!("60")),
            (db.clone(), "BackupRetentionPeriod", json!(3)),
        ],
        vec![
            (l(VPC, "main"), "Tags", tag("one")),
            (l(SUBNET, "a"), "MapPublicIpOnLaunch", json!(false)),
            (
                l(GROUP, "web"),
                "SecurityGroupEgress",
                json!([{"IpProtocol": "tcp", "FromPort": 443, "ToPort": 443, "CidrIp": "0.0.0.0/0"}]),
            ),
            (
                files.clone(),
                "LifecycleConfiguration",
                json!({"Rules": [{"Id": "old-versions", "Status": "Enabled", "NoncurrentVersionExpiration": {"NoncurrentDays": 30}}]}),
            ),
            (l(QUEUE, "orders"), "MessageRetentionPeriod", json!(1209600)),
            (role.clone(), "MaxSessionDuration", json!(7200)),
            (key.clone(), "Description", json!("shop data")),
            (l(RECORD, "www"), "ResourceRecords", json!(["192.0.2.2", "192.0.2.3"])),
            (db.clone(), "MaxAllocatedStorage", json!(40)),
        ],
        vec![
            (l(GROUP, "web"), "Tags", tag("web")),
            (
                files.clone(),
                "PublicAccessBlockConfiguration",
                json!({"BlockPublicAcls": true, "BlockPublicPolicy": true, "IgnorePublicAcls": true, "RestrictPublicBuckets": true}),
            ),
            (l(QUEUE, "orders"), "ReceiveMessageWaitTimeSeconds", json!(20)),
            (
                role.clone(),
                "Policies",
                json!([{"PolicyName": "read", "PolicyDocument": policy("s3:GetObject")}]),
            ),
            (key.clone(), "Tags", tag("data")),
            (db.clone(), "PreferredMaintenanceWindow", json!("Sun:03:00-Sun:04:00")),
            (l(SUBNET, "b"), "Tags", tag("b")),
        ],
        vec![
            (
                files.clone(),
                "BucketEncryption",
                json!({"ServerSideEncryptionConfiguration": [{"ServerSideEncryptionByDefault": {"SSEAlgorithm": "AES256"}, "BucketKeyEnabled": false}]}),
            ),
            (
                l(QUEUE, "orders"),
                "RedrivePolicy",
                json!({"deadLetterTargetArn": {"from": l(QUEUE, "dead"), "field": "Arn"}, "maxReceiveCount": 5}),
            ),
            (role.clone(), "ManagedPolicyArns", json!(["arn:aws:iam::aws:policy/ReadOnlyAccess"])),
            (db.clone(), "AllocatedStorage", json!("25")),
            (
                l(GROUP, "web"),
                "SecurityGroupIngress",
                json!([{"IpProtocol": "tcp", "FromPort": 443, "ToPort": 443, "CidrIp": "10.0.0.0/8"}, {"IpProtocol": "-1", "SourceSecurityGroupId": {"from": l(GROUP, "db"), "field": "GroupId"}}]),
            ),
        ],
        vec![
            (files, "Tags", tag("files")),
            (l(QUEUE, "orders"), "MaximumMessageSize", json!(65536)),
            (role, "Policies", json!([{"PolicyName": "read", "PolicyDocument": policy("s3:ListBucket")}])),
            (db, "DeletionProtection", json!(true)),
            // Only with a new subnet, and the range of addresses is taken by the old one.
            (l(GROUP, "web"), "GroupDescription", json!("web servers")),
            (l(QUEUE, "dead"), "Tags", json!([{"Key": "zone", "Value": zone}])),
        ],
    ]
}
