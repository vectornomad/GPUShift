#![cfg(unix)]
use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

#[test]
fn unreachable_ssh_returns_nonzero_and_reports_unreachable() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = env::temp_dir().join(format!("gpushift-status-{}-{unique}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let profile = root.join("profiles.tsv");
    fs::write(
        &profile,
        "offline\tNVIDIA\tTest worker\tgpu.example.com\t22\tubuntu\t-\t-\n",
    )
    .unwrap();
    let ssh = root.join("ssh");
    fs::write(&ssh, "#!/bin/sh\nexit 255\n").unwrap();
    let mut permissions = fs::metadata(&ssh).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&ssh, permissions).unwrap();
    let path = format!(
        "{}:{}",
        root.display(),
        env::var("PATH").unwrap_or_default()
    );
    let result = Command::new(env!("CARGO_BIN_EXE_gpushift"))
        .args(["status", "offline"])
        .env("GPUSHIFT_PROFILES", &profile)
        .env("PATH", path)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        !result.status.success(),
        "unreachable worker must return failure"
    );
    assert!(stdout.contains("UNREACHABLE\toffline"), "stdout: {stdout}");
    assert!(stderr.contains("unreachable"), "stderr: {stderr}");
    fs::remove_dir_all(root).unwrap();
}
