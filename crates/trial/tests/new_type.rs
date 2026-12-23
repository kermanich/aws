//! AWS has a type that is not in our list yet, so nobody has said whether it holds data. In a program of its own, because
//! the types are read once for each program.
use kermanich_aws_sim::Settings;
use kermanich_aws_trial::{Options, Trial};
use kermanich_aws_types::{DATA_TYPES, build, data::DataList, default_schemas, schemas};
use kermanich_control::db::{OpKind, OpRow};
use kermanich_model::HoldsData;
use kermanich_types::package::Package;
use std::time::Duration;

const NEW: &str = "AWS::IAM::Role";
const OLD: &str = "AWS::EC2::VPC";
const REGION: &str = "eu-north-1";
const HOUR: Duration = Duration::from_secs(3600);

#[tokio::test(start_paused = true)]
async fn a_delete_of_a_type_that_nobody_has_looked_at_asks_a_person() {
    // Both hold nothing. One of them loses its line in the list.
    let list = DataList::parse("d", DATA_TYPES).unwrap();
    assert!([NEW, OLD].iter().all(|k| list.get(k).data == HoldsData::No));
    let less: String =
        DATA_TYPES.lines().filter(|l| !l.contains(&format!(" {NEW}: "))).map(|l| format!("{l}\n")).collect();
    let list = DataList::parse("d", &less).unwrap();
    let b = build(&schemas(&default_schemas()).unwrap(), &list, "test", "without one line").unwrap();
    assert!(b.missing.iter().any(|k| k == NEW));
    kermanich_types::install(Package::open(b.bytes).unwrap()).unwrap();

    let o = Options { region: REGION.into(), seed: 1, creates: 0, kill_within: 1, real: None };
    let t = Trial::new(o, Settings::default()).unwrap();
    let life = t.machine.start();
    let id = t.machine.world.id();
    // Many stay, so that their number is no reason to ask.
    let files = |roles: usize, networks: usize| {
        let head = format!(
            "target: {id}\ninstallation: {}\nnamespace: /test\naws:\n  account: \"{}\"\n  region: {REGION}\n  manage: true\n",
            t.run, t.machine.place.account
        );
        let role = |i| {
            format!(
                "kind: {NEW}\nname: r{i}\nspec:\n  AssumeRolePolicyDocument:\n    Version: \"2012-10-17\"\n    Statement:\n      \
                 - {{Effect: Allow, Principal: {{Service: sqs.amazonaws.com}}, Action: \"sts:AssumeRole\"}}\n"
            )
        };
        let network = |i| format!("kind: {OLD}\nname: n{i}\nspec: {{CidrBlock: 10.{i}.0.0/16}}\n");
        let all: Vec<String> = (0..roles).map(role).chain((0..networks).map(network)).collect();
        vec![
            ("targets/test/target.yaml".to_owned(), head.into_bytes()),
            ("targets/test/all.yaml".to_owned(), all.join("---\n").into_bytes()),
        ]
    };
    life.apply(&files(10, 10), "targets/test").await.unwrap();
    life.settled(&id, HOUR).await.unwrap();
    let there = |k: &str| t.sim.as_ref().unwrap().objects().iter().filter(|o| o.kind == k).count();
    let (roles, networks) = (there(NEW), there(OLD));

    // The one that is known leaves the files, and goes.
    life.apply(&files(10, 9), "targets/test").await.unwrap();
    tokio::time::sleep(HOUR).await;
    assert_eq!((there(NEW), there(OLD)), (roles, networks - 1));
    // The other one does, and a person is asked.
    life.apply(&files(9, 9), "targets/test").await.unwrap();
    tokio::time::sleep(3 * HOUR).await;
    let open = |o: &OpRow| matches!(o.kind, OpKind::Permit { at: None });
    let asked: Vec<OpRow> = life.view().rows::<OpRow>("").into_iter().filter(open).collect();
    assert_eq!(asked.iter().map(|o| o.label.as_str()).collect::<Vec<_>>(), [format!("{NEW}/r9")]);
    assert!(asked[0].loses.join(" ").contains("nobody has looked at this type"), "{:?}", asked[0].loses);
    assert_eq!((there(NEW), there(OLD)), (roles, networks - 1));
    life.permit(&asked[0].label).await.unwrap();
    tokio::time::sleep(HOUR).await;
    assert_eq!((there(NEW), there(OLD)), (roles - 1, networks - 1));
}
