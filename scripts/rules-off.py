#!/usr/bin/env python3
"""Switches off one protective rule after the other, in a copy, and checks that a test notices.

usage: rules-off.py <empty folder for the copy> [name of one rule]
"""
import pathlib, re, shutil, subprocess, sys

here = pathlib.Path(__file__).resolve().parents[1]
engine, core = "aws/crates/engine/src/", "core/crates/control/src/"
OBSERVE = [
    (engine + "client.rs", "if !c.manage {", "if false {"),
    (engine + "act.rs", "if !c.manage {", "if false {"),
    (engine + "decide.rs", "if !cloud.manage {", "if false {"),
    (core + "driver.rs", "is_some_and(|c| !c.manage)", "is_some_and(|_| false)"),
]
# Rule, test that has to fail, changes (file, old text, new text). Every occurrence is changed.
RULES = [
    ("observed accounts are not written to", "an_observed_account", OBSERVE),
    ("no writes before the review of the list", "a_real_account",
     [(engine + "client.rs", "let open = self.reviewed ||", "let open = true ||")]),
    ("things of another installation", "foreign_mark",
     [(engine + "decide.rs", "        if others {", "        if false && others {")]),
    ("at most four databases", "no_more_databases",
     [(engine + "act.rs", "all.len() + sent >= self.most", "false")]),
    ("corrections stop when somebody fights back", "fights_back",
     [(core + "cloud/drift.rs", "const FIGHT: usize = 5;", "const FIGHT: usize = 500;")]),
    ("drift is corrected only when ordered", "only_reported",
     [(core + "cloud/drift.rs", "a.manage && a.on_drift == OnDrift::Correct", "a.manage")]),
    ("objects never move to another account", "never_move",
     [(core + "cloud/mod.rs", "&& let Some(o) = lives()", "&& let Some(o) = lives().filter(|_| false)")]),
    ("emptying a bucket needs a person", "operations_do",
     [("aws/depth.yaml", 'empty: "every object in the bucket, with all versions"', "empty: nothing")]),
    ("vanished data is not replaced unasked", "vanished",
     [(core + "driver.rs", "if gone && call.effect == Effect::Create && self.unagreed(&mut r) {",
       "if false && gone && call.effect == Effect::Create && self.unagreed(&mut r) {")]),
    ("no credential means: cannot tell", "without_a_credential",
     [(core + "engines.rs", "Err(f) => Reading::CannotTell { why: f.text },", "Err(_) => Reading::NotFound,")]),
    ("strays are reported", "strays",
     [(core + "cloud/sweep.rs", "filter(|f| !known(&v, f))", "filter(|f| false && !known(&v, f))")]),
    ("the same token for the same create", "eight_points",
     [(engine + "act.rs", 'json!(format!("{}-{round}", p.token))',
       'json!(format!("{}-{round}-{}", p.token, (self.client.clock)()))'),
      (engine + "act.rs", "pub async fn find(&self, p: &Perform) -> Result<Vec<Found>, Fault> {",
       "pub async fn find(&self, p: &Perform) -> Result<Vec<Found>, Fault> {\n        if true { let _ = p; return Ok(vec![]); }")]),
    ("a replacement counts only when the new object exists", "another_network",
     [(engine + "decide.rs", "m.new = Some(now);", "m.applied = now;")]),
    ("a replica is only deleted without a snapshot if RDS agrees", "promoted",
     [(engine + "act.rs", "if copy && !really {", "if false && copy && !really {")]),
    ("a create that was accepted is never started again", "eight_points",
     [(core + "driver.rs", "_ => i.attempt == 1 || b.local", "_ => true || b.local")]),
    ("equal names of different kinds", "same_name",
     [(core + "plan.rs", "Some(o) if o.kind != d.kind => None,", "Some(o) if false && o.kind != d.kind => None,")]),
    ("what nobody has looked at counts as a loss", "nobody_has_looked_at",
     [(engine + "depth.rs", '_ => named(&format!("possibly data: nobody', '_ if true => Loss::Nothing,\n        _ => named(&format!("possibly data: nobody')]),
    ("nothing without a mark is taken over unasked", "never_taken_over",
     [(core + "driver.rs", "if ours.is_empty() && !unmarked.is_empty() {", "if ours.is_empty() && !unmarked.is_empty() {\n                ours = unmarked.clone();\n            }\n            if false {")]),
]


def main():
    copy = pathlib.Path(sys.argv[1]).resolve()
    only = sys.argv[2] if len(sys.argv) > 2 else ""
    if copy.exists() and any(copy.iterdir()):
        sys.exit(f"{copy} is not empty")
    skip = shutil.ignore_patterns("target", ".git")
    for r in ("sdk", "core", "aws"):
        shutil.copytree(here.parent / r, copy / r, ignore=skip)
    bad = 0

    def test(name):
        c = ["cargo", "test", "-q", "--no-fail-fast", "-p", "kermanich-aws-trial", "-p", "kermanich-engine-aws",
             "--test", "rules", "--test", "points", "--test", "conform", "--test", "copies", "--test", "losses", "--", name]
        r = subprocess.run(c, cwd=copy / "aws", capture_output=True, text=True)
        out = r.stdout + r.stderr
        if "could not compile" in out:
            sys.exit(out[-3000:])
        if not re.search(r"[1-9]\d* (passed|failed)", out):
            sys.exit(f"no test is called {name}")
        return not re.search(r"[1-9]\d* failed", out)

    for rule, name, changes in RULES:
        if only not in rule:
            continue
        old = {}
        for file, a, b in changes:
            p = copy / file
            text = p.read_text()
            old.setdefault(p, text)
            if a not in text:
                sys.exit(f"{file} has no `{a}` any more")
            p.write_text(text.replace(a, b))
        off = test(name)
        for p, text in old.items():
            p.write_text(text)
        print(f"{'ok  ' if not off else 'BAD '} without `{rule}` the test `{name}` {'still passes' if off else 'fails'}", flush=True)
        bad += off
    if not only:
        fine = all(test(n) for _, n, _ in RULES)
        print("with all rules every test passes" if fine else "BAD  a test fails with all rules on")
        bad += not fine
    sys.exit(bad > 0)


main()
