//! What files would cost before anything is made, and what an account has cost. With AWS's real list prices for a few
//! things, from a simulated price list.
#[path = "common/bench.rs"]
#[allow(dead_code)]
mod bench;
use bench::{Bench, TARGET, minutes};
use kermanich_aws_sim::Settings;
use kermanich_proto::{
    client::{Reply, Request},
    cloud::{AccountBill, CloudReply, CloudRequest, Cost, Price, PriceList},
};

async fn price(b: &Bench, objects: &str) -> PriceList {
    let r = CloudRequest::Price { files: b.files(objects), target: TARGET.into() };
    match b.life.ask(Request::Cloud(r)).await.unwrap() {
        Reply::Cloud(CloudReply::Price(l)) => *l,
        x => panic!("{x:?}"),
    }
}
async fn costs(b: &Bench, days: u32) -> Vec<AccountBill> {
    match b.life.ask(Request::Cloud(CloudRequest::Costs { days })).await.unwrap() {
        Reply::Cloud(CloudReply::Costs(l)) => l,
        x => panic!("{x:?}"),
    }
}
fn month(l: &[Price], object: &str) -> u64 {
    match l.iter().find(|p| p.object == object).map(|p| &p.cost) {
        Some(Cost::Month(m)) => *m,
        x => panic!("{object}: {x:?} of {l:#?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn the_price_is_known_before_anything_is_made() {
    let b = Bench::new(Settings::default());
    let volume = |gib: u32| {
        format!(
            "kind: AWS::EC2::Volume\nname: data\nspec: {{AvailabilityZone: eu-central-1a, Size: {gib}, VolumeType: gp3}}\n"
        )
    };
    let more = "---\nkind: AWS::RDS::DBInstance\nname: db\nspec: {Engine: postgres, DBInstanceClass: db.t4g.micro, \
                MultiAZ: true, AllocatedStorage: '20', StorageType: gp3, ManageMasterUserPassword: true, MasterUsername: a}\n\
                ---\nkind: AWS::EC2::EIP\nname: ip\nspec: {}\n\
                ---\nkind: AWS::KMS::Key\nname: key\nspec: {}\n\
                ---\nkind: AWS::SQS::Queue\nname: q\nspec: {}\n\
                ---\nkind: AWS::IAM::ManagedPolicy\nname: p\nspec: {PolicyDocument: {Version: '2012-10-17', Statement: []}}\n";
    let l = price(&b, &format!("{}{more}", volume(100))).await;
    assert!(l.now.is_empty(), "nothing is there");
    let of = |o: &str| month(&l.after, o);
    // 100 * 0.0952, and 730 * 0.037 + 20 * 0.274.
    assert_eq!(of("AWS::EC2::Volume/data"), 9_520_000);
    assert_eq!(of("AWS::RDS::DBInstance/db"), 27_010_000 + 5_480_000);
    assert_eq!((of("AWS::EC2::EIP/ip"), of("AWS::KMS::Key/key")), (3_650_000, 1_000_000));
    let cost = |o: &str| l.after.iter().find(|p| p.object == o).unwrap().cost.clone();
    assert_eq!((cost("AWS::SQS::Queue/q"), cost("AWS::IAM::ManagedPolicy/p")), (Cost::ByUse, Cost::Free));
    assert!(b.real("AWS::EC2::Volume").is_empty() && b.life.of(&b.id).is_empty(), "nothing was made");

    // Then against what is there.
    b.apply(&volume(100)).await;
    b.ready(minutes(20)).await;
    let l = price(&b, &volume(300)).await;
    let of = |l: &[Price]| month(l, "AWS::EC2::Volume/data");
    assert_eq!((of(&l.now), of(&l.after)), (9_520_000, 28_560_000));
}

#[tokio::test(start_paused = true)]
async fn parts_of_a_machine_group_have_their_prices() {
    let b = Bench::new(Settings::default());
    let group = |count: u32, kind: &str| {
        format!(
            "kind: NodeGroup\nname: web\nspec:\n  class: aws\n  machines: {count}\n  aws: {{subnet: {}, image: ami-0123456789abcdef0, \
             type: {kind}, disk: 30Gi}}\n",
            b.subnets[0]
        )
    };
    let l = price(&b, &group(2, "t4g.small")).await;
    // 730 * 0.0192 and 30 * 0.0952 for each.
    for n in ["AWS::EC2::Instance/web-1", "AWS::EC2::Instance/web-2"] {
        assert_eq!(month(&l.after, n), 14_016_000 + 2_856_000, "{:#?}", l.after);
    }
    assert!(l.after.iter().any(|p| p.note.contains("spot")), "{:#?}", l.after);
    // A type that the list does not have is said to be unknown.
    let l = price(&b, &group(1, "x99.large")).await;
    assert!(
        l.after.iter().any(|p| p.cost == Cost::Unknown && p.note.contains("x99.large")),
        "{:#?}",
        l.after
    );
}

#[tokio::test(start_paused = true)]
async fn the_bill_of_an_account_is_told_by_day() {
    let b = Bench::new(Settings::default());
    b.apply("kind: AWS::SQS::Queue\nname: q\nspec: {}\n").await;
    let l = costs(&b, 3).await;
    let [a] = &l[..] else { panic!("{l:?}") };
    assert!(a.problem.is_none(), "{a:?}");
    assert_eq!(a.bill.days.len(), 3);
    assert_eq!(a.bill.days[0].services[0], ("Amazon Relational Database Service".into(), 1_234_568));
    assert!(a.bill.days.iter().all(|d| d.estimated));
}

#[tokio::test(start_paused = true)]
async fn whoever_leaves_sees_what_is_left() {
    let b = Bench::new(Settings::default());
    // The first one cannot carry a mark.
    let files = "kind: AWS::EC2::PlacementGroup\nname: q\nspec: {Strategy: spread}\n---\n\
                 kind: AWS::EC2::VPC\nname: net\nspec: {CidrBlock: 10.90.0.0/24}\n";
    b.apply(files).await;
    b.ready(minutes(20)).await;
    let left = async || {
        let r = CloudRequest::Left { place: b.trial.machine.place.clone() };
        let l = match b.life.ask(Request::Cloud(r)).await.unwrap() {
            Reply::Cloud(CloudReply::Left(l)) => l.all,
            x => panic!("{x:?}"),
        };
        let mut objects: Vec<_> = l.into_iter().map(|x| x.1.unwrap_or_default()).collect();
        objects.sort();
        objects
    };
    let ours = ["AWS::EC2::PlacementGroup/q", "AWS::EC2::VPC/net"];
    assert_eq!(left().await, ours);
    // One of another installation is none of our business, and one that nobody knows is named as such.
    let make = |i: &str| {
        let t = serde_json::json!([{"Key": "kermanich:installation", "Value": i}]);
        b.sim.make(bench::REGION, "AWS::SQS::Queue", serde_json::json!({"QueueName": i, "Tags": t})).unwrap();
    };
    make("another");
    make(&b.trial.machine.installation);
    assert_eq!(left().await, ["", ours[0], ours[1]]);
    // The target goes, and only the unknown one stays.
    b.life.apply(&b.empty(), TARGET).await.unwrap();
    // So many of a target at once need a person, also without any data.
    tokio::time::sleep(minutes(5)).await;
    assert_eq!(left().await, ["", ours[0], ours[1]]);
    for o in ours {
        b.life.permit(o).await.unwrap();
    }
    tokio::time::sleep(minutes(30)).await;
    assert_eq!(left().await, [""]);
}
