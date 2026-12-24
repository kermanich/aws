#!/bin/sh
# Downloads AWS's public descriptions of all its types. Needs no account. Give a region as the first
# argument; types differ a little between regions.
set -eu
cd "$(dirname "$0")"
region=${1:-us-east-1}
curl -q -fsS --retry 3 -o new.zip "https://schema.cloudformation.$region.amazonaws.com/CloudformationSchema.zip"
mv new.zip CloudformationSchema.zip
shasum -a 256 CloudformationSchema.zip
