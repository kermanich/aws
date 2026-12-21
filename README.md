# kermanich aws

The engine for AWS: it imports, plans, changes and watches cloud resources, mostly through AWS Cloud Control, which covers 1,861 of 1,957 types in the same way.

Part of [kermanich](https://github.com/kermanich), one control plane for a cluster and the cloud around it. **Early work: not ready for production.**

**It has only managed a simulated AWS so far.** On a real account it writes only to types whose entry in [`data-types.yaml`](data-types.yaml) was reviewed: that list says which types hold data, so that deleting them needs a signature. The groups marked as reviewed were read by an AI at the owner's request. Check them yourself before you rely on them. [`CUT3.md`](CUT3.md) lists what only a real account can prove.

| Program | What it does |
|---|---|
| `kermanich-engine-aws` | reads, plans and changes objects, mostly through Cloud Control |
| `kermanich-broker-aws` | holds the key and lends short-lived credentials, one role for reading and one for writing |
| `kermanich-aws-types` | makes the type package from AWS's published schemas, and records a review of the data list |
| `kermanich-aws-sim` | a simulated AWS account as an HTTP server ([where its behaviour comes from](crates/sim/SOURCES.md)) |
| `kermanich-aws-trial` | the final test of build 3. `--real` points it at an account |
| `kermanich-aws-empty` | removes what a test run has left, by its mark. Says only what it would do unless `--delete` is given |

## Trying it without an account

```
schemas/fetch.sh                        # AWS's schemas, 1,957 types
cargo test --workspace                  # needs ../sdk and ../core next to this folder
cargo run --release -p kermanich-aws-trial
scripts/smoke.sh /tmp/k                 # the real programs, each as its own process
scripts/rules-off.py /tmp/off           # switches off each protective rule and expects a failed test
```


## Specs

[`spec3.md`](spec3.md) · [`CUT3.md`](CUT3.md)

## Licence

Apache-2.0, see [`LICENSE`](LICENSE).
