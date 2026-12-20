"""AWS's own client against our simulation: it signs, sends and reads, and checks our formats.
Needs boto3. Usage: boto.py http://127.0.0.1:7700"""
import io, json, sys, time, zipfile
import boto3
from botocore.config import Config
from botocore.exceptions import ClientError

URL = sys.argv[1]
def client(name, region="eu-north-1", key=("AKIASIMULATION", "simulation", None)):
    return boto3.client(name, region_name=region, endpoint_url=URL, aws_access_key_id=key[0],
                        aws_secret_access_key=key[1], aws_session_token=key[2],
                        config=Config(retries={"max_attempts": 1}))
def refused(code, f, **k):
    try:
        f(**k)
    except ClientError as e:
        assert e.response["Error"]["Code"] == code, (code, e.response)
        return e
    raise AssertionError(f"{code} expected")
cc = client("cloudcontrol")
def wait(e, end="SUCCESS"):
    e = e["ProgressEvent"]
    while e["OperationStatus"] in ("PENDING", "IN_PROGRESS"):
        time.sleep(0.02)
        e = cc.get_resource_request_status(RequestToken=e["RequestToken"])["ProgressEvent"]
    assert e["OperationStatus"] == end, e
    return e
def make(kind, model, **k):
    return wait(cc.create_resource(TypeName=kind, DesiredState=json.dumps(model), **k))["Identifier"]
def get(kind, id):
    for _ in range(50):  # Readings lag behind.
        try:
            return json.loads(cc.get_resource(TypeName=kind, Identifier=id)["ResourceDescription"]["Properties"])
        except cc.exceptions.ResourceNotFoundException:
            time.sleep(0.02)
    raise AssertionError(id)

# Cloud Control
e1 = cc.create_resource(TypeName="AWS::EC2::VPC", DesiredState='{"CidrBlock":"10.0.0.7/16"}', ClientToken="one")
e2 = cc.create_resource(TypeName="AWS::EC2::VPC", DesiredState='{"CidrBlock":"10.0.0.7/16"}', ClientToken="one")
assert e1["ProgressEvent"]["RequestToken"] == e2["ProgressEvent"]["RequestToken"]
refused("ClientTokenConflictException", cc.create_resource, TypeName="AWS::EC2::VPC", DesiredState='{"CidrBlock":"10.1.0.0/16"}', ClientToken="one")
vpc = wait(e1)["Identifier"]
assert get("AWS::EC2::VPC", vpc)["CidrBlock"] == "10.0.0.0/16"
refused("ValidationException", cc.create_resource, TypeName="AWS::EC2::VPC", DesiredState='{"Cidr":"10.1.0.0/16"}')
refused("TypeNotFoundException", cc.get_resource, TypeName="AWS::No::Type", Identifier="x")
refused("UnsupportedActionException", cc.create_resource, TypeName="AWS::ManagedBlockchain::Member", DesiredState="{}")
refused("NotUpdatableException", cc.update_resource, TypeName="AWS::EC2::VPC", Identifier=vpc, PatchDocument='[{"op":"replace","path":"/CidrBlock","value":"10.2.0.0/16"}]')
subnets = [make("AWS::EC2::Subnet", {"VpcId": vpc, "CidrBlock": f"10.0.{i}.0/24", "AvailabilityZone": "eu-north-1" + "ab"[i]}) for i in (0, 1)]
assert "DependencyViolation" in wait(cc.delete_resource(TypeName="AWS::EC2::VPC", Identifier=vpc), "FAILED")["StatusMessage"]
for _ in range(3):
    make("AWS::SQS::Queue", {})
time.sleep(0.2)
pages = list(cc.get_paginator("list_resources").paginate(TypeName="AWS::SQS::Queue", PaginationConfig={"PageSize": 2}))
assert [len(p["ResourceDescriptions"]) for p in pages] == [2, 1]
group = make("AWS::RDS::DBSubnetGroup", {"DBSubnetGroupDescription": "d", "SubnetIds": subnets})
db = make("AWS::RDS::DBInstance", {"DBInstanceIdentifier": "Main", "Engine": "postgres", "DBInstanceClass": "db.t4g.micro", "AllocatedStorage": "20",
     "MasterUsername": "u", "MasterUserPassword": "secret-secret", "DBSubnetGroupName": group, "DeletionProtection": True, "Tags": [{"Key": "a", "Value": "b"}]})
m = get("AWS::RDS::DBInstance", db)
assert db == "main" and "MasterUserPassword" not in m and m["Endpoint"]["Port"] == "5432", m
# STS and IAM
doc = {"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": {"AWS": "123456789012"}, "Action": "sts:AssumeRole"}]}
read = {"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Action": ["cloudformation:GetResource", "ec2:Describe*"], "Resource": "*"}]}
make("AWS::IAM::Role", {"RoleName": "reader", "AssumeRolePolicyDocument": doc, "Policies": [{"PolicyName": "p", "PolicyDocument": read}]})
assert get("AWS::IAM::Role", "reader")["AssumeRolePolicyDocument"]["Statement"][0]["Principal"]["AWS"] == "arn:aws:iam::123456789012:root"
sts = client("sts")
assert sts.get_caller_identity()["Account"] == "123456789012"
c = sts.assume_role(RoleArn="arn:aws:iam::123456789012:role/reader", RoleSessionName="operation-1", DurationSeconds=900)["Credentials"]
lent = client("cloudcontrol", key=(c["AccessKeyId"], c["SecretAccessKey"], c["SessionToken"]))
lent.get_resource(TypeName="AWS::EC2::VPC", Identifier=vpc)
refused("AccessDeniedException", lent.create_resource, TypeName="AWS::EC2::VPC", DesiredState='{"CidrBlock":"10.0.0.0/16"}')
r = client("iam").simulate_principal_policy(PolicySourceArn="arn:aws:iam::123456789012:role/reader", ActionNames=["ec2:DescribeVpcs", "ec2:CreateVpc"])
assert [x["EvalDecision"] for x in r["EvaluationResults"]] == ["allowed", "implicitDeny"]
refused("SignatureDoesNotMatch", client("sts", key=("AKIASIMULATION", "wrong", None)).get_caller_identity)
# RDS
rds = client("rds")
d = rds.describe_db_instances(DBInstanceIdentifier="main")["DBInstances"][0]
assert d["DBInstanceStatus"] == "available" and d["DeletionProtection"] and d["Endpoint"]["Port"] == 5432 and d["TagList"] == [{"Key": "a", "Value": "b"}], d
rds.create_db_snapshot(DBSnapshotIdentifier="s1", DBInstanceIdentifier="main")
refused("InvalidDBInstanceState", rds.delete_db_instance, DBInstanceIdentifier="main", SkipFinalSnapshot=True)
rds.get_waiter("db_snapshot_available").wait(DBSnapshotIdentifier="s1", WaiterConfig={"Delay": 0.05})
refused("InvalidParameterCombination", rds.delete_db_instance, DBInstanceIdentifier="main", SkipFinalSnapshot=True)
rds.modify_db_instance(DBInstanceIdentifier="main", DeletionProtection=False, ApplyImmediately=True)
rds.delete_db_instance(DBInstanceIdentifier="main", FinalDBSnapshotIdentifier="final", DeleteAutomatedBackups=False)
rds.get_waiter("db_instance_deleted").wait(DBInstanceIdentifier="main", WaiterConfig={"Delay": 0.05})
assert {s["DBSnapshotIdentifier"] for s in rds.describe_db_snapshots()["DBSnapshots"]} == {"s1", "final"}
b = rds.describe_db_instance_automated_backups()["DBInstanceAutomatedBackups"]
assert b[0]["Status"] == "retained"
rds.delete_db_instance_automated_backup(DbiResourceId=b[0]["DbiResourceId"])
rds.delete_db_snapshot(DBSnapshotIdentifier="s1")
refused("DBSnapshotNotFound", rds.delete_db_snapshot, DBSnapshotIdentifier="s1")
# S3
bucket = make("AWS::S3::Bucket", {"VersioningConfiguration": {"Status": "Enabled"}, "Tags": [{"Key": "k", "Value": "v"}]})
s3 = client("s3")
for i in range(3):
    s3.put_object(Bucket=bucket, Key=f"a b/ü{i % 2}", Body=b"x")
s3.delete_object(Bucket=bucket, Key="a b/ü0")
v = s3.list_object_versions(Bucket=bucket, MaxKeys=3)
assert len(v["Versions"]) + len(v["DeleteMarkers"]) == 3 and v["IsTruncated"]
assert [x["Name"] for x in s3.list_buckets()["Buckets"]] == [bucket]
assert s3.get_bucket_tagging(Bucket=bucket)["TagSet"] == [{"Key": "k", "Value": "v"}]
assert "BucketNotEmpty" in wait(cc.delete_resource(TypeName="AWS::S3::Bucket", Identifier=bucket), "FAILED")["StatusMessage"]
for p in s3.get_paginator("list_object_versions").paginate(Bucket=bucket, PaginationConfig={"PageSize": 2}):
    for x in p.get("Versions", []) + p.get("DeleteMarkers", []):
        s3.delete_objects(Bucket=bucket, Delete={"Objects": [{"Key": x["Key"], "VersionId": x["VersionId"]}]})
wait(cc.delete_resource(TypeName="AWS::S3::Bucket", Identifier=bucket))
# KMS
key = make("AWS::KMS::Key", {"Description": "d"})
kms = client("kms")
kms.rotate_key_on_demand(KeyId=key)
assert len(kms.list_key_rotations(KeyId=key)["Rotations"]) == 1
kms.schedule_key_deletion(KeyId=key, PendingWindowInDays=7)
assert kms.describe_key(KeyId=key)["KeyMetadata"]["KeyState"] == "PendingDeletion"
refused("KMSInvalidStateException", kms.enable_key, KeyId=key)
kms.cancel_key_deletion(KeyId=key)
assert kms.describe_key(KeyId=key)["KeyMetadata"]["KeyState"] == "Disabled"
# Tagging
make("AWS::SQS::Queue", {"QueueName": "marked", "Tags": [{"Key": "kermanich:object", "Value": "1"}]})
time.sleep(0.2)
t = client("resourcegroupstaggingapi").get_resources(TagFilters=[{"Key": "kermanich:object"}])["ResourceTagMappingList"]
assert [x["ResourceARN"] for x in t] == ["arn:aws:sqs:eu-north-1:123456789012:marked"]
print("boto3 understands the simulation")
