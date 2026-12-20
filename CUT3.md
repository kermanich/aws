# What build 3 does not prove

Status: 2026-12-20. **Nothing here has ever talked to AWS.** All results come from a simulation that we wrote ([where its behaviour comes from](crates/sim/SOURCES.md)), and for STS, S3, tags, KMS and RDS operations also from moto 5.2.7, which others wrote. Creating, changing and deleting through Cloud Control was seen only by our own simulation.

So no type is "verified" in the sense of `spec3.md`, section 6. The ten types carry the maturity `simulated`.

## Before the first call: 30–60 minutes of a person

- [ ] Account by `aws-cost.md`: used for nothing else, spend limit $50 (plan A, eu-north-1) or policies that deny (plan B, eu-central-1). Alerts at $3 a day and $25 a month.
- [ ] Review `data-types.yaml`: 228 unsure types in 9 groups first, then skim 122 yes and 1,607 no. Until every group has a valid review the engine refuses to write to a real account, and the emptying program to delete. Only a person may do this.
- [ ] Roles `kermanich-reader` and `kermanich-writer`, and a user `broker` that may do nothing but take these two. `kermanich doctor aws` prints the rights that are missing as a policy.
- [ ] A second key for the "hand" of the test, which plays the person at the console. It needs wider rights, also on the writer's role for point 7.
- [ ] Run the emptying program by a timer on another machine than the one under test: `kermanich-aws-empty --account … --region … --older-than-hours 6 --key … --delete`.

## Checklist, cheapest first

### 1. Free: reading only (first hour)

- [ ] `kermanich doctor aws`: do real answers about missing rights look as the simulation guesses (`GeneralServiceException` with "AccessDenied")?
- [ ] Import of the empty account. How many of the 1,957 types can be listed, how many answer "access denied", and how long it takes. Rarely used services may refuse under plan A; that is only reported.
- [ ] Which limits Cloud Control has. Not published. The budget starts at 5 calls a second and slows down by itself.
- [ ] Which lists give all properties, and which only the identifier.
- [ ] Time of a drift round over the real number of objects.
- [ ] The default VPC and its parts are recognised as made by AWS.

### 2. Free or cents: VPC, subnet, security group, role, queue, log group (hours 2–3)

- [ ] The same token twice: one object. With other parameters: the error that the model names.
- [ ] Owner marks arrive with the create, for each type.
- [ ] How long readings and lists lag. We wait 60 s, and 15 minutes for how long a queue keeps messages.
- [ ] How long a new role cannot be used. We allow 2 minutes.
- [ ] Every settable field changed once, and the plan line compared. This is what makes a type "verified".
- [ ] A patch of an object with write-only properties is accepted.
- [ ] A replacement of a security group that others use.
- [ ] 200 creates with kills (no keys, no zones): `kermanich-aws-trial` does it. Zero orphans by a full listing.
- [ ] Adopting objects that Terraform made. Here a "hand" makes them directly; Terraform was not used.

### 3. Cents: S3, KMS, Route 53 (hour 4)

- [ ] S3: emptying a bucket with versions, delete markers and broken uploads. moto agrees; AWS has not been asked.
- [ ] KMS: what Cloud Control says about a key that waits for its deletion. We guess "not found" and then ask KMS. A key costs nothing while it waits 7 days, and the account is not empty before that.
- [ ] Route 53: the identifier of a record without `SetIdentifier`. **Delete the zone within 12 hours**, otherwise it costs $0.50.

### 4. About $0.20 a run, 1–2 hours: RDS (hour 5 and later)

- [ ] Create, change, resize, reboot. Real times; the simulation takes 5–15 minutes.
- [ ] Failover needs Multi-AZ, twice the price.
- [ ] Deletion protection off and delete: two signatures, final snapshot, then gone.
- [ ] Restore into a new instance and read the row, over TLS. See "Reading the row" below.
- [ ] A read replica and a member of a cluster: deleted without a snapshot, as RDS demands. Costs a second database.
- [ ] A database in the state `failed`: RDS deletes it only without a snapshot. **We refuse this today**, a person has to delete it.
- [ ] Final snapshots and retained backups are gone after emptying.
- [ ] The whole of `kermanich-aws-trial --real <account> --accounts <file> --hand <file> --region <region>`, then look at the bill the next day.

### 5. Costs time: a week

- [ ] Drift checks for 24 real hours next to other programs that use the same limits.
- [ ] The limit on databases: 4 open ones for each account, our own cap (AWS's is 40).

**Avoid in all runs:** NAT gateways, AWS Config, public addresses. The test uses none of them.

## Reading the row without a public database

A small Lambda function in the private subnets writes and reads the row. It has its own minimal Postgres client in Python (`crates/trial/src/pg.py`), so it needs no packages, no NAT gateway and no public address, and costs practically nothing. RDS makes the password and keeps it in Secrets Manager (cents for the hours of a run). The test reads it there with the hand's key and passes it in the call of the function. **In the simulation the code of the function does not run**; the simulation plays its part. The client itself was tried against a real PostgreSQL 16.2, without TLS: an error when no server is there, a row written and read, a wrong password refused. That run was made outside this agent's session; the log is `.night/notes/try-postgres.log`. The coordinator also checked it over TLS 1.3 against Debian's PostgreSQL 17 in a VM. Reading the row *after a restore* was not part of either run.

**The client does not verify the server's certificate, on purpose for now.** It encrypts if the server offers it, and accepts any certificate. What is at stake: a made-up row, and a password that RDS made for a database that lives for hours. The way leads only through our own private subnets, and the password itself is never sent (SCRAM). Do not copy this client into the product. To fix it, the test has to put AWS's published CA bundle for RDS into the function, because the function has no way to the internet.

## Not built, or different from the spec

| What | State |
|---|---|
| AWS SDK for Rust | not used. Own small client for HTTP and signatures, checked against AWS's signature examples and by boto3 against our server |
| Keys from OpenBao through the courier | **missing**. The broker reads its key from a file or uses a web identity token |
| Known quotas in plans | cut |
| Drift: events, who changed it, policy `pullRequest` | cut. Drift is found by looking |
| Cost of strays, grouping an import by VPC or tag | cut. Import writes files by service |
| Verified types | none. All ten are `simulated` |
| Aurora, several accounts in one plan, GovCloud, China | not in scope |
| Schemas in Git | AWS publishes them without a licence note. `schemas/fetch.sh` downloads them. **The owner decides** |

## What was measured against the simulation

| What | Result |
|---|---|
| All eight points of the final test, ordinary account | on the final code, with signed approvals: 10 seeds without a failure. Before the approvals were real, 28 seeds in a row, and 24 others, one of which failed because of a flaw in the simulation |
| The same with everything three times slower, readings up to 40 s old, lists up to 55 s, 1% of requests and 1% of answers lost | the same 10 and 28 seeds |
| Plan lines that were promised as exact | 39 of 39 came true. 8 more lines were not exact or cannot be checked |
| 200 creates with 82–248 kills | 0 duplicates, 0 missing, 0 orphans by a full listing |
| 100,000 observed objects, 24 hours of drift checks within 5 calls a second | 359 changes by hand, all found, the slowest after 22.7 h. Every object read within 25 h. 1.7 calls a second |
| Memory of core, account, log and store in one process | 0.46 GiB for 5,000 objects, 1.2 for 20,000, 2.5 for 50,000. 100,000 took 4.8 GB, which is too much for this Mac, so the test now stops at 2 GiB of its own data and takes 20,000 unless told otherwise. How much of it is the core's was not measured |
| The first look at 100,000 objects | 7 hours to adopt, 14 until all are ready. The budget sets that, not our speed |
| Type package | 1,957 types, 2.7 MiB, open in 6.3 ms, 1,854 usable |

The real share of true plan lines will be lower. Our simulation and our engine share our misunderstandings.

## What the tests can see

`scripts/rules-off.py <empty folder>` switches off 18 protective rules, one at a time, in a copy. A test failed each time: observed accounts are not written to; no writes before the review; things of another installation; at most four databases; corrections stop when somebody fights back; correction only when ordered; objects never move to another account; emptying a bucket needs a person; vanished data is not replaced unasked; no credential means "cannot tell"; strays are reported; the same token for the same create; a replacement counts only when the new object exists; a replica goes without a snapshot only if RDS agrees that it is one; a create that was accepted is never started again; equal names of different kinds; a change that nobody has looked at counts as a loss; nothing without our mark is taken over unasked.

Found late, and worth remembering:

- A replacement whose create was answered with "slower" was forgotten, and the object looked settled in its old form. Only a run with a slow and lossy account showed it. The conformance kit now turns away every call once and compares the result with the plan.
- Comparing with the Terraform provider showed two things that the schemas do not say: fields of a key that can never change, and replicas that RDS deletes only without a last snapshot. There will be more of this in the other 1,844 types.
- The proof with rules switched off needs the run with all rules on. Once, after a merge, the final test failed for another reason, and two of the proofs were worth nothing until that was repaired.
- A change in place was harmless unless it was on a short list of known losses. That let an unknown property of 350 types pass. Now the list names what is harmless. **Please read it with the list of types: `HARMLESS` in `crates/engine/src/depth.rs`.**
- Adopting a role was refused when a bucket of the same name was managed, because the outside identity holds no kind.
