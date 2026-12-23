//! From the file that a person applies to credentials, with the rights that the engine asks for and no others. IAM is
//! simulated; what it decides follows its documents and was not compared with the real one yet.
mod common;
use common::{REGION, START, types};
use kermanich_aws_access::{FIRST, Names, OWN, Options, TAG, Way, template};
use kermanich_aws_broker::{Broker, Courier, Office, accounts};
use kermanich_aws_sim::{Aws as Account, Settings};
use kermanich_engine_aws::Aws;
use kermanich_proto::{
    Fault,
    cloud::{
        AdoptRequest, BrokerReply, BrokerRequest, Credential, InCloud, Look, Outside, Place, Role, Urgency,
    },
    secrets::{BROKER, Certificate},
};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DnType, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, SanType,
};
use serde_json::{Value as Json, json};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

const ID: &str = "123456789012";
const URI: &str = "spiffe://prod.internal/w/kermanich-broker-aws";

/// Signs as our courier does: the names are its own and never those of the request.
struct Authority {
    pem: String,
    issuer: Arc<Issuer<'static, KeyPair>>,
    asked: Arc<AtomicU64>,
}
impl Authority {
    fn new() -> Authority {
        let key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::default();
        p.distinguished_name.push(DnType::CommonName, "prod workloads");
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        p.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let pem = p.self_signed(&key).unwrap().pem();
        Authority { pem, issuer: Arc::new(Issuer::new(p, key)), asked: Arc::default() }
    }
    fn courier(&self, name: &str, uri: &str) -> Courier {
        self.until(name, uri, 4096)
    }
    /// The certificate says that it ends in this year.
    fn until(&self, name: &str, uri: &str, year: i32) -> Courier {
        let (issuer, asked, name, uri) =
            (self.issuer.clone(), self.asked.clone(), name.to_owned(), uri.to_owned());
        Arc::new(move |csr| {
            asked.fetch_add(1, Ordering::Relaxed);
            let mut c = CertificateSigningRequestParams::from_der(&csr.into()).unwrap();
            c.params.distinguished_name = Default::default();
            c.params.distinguished_name.push(DnType::CommonName, name.clone());
            c.params.subject_alt_names = vec![SanType::URI(uri.clone().try_into().unwrap())];
            c.params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
            c.params.not_after = rcgen::date_time_ymd(year, 1, 1);
            let chain = c.signed_by(&issuer).unwrap().pem();
            let c = Certificate { chain, ca: String::new(), from: START, until: START + 3_600_000 };
            Box::pin(async { Ok::<_, Fault>(c) })
        })
    }
}
fn options(way: Way, write: bool) -> Options {
    Options {
        account: ID.into(),
        installation: "prod".into(),
        kinds: OWN
            .iter()
            .chain(&["AWS::IAM::Role", "AWS::IAM::InstanceProfile"])
            .map(|k| (*k).into())
            .collect(),
        write,
        take_over: false,
        also: vec![],
        way,
    }
}
fn shown(a: &Authority) -> Way {
    Way::Certificate { authority: a.pem.clone(), name: BROKER.into(), uri: URI.into() }
}
struct There {
    account: Account,
    engine: Aws,
}
fn place(role: Option<String>) -> There {
    types();
    let start = tokio::time::Instant::now();
    let clock = move || START + start.elapsed().as_millis() as u64;
    let account = Account::new(
        Settings { machine_role: role, role_lag: 0, check_time: true, ..Default::default() },
        clock,
    );
    let engine = Aws::new(Arc::new(account.clone()), Arc::new(clock), Arc::new(|_| Box::pin(async {})), 4);
    There { account, engine }
}
impl There {
    fn apply(&self, o: &Options) -> Vec<String> {
        let (file, notes) = template(o).unwrap();
        self.account.apply_stack(REGION, "kermanich-prod-access", &file).unwrap();
        notes
    }
    fn broker(&self, proof: &str, courier: Courier) -> Broker {
        let n = Names::new(ID, "prod");
        let text = format!("aws:\n  \"{ID}\": {{reader: {}, writer: {}, {proof}}}\n", n.reader(), n.writer());
        let clock = self.account.clock.clone();
        Broker {
            accounts: accounts("accounts.yaml", text.as_bytes()).unwrap(),
            transport: Arc::new(self.account.clone()),
            metadata: Arc::new(self.account.clone()),
            office: Office::new(courier, clock.clone()),
            clock,
        }
    }
    fn as_role(&self, credential: Credential, manage: bool) -> InCloud {
        InCloud {
            place: at(),
            target: "t1".into(),
            manage,
            correct: false,
            credential: Some(credential),
            urgency: Urgency::Change,
        }
    }
    /// Which rights the role still lacks, by AWS's own simulator.
    async fn missing(&self, b: &Broker, role: Role) -> Vec<String> {
        let c = self.as_role(lend(b, role).await.unwrap(), role == Role::Writer);
        let kinds = options(Way::Machine { role: String::new() }, true).kinds;
        let l = Look { installation: "prod".into(), cloud: c, kinds };
        self.engine.rights(&l).await.unwrap().into_iter().map(|m| m.action).collect()
    }
    /// One change through Cloud Control with the rights of the writer: its error, or nothing.
    async fn change(&self, w: &InCloud, action: &str, body: Json) -> Option<String> {
        let a = match self.engine.client.control(w, action, body).await {
            Err(e) => return Some(e.to_string()),
            Ok(a) => a,
        };
        let token = a["ProgressEvent"]["RequestToken"].clone();
        for _ in 0..200 {
            let a = self
                .engine
                .client
                .control(w, "GetResourceRequestStatus", json!({"RequestToken": token}))
                .await;
            let p = a.unwrap()["ProgressEvent"].clone();
            match p["OperationStatus"].as_str().unwrap() {
                "SUCCESS" => return None,
                "FAILED" => return Some(p.to_string()),
                _ => tokio::time::sleep(std::time::Duration::from_secs(5)).await,
            }
        }
        panic!("it never ends")
    }
    async fn make(&self, w: &InCloud, kind: &str, model: Json) -> Option<String> {
        self.change(w, "CreateResource", json!({"TypeName": kind, "DesiredState": model.to_string()})).await
    }
    async fn edit(&self, w: &InCloud, kind: &str, id: &str, patch: Json) -> Option<String> {
        let b = json!({"TypeName": kind, "Identifier": id, "PatchDocument": patch.to_string()});
        self.change(w, "UpdateResource", b).await
    }
    async fn remove(&self, w: &InCloud, kind: &str, id: &str) -> Option<String> {
        self.change(w, "DeleteResource", json!({"TypeName": kind, "Identifier": id})).await
    }
}
fn at() -> Place {
    Place { cloud: "aws".into(), account: ID.into(), region: REGION.into() }
}
async fn lend(b: &Broker, role: Role) -> Result<Credential, String> {
    match b.answer(BrokerRequest::Lend { place: at(), role, reason: "x".into() }).await {
        Ok(BrokerReply::Credential(c)) => Ok(c),
        Ok(x) => panic!("{x:?}"),
        Err(f) => Err(format!("{} {}", f.code, f.text)),
    }
}
fn nobody() -> Courier {
    Arc::new(|_| Box::pin(async { Err(Fault::new("NoProof", "not here")) }))
}
fn denied(r: Option<String>, what: &str) {
    let r = r.unwrap_or_else(|| panic!("{what}: it was allowed"));
    assert!(r.contains("not authorized") || r.contains("AccessDenied"), "{what}: {r}");
}

#[tokio::test(start_paused = true)]
async fn outside_aws_a_certificate_is_enough() {
    let (p, a) = (place(None), Authority::new());
    let proof = format!("certificate: {{region: {REGION}, alias: kermanich-prod}}");
    let b = p.broker(&proof, a.courier(BROKER, URI));
    assert!(lend(&b, Role::Reader).await.is_err(), "nothing is applied yet");

    // Reading first. The writer does not exist.
    p.apply(&options(shown(&a), false));
    assert_eq!(p.missing(&b, Role::Reader).await, [""; 0]);
    assert!(lend(&b, Role::Writer).await.is_err());
    // Writing is the second step, with the same stack.
    p.apply(&options(shown(&a), true));
    assert_eq!(p.missing(&b, Role::Reader).await, [""; 0]);
    assert_eq!(p.missing(&b, Role::Writer).await, [""; 0]);
    let asked = a.asked.load(Ordering::Relaxed);
    tokio::time::advance(std::time::Duration::from_secs(1900)).await;
    lend(&b, Role::Reader).await.unwrap();
    assert_eq!(
        (asked, a.asked.load(Ordering::Relaxed)),
        (1, 2),
        "one certificate, and a new one after half its time"
    );

    // A workload has a certificate of the same authority, and another authority can write any name.
    let workload = "01hzy3v9k7e8x2m4n6p8r0t2w4";
    let other = p.broker(&proof, a.courier(workload, &format!("spiffe://prod.internal/w/{workload}")));
    assert!(lend(&other, Role::Reader).await.unwrap_err().starts_with("RoleRefused"));
    let named = p.broker(&proof, a.courier(BROKER, &format!("spiffe://prod.internal/w/{workload}")));
    assert!(lend(&named, Role::Reader).await.unwrap_err().starts_with("RoleRefused"));
    let forged = p.broker(&proof, Authority::new().courier(BROKER, URI));
    assert!(lend(&forged, Role::Reader).await.unwrap_err().starts_with("RoleRefused"));
    let old = p.broker(&proof, a.until(BROKER, URI, 2020));
    assert!(lend(&old, Role::Reader).await.unwrap_err().starts_with("RoleRefused"));

    // Taking it back.
    assert!(p.account.delete_stack("kermanich-prod-access"));
    assert!(lend(&b, Role::Reader).await.is_err());
    assert!(p.account.objects().iter().all(|o| o.by_aws), "something is left in the account");
}
/// A target with one queue and one network. Whatever the core asks the reader for has to work with these rights too.
#[tokio::test(start_paused = true)]
async fn few_types_are_enough_to_look_for_our_mark_and_to_import() {
    let (p, a) = (place(None), Authority::new());
    let b = p
        .broker(&format!("certificate: {{region: {REGION}, alias: kermanich-prod}}"), a.courier(BROKER, URI));
    let kinds = vec!["AWS::SQS::Queue".to_owned(), "AWS::EC2::VPC".to_owned()];
    p.apply(&Options { kinds: kinds.clone(), ..options(shown(&a), false) });
    let cloud = p.as_role(lend(&b, Role::Reader).await.unwrap(), false);
    let l = Look { installation: "prod".into(), cloud: cloud.clone(), kinds };
    assert!(p.engine.rights(&l).await.unwrap().is_empty());
    let mark = json!([{"Key": TAG, "Value": "prod"}]);
    let make = |kind: &str, m: Json| (kind.to_owned(), p.account.make(REGION, kind, m).unwrap());
    let both = [
        make("AWS::SQS::Queue", json!({"QueueName": "old", "Tags": mark})),
        make("AWS::EC2::VPC", json!({"CidrBlock": "10.91.0.0/24", "Tags": mark})),
    ];
    let marked = p.engine.marked(&Look { kinds: vec![], ..l }).await.unwrap();
    // Not the roles and the trust of the stack itself, or an account would never be empty.
    let mut names: Vec<_> = marked.iter().map(|f| f.summary.rsplit([':', '/']).next().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(names, ["old", both[1].1.as_str()]);
    for (kind, id) in both {
        let what = Outside { kind, handle: at().handle(&id), identifier: id };
        let a = AdoptRequest { installation: "prod".into(), cloud: cloud.clone(), what };
        p.engine.adopt(&a).await.unwrap();
    }
}
#[tokio::test(start_paused = true)]
async fn inside_aws_the_machine_is_enough() {
    let n = Names::new(ID, "prod");
    let p = place(Some(n.member()));
    let b = p.broker("machine: true", nobody());
    let e = lend(&b, Role::Reader).await.unwrap_err();
    assert!(e.starts_with("NoProof") && e.contains("role"), "{e}");
    p.apply(&options(Way::Machine { role: String::new() }, true));
    assert_eq!(p.missing(&b, Role::Reader).await, [""; 0]);
    assert_eq!(p.missing(&b, Role::Writer).await, [""; 0]);
    // The machine itself may do nothing else.
    let keys = kermanich_aws_broker::machine(&p.account).await.unwrap();
    let own = Credential {
        key_id: keys.id,
        secret: keys.secret,
        session: keys.session,
        expires: u64::MAX,
        name: "machine".into(),
    };
    let own = p.as_role(own, true);
    assert_eq!(p.engine.client.account(&own).await.unwrap(), ID, "(control)");
    denied(p.make(&own, "AWS::S3::Bucket", json!({})).await, "a bucket by the machine");
}
/// Somebody has the credential of the writer. What they reach is bad enough, and it must not become more.
#[tokio::test(start_paused = true)]
async fn a_stolen_writer_cannot_get_more_rights() {
    let n = Names::new(ID, "prod");
    let p = place(Some(n.member()));
    p.apply(&options(Way::Machine { role: String::new() }, true));
    let b = p.broker("machine: true", nobody());
    let w = p.as_role(lend(&b, Role::Writer).await.unwrap(), true);
    let boundary = n.iam(&format!("policy/{}", n.boundary()));
    let trust = json!({"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": {"AWS": "*"}, "Action": "sts:AssumeRole"}]});
    let role = |name: &str, path: &str, bound: bool| {
        let mut r = json!({"RoleName": name, "Path": path, "AssumeRolePolicyDocument": trust,
            "ManagedPolicyArns": ["arn:aws:iam::aws:policy/AdministratorAccess"]});
        if bound {
            r["PermissionsBoundary"] = json!(boundary);
        }
        r
    };
    const ROLE: &str = "AWS::IAM::Role";
    // What it is for works.
    assert_eq!(p.make(&w, "AWS::S3::Bucket", json!({"BucketName": "of-prod"})).await, None);
    assert_eq!(p.make(&w, ROLE, role("app", &n.path(), true)).await, None);

    denied(p.make(&w, ROLE, role("free", &n.path(), false)).await, "a role without the boundary");
    denied(p.make(&w, ROLE, role("free", "/", true)).await, "a role at another place");
    let open = json!([{"op": "remove", "path": "/PermissionsBoundary"}]);
    denied(p.edit(&w, ROLE, "app", open).await, "taking the boundary away");
    let more = json!([{"op": "add", "path": "/ManagedPolicyArns/0", "value": "arn:aws:iam::aws:policy/AdministratorAccess"}]);
    for r in [n.reader(), n.writer(), n.member()] {
        denied(p.edit(&w, ROLE, &r, more.clone()).await, "more rights for our own roles");
        denied(p.remove(&w, ROLE, &r).await, "deleting our own roles");
    }
    let whole = json!([{"op": "replace", "path": "/PolicyDocument", "value": {"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Action": "*", "Resource": "*"}]}}]);
    denied(p.edit(&w, "AWS::IAM::ManagedPolicy", &boundary, whole).await, "another boundary");
    let user =
        json!({"UserName": "door", "ManagedPolicyArns": ["arn:aws:iam::aws:policy/AdministratorAccess"]});
    denied(p.make(&w, "AWS::IAM::User", user).await, "a user");

    // The role with the boundary says it may do everything, and may not.
    let arn = n.iam("role/kermanich/prod/app");
    assert!(
        p.account.objects().iter().any(|o| o.kind == ROLE && o.model["Arn"] == arn.as_str()),
        "(control)"
    );
    denied(assume(&p, &w, &arn).await, "the writer as another role");

    // A machine with the role of the members would be a member's way to the writer.
    let net = json!({"CidrBlock": "10.0.0.0/16"});
    let vpc = p.account.make(REGION, "AWS::EC2::VPC", net).unwrap();
    let subnet = json!({"VpcId": vpc, "CidrBlock": "10.0.0.0/24", "AvailabilityZone": format!("{REGION}a")});
    let subnet = p.account.make(REGION, "AWS::EC2::Subnet", subnet).unwrap();
    let mark = json!([{"Key": TAG, "Value": "prod"}]);
    let machine = |tags: &Json, profile: Option<String>| {
        let mut m = json!({"ImageId": "ami-0123456789abcdef0", "InstanceType": "t3.micro", "SubnetId": subnet, "Tags": tags});
        if let Some(f) = profile {
            m["IamInstanceProfile"] = json!(f);
        }
        m
    };
    const MACHINE: &str = "AWS::EC2::Instance";
    denied(
        p.make(&w, MACHINE, machine(&mark, Some(n.member()))).await,
        "a machine with the role of the members",
    );
    assert_eq!(p.make(&w, MACHINE, machine(&mark, None)).await, None, "a machine of our own");
    // What a group of machines makes, so that they join by themselves.
    let own = json!({"RoleName": "web", "Path": n.path(), "PermissionsBoundary": boundary, "AssumeRolePolicyDocument": trust});
    assert_eq!(p.make(&w, ROLE, own).await, None);
    let own = json!({"InstanceProfileName": "web", "Path": n.path(), "Roles": ["web"]});
    assert_eq!(p.make(&w, "AWS::IAM::InstanceProfile", own).await, None);
    assert_eq!(
        p.make(&w, MACHINE, machine(&mark, Some("web".into()))).await,
        None,
        "with a role of the group"
    );

    // Machines of others: neither ended, nor marked as ours first.
    let theirs =
        p.account.make(REGION, MACHINE, machine(&json!([{"Key": "team", "Value": "x"}]), None)).unwrap();
    denied(p.remove(&w, MACHINE, &theirs).await, "ending a machine of others");
    let ours = json!([{"op": "add", "path": "/Tags/-", "value": {"Key": TAG, "Value": "prod"}}]);
    denied(p.edit(&w, MACHINE, &theirs, ours.clone()).await, "marking a machine of others");
    // Except while a person takes machines over.
    p.apply(&Options { take_over: true, ..options(Way::Machine { role: String::new() }, true) });
    assert_eq!(p.edit(&w, MACHINE, &theirs, ours.clone()).await, None);
    // The members never, not even then.
    let first = json!([{"Key": FIRST, "Value": "prod"}]);
    let member = p.account.make(REGION, MACHINE, machine(&first, None)).unwrap();
    denied(p.remove(&w, MACHINE, &member).await, "ending a member");
    denied(p.edit(&w, MACHINE, &member, ours).await, "marking a member");
    p.apply(&options(Way::Machine { role: String::new() }, true));
}
async fn assume(p: &There, w: &InCloud, arn: &str) -> Option<String> {
    let f = [("RoleArn", arn), ("RoleSessionName", "thief"), ("DurationSeconds", "3600")];
    p.engine.client.query(w, "sts", "AssumeRole", &f).await.err().map(|e| e.to_string())
}
