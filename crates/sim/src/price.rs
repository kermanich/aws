//! AWS Price List and Cost Explorer. Models: `pricing/2017-10-15`, `ce/2017-10-25`.
//!
//! The prices are lines of AWS's public list for eu-central-1, read on 2026-12-22, with the neighbours that could be
//! taken for them. Any other region has none here.
use crate::{Answer, Call, Fail, World, fail, iam};
use serde_json::{Value as Json, json};

/// Service, usage, unit, dollars, and the fields by which lines differ.
type Line = (&'static str, &'static str, &'static str, &'static str, &'static [(&'static str, &'static str)]);
const LINUX: &[(&str, &str)] = &[
    ("operation", "RunInstances"),
    ("operatingSystem", "Linux"),
    ("tenancy", "Shared"),
    ("preInstalledSw", "NA"),
];
const LINES: &[Line] = &[
    ("AmazonEC2", "EUC1-BoxUsage:t4g.small", "Hrs", "0.0192000000", LINUX),
    ("AmazonEC2", "EUC1-BoxUsage:t4g.medium", "Hrs", "0.0384000000", LINUX),
    ("AmazonEC2", "EUC1-UnusedBox:t4g.medium", "Hrs", "0.0384000000", LINUX),
    ("AmazonEC2", "EUC1-Reservation:t4g.medium", "Hrs", "0.0000000000", LINUX),
    ("AmazonEC2", "EUC1-EBS:VolumeUsage.gp3", "GB-Mo", "0.0952000000", &[("volumeApiName", "gp3")]),
    ("AmazonEC2", "EUC1-EBS:VolumeP-IOPS.gp3", "IOPS-Mo", "0.0060000000", &[("volumeApiName", "gp3")]),
    (
        "AmazonEC2",
        "EUC1-EBS:VolumeP-Throughput.gp3",
        "GiBps-mo",
        "48.7424000000",
        &[("volumeApiName", "gp3")],
    ),
    ("AmazonEC2", "EUC1-NatGateway-Hours", "Hrs", "0.0520000000", &[("operation", "NatGateway")]),
    (
        "AmazonEC2",
        "EUC1-RegionalNatGateway-Hours",
        "Hrs",
        "0.0520000000",
        &[("operation", "RegionalNatGateway")],
    ),
    (
        "AmazonVPC",
        "EUC1-PublicIPv4:InUseAddress",
        "Hrs",
        "0.0050000000",
        &[("group", "VPCPublicIPv4Address")],
    ),
    ("AmazonVPC", "EUC1-PublicIPv4:IdleAddress", "Hrs", "0.0050000000", &[("group", "VPCPublicIPv4Address")]),
    ("AWSELB", "EUC1-LoadBalancerUsage", "Hrs", "0.0270000000", &[("operation", "LoadBalancing:Network")]),
    ("AWSELB", "EUC1-TS-LoadBalancerUsage", "Hrs", "0.0060000000", &[("operation", "LoadBalancing:Network")]),
    (
        "AWSELB",
        "EUC1-LoadBalancerUsage",
        "Hrs",
        "0.0270000000",
        &[("operation", "LoadBalancing:Application")],
    ),
    ("AWSELB", "EUC1-LoadBalancerUsage", "Hrs", "0.0147000000", &[("operation", "LoadBalancing:Gateway")]),
    (
        "AmazonRDS",
        "EUC1-InstanceUsage:db.t4g.micro",
        "Hrs",
        "0.0190000000",
        &[("databaseEngine", "PostgreSQL")],
    ),
    ("AmazonRDS", "EUC1-InstanceUsage:db.t4g.micro", "Hrs", "0.0190000000", &[("databaseEngine", "MySQL")]),
    (
        "AmazonRDS",
        "EUC1-Multi-AZUsage:db.t4g.micro",
        "Hrs",
        "0.0370000000",
        &[("databaseEngine", "PostgreSQL")],
    ),
    ("AmazonRDS", "EUC1-UnusedBox:db.t4g.micro", "Hrs", "0.0190000000", &[("databaseEngine", "PostgreSQL")]),
    ("AmazonRDS", "EUC1-RDS:GP3-Storage", "GB-Mo", "0.1370000000", &[("databaseEngine", "PostgreSQL")]),
    (
        "AmazonRDS",
        "EUC1-RDS:Multi-AZ-GP3-Storage",
        "GB-Mo",
        "0.2740000000",
        &[("databaseEngine", "PostgreSQL")],
    ),
    (
        "AmazonElastiCache",
        "EUC1-NodeUsage:cache.t4g.micro",
        "Hrs",
        "0.0144000000",
        &[("cacheEngine", "Valkey")],
    ),
    (
        "AmazonElastiCache",
        "EUC1-NodeUsage:cache.t4g.micro",
        "Hrs",
        "0.0180000000",
        &[("cacheEngine", "Redis")],
    ),
    ("awskms", "eu-central-1-KMS-Keys", "Keys", "1.0000000000", &[]),
    ("AWSSecretsManager", "EUC1-AWSSecretsManager-Secrets", "Secrets", "0.4000000000", &[]),
    ("AWSSecretsManager", "EUC1-AWSSecretsManagerAPIRequest", "API Requests", "0.0000050000", &[]),
    ("AmazonRoute53", "HostedZone", "HostedZone", "0.5000000000", &[]),
];

fn attributes((service, usage, _, _, more): &Line) -> Json {
    let mut a = json!({"servicecode": service, "usagetype": usage, "operation": ""});
    a["regionCode"] = json!(if *service == "AmazonRoute53" { "" } else { "eu-central-1" });
    if let Some((what, class)) =
        usage.split_once(':').filter(|(u, _)| !u.ends_with("EBS") && !u.ends_with("RDS"))
    {
        a["instanceType"] = json!(class);
        if *service == "AmazonEC2" {
            a["capacitystatus"] = json!(match what {
                "EUC1-BoxUsage" => "Used",
                "EUC1-UnusedBox" => "UnusedCapacityReservation",
                _ => "AllocatedCapacityReservation",
            });
        }
    }
    more.iter().for_each(|(k, v)| a[*k] = json!(v));
    a
}
pub(crate) fn list(w: &mut World, c: &Call, action: &str) -> Result<Answer, Fail> {
    iam::allow(w, c, &format!("pricing:{action}"), "AccessDeniedException")?;
    if action != "GetProducts" {
        return fail(400, "UnknownOperationException", action);
    }
    let filters = c.json["Filters"].as_array().cloned().unwrap_or_default();
    let fits = |l: &&Line| {
        let a = attributes(l);
        c.json["ServiceCode"] == l.0
            && filters.iter().all(|f| a[f["Field"].as_str().unwrap_or_default()] == f["Value"])
    };
    let all: Vec<String> = LINES
        .iter()
        .filter(fits)
        .map(|l| {
            let (unit, usd) = (l.2, l.3);
            let price =
                json!({"beginRange": "0", "endRange": "Inf", "unit": unit, "pricePerUnit": {"USD": usd}});
            let terms = json!({"OnDemand": {"A.B": {"priceDimensions": {"A.B.C": price}}}});
            json!({"product": {"attributes": attributes(l)}, "serviceCode": l.0, "terms": terms}).to_string()
        })
        .collect();
    // Small pages, so that whoever reads only the first one is found out.
    let from: usize = c.json["NextToken"].as_str().and_then(|t| t.parse().ok()).unwrap_or(0);
    let mut a =
        json!({"FormatVersion": "aws_v1", "PriceList": all.iter().skip(from).take(1).collect::<Vec<_>>()});
    if from + 1 < all.len() {
        a["NextToken"] = json!((from + 1).to_string());
    }
    Ok(Answer::Json("1.1", a))
}
/// Nothing here adds up what the simulated objects cost: every day has the same made-up bill.
pub(crate) fn costs(w: &mut World, c: &Call, action: &str) -> Result<Answer, Fail> {
    iam::allow(w, c, &format!("ce:{action}"), "AccessDeniedException")?;
    if action != "GetCostAndUsage" {
        return fail(400, "UnknownOperationException", action);
    }
    let day = |k: &str| c.json["TimePeriod"][k].as_str().and_then(|d| d.parse::<jiff::civil::Date>().ok());
    let (Some(from), Some(to)) = (day("Start"), day("End")) else {
        return fail(400, "ValidationException", "TimePeriod");
    };
    if from >= to {
        return fail(
            400,
            "ValidationException",
            "Start date (and hour) should be before end date (and hour)",
        );
    }
    let group = |name: &str, usd: &str| json!({"Keys": [name], "Metrics": {"UnblendedCost": {"Amount": usd, "Unit": "USD"}}});
    let days: Vec<Json> = from
        .series(jiff::Span::new().days(1))
        .take_while(|d| *d < to)
        .map(|d| {
            json!({
                "TimePeriod": {"Start": d.to_string(), "End": d.tomorrow().map(|d| d.to_string()).unwrap_or_default()},
                "Groups": [group("Amazon Relational Database Service", "1.2345678901"), group("Tax", "2.0E-7")],
                "Total": {}, "Estimated": true,
            })
        })
        .collect();
    Ok(Answer::Json("1.1", json!({"ResultsByTime": days, "DimensionValueAttributes": []})))
}
