#!/usr/bin/env bash
# The pre-deployment gate (#15): an image is deployed only if the signature bound to the
# exact digest being deployed verifies under the published public key. Fails closed on
# anything else. Lambda does not verify signatures itself; this runs before it deploys.
# Rocky's pull-time enforcement is the policy.json sigstoreSigned policy (see
# docs/cases-image-signing.md) — this script is the deployment-side twin.
set -euo pipefail

image="${1:?usage: verify-deploy-image.sh <image@digest> <public-key-file>}"
pub="${2:?usage: verify-deploy-image.sh <image@digest> <public-key-file>}"

case "$image" in
  *@sha256:*) ;;
  *) echo "FAIL: $image carries no digest — the gate verifies a digest, not a tag" >&2; exit 1 ;;
esac
[ -r "$pub" ] || { echo "FAIL: cannot read the public key $pub" >&2; exit 1; }
command -v cosign >/dev/null 2>&1 || { echo "FAIL: cosign is not installed" >&2; exit 1; }

if ! cosign verify --key "$pub" "$image" >/dev/null 2>&1; then
  echo "FAIL: $image does not carry a signature that verifies under $pub" >&2
  exit 1
fi
echo "PASS: $image verifies under $pub — safe to deploy"
