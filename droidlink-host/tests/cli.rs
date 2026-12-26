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
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_droidlink"))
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
