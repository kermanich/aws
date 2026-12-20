//! The simulation against AWS's own client, and the behaviour that a client cannot show.
use kermanich_aws_sim::{Aws, Settings, http::serve};
use kermanich_aws_wire::Request;
use serde_json::json;
use std::time::{Duration, Instant};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs KERMANICH_BOTO_PYTHON, a Python with boto3"]
async fn the_client_of_aws_understands_it() {
    let python = std::env::var("KERMANICH_BOTO_PYTHON").expect("KERMANICH_BOTO_PYTHON is set");
    let start = Instant::now();
    let set = Settings { rate: 1e6, ..Settings::default() };
    let aws = Aws::new(set, move || 1_790_000_000_000 + (start.elapsed() * 1000).as_millis() as u64);
    aws.add_user(
        "root",
        "AKIASIMULATION",
        "simulation",
        vec![json!({"Statement": {"Effect": "Allow", "Action": "*"}})],
    );
    let at = serve(aws.clone(), "127.0.0.1:0".parse().unwrap()).await.unwrap();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/boto.py");
    let run = tokio::process::Command::new(python).arg(script).arg(format!("http://{at}")).output();
    let out = tokio::time::timeout(Duration::from_secs(120), run).await.unwrap().unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(aws.log().len() > 100, "the client has really called the simulation");
}

#[tokio::test]
async fn only_the_last_calls_are_remembered() {
    let aws = Aws::new(Settings { log: 100, ..Settings::default() }, || 1_790_000_000_000);
    for i in 0..250 {
        let r = Request { body: format!("Action=N{i}").into_bytes(), ..form() };
        aws.handle(&r).unwrap();
    }
    let log = aws.log();
    assert_eq!((log.len(), log[0].action.as_str(), log[99].action.as_str()), (100, "N150", "N249"));
}
/// Without a signature, so it is refused, and noted.
fn form() -> Request {
    Request {
        method: "POST".into(),
        path: "/".into(),
        headers: vec![("content-type".into(), "application/x-www-form-urlencoded".into())],
        ..Request::default()
    }
}
