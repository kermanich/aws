//! Elastic Load Balancing v2, as far as a network load balancer in front of machines needs it. API
//! reference 2015-12-01 and the guide of Network Load Balancers; see SOURCES.md.
use crate::{
    Fail, SECOND, World, fail,
    types::{self, GROUP, SUBNET, VPC},
};
use serde_json::{Map, Value as Json, json};
use std::{collections::BTreeSet, net::Ipv4Addr};

pub(crate) const BALANCER: &str = "AWS::ElasticLoadBalancingV2::LoadBalancer";
pub(crate) const TARGETS: &str = "AWS::ElasticLoadBalancingV2::TargetGroup";
pub(crate) const LISTENER: &str = "AWS::ElasticLoadBalancingV2::Listener";

fn text(m: &Map<String, Json>, k: &str) -> String {
    m.get(k).and_then(Json::as_str).unwrap_or_default().to_owned()
}
fn list(m: &Map<String, Json>, k: &str) -> Vec<String> {
    let all = m.get(k).and_then(Json::as_array).into_iter().flatten();
    all.filter_map(|v| v.as_str().map(str::to_owned)).collect()
}
fn bad<T>(t: impl Into<String>) -> Result<T, Fail> {
    fail(400, "InvalidRequest", t)
}
/// Whoever reads gets every attribute, also those that nobody wrote.
fn attributes(m: &mut Map<String, Json>, k: &str, usual: &[(&str, &str)]) -> Result<(), Fail> {
    let mut all: Vec<Json> = m.get(k).and_then(Json::as_array).cloned().unwrap_or_default();
    if let Some(a) = all.iter().find(|a| !usual.iter().any(|(k, _)| a["Key"] == *k)) {
        return bad(format!("Attribute key {} is not recognized (InvalidConfigurationRequest)", a["Key"]));
    }
    for (key, value) in usual {
        if !all.iter().any(|a| a["Key"] == *key) {
            all.push(json!({"Key": key, "Value": value}));
        }
    }
    all.sort_by_key(|a| a["Key"].to_string());
    m.insert(k.into(), json!(all));
    Ok(())
}
fn name(w: &mut World, m: &mut Map<String, Json>) -> String {
    if !m.contains_key("Name") {
        m.insert("Name".into(), json!(format!("cloudcontrol-{}", types::hex(&mut w.rng, 12))));
    }
    text(m, "Name")
}

pub(crate) fn fill(
    w: &mut World,
    at: &str,
    kind: &str,
    m: &mut Map<String, Json>,
    old: Option<&Json>,
) -> Result<(), Fail> {
    let prefix = format!("arn:aws:elasticloadbalancing:{at}:{}", w.set.account);
    match kind {
        BALANCER => balancer(w, at, m, old, &prefix),
        TARGETS => targets(w, at, m, old.is_none(), &prefix),
        _ => listener(w, at, m, old),
    }
}
fn balancer(
    w: &mut World,
    at: &str,
    m: &mut Map<String, Json>,
    old: Option<&Json>,
    prefix: &str,
) -> Result<(), Fail> {
    let mut zones = BTreeSet::new();
    let mut vpc = String::new();
    let subnets = list(m, "Subnets");
    if subnets.is_empty() {
        return bad("At least one subnet must be specified");
    }
    for s in &subnets {
        let Some(o) = w.real(at, SUBNET, s) else {
            return bad(format!("The subnet ID '{s}' does not exist (SubnetNotFound)"));
        };
        vpc = o.model["VpcId"].as_str().unwrap_or_default().into();
        if !zones.insert(o.model["AvailabilityZone"].to_string()) {
            return bad(
                "A load balancer cannot be attached to multiple subnets in the same Availability Zone",
            );
        }
    }
    let groups = list(m, "SecurityGroups");
    if let Some(g) = groups.iter().find(|g| w.real(at, GROUP, g).is_none_or(|o| o.model["VpcId"] != *vpc)) {
        return bad(format!("The security group {g} does not exist here (InvalidSecurityGroup)"));
    }
    let network = text(m, "Type") == "network";
    if let Some(old) = old.filter(|_| network) {
        let had = old["SecurityGroups"].as_array().is_some_and(|a| !a.is_empty());
        if had == groups.is_empty() {
            return bad("You cannot add or take away all security groups of this Network Load Balancer");
        }
    }
    if text(m, "Scheme").is_empty() {
        m.insert("Scheme".into(), json!("internet-facing"));
    }
    if m["Scheme"] == "internet-facing" {
        let open = |o: &crate::Object| o.model["VpcId"] == *vpc && !o.model["InternetGatewayId"].is_null();
        if !w.of(at, "AWS::EC2::VPCGatewayAttachment").any(open) {
            return bad(format!("VPC {vpc} has no internet gateway (InvalidSubnet)"));
        }
    }
    if old.is_none() {
        let n = name(w, m);
        if w.of(at, BALANCER).any(|o| o.model["Name"] == *n) {
            return fail(400, "AlreadyExists", format!("A load balancer with the name '{n}' already exists"));
        }
        let id = types::hex(&mut w.rng, 16);
        let full = format!("{}/{n}/{id}", if network { "net" } else { "app" });
        m.insert("LoadBalancerName".into(), json!(n));
        m.insert("LoadBalancerArn".into(), json!(format!("{prefix}:loadbalancer/{full}")));
        m.insert("LoadBalancerFullName".into(), json!(full));
        m.insert("DNSName".into(), json!(format!("{n}-{id}.elb.{at}.amazonaws.com")));
        // General reference, "Elastic Load Balancing endpoints", for Frankfurt. Others only look like one.
        let zone = if at == "eu-central-1" { "Z3F0SRJ5LGBH90" } else { "Z0000000000000" };
        m.insert("CanonicalHostedZoneID".into(), json!(zone));
        m.entry("IpAddressType").or_insert(json!("ipv4"));
    }
    if !network {
        return Ok(());
    }
    let usual = [
        ("access_logs.s3.bucket", ""),
        ("access_logs.s3.enabled", "false"),
        ("access_logs.s3.prefix", ""),
        ("deletion_protection.enabled", "false"),
        ("dns_record.client_routing_policy", "any_availability_zone"),
        ("ipv6.deny_all_igw_traffic", "false"),
        ("load_balancing.cross_zone.enabled", "false"),
        ("zonal_shift.config.enabled", "false"),
    ];
    attributes(m, "LoadBalancerAttributes", &usual)
}
fn targets(w: &mut World, at: &str, m: &mut Map<String, Json>, new: bool, prefix: &str) -> Result<(), Fail> {
    let vpc = text(m, "VpcId");
    if w.real(at, VPC, &vpc).is_none() {
        return bad(format!("The VPC ID '{vpc}' is not found"));
    }
    if new {
        let n = name(w, m);
        let full = format!("targetgroup/{n}/{}", types::hex(&mut w.rng, 16));
        m.insert("TargetGroupName".into(), json!(n));
        m.insert("TargetGroupArn".into(), json!(format!("{prefix}:{full}")));
        m.insert("TargetGroupFullName".into(), json!(full));
        m.insert("LoadBalancerArns".into(), json!([]));
    }
    let port = m.get("Port").cloned().unwrap_or(Json::Null);
    if text(m, "TargetType") == "ip" {
        for t in m.get_mut("Targets").and_then(Json::as_array_mut).into_iter().flatten() {
            let a = t["Id"].as_str().unwrap_or_default().to_owned();
            // Register targets for your Network Load Balancer: "You can't register publicly routable".
            let inside = a
                .parse::<Ipv4Addr>()
                .is_ok_and(|a| a.is_private() || (a.to_bits() >> 22) == (0x6440_0000 >> 22));
            if !inside {
                return bad(format!("The IP address '{a}' is not a valid target (InvalidTarget)"));
            }
            if t["Port"].is_null() {
                t["Port"] = port.clone();
            }
        }
    }
    for (k, v) in [
        ("IpAddressType", json!("ipv4")),
        ("HealthCheckEnabled", json!(true)),
        ("HealthCheckIntervalSeconds", json!(30)),
        ("HealthCheckPort", json!("traffic-port")),
        ("HealthCheckProtocol", json!("TCP")),
        ("HealthCheckTimeoutSeconds", json!(10)),
        ("HealthyThresholdCount", json!(5)),
        ("UnhealthyThresholdCount", json!(2)),
    ] {
        m.entry(k).or_insert(v);
    }
    let keeps = if text(m, "TargetType") == "ip" { "false" } else { "true" };
    let usual = [
        ("deregistration_delay.connection_termination.enabled", "false"),
        ("deregistration_delay.timeout_seconds", "300"),
        ("load_balancing.cross_zone.enabled", "use_load_balancer_configuration"),
        ("preserve_client_ip.enabled", keeps),
        ("proxy_protocol_v2.enabled", "false"),
        ("stickiness.enabled", "false"),
        ("stickiness.type", "source_ip"),
        ("target_group_health.dns_failover.minimum_healthy_targets.count", "1"),
        ("target_group_health.dns_failover.minimum_healthy_targets.percentage", "off"),
        ("target_group_health.unhealthy_state_routing.minimum_healthy_targets.count", "1"),
        ("target_group_health.unhealthy_state_routing.minimum_healthy_targets.percentage", "off"),
        ("target_health_state.unhealthy.connection_termination.enabled", "true"),
        ("target_health_state.unhealthy.draining_interval_seconds", "0"),
    ];
    attributes(m, "TargetGroupAttributes", &usual)
}
fn listener(w: &mut World, at: &str, m: &mut Map<String, Json>, old: Option<&Json>) -> Result<(), Fail> {
    let arn = text(m, "LoadBalancerArn");
    if w.real(at, BALANCER, &arn).is_none() {
        return bad("One or more load balancers not found (LoadBalancerNotFound)");
    }
    let me = old.map_or(&Json::Null, |o| &o["ListenerArn"]).clone();
    let mine = |o: &&crate::Object| o.model["LoadBalancerArn"] == *arn && o.model["ListenerArn"] != me;
    if w.of(at, LISTENER).filter(mine).any(|o| Some(&o.model["Port"]) == m.get("Port")) {
        return fail(
            400,
            "AlreadyExists",
            "A listener already exists on this port for this load balancer (DuplicateListener)",
        );
    }
    for a in m.get("DefaultActions").and_then(Json::as_array).into_iter().flatten() {
        let group = a["TargetGroupArn"].as_str().unwrap_or_default();
        let Some(g) = w.real(at, TARGETS, group) else {
            return bad(format!("Target groups '{group}' not found (TargetGroupNotFound)"));
        };
        if g.model["Protocol"] != m["Protocol"] {
            return bad("The protocol of the target group does not fit (IncompatibleProtocols)");
        }
        let elsewhere = |o: &crate::Object| o.model["LoadBalancerArn"] != *arn && uses(&o.model, group);
        if w.of(at, LISTENER).any(elsewhere) {
            return bad(format!(
                "The target group {group} belongs to another load balancer (TargetGroupAssociationLimit)"
            ));
        }
    }
    if old.is_none() {
        let id = types::hex(&mut w.rng, 16);
        let arn = format!("{}/{id}", arn.replacen(":loadbalancer/", ":listener/", 1));
        m.insert("ListenerArn".into(), json!(arn));
    }
    Ok(())
}
fn uses(listener: &Json, group: &str) -> bool {
    listener["DefaultActions"].as_array().into_iter().flatten().any(|a| a["TargetGroupArn"] == group)
}

pub(crate) fn may_delete(w: &World, region: &str, o: &crate::Object) -> Result<(), Fail> {
    if o.kind == TARGETS && w.of(region, LISTENER).any(|l| uses(&l.model, &o.id)) {
        return bad(format!(
            "Target group '{}' is currently in use by a listener or a rule (ResourceInUse)",
            o.id
        ));
    }
    let on = |a: &Json| a["Key"] == "deletion_protection.enabled" && a["Value"] == "true";
    if o.model["LoadBalancerAttributes"].as_array().into_iter().flatten().any(on) {
        return bad(
            "Load balancer cannot be deleted because deletion protection is enabled (OperationNotPermitted)",
        );
    }
    Ok(())
}
/// A target that was taken out drains for `deregistration_delay.timeout_seconds`, and as long as that
/// `DescribeTargetHealth` still names it. Both controllers for Kubernetes skip such targets themselves.
pub(crate) fn drain(m: &mut Map<String, Json>, old: &Json, now: u64) {
    let seconds = m["TargetGroupAttributes"].as_array().into_iter().flatten();
    let seconds = seconds.filter(|a| a["Key"] == "deregistration_delay.timeout_seconds");
    let ms = seconds.filter_map(|a| a["Value"].as_str()?.parse::<u64>().ok()).next().unwrap_or(300) * SECOND;
    let has = |m: &Json, t: &Json| m["Targets"].as_array().into_iter().flatten().any(|x| x == t);
    let new = Json::Object(m.clone());
    let mut all: Vec<Json> = old["_leaving"].as_array().cloned().unwrap_or_default();
    for t in old["Targets"].as_array().into_iter().flatten() {
        all.push(json!({"target": t, "until": now + ms}));
    }
    all.retain(|l| l["until"].as_u64() > Some(now) && !has(&new, &l["target"]));
    m.insert("_leaving".into(), json!(all));
}
/// What a reader gets. That Cloud Control passes the draining ones on is our guess, the worse of two.
pub(crate) fn read(m: &Json, now: u64) -> Json {
    let mut m = m.clone();
    let still: Vec<Json> = m["_leaving"].as_array().into_iter().flatten().cloned().collect();
    if let Some(all) = m["Targets"].as_array_mut() {
        all.extend(
            still.into_iter().filter(|l| l["until"].as_u64() > Some(now)).map(|l| l["target"].clone()),
        );
    }
    m
}
/// "Deleting a load balancer also deletes its listeners."
pub(crate) fn gone(w: &mut World, id: &str) {
    w.objects.retain(|_, o| !(o.kind == LISTENER && o.model["LoadBalancerArn"] == id));
}
/// A load balancer is `provisioning` for a while. How long is our guess.
pub(crate) const PROVISION: (u64, u64) = (90, 240);
