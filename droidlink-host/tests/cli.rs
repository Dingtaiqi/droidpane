#[cfg(unix)]
#[test]
fn mock_adb_and_python_ipc() {
    let status = std::process::Command::new("python3")
        .args([
            "-B",
            "tests/mock_device.py",
            env!("CARGO_BIN_EXE_droidlink"),
        ])
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."))
        .status()
        .expect("python3");
    assert!(status.success());
}

#[test]
fn cli_self_test() {
    // Cross-built test binaries may be run next to the CLI after export.
    let built = std::path::PathBuf::from(env!("CARGO_BIN_EXE_droidlink"));
    let local = std::env::current_exe()
        .unwrap()
        .with_file_name(format!("droidlink{}", std::env::consts::EXE_SUFFIX));
    let out = std::process::Command::new(if built.is_file() { built } else { local })
        .args(["self-test", "4"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .contains("OFFLINE PASS")
    );
}
