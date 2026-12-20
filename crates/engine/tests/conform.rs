//! The conformance checks of the sdk, for the ten types in depth and some others that only their
//! schema describes. Every type is created, changed and deleted, with a kill before and after every
//! call, and adopted.
mod common;
use common::{REGION, World, v};
use kermanich_aws_sim::Settings;
use kermanich_conform::{Case, Destroyed, check};
use kermanich_model::Object;
use kermanich_proto::{BoxFuture, cloud::InCloud, engine::Child};
use serde_json::{Value as Json, json};
use std::time::Duration;

struct Account<'a>(&'a World);
impl kermanich_conform::World for Account<'_> {
    fn snapshot(&self) -> BoxFuture<'_, String> {
        let all: Vec<String> =
            self.0.account.objects().iter().map(|o| format!("{} {} {}", o.kind, o.id, o.model)).collect();
        Box::pin(async move { all.join("\n") })
    }
    fn count<'a>(&'a self, o: &'a Object) -> BoxFuture<'a, usize> {
        // Keys stay for 30 days; the engine has done its part.
        let mine = |x: &kermanich_aws_sim::Object| {
            // Records have no tags, and there is one name for all cases here.
            x.kind == "AWS::Route53::RecordSet" && !x.by_aws
                || x.kind != "AWS::RDS::DBSnapshot"
                    && x.model["_gone_at"].is_null()
                    && x.model.to_string().contains(&o.id.to_string())
        };
        let n = self.0.account.objects().iter().filter(|x| mine(x)).count();
        Box::pin(async move { n })
    }
    fn destroyed(&self) -> BoxFuture<'_, Vec<Destroyed>> {
        Box::pin(async { vec![] })
    }
    fn set_broken(&self, broken: bool) -> BoxFuture<'_, ()> {
        self.0.account.settings(|s| s.server_error = if broken { 1.0 } else { 0.0 });
        Box::pin(async {})
    }
    fn by_hand<'a>(&'a self, o: &'a Object) -> BoxFuture<'a, Option<String>> {
        let id = self.0.account.make(REGION, &o.kind, o.spec.to_json().unwrap()).unwrap();
        Box::pin(async move { Some(format!("123456789012/{REGION}/{id}")) })
    }
    fn children<'a>(&'a self, _: &'a Object, _: &'a [Child]) -> BoxFuture<'a, Vec<Object>> {
        Box::pin(async { vec![] })
    }
    fn settle(&self) -> Option<Duration> {
        Some(Duration::from_secs(15))
    }
    fn cloud(&self, observe: bool) -> Option<InCloud> {
        Some(self.0.cloud(!observe))
    }
    fn now(&self) -> u64 {
        self.0.now()
    }
}

async fn conforms(kind: &str, spec: Json, change: Json, world: impl Fn(&World) -> (Json, Json)) {
    // Slow without optimisation, above all for databases.
    for seed in 1..=if cfg!(debug_assertions) { 1 } else { 3 } {
        let w = World::new(Settings { seed, ..Settings::default() });
        let (a, b) = world(&w);
        let merge = |x: &Json, y: Json| {
            let mut m = x.as_object().unwrap().clone();
            m.extend(y.as_object().unwrap().clone());
            Json::Object(m)
        };
        let (spec, change) = (merge(&spec, a), merge(&merge(&spec, change.clone()), b));
        let case = Case { kind: kind.into(), name: "x".into(), spec: v(spec), change: Some(v(change)) };
        let found = check(&w.engine, &Account(&w), &case).await.unwrap();
        assert!(
            found.is_empty(),
            "{kind}, seed {seed}:\n{}",
            found.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n")
        );
        assert!(w.account.log().len() > 20, "nothing was really called");
    }
}
fn nothing(_: &World) -> (Json, Json) {
    (json!({}), json!({}))
}

#[tokio::test(start_paused = true)]
async fn vpc() {
    conforms(
        "AWS::EC2::VPC",
        json!({"CidrBlock": "10.9.0.0/16"}),
        json!({"EnableDnsHostnames": true, "Tags": [{"Key": "a", "Value": "b"}]}),
        nothing,
    )
    .await;
}
#[tokio::test(start_paused = true)]
async fn vpc_with_another_network() {
    conforms(
        "AWS::EC2::VPC",
        json!({"CidrBlock": "10.9.0.0/16"}),
        json!({"CidrBlock": "10.8.0.0/16"}),
        nothing,
    )
    .await;
}
#[tokio::test(start_paused = true)]
async fn security_group() {
    let rules = json!([{"IpProtocol": "TCP", "FromPort": 443, "ToPort": 443, "CidrIp": "0.0.0.0/0"}, {"IpProtocol": "17", "FromPort": 53, "ToPort": 53, "CidrIp": "10.0.0.0/8"}]);
    conforms("AWS::EC2::SecurityGroup", json!({"GroupDescription": "d", "SecurityGroupIngress": rules}), json!({"SecurityGroupIngress": [{"IpProtocol": "tcp", "FromPort": 80, "ToPort": 80, "CidrIp": "0.0.0.0/0"}]}), |w| {
        let (vpc, _) = w.network();
        (json!({"VpcId": vpc}), json!({"VpcId": vpc}))
    })
    .await;
}
#[tokio::test(start_paused = true)]
async fn role() {
    let trust = json!({"Version": "2012-10-17", "Statement": {"Effect": "Allow", "Principal": {"AWS": ["123456789012"]}, "Action": ["sts:AssumeRole"]}});
    conforms(
        "AWS::IAM::Role",
        json!({"AssumeRolePolicyDocument": trust}),
        json!({"MaxSessionDuration": 7200, "Description": "x"}),
        nothing,
    )
    .await;
}
#[tokio::test(start_paused = true)]
async fn key() {
    conforms("AWS::KMS::Key", json!({"Description": "a"}), json!({"EnableKeyRotation": true}), nothing).await;
}
#[tokio::test(start_paused = true)]
async fn bucket() {
    conforms(
        "AWS::S3::Bucket",
        json!({}),
        json!({"VersioningConfiguration": {"Status": "Enabled"}}),
        nothing,
    )
    .await;
}
#[tokio::test(start_paused = true)]
async fn queue() {
    conforms(
        "AWS::SQS::Queue",
        json!({"VisibilityTimeout": 60}),
        json!({"VisibilityTimeout": 90, "DelaySeconds": 5}),
        nothing,
    )
    .await;
}
#[tokio::test(start_paused = true)]
async fn log_group_that_only_its_schema_describes() {
    conforms("AWS::Logs::LogGroup", json!({"RetentionInDays": 7}), json!({"RetentionInDays": 30}), nothing)
        .await;
}

#[tokio::test(start_paused = true)]
async fn subnet_whose_place_is_taken_by_the_old_one() {
    let w = |w: &World| {
        let (vpc, _) = w.network();
        (json!({"VpcId": vpc}), json!({"VpcId": vpc}))
    };
    let zone = |z: &str| json!({"CidrBlock": "10.0.7.0/24", "AvailabilityZone": format!("{REGION}{z}")});
    conforms("AWS::EC2::Subnet", zone("a"), zone("b"), w).await;
}
#[tokio::test(start_paused = true)]
async fn record_set() {
    let w = |w: &World| {
        let zone =
            w.account.make(REGION, "AWS::Route53::HostedZone", json!({"Name": "example.org"})).unwrap();
        (json!({"HostedZoneId": zone}), json!({"HostedZoneId": zone}))
    };
    // One name for all cases: the one before is always gone.
    let record =
        |v: &str| json!({"Name": "WWW.example.org.", "Type": "A", "TTL": "300", "ResourceRecords": [v]});
    conforms("AWS::Route53::RecordSet", record("192.0.2.1"), record("192.0.2.2"), w).await;
}
#[tokio::test(start_paused = true)]
async fn subnet_group() {
    let w = |w: &World| {
        let (_, s) = w.network();
        (json!({"SubnetIds": s}), json!({"SubnetIds": s}))
    };
    conforms(
        "AWS::RDS::DBSubnetGroup",
        json!({"DBSubnetGroupDescription": "a"}),
        json!({"DBSubnetGroupDescription": "b"}),
        w,
    )
    .await;
}
#[tokio::test(start_paused = true)]
async fn database() {
    let spec = json!({"Engine": "postgres", "EngineVersion": "16", "DBInstanceClass": "db.t4g.micro", "AllocatedStorage": "20",
        "MasterUsername": "main", "ManageMasterUserPassword": true, "DBSubnetGroupName": "group"});
    let w = |w: &World| {
        w.network();
        (json!({}), json!({}))
    };
    conforms("AWS::RDS::DBInstance", spec, json!({"AllocatedStorage": "30", "BackupRetentionPeriod": 7}), w)
        .await;
}
