# kermanich aws

The engine for AWS. Part of [kermanich](https://github.com/kermanich/design/blob/main/IDEA.md), a planned replacement for Kubernetes and Terraform Enterprise.

**Build 3 works against a simulated AWS and has never talked to a real one.** It refuses to write to a real account until a person has reviewed [`data-types.yaml`](data-types.yaml). [`CUT3.md`](CUT3.md) lists what only a real account can prove, cheapest first.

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

- [`spec3.md`](spec3.md): build 3
- [`CUT3.md`](CUT3.md): what is missing and what only a real account can prove

Licence: Apache-2.0.
