"""Makes things in moto with AWS's own client, or says what is there. Arguments: URL, command."""
import json, sys
import boto3

url, what = sys.argv[1], sys.argv[2:]
def client(name):
    return boto3.client(name, endpoint_url=url, region_name="eu-north-1", aws_access_key_id="test", aws_secret_access_key="test")
s3, rds, kms, iam = client("s3"), client("rds"), client("kms"), client("iam")
out = {}
if what[0] == "make":
    s3.create_bucket(Bucket="bbb", CreateBucketConfiguration={"LocationConstraint": "eu-north-1"})
    s3.put_bucket_versioning(Bucket="bbb", VersioningConfiguration={"Status": "Enabled"})
    for i in range(30):
        s3.put_object(Bucket="bbb", Key=f"a b/ü+{i % 10}", Body=b"x" * i)
    s3.delete_object(Bucket="bbb", Key="a b/ü+3")
    s3.create_multipart_upload(Bucket="bbb", Key="half")
    s3.put_bucket_tagging(Bucket="bbb", Tagging={"TagSet": [{"Key": "kermanich:installation", "Value": "i"}]})
    rds.create_db_instance(DBInstanceIdentifier="db", Engine="postgres", DBInstanceClass="db.t4g.micro", AllocatedStorage=20, MasterUsername="main", MasterUserPassword="password", BackupRetentionPeriod=1)
    out["key"] = kms.create_key(Description="d")["KeyMetadata"]["KeyId"]
    trust = {"Version": "2012-10-17", "Statement": [{"Effect": "Allow", "Principal": {"AWS": "*"}, "Action": "sts:AssumeRole"}]}
    iam.create_role(RoleName="reader", AssumeRolePolicyDocument=json.dumps(trust))
elif what[0] == "look":
    v = s3.list_object_versions(Bucket="bbb")
    out["versions"] = len(v.get("Versions", [])) + len(v.get("DeleteMarkers", []))
    out["uploads"] = len(s3.list_multipart_uploads(Bucket="bbb").get("Uploads", []))
    k = kms.describe_key(KeyId=what[1])["KeyMetadata"]
    out["key"], out["enabled"] = k["KeyState"], k["Enabled"]
    out["rotations"] = len(kms.list_key_rotations(KeyId=what[1]).get("Rotations", []))
    out["databases"] = [d["DBInstanceIdentifier"] for d in rds.describe_db_instances()["DBInstances"]]
    out["snapshots"] = {s["DBSnapshotIdentifier"]: {t["Key"]: t["Value"] for t in s.get("TagList", [])} for s in rds.describe_db_snapshots()["DBSnapshots"]}
print(json.dumps(out))
