# aws, build 3: the first cloud

Status: built in the night of 2026-12-20 against a simulation. **No type is verified**, because that needs a real account: see `CUT3.md`. Deviations are in section 11.

One engine for AWS. Broad coverage comes from Cloud Control, which handles 1,861 of 1,957 types in the same way. Depth comes type by type.

## 1. Scope

**In:** reading, listing and planning all usable types; writing all types through Cloud Control; ten verified types; adoption.
**Out:** base resources on AWS, converted provider code, several accounts in one plan, GovCloud and China.

**Needed from the owner:** an AWS account used for nothing else, with a budget alarm, and the reviewed list of types that hold data.

## 2. Two ways to call AWS

| | Cloud Control | The service's own API |
|---|---|---|
| Used for | everything by default | reading where Cloud Control cannot, and steps it does not offer |
| Safe repeat | request token, kept for 36 hours | by type: token, name, or mark |
| After the token has expired | `Find` by name or owner mark | same |
| Update that needs a replacement | AWS refuses. We report `NeedsReplacement` | we check before calling |

- One request per object at a time. Progress is asked for with growing pauses, starting at 1 s.
- `ConcurrentOperationException` means wait. `AlreadyExists` after an unclear answer means `Find`, and then compare the owner mark: ours, or somebody else's.
- The AWS SDK for Rust, with only the services needed. Its own retries are switched off, because repeating is the core's decision.

## 3. Owner mark

Tags `kermanich:installation`, `kermanich:object` and `kermanich:target`, set in the same call that creates the object. For types that cannot be tagged, the mapping exists only in our store, and the plan says so. An object with the mark of another installation is never touched.

## 4. Names

Every name is fresh: `<name>-<last 8 characters of the ID>`, shortened to the type's limit. Names that a user fixes are allowed. Replacing such an object then means: delete, confirm it is gone, wait for the longest call time, create. The plan shows the gap.

## 5. Planning

- Rules from the type package, marked "cloud model, unverified", unless the type is verified.
- Policies and other JSON documents are compared by meaning: order of keys, single value or list, account ID or full name.
- IAM's delay is expected: "cannot assume role" within 2 minutes after creating a role is a repeat, not a failure.
- Quotas that are known are checked, and the plan names the missing amount.

## 6. Verified types

`EC2::VPC`, `EC2::Subnet`, `EC2::SecurityGroup`, `IAM::Role`, `KMS::Key`, `S3::Bucket`, `SQS::Queue`, `Route53::RecordSet`, `RDS::DBSubnetGroup`, `RDS::DBInstance`.

A type is verified when all of this holds:
1. Every settable field was changed once against real AWS, and the plan line was true.
2. Create, change and delete survived a kill before and after every call.
3. Adopting an object made by hand plans nothing.
4. Its rules were compared with the Terraform provider's source, and each difference has an explanation.
5. All ways to lose data are declared.
6. Its day 2 operations exist.

| Type | Operations in this build | Losing data |
|---|---|---|
| `RDS::DBInstance` | snapshot, restore to a **new** instance, reboot, failover, resize | delete, shorter backup window, switching off deletion protection, restore over nothing is not offered |
| `S3::Bucket` | empty (signed), versions on | delete of a bucket with content is refused by AWS and by us, shorter lifecycle, versions off |
| `KMS::Key` | rotate, schedule deletion, cancel it | schedule deletion |

**RDS rules learned from the Terraform provider** (`tf-aws` `2e4ba701`, `internal/service/rds/instance.go`): it can switch off deletion protection by itself (lines 2512–2545), and an imported instance skips the final snapshot (line 2572). Ours never does the first without a signature that names it, and always takes a final snapshot unless the signature says otherwise.

## 7. When things fail

| Failure | Result |
|---|---|
| Engine killed after AWS accepted a create | same token again, or `Find` by mark. One object, not two |
| Cloud Control reports failure after creating something | `Read`, adopt what exists, continue |
| An error code we do not know | `Unclear`, never `NotFound` and never `Refused` |
| A change takes hours (RDS storage) | the object waits with progress. Other objects go on |

## 8. Final test of build 3

In the test account, about 60 objects made by Terraform and by hand:

1. Import. Sync the files back. **Zero planned changes.**
2. Change one tag and one security rule by hand in the console. Both show up as drift with the right path.
3. Create a network, a database, a bucket, a queue and a role from Git. **At least 95% of exact plan lines come true** *(target; the real number is what we want to learn)*.
4. 200 creates of cheap types with kills at random moments: no orphan, no duplicate, checked against a full listing of the account.
5. Remove the database from Git: it waits. Sign. A final snapshot exists, then the instance is gone.
6. Restore that snapshot into a new instance and read the test row.
7. Take away the writer's rights in the middle. Nothing is lost, the reason is shown, and it continues once the rights are back.
8. Empty the account and show that nothing costs money any more.

The account is emptied by a separate program that only deletes objects with the mark of this test run.

## 9. Prior art

Read before coding and recorded here with file and commit: `tf-aws` `2e4ba701` for the ten types; `tf-awscc` for how it treats write-only fields and refused updates; `kcc` `c49d1c67`, `pkg/lease/leaser/leaser.go`, for why a lease does not protect a cloud object. All reading only. Nothing is ported in this build, so the repository stays Apache-2.0.

## 10. Order of work and cut list

One agent for 8 hours, a second one from hour 4 for verified types. Real AWS from hour 3 on; RDS objects take 5–15 minutes each, so they run in parallel with other work.

**Cut first:** `Route53`, `KMS` and `SQS` as verified types (they stay generic), known quotas.
**Never cut:** final tests 1, 4 and 5.

Size: 6,000–8,000 lines including tests *(estimate)*. Cost at AWS: a few dollars a day while tests run, if everything is deleted afterwards *(estimate)*.

## 11. As built

| Spec | Built |
|---|---|
| The AWS SDK for Rust | an own small client, so that tokens, repeats and errors are ours alone |
| 10 verified types | 10 types in depth with maturity `simulated` |
| `NeedsReplacement` when AWS refuses | built. For the ten types the plan knows before |
| Known quotas | cut |
| Test objects by Terraform and by hand | by a "hand" that calls the services directly. Terraform was not used |
| Test row | written and read by a Lambda function inside the private network, so the database stays private |
| — | added: at most 4 open databases in an account (`KERMANICH_AWS_MOST`) |
| Signing in steps 5 and 8 | real signed approvals since the merge with build 2, with a software key that belongs to the test |
| — | added: a change in place of a type that holds data asks a person, unless somebody has looked at that property (`HARMLESS` in `engine/src/depth.rs`). Names such as `Lifecycle`, `Retention` or `Backup` ask in every type |
| — | added: after a lost create, something with the right name and without our mark becomes ours only if a person says so. It concerns types without tags, such as DNS records, once AWS has forgotten our token after 36 hours |
| — | added: a replacement counts as applied only when the new object exists |

**Prior art read** (reading only, nothing ported):

| Read | What came of it |
|---|---|
| `tf-aws` `2e4ba701`: `ForceNew` of the ten types in `ec2/vpc_.go`, `ec2/vpc_subnet.go`, `ec2/vpc_security_group.go`, `iam/role.go`, `kms/key.go`, `s3/bucket.go`, `sqs/queue.go`, `route53/record.go`, `rds/subnet_group.go`, `rds/instance.go`, compared with the schemas | `KMS::Key` marks nothing as fixed, although `KeySpec`, `KeyUsage`, `MultiRegion` and `Origin` can never change. The provider makes a new key; we refuse, as CloudFormation does, so that nobody loses a key by editing a field |
| | a database's `AvailabilityZone` and `Engine`, and restoring from a snapshot: the provider replaces, we try in place because the schema says "depends". The plan line is marked as estimated |
| `tf-aws`, `rds/instance.go`, lines 2488–2580, the delete | it switches off deletion protection by itself, and after an import it skips the final snapshot. We do neither |
| `tf-awscc` `4578184e`, `internal/provider/all_schemas.hcl` | 64 types have no resource there, nearly all because of limits of its code generator (recursion, two names that become one). None of that applies to types as data. About 17 types were withdrawn by AWS and still have a schema: they answer "type not found", which an import only reports |
| `kcc` `c49d1c67`, `pkg/lease/leaser/leaser.go` | "No protections are made for race conditions: the last writer will win." So our mark says whose an object is, and is no lock |
| `aws/api-models-aws` `fb6d69ae` | wire formats, errors, and the sentences named in `crates/sim/SOURCES.md` |

From RDS's own text came one more rule: a read replica or a member of a cluster can only be deleted *without* a last snapshot. The plan says so, and the engine first asks RDS whether it still is one.
