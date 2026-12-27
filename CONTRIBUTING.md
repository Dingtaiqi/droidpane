# Contributing to DroidPane

Thanks for considering a contribution to DroidPane!

## Prerequisites

- **Rust** stable toolchain (edition 2024) with `rustfmt` and `clippy`
- **JDK 21** (`javac`, `jar`, `java`)
- **Android SDK** with `platforms;android-36` and `build-tools;36.0.0` (set `ANDROID_SDK_ROOT`)
- **Python 3** (for mock ADB / IPC integration tests)
- **MinGW-w64** (`x86_64-w64-mingw32-gcc`) when cross-compiling Windows targets from Linux

## Building & Testing

`.cargo/config.toml` enables offline builds (`net.offline = true`) and limits build parallelism (`build.jobs = 2`).

If you are building on a fresh machine with internet access, populate the Cargo cache once:

```bash
cargo fetch --locked --config net.offline=false
cargo fetch --locked --target x86_64-pc-windows-gnu --config net.offline=false
```

Always build the Android DEX agent before running Cargo builds (the JAR is embedded via `include_bytes!`):

```bash
export ANDROID_SDK_ROOT=/path/to/android-sdk
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc

./droidlink-android/build.sh
cargo fmt --all -- --check
cargo test --offline --locked --workspace
cargo clippy --offline --locked --workspace --all-targets -- -D warnings
cargo clippy --offline --locked --workspace --all-targets --target x86_64-pc-windows-gnu -- -D warnings
cargo build --release --offline --locked --workspace
cargo build --release --offline --locked --target x86_64-pc-windows-gnu
bash conformance/run.sh
target/release/droidlink self-test 1024
```

## Guidelines

- Keep the Android agent strictly **zero-root (UID 2000)** and **zero-APK**. Never add silent privilege escalation or background clipboard polling.
- When changing the wire protocol (`DLNK`) or Java agent (`droidlink-android/src/`), update both Rust and Java sides together and re-run `conformance/run.sh`.
- Keep changes focused and small. Do not commit generated artifacts under `target/`.
- Clearly state in your PR which checks you ran and which hardware/OS combinations remain untested.

## License

By contributing, you agree that your contributions will be dual-licensed under MIT OR Apache-2.0, matching the repository.
