# ledgerr-crypto-audit

Labels every charge in a [FOCUS](https://focus.finops.org) billing feed as compliant or
non-compliant with a post-quantum cryptography policy, and signs the result.

| Verdict | Meaning |
|---|---|
| `compliant` | every declared algorithm is approved and its evidence is current |
| `non_compliant` | at least one algorithm is not approved; this wins over everything else |
| `not_applicable` | the register says why no cryptography is bought (tax, for example) |
| `unassessed` | no register entry, unknown algorithm, or stale evidence; never counts as compliant |

RSA, DH and DSA fall to the same quantum attack as elliptic curves, so all are treated alike.
That is fixed in code: a policy that approves one of them does not load.

`compliant` means compliant with the policy file you pass. The default asks for the ASD ISM
post-quantum target set today, while the ISM itself still allows RSA and elliptic curves until the
end of 2030. A verdict is only as good as the register: the tool checks that evidence is named and
recent, not that it is true.

## Use

```bash
just crypto-audit feed.jsonl register.toml out/2026-12
just crypto-self-audit        # ledgrrr's own cryptography

ledgrrr-crypto-audit keygen --out audit.key          # ML-DSA-87; writes audit.key.pub too
ledgrrr-crypto-audit audit --feed feed.jsonl --register register.toml --as-of 2026-12-27 \
    --out-dir out/2026-12 --sign-key audit.key --previous out/2026-11/attestation.json \
    --require-compliant                              # exit 2 when not compliant, 1 on error
ledgrrr-crypto-audit verify --out-dir out/2026-12 --feed feed.jsonl --register register.toml \
    --public-key audit.key.pub --previous out/2026-11/attestation.json
ledgrrr-crypto-audit tags --register register.toml --as-of 2026-12-27
ledgrrr-crypto-audit scan-lock Cargo.lock
```

The out-dir gets `report.json`, `report.md`, `evidence.json` (an arc-kit-au graph) and, when signed,
`attestation.json` and `attestation.sig`. The signature covers the feed, register,
policy and all three output files. A chain uses one key; a new key starts a new chain.

Agents get the same audit, unsigned, from the `ledgerr_focus` tool's `audit_crypto` action. It reads
only files below `LEDGRRR_AUDIT_DIR` (default `~/.local/share/ledgrrr/audit`).

## Register

```toml
schema = 1

[[asset]]                     # matches when all patterns do; of several matching assets the strictest verdict counts
id = "artifact-signing"
product = "platform"
match = { ServiceName = "(?i)^(trusted|artifact) signing$" }  # FOCUS column or `"tag:name"` = regex
[[asset.use]]
purpose = "code-signing"
algorithm = "RSA-4096"
evidence = "https://example.com/what-was-checked"
checked = "2026-12-27"

[[asset]]
id = "tax"
product = "none"
match = { ChargeCategory = "^Tax$" }
not_applicable = "tax buys no cryptography"
```

See [`policy/default.toml`](policy/default.toml) for the policy format and
[`self/register.toml`](self/register.toml) for a full register.
