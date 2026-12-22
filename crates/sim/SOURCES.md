# Where the behaviour of the simulation comes from

The simulation must behave like AWS and not like our engine wants AWS to be. Each behaviour has one of these grounds:

- **model**: AWS's published API model, `aws/api-models-aws`, commit `fb6d69ae`, with service and shape.
- **guide**: AWS's user guide, read on 2026-12-20.
- **schema**: the public CloudFormation schema of the type, file of 2026-12-19.
- **guess**: nobody at AWS wrote it down, or we did not find it. Every guess is a line in [`CUT3.md`](../../CUT3.md).

## Cloud Control

| Behaviour | Ground |
|---|---|
| AWS JSON 1.0 over HTTP, names of actions, shapes and errors | model `cloudcontrol` |
| The same token gives the same request back. After 36 hours it counts as a new request | model, `CreateResourceInput$ClientToken` |
| The same token with other parameters: `ClientTokenConflictException` | model |
| Progress can be asked for during 7 days | guide, "Managing resource operation requests" |
| A second change of a busy object: `ConcurrentOperationException` | model |
| Changes are JSON patches (RFC 6902), applied in order; one bad operation refuses all | guide, "Updating a resource" |
| A property that can only be set at creation: `NotUpdatableException` | model |
| Lists also show what was not made through Cloud Control, with all or only some properties | guide, "Discovering resources" |
| Which types can be listed, which lists need a parent | schema, `handlers.list` |
| *Which* types show all properties in a list | **guess**: a third of them |
| Write-only properties are never shown | schema, `writeOnlyProperties` |
| A patch of something with write-only properties is accepted if it does not touch them | **guess** |
| Missing rights: a read fails with `GeneralServiceException` and "AccessDenied"; a write fails in its progress | **guess** for the exact code |
| All rights that the schema names for a handler are needed | **guess**, stricter than AWS |
| A create can make the object and then report a failure | **guess** for how often |
| `ThrottlingException` | model. The limits are a **guess**: 20 calls a second for each API and region |

## Consistency and time

| Behaviour | Ground |
|---|---|
| A reading shows an old state for up to 2 s, a list for up to 10 s | **guess**; that it happens is documented for EC2 and IAM. `points.rs` also runs with 40 s and 55 s |
| A new role cannot be used for up to 8 s | IAM's delay is documented, its length is a **guess** |
| A database needs 5–15 minutes | user guide: "several minutes"; the numbers are a **guess** |
| All other times | **guess** |

## The services

| Behaviour | Ground |
|---|---|
| VPC: host bits in the network are cut off. A VPC with content cannot be deleted. The default security group goes with it | model `ec2`, `CreateVpc`, `DeleteVpc` |
| Security group: without a rule for outgoing traffic AWS adds one that allows everything | EC2 user guide |
| S3: new buckets are encrypted and closed to the public | S3 user guide |
| S3: a bucket is deleted only without objects, versions and delete markers | model `s3`, `DeleteBucket` |
| SQS: a name is blocked for 60 s after the delete | model `sqs`, `QueueDeletedRecently` |
| KMS: deletion waits 7–30 days. After a cancel the key is `Disabled`. At most 25 rotations on demand | model `kms`, `ScheduleKeyDeletion`, `CancelKeyDeletion`, `RotateKeyOnDemand` |
| KMS: Cloud Control does not find a key that waits for its deletion | **guess**, from the general contract for resource handlers |
| RDS: `deleting` until the final snapshot exists. Automated backups go with the instance unless they are kept | model `rds`, `DeleteDBInstance` |
| RDS: restore makes a new instance | model `rds`, `RestoreDBInstanceFromDBSnapshot` |
| Route 53: a new zone has an SOA and NS records, and only a zone without others can be deleted | model `route-53`, `CreateHostedZone`, `DeleteHostedZone` |
| Route 53: identifier of a record without `SetIdentifier` | **guess** |
| STS: `GetCallerIdentity` needs no rights | model `sts` |
| All other types: usual values, fixed properties and identifiers as the schema says, and nothing else | schema |

## What checks the simulation itself

- boto3, AWS's own client for Python, talks to it (`tests/boto.rs`). It shows that the wire formats are right, not that the behaviour is.
- The engine also runs against moto 5.2.7 (Apache-2.0), which others wrote: STS, emptying S3 buckets with versions, tags, KMS and RDS operations. moto has no Cloud Control, so **creating and changing through Cloud Control is confirmed only by our own simulation.**

## Load balancers (network)

API reference `2015-12-01` and the user guide for Network Load Balancers, read on 2026-12-21.

| Behaviour | Ground |
|---|---|
| One subnet for each zone; subnets and groups have to exist | API, `CreateLoadBalancer` |
| Security groups cannot be added to a balancer that was made without one | guide, "Update the security groups" |
| All of them cannot be taken away either | **guess** |
| `internet-facing` in a VPC without an internet gateway is refused | **guess**: seen in many reports, not in the reference |
| Readings show every attribute, also those that nobody wrote. Usual values | API, `LoadBalancerAttribute`, `TargetGroupAttribute` |
| `preserve_client_ip.enabled` is off for `ip` targets over TCP | guide, "Client IP preservation" |
| Public addresses are no targets | guide, "Register targets"; only private ranges and 100.64.0.0/10 |
| A target that was taken out is still named while it drains, 300 s | API, `DescribeTargetHealth`. That Cloud Control passes it on is a **guess** |
| A target group belongs to one balancer, and cannot be deleted while a listener uses it | API, errors of `CreateListener` and `DeleteTargetGroup` |
| Deleting a balancer deletes its listeners. Deletion protection refuses it | API, `DeleteLoadBalancer` |
| Zone of the DNS name in Frankfurt, `Z3F0SRJ5LGBH90` | general reference, endpoints |
| 90 to 240 s until a balancer exists | **guess** |
| Health checks and connections | not simulated |

## Disks and machines (EC2)

API reference `2016-11-15` and the EBS user guide, read on 2026-12-21.

| Behaviour | Ground |
|---|---|
| Sizes, IOPS and throughput of each type | API, `CreateVolume`, `ModifyVolume` |
| Four changes of a disk in a rolling 24 hours, each after the last has ended. Never smaller | API, `ModifyVolume` |
| The code for a fifth change, `VolumeModificationRateExceeded`, and 10 minutes for one change | **guess** |
| Attach: the same zone, an instance that runs or is stopped, a free name, a disk that is not in use | API, `AttachVolume`, and the page of error codes |
| 26 free places on an instance | **guess**: the real number depends on the type |
| Detach of a disk that is still mounted hangs | API, `DetachVolume` (`busy`). That Cloud Control gives up after 10 minutes is a **guess** |
| `StopInstances`: `stopping`, then `stopped`. The answer has no `…Result` around it | API, `StopInstances`, `InstanceState` |
| A terminated instance lets go of its disks, and is told for less than an hour more | API, `DescribeInstances`. The first half also from the user guide |
| `DescribeInstances` lists the disk an instance starts from and those attached, under `blockDeviceMapping`, with `rootDeviceName` | API, `DescribeInstances`, `Instance`, `InstanceBlockDeviceMapping` |
| The name of the disk it starts from, `/dev/xvda` | **guess**: it depends on the image |
| The subnet decides the zone of an instance | API, `RunInstances` (`SubnetId`) |
| A new launch template has a first version, and an ID | API, `CreateLaunchTemplate`, `LaunchTemplate`. That the ID starts with `lt-` and the first version is 1 and the default is a **guess** |
| How Cloud Control words these errors | **guess**: code and text as EC2 gives them |
| Content of a disk, and who has it mounted | not simulated. The test says it |
