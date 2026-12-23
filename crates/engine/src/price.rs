//! What things cost before they are made, from AWS's public price list, and what an account has cost.
//!
//! A price is only given if exactly one line of the list fits. Everything else is said to be unknown, never to be 0.
use crate::{Aws, act::fault};
use kermanich_model::{Value, cloud::links};
use kermanich_proto::{
    Fault,
    cloud::{Bill, Cost, Day, InCloud, Look, Price, Quote, ToPrice},
};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;

/// AWS's own month in its price pages.
const HOURS: u64 = 730;

/// Some of one line of the price list, for a month.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Part {
    service: &'static str,
    /// Without what the region puts before it: `EUC1-BoxUsage:t4g.small`, `BoxUsage:t4g.small` in us-east-1.
    usage: String,
    /// Fields of the list that have to be equal.
    fields: Vec<(&'static str, String)>,
    /// The unit that the price has to be for. Another one means that the list has changed.
    unit: &'static str,
    /// Units a month, times 1000.
    milli: u64,
    what: String,
}
fn part(service: &'static str, usage: impl Into<String>, unit: &'static str, many: u64, what: &str) -> Part {
    let milli = many * if unit == "Hrs" { HOURS * 1000 } else { 1000 };
    Part { service, usage: usage.into(), fields: vec![], unit, milli, what: what.into() }
}
impl Part {
    fn with(mut self, field: &'static str, value: impl Into<String>) -> Part {
        self.fields.push((field, value.into()));
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Known {
    /// With what is not in the sum.
    Parts(Vec<Part>, &'static str),
    Free,
    ByUse(&'static str),
    Not(String),
}
use Known::{ByUse, Free, Not, Parts};

fn text<'a>(spec: &'a Value, path: &str, usual: &'a str) -> Result<&'a str, String> {
    match spec.get(path) {
        None | Some(Value::Null) => Ok(usual),
        Some(v) => v.as_text().ok_or_else(|| format!("{path} is known only later")),
    }
}
fn number(spec: &Value, path: &str, usual: u64) -> Result<u64, String> {
    match spec.get(path) {
        None | Some(Value::Null) => Ok(usual),
        // RDS wants a number as text.
        Some(Value::Text(t)) => t.parse().map_err(|_| format!("{path} is no number")),
        Some(v) => {
            v.as_int().and_then(|n| n.try_into().ok()).ok_or_else(|| format!("{path} is known only later"))
        }
    }
}
fn yes(spec: &Value, path: &str) -> bool {
    spec.get(path).and_then(Value::as_bool) == Some(true)
}
fn size(spec: &Value, path: &str) -> usize {
    spec.get(path).and_then(Value::as_list).map_or(0, <[_]>::len)
}

/// `at`: where the size and the other settings stand, `Size` for a volume and `VolumeSize` for a disk of a machine.
fn disk(spec: &Value, at: &str) -> Result<Vec<Part>, String> {
    let gib = number(spec, at, 0)?;
    if gib == 0 {
        return Err(format!("{at} is not given, so AWS takes the size of the image or snapshot"));
    }
    let kind = text(spec, "VolumeType", "gp2")?;
    if !["gp2", "gp3", "st1", "sc1"].contains(&kind) {
        return Err(format!("the price of disks of the type {kind} has several steps"));
    }
    let of = |p: Part| p.with("volumeApiName", kind);
    let what = format!("{gib} GiB {kind}");
    let mut all = vec![of(part("AmazonEC2", format!("EBS:VolumeUsage.{kind}"), "GB-Mo", gib, &what))];
    if kind == "gp3" {
        let (iops, speed) = (number(spec, "Iops", 3000)?, number(spec, "Throughput", 125)?);
        if iops > 3000 {
            all.push(of(part(
                "AmazonEC2",
                "EBS:VolumeP-IOPS.gp3",
                "IOPS-Mo",
                iops - 3000,
                "more IOPS than 3000",
            )));
        }
        if speed > 125 {
            let mut p =
                part("AmazonEC2", "EBS:VolumeP-Throughput.gp3", "GiBps-mo", 0, "more than 125 MiB a second");
            // The setting is in MiB a second.
            p.milli = (speed - 125) * 1000 / 1024;
            all.push(of(p));
        }
    }
    Ok(all)
}
fn address(many: u64) -> Part {
    let what =
        if many == 1 { "a public IPv4 address".into() } else { format!("{many} public IPv4 addresses") };
    part("AmazonVPC", "PublicIPv4:InUseAddress", "Hrs", many, &what).with("group", "VPCPublicIPv4Address")
}
/// `all`: the other objects of the question, for a machine that takes its settings from a launch template.
fn machine(spec: &Value, all: &[ToPrice]) -> Result<Known, String> {
    let none = Value::Null;
    let mut template = &none;
    if let Some(t) = spec.get("LaunchTemplate") {
        let mut l = vec![];
        links(t, "", &mut l);
        let t = l.first().and_then(|(_, l)| all.iter().find(|o| format!("{}/{}", o.kind, o.name) == l.from));
        let t = t.and_then(|t| t.spec.get("LaunchTemplateData"));
        template = t.ok_or("its launch template is not in these files")?;
    }
    // What the machine says itself is stronger.
    let from = |k: &str| if spec.get(k).is_some_and(|v| *v != Value::Null) { spec } else { template };
    let kind = text(from("InstanceType"), "InstanceType", "")?;
    if kind.is_empty() {
        return Err("InstanceType is not given".into());
    }
    if text(from("Tenancy"), "Tenancy", "default")? != "default" || spec.get("HostId").is_some() {
        return Err("a machine that shares its hardware with nobody has other prices".into());
    }
    let mut parts = vec![
        part("AmazonEC2", format!("BoxUsage:{kind}"), "Hrs", 1, kind)
            .with("operatingSystem", "Linux")
            .with("operation", "RunInstances")
            .with("tenancy", "Shared")
            .with("capacitystatus", "Used")
            .with("preInstalledSw", "NA"),
    ];
    let disks =
        from("BlockDeviceMappings").get("BlockDeviceMappings").and_then(Value::as_list).unwrap_or_default();
    for e in disks.iter().filter_map(|d| d.get("Ebs")) {
        parts.extend(disk(e, "VolumeSize")?);
    }
    let nets =
        from("NetworkInterfaces").get("NetworkInterfaces").and_then(Value::as_list).unwrap_or_default();
    let public = nets.iter().filter(|n| yes(n, "AssociatePublicIpAddress")).count() as u64;
    if public > 0 {
        parts.push(address(public));
    }
    let spot = template.get("InstanceMarketOptions.MarketType").and_then(Value::as_text) == Some("spot");
    Ok(Parts(
        parts,
        match spot {
            true => {
                "at most: spot costs less, and its price changes. A public address from the subnet comes on top"
            }
            false => "as Linux. A public address from the subnet comes on top",
        },
    ))
}
fn database(spec: &Value) -> Result<Known, String> {
    if spec.get("DBClusterIdentifier").is_some_and(|c| *c != Value::Null) {
        return Err("prices of clusters are not known here".into());
    }
    let class = text(spec, "DBInstanceClass", "")?;
    let engine = match text(spec, "Engine", "")? {
        "postgres" => "PostgreSQL",
        "mysql" => "MySQL",
        "mariadb" => "MariaDB",
        "" => return Err("Engine is not given, as for a database from a snapshot".into()),
        e => return Err(format!("prices for the engine {e} depend on its licence")),
    };
    if class.is_empty() {
        return Err("DBInstanceClass is not given".into());
    }
    let two = yes(spec, "MultiAZ");
    let gib = number(spec, "AllocatedStorage", 0)?;
    let kind = match text(spec, "StorageType", "gp2")? {
        k @ ("gp2" | "gp3") => k.to_uppercase(),
        k => return Err(format!("the price of storage of the type {k} is not known here")),
    };
    let usage = if two { format!("Multi-AZUsage:{class}") } else { format!("InstanceUsage:{class}") };
    let disk = if two { format!("RDS:Multi-AZ-{kind}-Storage") } else { format!("RDS:{kind}-Storage") };
    let what = format!("{class}{}", if two { " in two zones" } else { "" });
    let of = |p: Part| p.with("databaseEngine", engine);
    Ok(Parts(
        vec![
            of(part("AmazonRDS", usage, "Hrs", 1, &what)),
            of(part("AmazonRDS", disk, "GB-Mo", gib, &format!("{gib} GiB {}", kind.to_lowercase()))),
        ],
        "without backups beyond the size of the database",
    ))
}
fn balancer(spec: &Value) -> Result<Known, String> {
    let (operation, what) = match text(spec, "Type", "application")? {
        "application" => ("LoadBalancing:Application", "application load balancer"),
        "network" => ("LoadBalancing:Network", "network load balancer"),
        "gateway" => ("LoadBalancing:Gateway", "gateway load balancer"),
        t => return Err(format!("no load balancer of the type {t} is known")),
    };
    let mut parts = vec![part("AWSELB", "LoadBalancerUsage", "Hrs", 1, what).with("operation", operation)];
    let nets = size(spec, "Subnets").max(size(spec, "SubnetMappings")) as u64;
    if text(spec, "Scheme", "internet-facing")? == "internet-facing"
        && nets > 0
        && !operation.ends_with("Gateway")
    {
        parts.push(address(nets));
    }
    Ok(Parts(parts, "traffic comes on top"))
}
fn cache(spec: &Value) -> Result<Known, String> {
    let class = text(spec, "CacheNodeType", "")?;
    let engine = match text(spec, "Engine", "")? {
        "valkey" => "Valkey",
        "redis" => "Redis",
        "memcached" => "Memcached",
        _ => return Err("Engine is not given".into()),
    };
    if class.is_empty() {
        return Err("CacheNodeType is not given".into());
    }
    let groups = number(spec, "NumNodeGroups", 1)?;
    let many = match (number(spec, "NumCacheNodes", 0)?, number(spec, "NumCacheClusters", 0)?) {
        (0, 0) => groups * (1 + number(spec, "ReplicasPerNodeGroup", 0)?),
        (n, m) => n.max(m),
    };
    let p = part(
        "AmazonElastiCache",
        format!("NodeUsage:{class}"),
        "Hrs",
        many,
        &format!("{many} times {class}"),
    );
    Ok(Parts(vec![p.with("cacheEngine", engine)], "without backups"))
}

fn known(o: &ToPrice, all: &[ToPrice]) -> Known {
    let (service, kind) = o.kind.strip_prefix("AWS::").and_then(|k| k.split_once("::")).unwrap_or_default();
    let s = &o.spec;
    let r = match (service, kind) {
        ("EC2", "Instance") => machine(s, all),
        ("EC2", "Volume") => disk(s, "Size")
            .map(|p| Parts(p, ""))
            .map_err(|e| e.replace("the image or snapshot", "the snapshot")),
        ("EC2", "NatGateway") => {
            let p = part("AmazonEC2", "NatGateway-Hours", "Hrs", 1, "NAT gateway")
                .with("operation", "NatGateway");
            Ok(Parts(vec![p], "its address, and each GB that goes through it, come on top"))
        }
        ("EC2", "EIP") => Ok(Parts(vec![address(1)], "")),
        ("EC2", "VPCEndpoint") => match text(s, "VpcEndpointType", "Gateway") {
            Ok("Gateway") => Ok(Free),
            _ => Err("the price of an endpoint with addresses is not known here".into()),
        },
        (
            "EC2",
            "VPC"
            | "Subnet"
            | "SecurityGroup"
            | "SecurityGroupIngress"
            | "SecurityGroupEgress"
            | "InternetGateway"
            | "VPCGatewayAttachment"
            | "RouteTable"
            | "Route"
            | "SubnetRouteTableAssociation"
            | "LaunchTemplate"
            | "VolumeAttachment"
            | "EIPAssociation"
            | "KeyPair"
            | "NetworkInterface"
            | "VPCCidrBlock"
            | "SubnetCidrBlock"
            | "EgressOnlyInternetGateway"
            | "PlacementGroup",
        )
        | (
            "IAM",
            "Role" | "InstanceProfile" | "ManagedPolicy" | "RolePolicy" | "Policy" | "OIDCProvider"
            | "ServiceLinkedRole",
        )
        | ("RDS", "DBSubnetGroup" | "DBParameterGroup" | "OptionGroup")
        | ("ElastiCache", "SubnetGroup" | "ParameterGroup")
        | ("KMS", "Alias")
        | ("S3", "BucketPolicy")
        | ("SQS", "QueuePolicy" | "QueueInlinePolicy")
        | ("SNS", "TopicPolicy" | "TopicInlinePolicy")
        | ("ElasticLoadBalancingV2", "TargetGroup" | "Listener" | "ListenerRule" | "ListenerCertificate")
        | ("Route53", "RecordSet")
        | ("Lambda", "Permission") => Ok(Free),
        ("CertificateManager", "Certificate") => match s.get("CertificateAuthorityArn") {
            None | Some(Value::Null) => Ok(Free),
            _ => Err("certificates of a private authority have prices of their own".into()),
        },
        ("RDS", "DBInstance") => database(s),
        ("ElasticLoadBalancingV2", "LoadBalancer") => balancer(s),
        ("ElastiCache", "ReplicationGroup" | "CacheCluster") => cache(s),
        ("KMS", "Key" | "ReplicaKey") => Ok(Parts(
            vec![part("awskms", "KMS-Keys", "Keys", 1, "key")],
            "the first two changes of its content add as much each",
        )),
        ("SecretsManager", "Secret") => Ok(Parts(
            vec![part("AWSSecretsManager", "AWSSecretsManager-Secrets", "Secrets", 1, "secret")],
            "",
        )),
        ("Route53", "HostedZone") => Ok(Parts(
            vec![part("AmazonRoute53", "HostedZone", "HostedZone", 1, "zone")],
            "it costs this from its first 12 hours on, and questions come on top",
        )),
        ("S3", "Bucket") => Ok(ByUse("each GB that lies in it, and each call")),
        ("SQS", "Queue") | ("SNS", "Topic") => Ok(ByUse("each call")),
        ("SNS", "Subscription") => Ok(ByUse("each message that is sent out")),
        ("Lambda", "Function") => Ok(ByUse("each call, and the time that it takes")),
        ("Logs", "LogGroup") => Ok(ByUse("each GB that is written and kept")),
        ("ECR", "Repository") => Ok(ByUse("each GB that lies in it")),
        ("DynamoDB", "Table") if text(s, "BillingMode", "PROVISIONED") == Ok("PAY_PER_REQUEST") => {
            Ok(ByUse("each GB that lies in it, and each call"))
        }
        _ => Err(format!("kermanich does not know what {} costs", o.kind)),
    };
    r.unwrap_or_else(Not)
}

/// Dollars as text, times 10^10.
fn dollars(t: &str) -> Option<u64> {
    let (whole, rest) = t.split_once('.').unwrap_or((t, ""));
    if whole.is_empty() || rest.len() > 10 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    whole.parse::<u64>().ok()?.checked_mul(10_000_000_000)?.checked_add(format!("{rest:0<10}").parse().ok()?)
}
/// Is this usage the one that is asked for, in whatever region?
fn is_usage(all: &str, usage: &str) -> bool {
    let Some(before) = all.strip_suffix(usage) else { return false };
    // `EUC1-` or, for a few services, `eu-central-1-`.
    let short = |b: &str| b.len() <= 5 && b.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    let long = |b: &str| b.split('-').count() >= 3 && b.bytes().last().is_some_and(|b| b.is_ascii_digit());
    before.is_empty() || before.strip_suffix('-').is_some_and(|b| short(b) || long(b))
}
/// The one line that fits, or why there is none. `list`: `PriceList` of `GetProducts`, each a document as text.
fn one(p: &Part, list: &[Json]) -> Result<u64, String> {
    let mut found = Vec::new();
    for l in list.iter().filter_map(Json::as_str) {
        let l: Json = serde_json::from_str(l).map_err(|_| "a line of the price list cannot be read")?;
        let a = &l["product"]["attributes"];
        if !a["usagetype"].as_str().is_some_and(|u| is_usage(u, &p.usage))
            || p.fields.iter().any(|(k, v)| a[*k] != **v)
        {
            continue;
        }
        // The first step of a price that falls with the amount.
        let terms = l["terms"]["OnDemand"].as_object().into_iter().flat_map(|t| t.values());
        let steps = terms.flat_map(|t| t["priceDimensions"].as_object().into_iter().flat_map(|d| d.values()));
        for s in steps.filter(|s| s["beginRange"] == "0") {
            if s["unit"] != p.unit {
                return Err(format!("{} is priced for another unit than {}", p.what, p.unit));
            }
            let d = s["pricePerUnit"]["USD"].as_str().and_then(dollars);
            found.push(d.ok_or_else(|| format!("the price of {} is not in dollars", p.what))?);
        }
    }
    match found[..] {
        [0] | [] => Err(format!("the price list has nothing for {}", p.what)),
        [d] => Ok(d),
        _ => Err(format!("the price list has {} prices for {}", found.len(), p.what)),
    }
}

impl Aws {
    /// Lines of the price list for one part.
    async fn listed(&self, c: &InCloud, p: &Part) -> Result<Vec<Json>, Fault> {
        let mut filters: Vec<(&str, &str)> = p.fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
        // Zones of Route 53 have no region.
        if p.service != "AmazonRoute53" {
            filters.push(("regionCode", &c.place.region));
        }
        if let Some((_, class)) = p.usage.split_once(':').filter(|(u, _)| u.ends_with("Usage")) {
            filters.push(("instanceType", class));
        }
        let filters: Vec<Json> =
            filters.iter().map(|(k, v)| json!({"Type": "TERM_MATCH", "Field": k, "Value": v})).collect();
        let (mut out, mut next) = (Vec::new(), Json::Null);
        // Each question names one thing, so there are few pages. A list without an end is no answer.
        for _ in 0..50 {
            let mut b = json!({"ServiceCode": p.service, "FormatVersion": "aws_v1", "Filters": filters});
            if !next.is_null() {
                b["NextToken"] = next;
            }
            let a = self.patient(|| self.client.prices(c, b.clone())).await.map_err(|e| fault(&e))?;
            out.extend(a["PriceList"].as_array().cloned().unwrap_or_default());
            next = a["NextToken"].clone();
            if next.as_str().is_none_or(str::is_empty) {
                return Ok(out);
            }
        }
        Err(Fault::new("TooLong", format!("the price list for {} has no end", p.what)))
    }

    /// What each object costs a month by the public prices, without discounts, taxes and free amounts.
    pub async fn prices(&self, q: &Quote) -> Result<Vec<Price>, Fault> {
        // One question for things that are alike.
        type Question<'a> = (String, Vec<(&'a str, String)>);
        let mut seen: BTreeMap<Question, Result<u64, String>> = BTreeMap::new();
        let mut out = Vec::new();
        for o in &q.objects {
            let (cost, note) = match known(o, &q.objects) {
                Free => (Cost::Free, String::new()),
                ByUse(what) => (Cost::ByUse, what.into()),
                Not(why) => (Cost::Unknown, why),
                Parts(parts, more) => {
                    let mut sum = Ok(0);
                    for p in &parts {
                        let key = (format!("{} {}", p.service, p.usage), p.fields.clone());
                        if !seen.contains_key(&key) {
                            let r = one(p, &self.listed(&q.cloud, p).await?);
                            seen.insert(key.clone(), r);
                        }
                        // 10^-10 dollars times 10^-3 units.
                        let of = |d: u64| (u128::from(d) * u128::from(p.milli) / 10_000_000) as u64;
                        sum = sum.and_then(|s: u64| seen[&key].clone().map(|d| s + of(d)));
                    }
                    let what: Vec<&str> = parts.iter().map(|p| p.what.as_str()).collect();
                    match sum {
                        Ok(s) => (
                            Cost::Month(s),
                            [&what.join(", "), more].join("; ").trim_end_matches("; ").into(),
                        ),
                        Err(why) => (Cost::Unknown, why),
                    }
                }
            };
            out.push(Price { object: format!("{}/{}", o.kind, o.name), cost, note });
        }
        Ok(out)
    }

    /// What the account has cost on each of the last `days` full days, by service. Credits are not taken off, or a gift
    /// from AWS would hide what is running. AWS asks 0.01 dollars for each question.
    pub async fn bill(&self, l: &Look, days: u32) -> Result<Bill, Fault> {
        let strange = || Fault::new("StrangeAnswer", "AWS sent costs that cannot be read");
        let today = jiff::Timestamp::from_millisecond((self.client.clock)() as i64).map_err(|_| strange())?;
        let today = today.to_zoned(jiff::tz::TimeZone::UTC).date();
        let first =
            today.checked_sub(jiff::Span::new().days(i64::from(days.clamp(1, 90)))).map_err(|_| strange())?;
        let (mut out, mut next) = (Bill::default(), Json::Null);
        for _ in 0..20 {
            let mut b = json!({
                "TimePeriod": {"Start": first.to_string(), "End": today.to_string()},
                "Granularity": "DAILY", "Metrics": ["UnblendedCost"],
                "GroupBy": [{"Type": "DIMENSION", "Key": "SERVICE"}],
                "Filter": {"Not": {"Dimensions": {"Key": "RECORD_TYPE", "Values": ["Credit", "Refund"]}}},
            });
            if !next.is_null() {
                b["NextPageToken"] = next;
            }
            let a = self.patient(|| self.client.costs(&l.cloud, b.clone())).await.map_err(|e| {
                let f = fault(&e);
                match f.code == "AccessDenied" {
                    true => f.fix("The owner of the account has to open \"IAM user and role access to Billing \
                                   information\" once, signed in as root. If that is done, `kermanich doctor aws` says \
                                   which right is missing"),
                    false => f,
                }
            })?;
            for d in a["ResultsByTime"].as_array().ok_or_else(strange)? {
                let date = d["TimePeriod"]["Start"].as_str().ok_or_else(strange)?;
                let i = out.days.iter().position(|x| x.date == date).unwrap_or_else(|| {
                    out.days.push(Day { date: date.into(), ..Day::default() });
                    out.days.len() - 1
                });
                let day = &mut out.days[i];
                day.estimated |= d["Estimated"] == true;
                for g in d["Groups"].as_array().into_iter().flatten() {
                    let m = &g["Metrics"]["UnblendedCost"];
                    if m["Unit"] != "USD" {
                        return Err(Fault::new("OtherMoney", "this account is not billed in dollars"));
                    }
                    let x: f64 = m["Amount"].as_str().and_then(|a| a.parse().ok()).ok_or_else(strange)?;
                    day.services
                        .push((g["Keys"][0].as_str().unwrap_or("?").into(), (x * 1e6).round() as i64));
                }
            }
            next = a["NextPageToken"].clone();
            if next.as_str().is_none_or(str::is_empty) {
                return Ok(out);
            }
        }
        Err(strange())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn price(usage: &str, more: Json, unit: &str, usd: &str) -> Json {
        let mut a = json!({"usagetype": usage});
        a.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let d =
            json!({"r": {"beginRange": "0", "endRange": "Inf", "unit": unit, "pricePerUnit": {"USD": usd}}});
        json!(
            json!({"product": {"attributes": a}, "terms": {"OnDemand": {"t": {"priceDimensions": d}}}})
                .to_string()
        )
    }
    #[test]
    fn only_one_line_that_fits_is_a_price() {
        let p = part("AmazonEC2", "NatGateway-Hours", "Hrs", 1, "NAT gateway");
        let nat = |usage: &str, usd: &str| price(usage, json!({}), "Hrs", usd);
        // The other gateway has another name in front.
        let list =
            [nat("EUC1-NatGateway-Hours", "0.0520000000"), nat("EUC1-RegionalNatGateway-Hours", "0.06")];
        assert_eq!(one(&p, &list), Ok(520_000_000));
        assert_eq!(
            one(&p, &[nat("NatGateway-Hours", "0.045")]),
            Ok(450_000_000),
            "us-east-1 has nothing in front"
        );
        assert!(one(&p, &[]).is_err());
        assert!(one(&p, &[nat("NatGateway-Hours", "0.0000000000")]).is_err(), "0 is no price");
        assert!(
            one(&p, &[nat("EUC1-NatGateway-Hours", "0.1"), nat("EUC1-NatGateway-Hours", "0.2")]).is_err()
        );
        assert!(one(&p, &[price("NatGateway-Hours", json!({}), "Quantity", "0.1")]).is_err(), "another unit");
        assert!(one(&p.with("operation", "x"), &list).is_err());
        assert!(
            is_usage("eu-central-1-KMS-Keys", "KMS-Keys")
                && !is_usage("EUC1-TS-LoadBalancerUsage", "LoadBalancerUsage")
        );
    }
    #[test]
    fn dollars_are_read_exactly() {
        assert_eq!(dollars("0.0000050000"), Some(50_000));
        assert_eq!(dollars("48.7424"), Some(487_424_000_000));
        assert_eq!(
            (dollars("1E-5"), dollars(""), dollars("-1"), dollars("0.12345678901")),
            (None, None, None, None)
        );
    }
    #[test]
    fn what_is_not_known_is_said() {
        let is = |kind: &str, spec: Json| {
            known(&ToPrice { kind: kind.into(), name: "x".into(), spec: Value::from_json(&spec) }, &[])
        };
        assert!(matches!(is("AWS::New::Thing", json!({})), Not(w) if w.contains("AWS::New::Thing")));
        assert!(matches!(is("AWS::EC2::Volume", json!({"Size": {"from": "A/b"}})), Not(_)));
        assert!(matches!(
            is("AWS::EC2::Instance", json!({"LaunchTemplate": {"LaunchTemplateId": "lt-1"}})),
            Not(_)
        ));
        assert!(matches!(
            is("AWS::RDS::DBInstance", json!({"Engine": "oracle-ee", "DBInstanceClass": "db.m7i.large"})),
            Not(_)
        ));
        assert!(matches!(is("AWS::DynamoDB::Table", json!({})), Not(_)), "provisioned is the usual mode");
        assert_eq!(is("AWS::IAM::Role", json!({})), Free);
    }
}
