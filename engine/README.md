# engine — hardened fork of oci-arm-catcher

Source of the `oci-arm-catcher` binary this repository deploys.

- Imported from [deeplabua/oci-arm-catcher](https://github.com/deeplabua/oci-arm-catcher) **v0.1.11**
  (commit `4719ecf`, MIT, © its author — see `LICENSE`), files only, no git history.
- `crates/signer` is [oci-request-signer](https://crates.io/crates/oci-request-signer) 0.2.0 (MIT),
  vendored so its HTTP client could be hardened.
- Every change and why: [`../SECURITY_AUDIT.md`](../SECURITY_AUDIT.md).

```bash
cargo test --workspace          # 70 tests, incl. security tests
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --locked
../tests/e2e.sh                 # 49 end-to-end + attack scenarios against a signature-checking mock
```

Usage, for any region (the Tokyo deployment uses `../config/catcher.env.example`):

```bash
oci-arm-catcher discover --oci-config ~/.oci/config            # read-only, prints settings lines
oci-arm-catcher check --env-file catcher.env --oci-config ~/.oci/config   # read-only preflight
oci-arm-catcher run   --env-file catcher.env --oci-config ~/.oci/config \
                      --state-dir state/ --notify-file notify.env
```

Exit codes: `0` launched / already exists / DONE present, `1` permanent error (STOPPED written),
`2` bad settings or unsafe files.
