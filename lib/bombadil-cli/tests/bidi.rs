use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn ladybird_startup_failure_reports_output_and_cleans_up() {
    let directory = tempfile::tempdir().unwrap();
    let driver = directory.path().join("WebDriver");
    fs::write(
        &driver,
        r#"#!/bin/sh
set -e
echo "$XDG_RUNTIME_DIR" > runtime
mkdir -p "$XDG_RUNTIME_DIR/webdriver"
: > "$XDG_RUNTIME_DIR/webdriver/session_$$"
echo 'driver startup failed' >&2
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&driver, fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_bombadil"))
        .current_dir(directory.path())
        .env("XDG_RUNTIME_DIR", directory.path())
        .env("LADYBIRD_WEBDRIVER", driver)
        .args(["bidi", "test", "--browser", "ladybird"])
        .args(["--output-path", "trace.bin", "http://localhost/"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("driver startup failed"), "{error}");
    let runtime = fs::read_to_string(directory.path().join("runtime")).unwrap();
    assert!(!std::path::Path::new(runtime.trim()).try_exists().unwrap());
}
