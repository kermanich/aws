//! `kermanich-aws-sim`: a simulated AWS account as a server.
use clap::Parser;
use kermanich_aws_sim::{Aws, Settings, http::serve};
use serde_json::json;
use std::{
    net::SocketAddr,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Parser)]
#[command(about = "A simulated AWS account. Nothing here reaches AWS")]
struct Args {
    #[arg(long, default_value = "127.0.0.1:7700")]
    listen: SocketAddr,
    #[arg(long, default_value = "123456789012")]
    account: String,
    /// Printed at the start, so that a run can be repeated
    #[arg(long)]
    seed: Option<u64>,
    /// How many times faster than real time the account lives
    #[arg(long, default_value_t = 1.0)]
    speed: f64,
    /// Adds the roles kermanich-reader and kermanich-writer, the user `broker` who may take them
    /// (AKIABROKER, secret broker) and the user `hand` who may do everything (AKIAHAND, secret hand)
    #[arg(long)]
    roles: bool,
    /// The metadata service answers as on a machine with this role
    #[arg(long)]
    machine_role: Option<String>,
    #[arg(long, default_value_t = 20.0)]
    rate: f64,
    #[arg(long, default_value_t = 0.0)]
    lose_answer: f64,
    #[arg(long, default_value_t = 0.0)]
    server_error: f64,
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let a = Args::parse();
    let seed = a.seed.unwrap_or_else(|| fastrand::u64(..));
    let (wall, start, speed) =
        (SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default(), Instant::now(), a.speed);
    let set = Settings {
        account: a.account,
        seed,
        rate: a.rate * speed,
        lose_answer: a.lose_answer,
        server_error: a.server_error,
        check_time: speed == 1.0,
        machine_role: a.machine_role,
        ..Settings::default()
    };
    let aws = Aws::new(set, move || (wall + start.elapsed().mul_f64(speed)).as_millis() as u64);
    let all = json!({"Statement": [{"Effect": "Allow", "Action": "*"}]});
    aws.add_user("root-of-the-simulation", "AKIASIMULATION", "simulation", vec![all]);
    if a.roles {
        aws.add_roles().map_err(std::io::Error::other)?;
    }
    let at = serve(aws, a.listen).await?;
    println!("http://{at} seed {seed} speed {speed}. Key AKIASIMULATION, secret simulation");
    tokio::signal::ctrl_c().await
}
