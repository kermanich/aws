//! EC2: disks (EBS), their attachments, and the states of machines. API reference 2016-11-15, the EBS
//! user guide and the type schemas; `SOURCES.md` names the page of each behaviour.
use crate::{Answer, Call, Fail, HOUR, Object, SECOND, World, fail, iam};
use kermanich_aws_wire::{Response, xml::Xml};
use serde_json::{Map, Value as Json, json};

pub(crate) const VOLUME: &str = "AWS::EC2::Volume";
pub(crate) const ATTACHMENT: &str = "AWS::EC2::VolumeAttachment";
pub(crate) const INSTANCE: &str = "AWS::EC2::Instance";
pub(crate) const TEMPLATE: &str = "AWS::EC2::LaunchTemplate";
const SPACE: &str = "http://ec2.amazonaws.com/doc/2016-11-15/";
/// Changes of one disk in a rolling day.
const CHANGES: usize = 4;
/// Disks that one machine takes beside its own, unless its `_disks` says otherwise.
const DISKS: u64 = 26;
/// So long a detach waits for the unmount before Cloud Control gives up.
const PATIENCE: u64 = 600 * SECOND;
/// The name of the disk that an instance starts from, as Debian's images have it.
const ROOT: &str = "/dev/xvda";

fn text(m: &Map<String, Json>, k: &str) -> String {
    m.get(k).and_then(Json::as_str).unwrap_or_default().to_owned()
}
fn or(m: &mut Map<String, Json>, k: &str, v: Json) {
    if m.get(k).is_none_or(Json::is_null) {
        m.insert(k.into(), v);
    }
}
fn bad<T>(t: impl Into<String>) -> Result<T, Fail> {
    fail(400, "InvalidRequest", t)
}
pub(crate) fn state(m: &Json) -> &str {
    m["State"]["Name"].as_str().unwrap_or_default()
}
fn set_state(m: &mut Json, name: &str) {
    let code = match name {
        "pending" => 0,
        "running" => 16,
        "shutting-down" => 32,
        "terminated" => 48,
        "stopping" => 64,
        _ => 80,
    };
    m["State"] = json!({"Code": code.to_string(), "Name": name});
}

/// What AWS adds to a new object or checks in a changed one.
pub(crate) fn fill(
    w: &mut World,
    at: &str,
    kind: &str,
    m: &mut Map<String, Json>,
    now: u64,
    new: bool,
) -> Result<(), Fail> {
    match kind {
        INSTANCE if new => {
            let by = m.get("LaunchTemplate").cloned().unwrap_or_default();
            let its = |t: &&Object| {
                ["LaunchTemplateId", "LaunchTemplateName"]
                    .iter()
                    .any(|k| by[k].is_string() && by[k] == t.model[k])
            };
            let of = w.of(at, TEMPLATE).find(its).map(|t| t.model.clone()).unwrap_or_default();
            if by.is_object() && of.is_null() {
                return bad(
                    "The specified launch template does not exist (InvalidLaunchTemplateName.NotFoundException)",
                );
            }
            let named = text(m, "IamInstanceProfile");
            let name = match named.as_str() {
                "" => of["LaunchTemplateData"]["IamInstanceProfile"]["Name"].as_str(),
                n => Some(n),
            };
            if let Some(n) = name {
                let known = w.real("global", "AWS::IAM::InstanceProfile", n).map(|p| p.made + w.set.role_lag);
                if known.is_none_or(|t| now < t) {
                    let what = "Value for parameter iamInstanceProfile.name is invalid";
                    return bad(format!("{what}. Invalid IAM Instance Profile name (InvalidParameterValue)"));
                }
            }
            or(m, "InstanceId", json!(format!("i-{}", crate::types::hex(&mut w.rng, 17))));
            // The subnet decides the zone (CreateSubnet, RunInstances).
            let subnet = text(m, "SubnetId");
            let zone = w.real(at, "AWS::EC2::Subnet", &subnet).map(|s| s.model["AvailabilityZone"].clone());
            // An address of the subnet, and a public one where the subnet gives them ("IP addressing" in its guide).
            let of = w.real(at, "AWS::EC2::Subnet", &subnet).map(|s| s.model.clone()).unwrap_or_default();
            let first = of["CidrBlock"]
                .as_str()
                .and_then(|c| c.split('/').next()?.parse::<std::net::Ipv4Addr>().ok());
            if let Some(f) = first {
                let n =
                    10 + w.of(at, INSTANCE).filter(|i| i.model["SubnetId"] == subnet.as_str()).count() as u32;
                or(m, "PrivateIp", json!(std::net::Ipv4Addr::from_bits(f.to_bits() + n).to_string()));
                if of["MapPublicIpOnLaunch"] == true {
                    or(m, "PublicIp", json!(format!("198.51.100.{}", w.rng.u8(1..255))));
                }
            }
            if let Some(z) = zone.filter(|z| z.is_string()) {
                or(m, "AvailabilityZone", z);
            }
            or(m, "AvailabilityZone", json!(format!("{at}a")));
            let mut j = Json::Object(std::mem::take(m));
            set_state(&mut j, "running");
            *m = j.as_object().cloned().unwrap_or_default();
            Ok(())
        }
        VOLUME => volume(w, at, m, now, new),
        ATTACHMENT if new => attach(w, at, m),
        // A first version (CreateLaunchTemplate). Its number 1 and the `lt-` are guesses.
        TEMPLATE if new => {
            or(m, "LaunchTemplateId", json!(format!("lt-{}", crate::types::hex(&mut w.rng, 17))));
            or(m, "LatestVersionNumber", json!("1"));
            or(m, "DefaultVersionNumber", json!("1"));
            Ok(())
        }
        // CreateLaunchTemplateVersion: a version is never changed, another data is the next one.
        TEMPLATE => {
            let old = w.real(at, TEMPLATE, &text(m, "LaunchTemplateId")).map(|o| o.model.clone());
            let old = old.unwrap_or_default();
            if m.get("LaunchTemplateData") != old.get("LaunchTemplateData") {
                let last: u64 = old["LatestVersionNumber"].as_str().and_then(|n| n.parse().ok()).unwrap_or(1);
                m.insert("LatestVersionNumber".into(), json!((last + 1).to_string()));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
fn volume(w: &mut World, at: &str, m: &mut Map<String, Json>, now: u64, new: bool) -> Result<(), Fail> {
    or(m, "VolumeType", json!("gp2"));
    let kind = text(m, "VolumeType");
    if kind == "gp3" {
        or(m, "Iops", json!(3000));
        or(m, "Throughput", json!(125));
    }
    let size = m.get("Size").and_then(Json::as_u64).unwrap_or_default();
    let range = match kind.as_str() {
        "gp3" => 1..=65_536,
        "gp2" => 1..=16_384,
        "io1" => 4..=16_384,
        "io2" => 4..=65_536,
        "st1" | "sc1" => 125..=16_384,
        _ => 1..=1024,
    };
    if new && size == 0 && text(m, "SnapshotId").is_empty() {
        return bad("The request must contain the parameter size/snapshotId (MissingParameter)");
    }
    if !range.contains(&size) {
        return bad(format!("Volume of {size}GiB is not in the range of {kind} (InvalidParameterValue)"));
    }
    if new {
        if !text(m, "AvailabilityZone").starts_with(at) {
            return bad("The zone is not valid (InvalidZone.NotFound)");
        }
        m.insert("VolumeId".into(), json!(format!("vol-{}", crate::types::hex(&mut w.rng, 17))));
        or(m, "Encrypted", json!(false));
        or(m, "MultiAttachEnabled", json!(false));
        return Ok(());
    }
    let Some(old) = w.real(at, VOLUME, &text(m, "VolumeId")).map(|o| o.model.clone()) else { return Ok(()) };
    for k in ["AvailabilityZone", "Encrypted", "KmsKeyId", "SnapshotId"] {
        if m.get(k).unwrap_or(&Json::Null) != &old[k] {
            return bad(format!("{k} of a volume cannot be changed"));
        }
    }
    if ["Size", "VolumeType", "Iops", "Throughput"]
        .iter()
        .all(|k| m.get(*k).unwrap_or(&Json::Null) == &old[*k])
    {
        return Ok(());
    }
    if size < old["Size"].as_u64().unwrap_or_default() {
        return bad("New size cannot be smaller than existing size (InvalidParameterValue)");
    }
    let mut all: Vec<u64> =
        old["_changes"].as_array().into_iter().flatten().filter_map(Json::as_u64).collect();
    all.retain(|t| now < t + 24 * HOUR);
    if all.last().is_some_and(|t| now < t + optimizing(w)) {
        let id = text(m, "VolumeId");
        return fail(
            400,
            "GeneralServiceException",
            format!("Volume {id} is currently being modified (IncorrectModificationState)"),
        );
    }
    if all.len() >= CHANGES {
        return fail(
            400,
            "GeneralServiceException",
            "You've reached the maximum modification rate per volume limit (VolumeModificationRateExceeded)",
        );
    }
    all.push(now);
    m.insert("_changes".into(), json!(all));
    Ok(())
}
/// How long a change goes on in the background. The new size can be used from the beginning of it.
fn optimizing(w: &World) -> u64 {
    (600.0 * w.set.slow) as u64 * SECOND
}

fn attach(w: &mut World, at: &str, m: &mut Map<String, Json>) -> Result<(), Fail> {
    let (disk, machine, device) = (text(m, "VolumeId"), text(m, "InstanceId"), text(m, "Device"));
    let Some(v) = w.real(at, VOLUME, &disk).map(|o| o.model.clone()) else {
        return fail(400, "NotFound", format!("The volume '{disk}' does not exist (InvalidVolume.NotFound)"));
    };
    let Some(i) = w.real(at, INSTANCE, &machine).map(|o| o.model.clone()) else {
        let text = format!("The instance ID '{machine}' does not exist (InvalidInstanceID.NotFound)");
        return fail(400, "NotFound", text);
    };
    if v["AvailabilityZone"] != i["AvailabilityZone"] {
        return bad(
            "The volume is not in the same availability zone as the instance (InvalidVolume.ZoneMismatch)",
        );
    }
    if !["running", "stopped"].contains(&state(&i)) {
        return bad(format!("Instance '{machine}' is not 'running' (IncorrectState)"));
    }
    if device.is_empty() {
        return bad("The request must contain the parameter device (MissingParameter)");
    }
    if w.of(at, ATTACHMENT).any(|o| o.model["VolumeId"] == disk.as_str()) {
        return bad(format!("{disk} is already attached to an instance (VolumeInUse)"));
    }
    let there: Vec<Json> = w
        .of(at, ATTACHMENT)
        .filter(|o| o.model["InstanceId"] == machine.as_str())
        .map(|o| o.model.clone())
        .collect();
    if there.iter().any(|a| a["Device"] == device.as_str()) {
        let text =
            format!("Invalid value '{device}' for unixDevice. Attachment point {device} is already in use");
        return bad(format!("{text} (InvalidParameterValue)"));
    }
    if there.len() as u64 >= i["_disks"].as_u64().unwrap_or(DISKS) {
        let text = "The maximum number of attachments of the instance is reached (AttachmentLimitExceeded)";
        return fail(400, "ServiceLimitExceeded", text);
    }
    Ok(())
}
fn attached_to<'a>(w: &'a World, at: &str, disk: &str) -> Option<&'a Object> {
    let key = |o: &&Object| o.kind == ATTACHMENT && o.region == at && o.model["VolumeId"] == disk;
    w.objects.values().find(key)
}
/// Something on a machine that runs still uses the disk.
fn busy(w: &World, at: &str, id: &str) -> bool {
    let Some((disk, machine)) = id.split_once('|') else { return false };
    w.real(at, VOLUME, disk).is_some_and(|o| o.model["_mounted"] == true)
        && w.real(at, INSTANCE, machine).is_some_and(|o| state(&o.model) == "running")
}
/// A detach that waits for the unmount: "stuck in the busy state while detaching".
pub(crate) fn detaching(w: &World, at: &str, kind: &str, id: &str, started: u64, now: u64) -> bool {
    kind == ATTACHMENT && now < started + PATIENCE && busy(w, at, id)
}
pub(crate) fn may_delete(w: &World, at: &str, o: &Object) -> Result<(), Fail> {
    match o.kind.as_str() {
        VOLUME if attached_to(w, at, &o.id).is_some() => {
            bad(format!("Volume {} is currently attached (VolumeInUse)", o.id))
        }
        ATTACHMENT if busy(w, at, &o.id) => {
            fail(400, "NotStabilized", "the volume is still busy: a file system on it is mounted")
        }
        _ => Ok(()),
    }
}
/// Machines that were told to stop, and disks of those that are gone.
pub(crate) fn due(w: &mut World, now: u64) {
    let mut gone = vec![];
    for o in w.objects.values_mut().filter(|o| o.kind == INSTANCE) {
        if state(&o.model) == "stopping" && o.model["_until"].as_u64().is_some_and(|t| t <= now) {
            set_state(&mut o.model, "stopped");
        }
        if state(&o.model) == "terminated" {
            gone.push(o.id.clone());
        }
    }
    if !gone.is_empty() {
        let left = |o: &Object| gone.iter().any(|g| o.model["InstanceId"] == g.as_str());
        w.objects.retain(|_, o| !(o.kind == ATTACHMENT && left(o)));
    }
}

pub(crate) fn call(w: &mut World, c: &Call, log: &mut crate::Entry) -> Result<Answer, Fail> {
    let action = c.form.get("Action").cloned().unwrap_or_default();
    let id = c.form.get("InstanceId.1").cloned().unwrap_or_default();
    let full = format!("ec2:{action}");
    // Service Authorization Reference: a "Describe" knows no resource.
    let ask = match action.starts_with("Describe") {
        true => crate::policy::Ask::new(&full),
        false => w.on_machine(&full, &c.region, INSTANCE, &id),
    };
    iam::allow_on(w, c, &ask, "UnauthorizedOperation")?;
    log.identifier.clone_from(&id);
    let none = || {
        let text = format!("The instance ID '{id}' does not exist");
        fail(400, "InvalidInstanceID.NotFound", text)
    };
    let word = |m: &Json| {
        Xml::new("x").with([
            Xml::leaf("code", m["State"]["Code"].as_str().unwrap_or("0")),
            Xml::leaf("name", state(m)),
        ])
    };
    let named = |name: &str, x: Xml| Xml::new(name).with(x.children);
    let body = match action.as_str() {
        "DescribeInstances" => {
            let Some(m) = w.seen(&c.region, INSTANCE, &id, c.now) else { return none() };
            let zone = Xml::leaf("availabilityZone", m["AvailabilityZone"].as_str().unwrap_or_default());
            // Its own disk, then those attached to it.
            let disk = |device: &str, volume: &str| {
                let ebs =
                    Xml::new("ebs").with([Xml::leaf("volumeId", volume), Xml::leaf("status", "attached")]);
                Xml::new("item").with([Xml::leaf("deviceName", device), ebs])
            };
            let mut disks = vec![disk(ROOT, &format!("vol-root-{id}"))];
            let there = w.of(&c.region, ATTACHMENT).filter(|o| o.model["InstanceId"] == id.as_str());
            disks.extend(there.map(|o| {
                disk(
                    o.model["Device"].as_str().unwrap_or_default(),
                    o.model["VolumeId"].as_str().unwrap_or_default(),
                )
            }));
            let address = |name: &str, k: &str| m[k].as_str().map(|a| Xml::leaf(name, a));
            let known = [address("privateIpAddress", "PrivateIp"), address("ipAddress", "PublicIp")];
            let item = Xml::new("item").with(known.into_iter().flatten()).with([
                Xml::leaf("instanceId", &id),
                named("instanceState", word(m)),
                Xml::new("placement").with([zone]),
                Xml::leaf("rootDeviceName", ROOT),
                Xml::new("blockDeviceMapping").with(disks),
            ]);
            let set = Xml::new("instancesSet").with([item]);
            Xml::new("reservationSet").with([Xml::new("item").with([set])])
        }
        "StopInstances" => {
            let took = (w.rng.u64(20..=90) as f64 * w.set.slow) as u64 * SECOND;
            let Some(o) = w.real_mut(&c.region, INSTANCE, &id) else { return none() };
            let before = o.model.clone();
            match state(&before) {
                "running" | "pending" => {
                    set_state(&mut o.model, "stopping");
                    o.model["_until"] = json!(c.now + took);
                }
                "terminated" | "shutting-down" => {
                    return fail(
                        400,
                        "IncorrectInstanceState",
                        format!("The instance '{id}' is not in a state from which it can be stopped"),
                    );
                }
                _ => {}
            }
            let item = Xml::new("item").with([
                Xml::leaf("instanceId", &id),
                named("currentState", word(&o.model)),
                named("previousState", word(&before)),
            ]);
            Xml::new("instancesSet").with([item])
        }
        a => return fail(400, "InvalidAction", format!("The action {a} is not valid for this web service.")),
    };
    // EC2 has no `…Result` around its answers.
    let x = Xml::new(&format!("{action}Response xmlns=\"{SPACE}\""))
        .with([Xml::leaf("requestId", crate::types::uuid(&mut w.rng)), body]);
    let headers = vec![("content-type".to_owned(), "text/xml;charset=UTF-8".to_owned())];
    Ok(Answer::Raw(Response { status: 200, headers, body: x.write().into_bytes() }))
}
/// Errors look different here as well: `Response`, `Errors`, `Error`.
pub(crate) fn error(f: &Fail, id: &str) -> String {
    let e = Xml::new("Error").with([Xml::leaf("Code", &f.code), Xml::leaf("Message", &f.text)]);
    Xml::new("Response").with([Xml::new("Errors").with([e]), Xml::leaf("RequestID", id)]).write()
}

impl crate::Aws {
    /// Starts, stops or ends a machine as a person in the console would, at once.
    pub fn machine(&self, region: &str, id: &str, to: &str) -> bool {
        self.edit(region, INSTANCE, id, |m| set_state(m, to))
    }
    pub fn machine_state(&self, region: &str, id: &str) -> String {
        self.with(|w, _| w.real(region, INSTANCE, id).map_or(String::new(), |o| state(&o.model).to_owned()))
    }
    /// The machine uses the disk, so that a detach waits.
    pub fn mounted(&self, region: &str, disk: &str, yes: bool) -> bool {
        let is = |w: &World| Some(w.real(region, VOLUME, disk)?.model["_mounted"] == true);
        match self.with(|w, _| is(w)) {
            None => false,
            Some(now) if now == yes => true,
            Some(_) => self.edit(region, VOLUME, disk, |m| m["_mounted"] = json!(yes)),
        }
    }
    /// The machine that a disk is attached to.
    pub fn disk_at(&self, region: &str, disk: &str) -> Option<String> {
        self.with(|w, _| attached_to(w, region, disk)?.model["InstanceId"].as_str().map(str::to_owned))
    }
}
