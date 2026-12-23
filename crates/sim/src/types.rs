//! What the services do with a model: values they choose, values they rewrite, names that are taken,
//! things that depend on each other. Ten types in depth, all others from their schema alone.
use crate::{
    Fail, Gone, Object, SECOND, World, anywhere, ec2, elb, fail, iam, kms, rds, s3, schema, schemas,
};
use fastrand::Rng;
use serde_json::{Map, Value as Json, json};

pub(crate) const VPC: &str = "AWS::EC2::VPC";
pub(crate) const SUBNET: &str = "AWS::EC2::Subnet";
pub(crate) const GROUP: &str = "AWS::EC2::SecurityGroup";
pub(crate) const ROLE: &str = "AWS::IAM::Role";
pub(crate) const KEY: &str = "AWS::KMS::Key";
pub(crate) const BUCKET: &str = "AWS::S3::Bucket";
pub(crate) const QUEUE: &str = "AWS::SQS::Queue";
pub(crate) const RECORD: &str = "AWS::Route53::RecordSet";
pub(crate) const SUBNETS: &str = "AWS::RDS::DBSubnetGroup";
pub(crate) const DATABASE: &str = "AWS::RDS::DBInstance";
pub(crate) const SNAPSHOT: &str = "AWS::RDS::DBSnapshot";
const FUNCTION: &str = "AWS::Lambda::Function";

/// IAM and Route 53 exist once for all regions.
pub fn place(kind: &str, region: &str) -> String {
    let global = ["AWS::IAM::", "AWS::Route53::", "AWS::CloudFront::"].iter().any(|p| kind.starts_with(p));
    if global { "global".into() } else { region.into() }
}
pub(crate) fn hex(r: &mut Rng, n: usize) -> String {
    (0..n).map(|_| char::from_digit(r.u32(0..16), 16).unwrap_or('0')).collect()
}
pub(crate) fn uuid(r: &mut Rng) -> String {
    format!("{}-{}-4{}-a{}-{}", hex(r, 8), hex(r, 4), hex(r, 3), hex(r, 3), hex(r, 12))
}
pub(crate) fn iso(ms: u64) -> String {
    let t = jiff::Timestamp::from_millisecond(ms as i64).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}
fn word(r: &mut Rng, n: usize) -> String {
    (0..n).map(|_| r.lowercase()).collect()
}
/// `10.0.0.5/16` becomes `10.0.0.0/16`, as `CreateVpc` documents.
fn cidr(s: &str) -> Option<(u32, u32, String)> {
    let (ip, n) = s.split_once('/')?;
    let (ip, n) = (ip.parse::<std::net::Ipv4Addr>().ok()?, n.parse::<u32>().ok().filter(|n| *n <= 32)?);
    let mask = if n == 0 { 0 } else { u32::MAX << (32 - n) };
    let ip = u32::from(ip) & mask;
    Some((ip, mask, format!("{}/{n}", std::net::Ipv4Addr::from(ip))))
}
fn s(m: &Json, k: &str) -> String {
    m[k].as_str().unwrap_or_default().to_owned()
}
fn or(m: &mut Map<String, Json>, k: &str, v: Json) {
    if m.get(k).is_none_or(Json::is_null) {
        m.insert(k.into(), v);
    }
}
/// Without what nobody can read: write-only properties, and our own notes.
pub(crate) fn readable(schema: &Json, m: &Json) -> Json {
    let mut m = m.clone();
    if let Some(m) = m.as_object_mut() {
        m.retain(|k, _| !k.starts_with('_'));
    }
    schema::paths(schema, "writeOnlyProperties").iter().for_each(|p| schema::strip(&mut m, p));
    m
}
/// What a list shows. The guide says: all properties, or a part of them, depending on the type.
pub(crate) fn listed(schema: &Json, m: &Json) -> Json {
    let name = schema["typeName"].as_str().unwrap_or_default();
    if name.len().is_multiple_of(3) {
        return readable(schema, m);
    }
    let ids = schema::top(schema, "primaryIdentifier");
    Json::Object(ids.into_iter().map(|k| (k.clone(), m[k.as_str()].clone())).collect())
}
pub(crate) fn same_fixed(schema: &Json, path: &[String], a: &Json, b: &Json) -> bool {
    schema::paths(schema, "writeOnlyProperties").iter().any(|p| path.starts_with(p))
        || schema::at(a, path) == schema::at(b, path)
}
/// Ordinary times. RDS: the user guide says several minutes; the rest is our guess.
pub(crate) fn duration(w: &mut World, kind: &str, handler: &str) -> u64 {
    let (a, b) = match (kind, handler) {
        (DATABASE, "create") => (300, 900),
        (DATABASE, "update") => (60, 900),
        (DATABASE, _) => (120, 400),
        (k, _) if k.starts_with("AWS::RDS::DBCluster") => (120, 600),
        (ROLE | KEY, "create") => (8, 25),
        (elb::BALANCER, "create") => elb::PROVISION,
        _ => (1, 12),
    };
    (w.rng.u64(a * SECOND..=b * SECOND) as f64 * w.set.slow) as u64
}
fn arn(w: &World, kind: &str, region: &str, what: &str) -> String {
    let service = kind.split("::").nth(1).unwrap_or_default().to_lowercase();
    let region = if region == "global" { "" } else { region };
    if kind == "AWS::Logs::LogGroup" {
        // CloudWatch Logs user guide: `…:log-group:NAME:*`, with the star in what Cloud Control shows.
        return format!(
            "arn:aws:logs:{region}:{}:log-group:{}:*",
            w.set.account,
            what.split_once('/').map_or(what, |x| x.1)
        );
    }
    format!("arn:aws:{service}:{region}:{}:{what}", w.set.account)
}

impl World {
    pub fn real(&self, region: &str, kind: &str, id: &str) -> Option<&Object> {
        self.objects.get(&(region.to_owned(), kind.to_owned(), id.to_owned()))
    }
    pub fn real_mut(&mut self, region: &str, kind: &str, id: &str) -> Option<&mut Object> {
        self.objects.get_mut(&(region.to_owned(), kind.to_owned(), id.to_owned()))
    }
    pub fn of<'a>(&'a self, region: &'a str, kind: &'a str) -> impl Iterator<Item = &'a Object> {
        let first = (region.to_owned(), kind.to_owned(), String::new());
        self.objects.range(first..).map(|(_, o)| o).take_while(move |o| o.kind == kind && o.region == region)
    }
    /// What a reader sees now, which can be a little old.
    pub fn seen(&self, region: &str, kind: &str, id: &str, now: u64) -> Option<&Json> {
        if let Some(o) = self.real(region, kind, id) {
            if kind == KEY && !o.model["_gone_at"].is_null() {
                return None; // The contract of handlers: what was deleted is not found.
            }
            return match &o.before {
                Some((old, until)) if *until > now => old.as_ref(),
                _ => Some(&o.model),
            };
        }
        let mut gone = self.gone.iter().map(|g| (&g.object, g.read_until));
        gone.find(|(o, t)| *t > now && o.kind == kind && o.region == region && o.id == id)
            .map(|(o, _)| &o.model)
    }
    pub fn listed(&self, region: &str, kind: &str, now: u64) -> Vec<(String, Json)> {
        let here = self.of(region, kind).filter(|o| o.listed_from <= now);
        let gone = self.gone.iter().filter(|g| g.list_until > now).map(|g| &g.object);
        let gone = gone.filter(|o| o.kind == kind && o.region == region);
        let mut all: Vec<(String, Json)> =
            here.chain(gone).map(|o| (o.id.clone(), o.model.clone())).collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }
    fn insert(&mut self, region: &str, kind: &str, id: &str, model: Json, now: u64, by_aws: bool) {
        let (read, list) = (now + self.lag(self.set.read_lag), now + self.lag(self.set.list_lag));
        let o = Object {
            kind: kind.into(),
            region: region.into(),
            id: id.into(),
            model,
            before: Some((None, read)),
            listed_from: list,
            made: now,
            by_aws,
        };
        self.objects.insert((region.into(), kind.into(), id.into()), o);
    }
    pub fn create(&mut self, region: &str, kind: &str, model: Json, now: u64) -> Result<String, Fail> {
        let Some(schema) = schemas().get(kind) else { return fail(400, "InvalidRequest", "no such type") };
        let at = place(kind, region);
        let Json::Object(mut m) = model else { return fail(400, "InvalidRequest", "the model is no object") };
        let ids = schema::top(schema, "primaryIdentifier");
        let given = schema::top(schema, "readOnlyProperties");
        if !matches!(kind, SUBNET | GROUP | BUCKET) {
            schema::usual(schema, &mut m);
        }
        self.fill(region, &at, kind, &mut m, now, true)?;
        // Every other property that only AWS sets and that looks like a name of something.
        let short = kind.rsplit("::").next().unwrap_or_default().to_lowercase();
        for k in given.iter().chain(&ids) {
            if !m.contains_key(k) && kind != RECORD {
                let v = if k.ends_with("Arn") {
                    let name = ids.iter().find_map(|i| m.get(i)?.as_str().map(str::to_owned));
                    let name = name.unwrap_or_else(|| hex(&mut self.rng, 12));
                    arn(self, kind, &at, &format!("{short}/{name}"))
                } else if k.ends_with("Id") || ids.contains(k) {
                    format!("{short}-{}", hex(&mut self.rng, 17))
                } else {
                    continue;
                };
                m.insert(k.clone(), json!(v));
            }
        }
        let m = Json::Object(m);
        let parts: Vec<String> = ids
            .iter()
            .filter_map(|k| match &m[k.as_str()] {
                Json::Null => None,
                Json::String(s) => Some(s.clone()),
                v => Some(v.to_string()),
            })
            .collect();
        let id = parts.join("|");
        let elsewhere = kind == BUCKET && self.objects.values().any(|o| o.kind == BUCKET && o.id == id);
        if elsewhere || self.real(&at, kind, &id).is_some() {
            return fail(
                400,
                "AlreadyExists",
                format!("Resource of type '{kind}' with identifier '{id}' already exists."),
            );
        }
        self.insert(&at, kind, &id, m.clone(), now, false);
        if kind == VPC {
            let group = s(&m, "DefaultSecurityGroup");
            let g = json!({"Id": group, "GroupId": group, "GroupName": "default", "VpcId": id,
                "GroupDescription": "default VPC security group",
                "SecurityGroupIngress": [{"IpProtocol": "-1", "SourceSecurityGroupId": group, "SourceSecurityGroupOwnerId": self.set.account}],
                "SecurityGroupEgress": [{"IpProtocol": "-1", "CidrIp": "0.0.0.0/0"}]});
            self.insert(&at, GROUP, &group, g, now, true);
            let acl = s(&m, "DefaultNetworkAcl");
            self.insert(&at, "AWS::EC2::NetworkAcl", &acl, json!({"Id": acl, "VpcId": id}), now, true);
            let table = format!("rtb-{}", hex(&mut self.rng, 17));
            self.insert(
                &at,
                "AWS::EC2::RouteTable",
                &table,
                json!({"RouteTableId": table, "VpcId": id}),
                now,
                true,
            );
        }
        Ok(id)
    }
    pub fn change(&mut self, region: &str, kind: &str, id: &str, new: Json, now: u64) -> Result<(), Fail> {
        let Some(schema) = schemas().get(kind) else { return Ok(()) };
        let Some(old) = self.real(region, kind, id).map(|o| o.model.clone()) else {
            return fail(400, "NotFound", format!("{kind} {id} was not found"));
        };
        let Json::Object(mut m) = new else { return fail(400, "InvalidRequest", "the model is no object") };
        if kind == DATABASE {
            rds::may_change(&old, &Json::Object(m.clone()))?;
        }
        // What nobody can read stays as it is unless it was sent again.
        let unread = schema::top(schema, "writeOnlyProperties");
        for (k, v) in old.as_object().into_iter().flatten() {
            if (k.starts_with('_') || unread.contains(k)) && !m.contains_key(k) {
                m.insert(k.clone(), v.clone());
            }
        }
        self.fill(region, region, kind, &mut m, now, false)?;
        if kind == elb::TARGETS {
            elb::drain(&mut m, &old, now);
        }
        let until = now + self.lag(self.set.read_lag);
        if let Some(o) = self.real_mut(region, kind, id) {
            o.before = Some((Some(std::mem::replace(&mut o.model, Json::Object(m))), until));
        }
        Ok(())
    }
    pub fn delete(&mut self, region: &str, kind: &str, id: &str, now: u64) -> Result<(), Fail> {
        may_delete(self, region, kind, id, false)?;
        if kind == KEY {
            let days = self.real(region, kind, id).and_then(|o| o.model["PendingWindowInDays"].as_u64());
            return kms::schedule(self, region, id, days.unwrap_or(30), now);
        }
        self.drop_object(region, kind, id, now);
        Ok(())
    }
    /// Takes it away, with everything that AWS takes along.
    pub fn drop_object(&mut self, region: &str, kind: &str, id: &str, now: u64) {
        let key = (region.to_owned(), kind.to_owned(), id.to_owned());
        let Some(object) = self.objects.remove(&key) else { return };
        if kind == VPC {
            let mine: Vec<_> = self
                .objects
                .iter()
                .filter(|(_, o)| o.by_aws && o.model["VpcId"] == id)
                .map(|(k, _)| k.clone())
                .collect();
            mine.iter().for_each(|k| drop(self.objects.remove(k)));
        }
        if kind == "AWS::Route53::HostedZone" {
            self.objects.retain(|_, o| !(o.by_aws && o.model["HostedZoneId"] == id));
        }
        if kind == QUEUE {
            self.queue_gone.insert((region.into(), s(&object.model, "QueueName")), now);
        }
        if kind == BUCKET {
            self.buckets.remove(id);
        }
        if kind == DATABASE {
            rds::gone(self, &object);
        }
        if kind == elb::BALANCER {
            elb::gone(self, id);
        }
        let (read, list) = (now + self.lag(self.set.read_lag), now + self.lag(self.set.list_lag));
        self.gone.push(Gone { object, read_until: read, list_until: list });
    }

    /// Adds what AWS chooses, and rewrites what it stores in another way.
    fn fill(
        &mut self,
        caller: &str,
        at: &str,
        kind: &str,
        m: &mut Map<String, Json>,
        now: u64,
        new: bool,
    ) -> Result<(), Fail> {
        let bad = |t: String| fail::<()>(400, "InvalidRequest", t);
        let get =
            |m: &Map<String, Json>, k: &str| m.get(k).and_then(Json::as_str).unwrap_or_default().to_owned();
        let account = self.set.account.clone();
        match kind {
            VPC => {
                if let Some(v) = m.get("CidrBlock").and_then(Json::as_str) {
                    let Some((_, mask, c)) = cidr(v) else {
                        return bad(format!("Value ({v}) for parameter cidrBlock is invalid."));
                    };
                    if !(16..=28).contains(&mask.count_ones()) {
                        return bad(format!("The CIDR '{v}' is invalid."));
                    }
                    m.insert("CidrBlock".into(), json!(c));
                } else if !m.contains_key("Ipv4IpamPoolId") {
                    return bad("Either 'cidrBlock' or 'ipv4IpamPoolId' should be provided.".into());
                }
                if new {
                    let x = |w: &mut World, p: &str| json!(format!("{p}-{}", hex(&mut w.rng, 17)));
                    m.insert("VpcId".into(), x(self, "vpc"));
                    m.insert("DefaultNetworkAcl".into(), x(self, "acl"));
                    m.insert("DefaultSecurityGroup".into(), x(self, "sg"));
                    m.insert("CidrBlockAssociations".into(), json!([x(self, "vpc-cidr-assoc")]));
                    m.insert("Ipv6CidrBlocks".into(), json!([]));
                }
                or(m, "InstanceTenancy", json!("default"));
                or(m, "EnableDnsSupport", json!(true));
                or(m, "EnableDnsHostnames", json!(false));
            }
            "AWS::EC2::VPCGatewayAttachment" => {
                let kind = if get(m, "InternetGatewayId").is_empty() { "VGW" } else { "IGW" };
                m.insert("AttachmentType".into(), json!(kind));
            }
            SUBNET => {
                let vpc = get(m, "VpcId");
                let Some(v) = self.real(at, VPC, &vpc) else {
                    return fail(400, "NotFound", format!("The vpc ID '{vpc}' does not exist"));
                };
                let (outer, c) = (cidr(&s(&v.model, "CidrBlock")), cidr(&get(m, "CidrBlock")));
                let (Some(outer), Some(c)) = (outer, c) else { return bad("The CIDR is invalid.".into()) };
                if new {
                    if c.0 & outer.1 != outer.0 || c.1 < outer.1 {
                        return bad(format!("The CIDR '{}' is invalid.", c.2));
                    }
                    let taken = self.of(at, SUBNET).filter(|o| o.model["VpcId"] == vpc.as_str()).any(|o| {
                        cidr(&s(&o.model, "CidrBlock")).is_some_and(|x| x.0 & c.1 == c.0 || c.0 & x.1 == x.0)
                    });
                    if taken {
                        return fail(
                            400,
                            "AlreadyExists",
                            format!("The CIDR '{}' conflicts with another subnet", c.2),
                        );
                    }
                    m.insert("SubnetId".into(), json!(format!("subnet-{}", hex(&mut self.rng, 17))));
                    let a = json!(format!("aclassoc-{}", hex(&mut self.rng, 17)));
                    m.insert("NetworkAclAssociationId".into(), a);
                    m.insert("Ipv6CidrBlocks".into(), json!([]));
                }
                m.insert("CidrBlock".into(), json!(c.2));
                or(m, "AvailabilityZone", json!(format!("{at}a")));
                let zone = get(m, "AvailabilityZone");
                let short: String = at.split('-').map(|p| if p.len() > 2 { &p[..1] } else { p }).collect();
                let n = zone.bytes().last().unwrap_or(b'a').wrapping_sub(b'a') + 1;
                or(m, "AvailabilityZoneId", json!(format!("{short}-az{n}")));
                for k in ["MapPublicIpOnLaunch", "AssignIpv6AddressOnCreation", "EnableDns64", "Ipv6Native"] {
                    or(m, k, json!(false));
                }
                let names = json!({"HostnameType": "ip-name", "EnableResourceNameDnsARecord": false, "EnableResourceNameDnsAAAARecord": false});
                or(m, "PrivateDnsNameOptionsOnLaunch", names);
            }
            GROUP => {
                if new {
                    let id = json!(format!("sg-{}", hex(&mut self.rng, 17)));
                    m.insert("Id".into(), id.clone());
                    m.insert("GroupId".into(), id);
                    let name = json!(format!("cloudcontrol-{}", word(&mut self.rng, 12)));
                    or(m, "GroupName", name);
                }
                if get(m, "VpcId").is_empty() {
                    let Some(v) = self.of(at, VPC).find(|o| o.by_aws).map(|o| o.id.clone()) else {
                        return bad("No default VPC for this user".into());
                    };
                    m.insert("VpcId".into(), json!(v));
                }
                let (vpc, name) = (get(m, "VpcId"), get(m, "GroupName"));
                if self.real(at, VPC, &vpc).is_none() {
                    return fail(400, "NotFound", format!("The vpc ID '{vpc}' does not exist"));
                }
                if new
                    && self
                        .of(at, GROUP)
                        .any(|o| o.model["VpcId"] == vpc.as_str() && o.model["GroupName"] == name.as_str())
                {
                    return fail(
                        400,
                        "AlreadyExists",
                        format!("The security group '{name}' already exists for VPC '{vpc}'"),
                    );
                }
                if m.get("SecurityGroupEgress").and_then(Json::as_array).is_none_or(Vec::is_empty) {
                    m.insert(
                        "SecurityGroupEgress".into(),
                        json!([{"CidrIp": "0.0.0.0/0", "IpProtocol": "-1"}]),
                    );
                }
                for k in ["SecurityGroupIngress", "SecurityGroupEgress"] {
                    let Some(Json::Array(rules)) = m.get_mut(k) else { continue };
                    for r in rules.iter_mut() {
                        let p = r["IpProtocol"].as_str().unwrap_or_default().to_lowercase();
                        let p = match p.as_str() {
                            "1" => "icmp",
                            "6" => "tcp",
                            "17" => "udp",
                            "58" => "icmpv6",
                            p => p,
                        };
                        r["IpProtocol"] = json!(p);
                        if !["icmp", "tcp", "udp", "icmpv6"].contains(&p) {
                            // All ports are meant, whatever was written.
                            r.as_object_mut()
                                .into_iter()
                                .for_each(|r| r.retain(|k, _| k != "FromPort" && k != "ToPort"));
                        }
                        if r["SourceSecurityGroupId"].is_string() {
                            r["SourceSecurityGroupOwnerId"] = json!(account);
                        }
                    }
                    // Rules have no order, and they do not come back in ours.
                    rules.sort_by_key(|r| std::cmp::Reverse(r.to_string()));
                    rules.dedup();
                }
            }
            "AWS::IAM::ManagedPolicy" | "AWS::IAM::InstanceProfile" => {
                let (what, name, own) = match kind {
                    "AWS::IAM::ManagedPolicy" => ("policy", "ManagedPolicyName", "PolicyArn"),
                    _ => ("instance-profile", "InstanceProfileName", "Arn"),
                };
                let made = json!(format!("cloudcontrol-{}", word(&mut self.rng, 12)));
                or(m, name, made);
                or(m, "Path", json!("/"));
                let arn = format!("arn:aws:iam::{account}:{what}{}{}", get(m, "Path"), get(m, name));
                m.insert(own.into(), json!(arn));
                if what == "policy" {
                    let d = iam::document(&m["PolicyDocument"]);
                    // IAM quotas: 6144 characters, and spaces do not count.
                    if d.to_string().len() > 6144 {
                        return fail(400, "LimitExceeded", "Cannot exceed quota for PolicySize: 6144");
                    }
                    m.insert("PolicyDocument".into(), d);
                }
            }
            anywhere::ANCHOR | anywhere::PROFILE => {
                let (what, id, own) = match kind {
                    anywhere::ANCHOR => ("trust-anchor", "TrustAnchorId", "TrustAnchorArn"),
                    _ => ("profile", "ProfileId", "ProfileArn"),
                };
                if new {
                    let u = json!(uuid(&mut self.rng));
                    m.insert(id.into(), u);
                }
                let arn = |w: &str| json!(format!("arn:aws:rolesanywhere:{caller}:{account}:{w}"));
                m.insert(own.into(), arn(&format!("{what}/{}", get(m, id))));
                if m.contains_key("AliasName") {
                    m.insert("AliasArn".into(), arn(&format!("alias/{what}/{}", get(m, "AliasName"))));
                }
            }
            ROLE => {
                if m.get("ManagedPolicyArns").and_then(Json::as_array).is_some_and(|a| a.len() > 10) {
                    return fail(400, "LimitExceeded", "Cannot exceed quota for PoliciesPerRole: 10");
                }
                if new {
                    let name = json!(format!("cloudcontrol-{}", word(&mut self.rng, 12)));
                    or(m, "RoleName", name);
                    let name = get(m, "RoleName");
                    if self.of(at, ROLE).any(|o| o.id.eq_ignore_ascii_case(&name)) {
                        return fail(400, "AlreadyExists", format!("Role with name {name} already exists."));
                    }
                    let id: String = (0..17).map(|_| self.rng.alphanumeric().to_ascii_uppercase()).collect();
                    m.insert("RoleId".into(), json!(format!("AROA{id}")));
                    or(m, "Path", json!("/"));
                    m.insert(
                        "Arn".into(),
                        json!(format!("arn:aws:iam::{account}:role{}{name}", get(m, "Path"))),
                    );
                }
                or(m, "MaxSessionDuration", json!(3600));
                or(m, "Description", json!(""));
                let mut d = iam::document(&m["AssumeRolePolicyDocument"]);
                if !d["Statement"].is_array() && !d["Statement"].is_object() {
                    return bad("MalformedPolicyDocument: This policy contains invalid Json".into());
                }
                full_names(&mut d, &account);
                m.insert("AssumeRolePolicyDocument".into(), d);
                for p in m.get_mut("Policies").and_then(Json::as_array_mut).into_iter().flatten() {
                    p["PolicyDocument"] = iam::document(&p["PolicyDocument"]);
                }
            }
            KEY => {
                if new {
                    let id = uuid(&mut self.rng);
                    m.insert("Arn".into(), json!(format!("arn:aws:kms:{at}:{account}:key/{id}")));
                    m.insert("KeyId".into(), json!(id));
                }
                or(m, "Enabled", json!(true));
                or(m, "EnableKeyRotation", json!(false));
                or(m, "Description", json!(""));
                let mut d = iam::document(m.get("KeyPolicy").unwrap_or(&Json::Null));
                // The schema's usual value has gaps to fill in.
                if d.is_null() || d.to_string().contains("<account-id>") {
                    d = json!({"Version": "2012-10-17", "Id": "key-default", "Statement": [{
                        "Sid": "Enable IAM User Permissions", "Effect": "Allow",
                        "Principal": {"AWS": format!("arn:aws:iam::{account}:root")}, "Action": "kms:*", "Resource": "*"}]});
                }
                full_names(&mut d, &account);
                m.insert("KeyPolicy".into(), d);
            }
            BUCKET => s3::fill(self, at, m, new)?,
            elb::BALANCER | elb::TARGETS | elb::LISTENER => {
                let id = schema::top(&schemas()[kind], "primaryIdentifier");
                let old = id.first().filter(|_| !new).map(|k| get(m, k));
                let old = old.and_then(|id| self.real(at, kind, &id)).map(|o| o.model.clone());
                elb::fill(self, at, kind, m, old.as_ref())?;
            }
            ec2::INSTANCE | ec2::VOLUME | ec2::ATTACHMENT | ec2::TEMPLATE => {
                ec2::fill(self, at, kind, m, now, new)?
            }
            QUEUE => {
                if new {
                    let fifo = m.get("FifoQueue") == Some(&json!(true));
                    let name = format!(
                        "cloudcontrol-{}{}",
                        word(&mut self.rng, 12),
                        if fifo { ".fifo" } else { "" }
                    );
                    or(m, "QueueName", json!(name));
                    let name = get(m, "QueueName");
                    if fifo != name.ends_with(".fifo") {
                        return bad("The name of a FIFO queue can only include alphanumeric characters, hyphens, or underscores, must end with .fifo suffix and be 1 to 80 in length.".into());
                    }
                    if self.queue_gone.get(&(at.into(), name.clone())).is_some_and(|t| now < t + 60 * SECOND)
                    {
                        return fail(
                            400,
                            "GeneralServiceException",
                            "You must wait 60 seconds after deleting a queue before you can create another with the same name. (QueueDeletedRecently)",
                        );
                    }
                    m.insert(
                        "QueueUrl".into(),
                        json!(format!("https://sqs.{at}.amazonaws.com/{account}/{name}")),
                    );
                    m.insert("Arn".into(), json!(format!("arn:aws:sqs:{at}:{account}:{name}")));
                }
                or(m, "DelaySeconds", json!(0));
                or(m, "MaximumMessageSize", json!(1_048_576));
                or(m, "MessageRetentionPeriod", json!(345_600));
                or(m, "ReceiveMessageWaitTimeSeconds", json!(0));
                or(m, "VisibilityTimeout", json!(30));
                let own = get(m, "KmsMasterKeyId").is_empty();
                or(m, "SqsManagedSseEnabled", json!(own));
                for k in ["RedrivePolicy", "RedriveAllowPolicy"] {
                    if let Some(v) = m.get_mut(k) {
                        *v = iam::document(v);
                    }
                }
            }
            RECORD => {
                let name = get(m, "Name").to_lowercase().trim_end_matches('.').to_owned();
                let zone = get(m, "HostedZoneId");
                let Some(z) = self.real("global", "AWS::Route53::HostedZone", &zone) else {
                    return fail(400, "NotFound", format!("No hosted zone found with ID: {zone}"));
                };
                let domain = s(&z.model, "Name").trim_end_matches('.').to_owned();
                if name != domain && !name.ends_with(&format!(".{domain}")) {
                    return bad(format!("RRSet with DNS name {name}. is not permitted in zone {domain}."));
                }
                m.insert("Name".into(), json!(name));
            }
            "AWS::Route53::HostedZone" if new => {
                let id: String = (0..19).map(|_| self.rng.alphanumeric().to_ascii_uppercase()).collect();
                m.insert("Id".into(), json!(format!("Z{id}")));
                let servers: Vec<String> =
                    (0..4).map(|i| format!("ns-{}.awsdns-{:02}.org", 500 + i, 10 + i)).collect();
                m.insert("NameServers".into(), json!(servers));
                let name = format!("{}.", get(m, "Name").to_lowercase().trim_end_matches('.'));
                m.insert("Name".into(), json!(name));
            }
            SUBNETS => {
                let name = json!(format!("cloudcontrol-{}", word(&mut self.rng, 12)));
                or(m, "DBSubnetGroupName", name);
                let name = get(m, "DBSubnetGroupName").to_lowercase();
                m.insert(
                    "DBSubnetGroupArn".into(),
                    json!(format!("arn:aws:rds:{at}:{account}:subgrp:{name}")),
                );
                m.insert("DBSubnetGroupName".into(), json!(name));
                let ids: Vec<String> = m["SubnetIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Json::as_str)
                    .map(str::to_owned)
                    .collect();
                let mut zones = std::collections::BTreeSet::new();
                for i in &ids {
                    let Some(o) = self.real(at, SUBNET, i) else {
                        return bad(format!("Some input subnets in :[{}] are invalid.", ids.join(", ")));
                    };
                    zones.insert(s(&o.model, "AvailabilityZone"));
                }
                if zones.len() < 2 {
                    return bad("The DB subnet group doesn't meet Availability Zone (AZ) coverage requirement. Current AZ coverage: 1. Add subnets to cover at least 2 AZs.".into());
                }
            }
            DATABASE => rds::fill(self, at, m, now, new)?,
            SNAPSHOT if new => rds::snapshot(self, at, m, now, "manual")?,
            FUNCTION => {
                let role = get(m, "Role").rsplit('/').next().unwrap_or_default().to_owned();
                let ready =
                    self.real("global", ROLE, &role).is_some_and(|o| o.made + self.set.role_lag <= now);
                if new && !ready {
                    return bad("The role defined for the function cannot be assumed by Lambda.".into());
                }
                let name = json!(format!("cloudcontrol-{}", word(&mut self.rng, 12)));
                or(m, "FunctionName", name);
                let name = get(m, "FunctionName");
                m.insert("Arn".into(), json!(format!("arn:aws:lambda:{caller}:{account}:function:{name}")));
                or(m, "MemorySize", json!(128));
                or(m, "Timeout", json!(3));
                or(m, "PackageType", json!("Zip"));
                or(m, "Architectures", json!(["x86_64"]));
                or(m, "EphemeralStorage", json!({"Size": 512}));
                or(m, "TracingConfig", json!({"Mode": "PassThrough"}));
                or(m, "RecursiveLoop", json!("Terminate"));
                or(m, "Description", json!(""));
                or(
                    m,
                    "LoggingConfig",
                    json!({"LogFormat": "Text", "LogGroup": format!("/aws/lambda/{name}")}),
                );
            }
            _ => {}
        }
        Ok(())
    }
}

/// "AWS": "123456789012" comes back as the full name of the account. IAM user guide, "Principal".
fn full_names(d: &mut Json, account: &str) {
    let long = |v: &mut Json| {
        if v.as_str().is_some_and(|s| s.len() == 12 && s.bytes().all(|b| b.is_ascii_digit())) {
            *v = json!(format!("arn:aws:iam::{}:root", v.as_str().unwrap_or(account)));
        }
    };
    match d {
        Json::Object(m) => {
            for (k, v) in m.iter_mut() {
                match v {
                    Json::Array(a) if k == "AWS" => a.iter_mut().for_each(long),
                    v if k == "AWS" => long(v),
                    v => full_names(v, account),
                }
            }
        }
        Json::Array(a) => a.iter_mut().for_each(|v| full_names(v, account)),
        _ => {}
    }
}

/// `first`: asked at the start, when AWS refuses at once.
pub(crate) fn may_delete(w: &World, region: &str, kind: &str, id: &str, first: bool) -> Result<(), Fail> {
    let uses = |kinds: &[&str]| {
        w.objects.values().any(|o| {
            kinds.contains(&o.kind.as_str())
                && o.region == region
                && o.id != id
                && !o.by_aws
                && o.model.to_string().contains(&format!("\"{id}\""))
        })
    };
    let depends = || {
        fail(
            400,
            "GeneralServiceException",
            format!("resource {id} has a dependent object (DependencyViolation)"),
        )
    };
    let Some(o) = w.real(region, kind, id) else {
        return fail(400, "NotFound", format!("{id} was not found"));
    };
    match kind {
        VPC if uses(&[SUBNET, GROUP, "AWS::EC2::RouteTable"]) => depends(),
        SUBNET if uses(&[SUBNETS, FUNCTION, "AWS::EC2::Instance", elb::BALANCER]) => depends(),
        GROUP if o.by_aws => fail(
            400,
            "InvalidRequest",
            "the specified group: \"default\" cannot be deleted by a user (CannotDelete)",
        ),
        GROUP if uses(&[GROUP, DATABASE, FUNCTION, elb::BALANCER]) => depends(),
        elb::BALANCER | elb::TARGETS => elb::may_delete(w, region, o),
        ec2::VOLUME => ec2::may_delete(w, region, o),
        // Whether it is still mounted is only known at the end.
        ec2::ATTACHMENT if !first => ec2::may_delete(w, region, o),
        SUBNETS if uses(&[DATABASE]) => fail(
            400,
            "InvalidRequest",
            format!(
                "Cannot delete the subnet group '{id}' because at least one database instance is still using it."
            ),
        ),
        BUCKET if w.buckets.get(id).is_some_and(|c| c.len() > 0) => fail(
            400,
            "GeneralServiceException",
            "The bucket you tried to delete is not empty. You must delete all versions in the bucket. (BucketNotEmpty)",
        ),
        DATABASE if o.model["DeletionProtection"] == true => fail(
            400,
            "InvalidRequest",
            "Cannot delete protected DB Instance, please disable deletion protection and try again.",
        ),
        RECORD if o.by_aws => fail(
            400,
            "InvalidRequest",
            "A HostedZone must contain at least one NS record and exactly one SOA record",
        ),
        "AWS::Route53::HostedZone"
            if w.objects.values().any(|r| r.kind == RECORD && !r.by_aws && r.model["HostedZoneId"] == id) =>
        {
            fail(
                400,
                "GeneralServiceException",
                "The specified hosted zone contains non-required resource record sets and so cannot be deleted. (HostedZoneNotEmpty)",
            )
        }
        KEY if first && !o.model["_gone_at"].is_null() => {
            fail(400, "NotFound", format!("{id} is pending deletion"))
        }
        _ => Ok(()),
    }
}
/// Records that every new zone has. Route 53 developer guide, "NS and SOA records that Amazon Route 53
/// creates for a public hosted zone".
fn first_records(w: &mut World, zone: &str) {
    let key = ("global".to_owned(), "AWS::Route53::HostedZone".to_owned(), zone.to_owned());
    let Some(z) = w.objects.get(&key).cloned() else { return };
    let all = [
        ("NS", "172800", z.model["NameServers"].clone()),
        (
            "SOA",
            "900",
            json!(["ns-500.awsdns-10.org. awsdns-hostmaster.amazon.com. 1 7200 900 1209600 86400"]),
        ),
    ];
    for (t, ttl, values) in all {
        let name = z.model["Name"].as_str().unwrap_or_default();
        let m = json!({"HostedZoneId": zone, "Name": name, "Type": t, "TTL": ttl, "ResourceRecords": values});
        let id = format!("{zone}|{name}|{t}");
        let o = Object {
            kind: "AWS::Route53::RecordSet".into(),
            id: id.clone(),
            model: m,
            by_aws: true,
            ..z.clone()
        };
        w.objects.insert(("global".into(), "AWS::Route53::RecordSet".into(), id), o);
    }
}
pub(crate) fn settled(w: &mut World, region: &str, kind: &str, id: &str, operation: &str) {
    if kind == DATABASE && operation == "CREATE" {
        rds::ready(w, region, id);
    }
    if kind == "AWS::Route53::HostedZone" && operation == "CREATE" {
        first_records(w, id);
    }
}
