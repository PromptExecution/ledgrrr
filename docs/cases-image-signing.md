# Signing the case-gate image — the cosign track

The owner accepted the dual-track (#15 decision record, 2026-12-30): **cosign-keyed
sigstore for OCI images** — Rocky's pull-time enforcement and the Lambda pre-deployment
gate — with **Azure PublicTrust kept as the strategic verified-identity signing track
for binaries** (a separate track; its OCI/Notation path is not enforceable by Podman
policy, which is why images go through cosign).

## What signs what

`.github/workflows/cases-image.yml`'s `sign` job signs the published multi-arch image
after `together` builds the manifest list:

- **cosign v2.6.6, checksum-pinned** (`cosign_checksums.txt`:
  `5fa3aa8eb78b8bdb29f129ee080a7581b411fa2240e270174f8b0ce18ef78905` for
  `cosign-linux-amd64`). v2 is the line whose **default** signature format is the legacy
  `sha256-<digest>.sig` registry attachment — the only format Podman's containers/image
  reads. cosign v3 defaults to Sigstore bundles via the OCI referrers API, which
  containers/image cannot see: a v3-signed image would verify with `cosign verify` yet
  fail Rocky's `podman pull` under a sigstore policy. If the pin ever moves to v3, the
  legacy format must be requested explicitly and re-tested against Podman first.
- **`--recursive`**: signs the manifest list *and* every arch, because Podman references
  per-arch digests and needs a signature for each (containers/image#1598; podman#21209).
- **Key from CI secrets** (`COSIGN_KEY`, optional `COSIGN_PASSWORD`). Custody — operator-
  held vs KMS — is the open #15 decision; the step's shape survives either. The key never
  appears in logs; the job verifies its own signature at the end.
- Signatures land in ghcr.io as `.sig` tags beside the image (private package: only
  holders of the package read token see them).

## Rocky side — prepared, NOT applied

Rocky is production; the owner coordinates changes there (including the org-policy
podman >= 5 upgrade — Rocky runs 4.9.3 today). When applied, record the podman version
and these files on Rocky's machine page, per the machine-page discipline:

`/etc/containers/registries.d/promptexecution-ghcr.yaml`

```yaml
docker:
    ghcr.io:
      use-sigstore-attachments: true
```

`/etc/containers/policy.json` — add under `transports.docker`:

```json
"ghcr.io/promptexecution/ledgrrr-cases": [
  {
    "type": "sigstoreSigned",
    "keyPath": "/etc/pki/containers/ledgrrr-cases-cosign.pub",
    "signedIdentity": { "type": "matchRepository" }
  }
]
```

The public key (`cosign.pub`) is distributed by the operator to
`/etc/pki/containers/ledgrrr-cases-cosign.pub`. With both in place, `podman pull` of an
unsigned or differently-signed image is rejected at pull time — the digest pin stays as
the second, independent control.

## The Lambda pre-deployment gate

`scripts/verify-deploy-image.sh <image@digest> <public-key>` is the gate #15 describes:
it verifies the signature bound to the exact digest about to be deployed and fails
closed otherwise (Lambda itself does not verify signatures; the gate before deployment
does). #17 wires it into the deployment path when that stage is authorised.

## Evidence note

cosign has never been run on this fleet before (the angos/ORAS spike recorded
"did not verify the cosign bundle (no cosign installed)"). This track is its first use
here, authorised by the owner's dual-track decision; the CI job's checksum pin and
self-verify step are the first-line evidence that the tooling works end to end.
