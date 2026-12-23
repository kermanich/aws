use kermanich_aws_broker::{Broker, Proof, accounts};
use kermanich_aws_sim::{Aws, Settings};
use kermanich_proto::cloud::{BrokerReply, BrokerRequest, Credential, Place, Role};
use serde_json::json;
use std::sync::Arc;

const NOW: u64 = 1_790_000_000_000;
fn place(account: &str) -> Place {
    Place { cloud: "aws".into(), account: account.into(), region: "eu-central-1".into() }
}
fn set_up(reader: &str) -> (Broker, Aws) {
    let sim = Aws::new(Settings::default(), || NOW);
    sim.add_user(
        "broker",
        "AKIABROKER",
        "s3cret",
        vec![json!({"Statement": {"Effect": "Allow", "Action": "sts:AssumeRole", "Resource": "*"}})],
    );
    let trust = json!({"Statement": {"Effect": "Allow", "Principal": {"AWS": "arn:aws:iam::123456789012:user/broker"}, "Action": "sts:AssumeRole"}});
    for r in ["r", "w"] {
        sim.make("global", "AWS::IAM::Role", json!({"RoleName": r, "AssumeRolePolicyDocument": trust}))
            .unwrap();
    }
    // One file per call: tests run at the same time, and one must not read the file that another is writing.
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let key = std::env::temp_dir().join(format!("kermanich-broker-test-{}-{n}", std::process::id()));
    std::fs::write(&key, "AKIABROKER s3cret\n").unwrap();
    let text = format!(
        "aws:\n  \"123456789012\":\n    reader: {reader}\n    writer: w\n    key: {}\n",
        key.display()
    );
    let accounts = accounts("accounts.yaml", text.as_bytes()).unwrap();
    (Broker::with_keys(accounts, Arc::new(sim.clone()), Arc::new(|| NOW)), sim)
}
async fn lend(b: &Broker, account: &str, role: Role) -> Result<Credential, String> {
    match b.answer(BrokerRequest::Lend { place: place(account), role, reason: "01abc/x y".into() }).await {
        Ok(BrokerReply::Credential(c)) => Ok(c),
        Ok(x) => panic!("{x:?}"),
        Err(f) => Err(format!("{} {}", f.code, f.text)),
    }
}
#[tokio::test]
async fn two_roles_with_names_that_the_log_of_the_account_shows() {
    let (b, _) = set_up("r");
    let r = lend(&b, "123456789012", Role::Reader).await.unwrap();
    let w = lend(&b, "123456789012", Role::Writer).await.unwrap();
    assert!(r.key_id != w.key_id && r.expires == NOW + 3_600_000, "{r:?}");
    assert_eq!(w.name, "kermanich-w-01abc-x-y");
    assert!(
        !format!("{w:?}").contains(std::str::from_utf8(w.secret.reveal()).unwrap()),
        "a credential can be printed"
    );
}
#[tokio::test]
async fn what_cannot_be_lent_says_why() {
    let (b, _) = set_up("missing");
    assert!(lend(&b, "123456789012", Role::Reader).await.unwrap_err().starts_with("RoleRefused"));
    assert!(lend(&b, "999999999999", Role::Reader).await.unwrap_err().starts_with("UnknownAccount"));
}
/// A slip in accounts.yaml: the role named for one account belongs to another one.
#[tokio::test]
async fn a_role_that_leads_to_another_account_is_not_lent() {
    let (mut b, _) = set_up("arn:aws:iam::123456789012:role/r");
    assert!(lend(&b, "123456789012", Role::Reader).await.is_ok());
    let a = b.accounts.remove("123456789012").unwrap();
    b.accounts.insert("210987654321".into(), a);
    assert!(lend(&b, "210987654321", Role::Reader).await.unwrap_err().starts_with("OtherAccount"));
}
#[test]
fn settings_that_would_let_a_plan_write() {
    let read = |t: &str| accounts("f", t.as_bytes()).unwrap_err();
    assert!(read("aws:\n  \"123456789012\": {reader: a, writer: a, key: /k}\n").contains("the same role"));
    assert!(read("aws:\n  \"123456789012\": {reader: a, writer: b}\n").contains("exactly one"));
    let one = |proof: &str| {
        let t = format!("aws:\n  \"123456789012\": {{reader: a, writer: b, {proof}}}\n");
        accounts("f", t.as_bytes()).map(|a| a["123456789012"].proof.clone())
    };
    assert_eq!(one("machine: true").unwrap(), Proof::Machine);
    let c = Proof::Certificate { region: "eu-central-1".into(), alias: "kermanich-prod".into() };
    assert_eq!(one("certificate: {region: eu-central-1, alias: kermanich-prod}").unwrap(), c);
    for bad in [
        "machine: false",
        "machine: true, key: /k",
        "machine: false, key: /k",
        "certificate: {region: eu-central-1}, token: /t",
        "certificate: {region: eu-central-1}",
        "certificate: {region: evil.example.com/, alias: a}",
        "certificate: {region: eu-central-1, alias: \"a/b\"}",
        "certificate: true",
    ] {
        assert!(one(bad).is_err(), "{bad}");
    }
    assert!(read("aws:\n  \"12\": {reader: a, writer: b, key: /k}\n").contains("no account"));
}
