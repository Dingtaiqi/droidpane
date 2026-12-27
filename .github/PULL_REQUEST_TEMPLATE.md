## Summary

<!-- Describe what this PR changes and why. -->

## Checklist

- [ ] `./droidlink-android/build.sh` passes (if Java/DEX changed)
- [ ] `cargo fmt --all -- --check` passes
- [ ] `cargo clippy --offline --locked --workspace --all-targets -- -D warnings` passes
- [ ] `cargo clippy --offline --locked --workspace --all-targets --target x86_64-pc-windows-gnu -- -D warnings` passes
- [ ] `cargo test --offline --locked --workspace` passes
- [ ] `bash conformance/run.sh` passes (if protocol/agent changed)
- [ ] Docs updated (`README.md` / `README.zh-CN.md` / `ARCHITECTURE.md` / `GPU.md`) if user-facing behavior changed

## Hardware / OS verification

<!-- List what you actually tested (and note anything left untested). -->
