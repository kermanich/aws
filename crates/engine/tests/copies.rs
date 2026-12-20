//! What only the texts of AWS say, found by comparing with the Terraform provider.
mod common;
use common::{REGION, World, object, v};
use kermanich_aws_sim::Settings;
use kermanich_conform::{End, Run};
use kermanich_model::Loss;
use kermanich_proto::engine::{Engine, PlanInput, Step};
use serde_json::{Value as Json, json};

const DATABASE: &str = "AWS::RDS::DBInstance";

fn database(more: Json) -> Json {
    let mut m = json!({
        "Engine": "postgres", "EngineVersion": "16", "DBInstanceClass": "db.t4g.micro", "AllocatedStorage": "20",
        "MasterUsername": "main", "ManageMasterUserPassword": true, "DBSubnetGroupName": "group",
    });
    m.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    m
}
/// A wanted database that exists, made by hand with `real` and described by `told`.
async fn retire(w: &World, real: Json, told: Json) -> (End, usize, Vec<Loss>) {
    w.network();
    let id = w.account.make(REGION, DATABASE, database(real)).unwrap();
    let account = Account(w);
    let mut run = Run::new(&w.engine, &account, object(DATABASE, "x", database(told)));
    run.handle = Some(format!("123456789012/{REGION}/{id}"));
    run.retire();
    let end = run.settle().await;
    let losses = run.calls.iter().map(|c| c.loss.clone()).collect();
    (end, w.of("AWS::RDS::DBSnapshot").len(), losses)
}
struct Account<'a>(&'a World);
impl kermanich_conform::World for Account<'_> {
    fn snapshot(&self) -> kermanich_proto::BoxFuture<'_, String> {
        Box::pin(async { String::new() })
    }
    fn count<'a>(&'a self, _: &'a kermanich_model::Object) -> kermanich_proto::BoxFuture<'a, usize> {
        Box::pin(async { self.0.of(DATABASE).len() })
    }
    fn destroyed(&self) -> kermanich_proto::BoxFuture<'_, Vec<kermanich_conform::Destroyed>> {
        Box::pin(async { vec![] })
    }
    fn set_broken(&self, _: bool) -> kermanich_proto::BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn by_hand<'a>(
        &'a self,
        _: &'a kermanich_model::Object,
    ) -> kermanich_proto::BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
    fn children<'a>(
        &'a self,
        _: &'a kermanich_model::Object,
        _: &'a [kermanich_proto::engine::Child],
    ) -> kermanich_proto::BoxFuture<'a, Vec<kermanich_model::Object>> {
        Box::pin(async { vec![] })
    }
    fn cloud(&self, observe: bool) -> Option<kermanich_proto::cloud::InCloud> {
        Some(self.0.cloud(!observe))
    }
    fn now(&self) -> u64 {
        self.0.now()
    }
}

#[tokio::test(start_paused = true)]
async fn a_replica_goes_without_a_snapshot_and_says_so() {
    let w = World::new(Settings::default());
    let copy = json!({"SourceDBInstanceIdentifier": "main"});
    let (end, snapshots, losses) = retire(&w, copy.clone(), copy).await;
    assert_eq!((end, snapshots), (End::Gone, 0));
    let text = format!("{losses:?}");
    assert!(text.contains("read replica of main") && text.contains("no last snapshot"), "{text}");
}
/// Somebody promoted it, and its file still calls it a replica.
#[tokio::test(start_paused = true)]
async fn a_promoted_replica_is_not_thrown_away() {
    let w = World::new(Settings::default());
    let (end, _, _) = retire(&w, json!({}), json!({"SourceDBInstanceIdentifier": "main"})).await;
    assert_ne!(end, End::Gone);
    assert_eq!(w.of(DATABASE).len(), 1);
    assert!(w.of(DATABASE)[0].model["_gone_at"].is_null(), "it is being deleted");
}
#[tokio::test(start_paused = true)]
async fn what_a_key_is_never_changes() {
    let w = World::new(Settings::default());
    let account = Account(&w);
    let mut run = Run::new(&w.engine, &account, object("AWS::KMS::Key", "x", json!({"Description": "a"})));
    assert_eq!(run.settle().await, End::Settled);
    let before = Some(run.subject());
    run.change(v(json!({"Description": "a", "KeySpec": "RSA_2048", "KeyUsage": "SIGN_VERIFY"})));
    let after = Some(run.object.clone());
    let plan = w.engine.plan(&PlanInput { before, after, namespace_path: "/x".into() }).await;
    assert!(plan.unwrap_err().to_string().contains("never change"));
    let mut s = run.subject();
    s.reading = Some(w.engine.read(&s).await);
    assert!(!matches!(w.engine.next(&s).step, Step::Call(_)));
}
