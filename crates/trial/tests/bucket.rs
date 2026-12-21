//! `Bucket` with the class `aws`, on a simulated S3.
#[path = "common/bench.rs"]
#[allow(dead_code)]
mod bench;
#[path = "common/limit.rs"]
mod limit;
use bench::{Bench, REGION, TARGET, minutes};
use kermanich_aws_sim::Settings;
use kermanich_control::builtin::aws::bucket::{BUCKET, POLICY};
use kermanich_model::{Loss, Value};
use serde_json::json;

const MEDIA: &str = "kind: Bucket\nname: media\nspec:\n  class: aws\n";

#[tokio::test(start_paused = true)]
async fn never_public_always_with_versions_and_never_emptied() {
    let b = Bench::new(Settings { read_lag: 20_000, lose_answer: 0.02, ..Settings::default() });
    let p = b.plan(MEDIA).await.unwrap();
    assert_eq!(p.lines.iter().filter(|l| l.object.starts_with(BUCKET)).count(), 2, "{:?}", p.lines);
    b.apply(MEDIA).await;
    b.ready(minutes(20)).await;
    let real = b.real(BUCKET).pop().unwrap();
    assert_eq!(real.model["VersioningConfiguration"]["Status"], "Enabled");
    let closed = real.model["PublicAccessBlockConfiguration"].as_object().unwrap();
    assert!(closed.len() == 4 && closed.values().all(|v| *v == true), "{closed:?}");
    assert_eq!(real.model["LifecycleConfiguration"]["Rules"].as_array().unwrap().len(), 1);
    let policy = &b.real(POLICY)[0].model["PolicyDocument"]["Statement"][0];
    assert_eq!(
        policy["Resource"],
        json!([real.model["Arn"], format!("{}/*", real.model["Arn"].as_str().unwrap())])
    );
    let o = b.object("Bucket/media");
    let said = |k: &str| o.status.get(k).and_then(Value::as_text).unwrap_or_default().to_owned();
    assert_eq!((said("bucket"), said("region")), (real.id.clone(), REGION.into()));
    assert_eq!(said("endpoint"), format!("https://s3.{REGION}.amazonaws.com"));

    // A limit for old versions deletes content, so it waits for a signature.
    b.sim.put_file(&real.id, "a", b"one");
    b.sim.put_file(&real.id, "a", b"two");
    let short = format!("{MEDIA}  versions: {{keep: 30d}}\n");
    let p = b.plan(&short).await.unwrap();
    assert!(p.lines.iter().any(|l| l.loss != Loss::Nothing), "{:?}", p.lines);
    b.apply(&short).await;
    let rules =
        |b: &Bench| b.real(BUCKET)[0].model["LifecycleConfiguration"]["Rules"].as_array().unwrap().len();
    tokio::time::sleep(minutes(30)).await;
    assert_eq!(rules(&b), 1, "nobody has signed");
    let permit = async || {
        for o in b.life.of(&b.id) {
            b.life.permit(&o.label()).await.unwrap();
        }
    };
    permit().await;
    b.until("the new rule", minutes(20), |b| rules(b) == 2).await;

    // A person opens it by hand. The files say `report`, so it is reported.
    assert!(
        b.sim.edit(REGION, BUCKET, &real.id, |m| m["VersioningConfiguration"]["Status"] = json!("Suspended"))
    );
    b.until("drift", minutes(90), |b| {
        b.object(&format!("{BUCKET}/media"))
            .condition("Drift")
            .is_some_and(|c| c.text.contains("VersioningConfiguration"))
    })
    .await;

    // Deleting it, signed again and again, stops at the content.
    b.life.apply(&b.empty(), TARGET).await.unwrap();
    let mut why = false;
    for _ in 0..60 {
        permit().await;
        tokio::time::sleep(minutes(1)).await;
        assert_eq!(b.sim.files(&real.id), 2, "{}", b.state());
        // A lost answer may hide the reason for a moment.
        why |= b.state().contains("empty");
    }
    assert!(why, "{}", b.state());
}

#[tokio::test(start_paused = true)]
async fn mistakes_are_found_in_the_plan() {
    let b = Bench::new(Settings::default());
    for (text, why) in [
        ("kind: Bucket\nname: media\nspec: {}\n".to_owned(), "is required"),
        (format!("{MEDIA}  versions: {{keep: 36h}}\n"), "whole days"),
        (format!("{MEDIA}  public: [x]\n"), "public"),
    ] {
        let e = b.plan(&text).await.expect_err(why);
        assert!(e.contains(why), "{e}");
    }
    let e = b.life.plan(&b.files_with(MEDIA, false), TARGET).await.unwrap_err();
    assert!(e.contains("does not say in which account"), "{e}");
}
