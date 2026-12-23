//! Which rights kermanich needs in an account, as few as possible, and the CloudFormation file with which a
//! person who may do everything gives them. Nothing here talks to AWS.
//!
//! Prior art. kubernetes-sigs/cluster-api-provider-aws a0a1c21f0329,
//! `cmd/clusterawsadm/cloudformation/bootstrap/cluster_api_controller.go`: the roles are a CloudFormation stack that
//! an admin applies, service-linked roles only for named services. aws/karpenter-provider-aws f54d9542f09c,
//! `website/content/en/preview/getting-started/getting-started-with-karpenter/cloudformation.yaml`: changes only to
//! what carries the tag of the installation. Different: the list of actions is computed from the types in use, new
//! roles get a boundary, and reading and writing are two roles.
mod rights;
mod template;

pub use rights::{Limit, Need, limit, needs, reads_data};
pub use template::{Options, Way, template};

use kermanich_proto::cloud::{access_boundary, access_path, access_stem};

/// What kermanich makes by itself for `class: aws`, and what an account needs before the first machine. More types
/// come from the objects of the person.
pub const OWN: &[&str] = &[
    "AWS::EC2::EIP",
    "AWS::EC2::Instance",
    "AWS::EC2::InternetGateway",
    "AWS::EC2::LaunchTemplate",
    "AWS::EC2::NatGateway",
    "AWS::EC2::Route",
    "AWS::EC2::RouteTable",
    "AWS::EC2::SecurityGroup",
    "AWS::EC2::SecurityGroupIngress",
    "AWS::EC2::Subnet",
    "AWS::EC2::SubnetRouteTableAssociation",
    "AWS::EC2::VPC",
    "AWS::EC2::VPCGatewayAttachment",
    "AWS::EC2::Volume",
    "AWS::EC2::VolumeAttachment",
    "AWS::ElasticLoadBalancingV2::Listener",
    "AWS::ElasticLoadBalancingV2::LoadBalancer",
    "AWS::ElasticLoadBalancingV2::TargetGroup",
    "AWS::RDS::DBInstance",
    "AWS::RDS::DBParameterGroup",
    "AWS::RDS::DBSubnetGroup",
    "AWS::Route53::HostedZone",
    "AWS::Route53::RecordSet",
    "AWS::S3::Bucket",
    "AWS::S3::BucketPolicy",
];
/// Tag that says whose an object is.
pub const TAG: &str = "kermanich:installation";
/// On what `kermanich cloud start` has made: the first machines and their network. Not the mark of our own objects, so
/// that nothing here takes them for things that it may change.
pub const FIRST: &str = "kermanich:start";

/// Names of everything that belongs to the access of one installation. They follow from two words, so nobody has to
/// copy anything back from AWS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Names {
    pub account: String,
    pub installation: String,
}
impl Names {
    pub fn new(account: &str, installation: &str) -> Names {
        Names { account: account.into(), installation: installation.into() }
    }
    pub fn stem(&self) -> String {
        access_stem(&self.installation)
    }
    /// Of the CloudFormation stack.
    pub fn stack(&self) -> String {
        self.stem() + "-access"
    }
    pub fn reader(&self) -> String {
        self.stem() + "-reader"
    }
    pub fn writer(&self) -> String {
        self.stem() + "-writer"
    }
    pub fn member(&self) -> String {
        self.stem() + "-member"
    }
    pub fn boundary(&self) -> String {
        access_boundary(&self.installation)
    }
    pub fn iam(&self, what: &str) -> String {
        format!("arn:aws:iam::{}:{what}", self.account)
    }
    /// Where the roles, profiles and policies lie that kermanich makes for others.
    pub fn path(&self) -> String {
        access_path(&self.installation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_fit_and_differ() {
        let long = |c: &str| Names::new("111122223333", &format!("{}{c}", "a".repeat(62))).writer();
        assert!(long("a").len() <= 64 && long("a") != long("b"));
        assert_eq!(Names::new("111122223333", "prod").writer(), "kermanich-prod-writer");
    }
}
