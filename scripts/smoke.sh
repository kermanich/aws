#!/bin/sh
# The real programs, each as a process of its own, against the simulated AWS over HTTP.
# usage: smoke.sh <new folder with a short path>
set -eu
here=$(cd "$(dirname "$0")/.." && pwd); d=$1; region=eu-central-1; account=123456789012
core=$here/../core/target/debug; bin=$here/target/debug
test ! -e "$d"; mkdir -p "$d/etc" "$d/run" "$d/data" "$d/lib"
# The core begins a new store only where `kermanich setup` allows it.
touch "$d/data/new-store"
pids=""
stop() { for p in $pids; do kill "$p" 2>/dev/null || true; done; }
trap stop EXIT
start() { name=$1; shift; "$@" >"$d/$name.log" 2>&1 & pids="$pids $!"; last=$!; }
wait_for() { i=0; while ! eval "$1"; do i=$((i+1)); test $i -lt "${2:-60}" || { echo "FAILED: $1"; tail -5 "$d"/*.log; exit 1; }; sleep 1; done; }
export KERMANICH_RUN=$d/run KERMANICH_ETC=$d/etc KERMANICH_DATA=$d/data KERMANICH_PROGRAMS=$d/lib
export KERMANICH_CALLERS=$(id -u) NO_COLOR=1
k=$core/kermanich

start sim "$bin/kermanich-aws-sim" --listen 127.0.0.1:0 --roles --seed 7 --speed 20
wait_for 'grep -q http "$d/sim.log"'
export KERMANICH_AWS_SIMULATION=$(sed -n 's/^\(http[^ ]*\).*/\1/p' "$d/sim.log")
echo "installation: smoke" > "$d/etc/installation.yaml"
hash=$("$bin/kermanich-aws-types" build --schemas "$here/schemas/CloudformationSchema.zip" --data "$here/data-types.yaml" --to "$d/lib/aws.types" | grep -o 'sha256:[0-9a-f]*\|[0-9a-f]\{64\}' | head -1)
printf 'packages:\n  - file: aws.types\n    hash: "%s"\n' "$hash" > "$d/lib/types.yaml"
echo "AKIABROKER broker" > "$d/etc/key"; echo "AKIAHAND hand" > "$d/etc/hand"
printf 'aws:\n  "%s": {reader: kermanich-reader, writer: kermanich-writer, key: %s}\n' $account "$d/etc/key" > "$d/etc/accounts.yaml"
start core "$core/kermanich-core"; corepid=$last
wait_for '"$k" status >/dev/null 2>&1'
start broker "$bin/kermanich-broker-aws"
start engine "$bin/kermanich-engine-aws"
wait_for 'test -S "$d/run/broker.sock"'
wait_for 'test -S "$d/run/engines/aws.sock"'

echo "== a target by hand"
mkdir -p "$d/repo/targets/shop"
"$k" id > "$d/id"
cat > "$d/repo/targets/shop/target.yaml" <<X
target: $(cat "$d/id")
installation: smoke
namespace: /shop
aws:
  account: "$account"
  region: $region
  manage: true
X
cat > "$d/repo/targets/shop/all.yaml" <<X
kind: AWS::SQS::Queue
name: orders
spec:
  VisibilityTimeout: 60
---
kind: AWS::S3::Bucket
name: files
spec: {}
X
"$k" plan "$d/repo/targets/shop" || test $? = 2
"$k" apply "$d/repo/targets/shop"
ready() { "$k" get 2>/dev/null | grep "$1" | grep ready | grep -qv 'not ready'; }
wait_for 'ready orders' 120
wait_for 'ready files' 120
"$k" get
echo "== the core is killed and starts again"
kill -9 "$corepid"; start core2 "$core/kermanich-core"
wait_for 'ready orders' 60
echo "== import of the same account as a second target"
"$k" import aws --account $account --region $region --to "$d/repo/targets/old" --kind AWS::IAM::Role --kind AWS::SQS::Queue
"$k" plan "$d/repo/targets/old" > "$d/plan" || test $? = 2
cat "$d/plan"
if grep '^[ ]*[-~±>]' "$d/plan"; then echo "FAILED: an import that changes something"; exit 1; fi
"$k" apply "$d/repo/targets/old"
wait_for 'ready kermanich-reader' 60
echo "== doctor and status"
"$k" doctor aws
"$k" status aws
echo "== removed from the files"
sed -i.old '/---/,$d' "$d/repo/targets/shop/all.yaml"; rm "$d/repo/targets/shop/all.yaml.old"
"$k" apply "$d/repo/targets/shop" || test $? = 3
"$k" status || true
echo "== the emptying program does not touch what has no mark of a test run"
"$bin/kermanich-aws-empty" --account $account --region $region --run trial-1 --key "$d/etc/hand" --types "$d/lib/types.yaml" --simulation "$KERMANICH_AWS_SIMULATION"
echo "SMOKE OK"
