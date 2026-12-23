//! What a handler of Cloud Control asks IAM for. The schema of a type names actions and nothing more; on which
//! resource and with which facts a service asks is in the "Service Authorization Reference". Where a right is only
//! needed for one property, and that is documented, it is only asked for with that property.
use crate::{World, policy::Ask, types};
use serde_json::Value as Json;

const INSTANCE: &str = "AWS::EC2::Instance";
const VOLUME: &str = "AWS::EC2::Volume";

pub(crate) struct Work<'a> {
    pub kind: &'a str,
    pub region: &'a str,
    pub handler: &'a str,
    /// What is there. Null for a create.
    pub old: &'a Json,
    /// What there will be. Null unless something is written.
    pub new: &'a Json,
}
fn only_tags(w: &Work) -> bool {
    let rest = |m: &Json| {
        let mut m = m.as_object().cloned().unwrap_or_default();
        m.remove("Tags");
        m
    };
    rest(w.old) == rest(w.new)
}
impl World {
    fn iam_arn(&self, what: &str, m: &Json, name: &str) -> String {
        let path = m["Path"].as_str().unwrap_or("/");
        format!("arn:aws:iam::{}:{what}{path}{}", self.set.account, m[name].as_str().unwrap_or_default())
    }
    /// Every role that this gives to a service.
    fn passed(&self, kind: &str, m: &Json) -> Vec<String> {
        let mut out = Vec::new();
        if kind.starts_with("AWS::IAM::") {
            if kind == "AWS::IAM::InstanceProfile" {
                let names = m["Roles"].as_array().into_iter().flatten().filter_map(Json::as_str);
                out.extend(names.map(|n| self.role_arn(n)));
            }
            return out;
        }
        fn walk(j: &Json, out: &mut Vec<String>) {
            match j {
                Json::String(s) if s.starts_with("arn:aws:iam::") && s.contains(":role/") => {
                    out.push(s.clone())
                }
                Json::Array(a) => a.iter().for_each(|x| walk(x, out)),
                // Whom a policy allows something is no role that is passed.
                Json::Object(m) => {
                    m.iter().filter(|(k, _)| !k.contains("Polic")).for_each(|(_, v)| walk(v, out))
                }
                _ => {}
            }
        }
        walk(m, &mut out);
        let profile = match &m["IamInstanceProfile"] {
            Json::Null => m["LaunchTemplateData"]["IamInstanceProfile"]["Name"].as_str(),
            p => p.as_str(),
        };
        if let Some(p) = profile {
            let found = self.real("global", "AWS::IAM::InstanceProfile", p);
            let roles = found.map(|o| self.passed("AWS::IAM::InstanceProfile", &o.model)).unwrap_or_default();
            out.extend(if roles.is_empty() { vec![self.role_arn(p)] } else { roles });
        }
        out
    }
    pub(crate) fn role_arn(&self, name: &str) -> String {
        match self.real("global", types::ROLE, name) {
            Some(o) => self.iam_arn("role", &o.model, "RoleName"),
            None => format!("arn:aws:iam::{}:role/{name}", self.set.account),
        }
    }
    /// A machine or a disk with its tags.
    fn tagged<'a>(&self, ask: Ask<'a>, region: &str, kind: &str, id: &str, m: &Json) -> Ask<'a> {
        let what = if kind == VOLUME { "volume" } else { "instance" };
        let mut ask = ask.on(format!("arn:aws:ec2:{region}:{}:{what}/{id}", self.set.account));
        for t in m["Tags"].as_array().into_iter().flatten() {
            let (k, v) = (t["Key"].as_str().unwrap_or_default(), t["Value"].as_str().unwrap_or_default());
            ask = ask.with(&format!("aws:ResourceTag/{k}"), v);
        }
        ask
    }
    pub(crate) fn on_machine<'a>(&self, action: &'a str, region: &str, kind: &str, id: &str) -> Ask<'a> {
        let m = self.real(region, kind, id).map(|o| o.model.clone()).unwrap_or_default();
        self.tagged(Ask::new(action), region, kind, id, &m)
    }

    /// All of them have to be allowed. None: the right is not needed for this.
    pub(crate) fn asks<'a>(&self, permission: &'a str, w: &Work) -> Vec<Ask<'a>> {
        let ask = Ask::new(permission);
        let m = if w.new.is_null() { w.old } else { w.new };
        let (service, name) = permission.split_once(':').unwrap_or((permission, ""));
        match (service, name) {
            ("iam", "PassRole") => {
                let before = self.passed(w.kind, w.old);
                let new = self.passed(w.kind, w.new).into_iter().filter(|r| !before.contains(r));
                new.map(|r| ask.clone().on(r)).collect()
            }
            ("iam", "CreateServiceLinkedRole") => {
                // Asked for only while the service has no role of its own yet; which one follows from the type.
                let s = match w.kind.split("::").nth(1).unwrap_or_default() {
                    "ElasticLoadBalancingV2" => "elasticloadbalancing",
                    "RDS" => "rds",
                    "AutoScaling" => "autoscaling",
                    _ => "spot",
                };
                let role =
                    format!("arn:aws:iam::{}:role/aws-service-role/{s}.amazonaws.com/x", self.set.account);
                vec![ask.on(role).with("iam:AWSServiceName", format!("{s}.amazonaws.com"))]
            }
            ("iam", _) if w.kind == types::ROLE && w.handler != "read" && w.handler != "list" => {
                let bound = |m: &Json| m["PermissionsBoundary"].as_str().map(str::to_owned);
                if name == "DeleteRolePermissionsBoundary"
                    && (bound(w.old).is_none() || bound(w.new).is_some())
                {
                    return vec![];
                }
                // The key is about the role as it is; only these two set a new one.
                let sets =
                    ["CreateRole", "PutRolePermissionsBoundary"].contains(&name) || w.handler == "create";
                let ask = ask.on(self.iam_arn("role", m, "RoleName"));
                vec![match bound(if sets { w.new } else { w.old }) {
                    Some(b) => ask.with("iam:PermissionsBoundary", b),
                    None => ask,
                }]
            }
            ("iam", n) if n.contains("InstanceProfile") => {
                vec![ask.on(self.iam_arn("instance-profile", m, "InstanceProfileName"))]
            }
            ("iam", n) if n.contains("Policy") && w.kind == "AWS::IAM::ManagedPolicy" => {
                vec![ask.on(self.iam_arn("policy", m, "ManagedPolicyName"))]
            }
            ("kms", "CreateGrant") => vec![ask.with("kms:GrantIsForAWSResource", "true")],
            ("secretsmanager", _) if w.kind.starts_with("AWS::RDS::") => {
                match m["ManageMasterUserPassword"] == true {
                    true => vec![ask.on(format!(
                        "arn:aws:secretsmanager:{}:{}:secret:rds!db-x",
                        w.region, self.set.account
                    ))],
                    false => vec![],
                }
            }
            ("ssm", "CreateAssociation" | "DeleteAssociation") if w.kind == INSTANCE => {
                if m["SsmAssociations"].is_null() {
                    vec![]
                } else {
                    vec![ask]
                }
            }
            ("ec2", "CreateTags" | "DeleteTags") if [INSTANCE, VOLUME].contains(&w.kind) => {
                let id = |m: &Json| {
                    m[if w.kind == VOLUME { "VolumeId" } else { "InstanceId" }]
                        .as_str()
                        .unwrap_or("new")
                        .to_owned()
                };
                match w.handler {
                    "create" => {
                        let by = if w.kind == VOLUME { "CreateVolume" } else { "RunInstances" };
                        vec![
                            self.tagged(ask, w.region, w.kind, "new", &Json::Null)
                                .with("ec2:CreateAction", by),
                        ]
                    }
                    _ if w.old["Tags"] == w.new["Tags"] => vec![],
                    _ => vec![self.tagged(ask, w.region, w.kind, &id(w.old), w.old)],
                }
            }
            // A change of nothing but tags calls nothing else.
            ("ec2", _) if [INSTANCE, VOLUME].contains(&w.kind) && w.handler == "update" && only_tags(w) => {
                vec![]
            }
            ("ec2", _) if [INSTANCE, VOLUME].contains(&w.kind) => {
                let id =
                    m[if w.kind == VOLUME { "VolumeId" } else { "InstanceId" }].as_str().unwrap_or("new");
                // At a create the new thing has the tags that it is made with.
                vec![self.tagged(ask, w.region, w.kind, id, if w.old.is_null() { w.new } else { w.old })]
            }
            ("ec2", "AttachVolume" | "DetachVolume") => {
                let both = [(INSTANCE, "InstanceId"), (VOLUME, "VolumeId")];
                let of = |(k, f): (&str, &str)| {
                    self.on_machine(permission, w.region, k, m[f].as_str().unwrap_or_default())
                };
                both.map(of).into()
            }
            _ => vec![ask],
        }
    }
}
