use std::fs;

mod common;
use common::locust;

fn command(root: &std::path::Path) -> assert_cmd::Command {
    let mut command = locust();
    command
        .env("LOCUST_DATA_DIR", root.join("profile"))
        .env("LOCUST_BACKUP_ROOT", root.join("backups"));
    command
}

#[test]
fn apply_refuses_a_plain_http_url_unless_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let game = dir.path().join("game");
    fs::create_dir_all(&game).unwrap();
    let output = command(dir.path())
        .arg("apply")
        .arg(&game)
        .args(["--url", "http://example.com/patch.zip"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("plain http"), "{stderr}");
    assert!(stderr.contains("allow-insecure-http"), "{stderr}");
    // With the option, the plain-http rule no longer fires; the next
    // refusal is a different one (the host is not a reachable public one here
    // or the download fails), never the plain-http message.
    let allowed = command(dir.path())
        .arg("apply")
        .arg(&game)
        .args([
            "--url",
            "http://127.0.0.1:1/patch.zip",
            "--allow-insecure-http",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&allowed.stderr);
    assert!(!stderr.contains("plain http"), "{stderr}");
    assert!(stderr.contains("private network address"), "{stderr}");
}

#[test]
fn apply_checks_a_pinned_sha256_before_touching_the_game() {
    let dir = tempfile::tempdir().unwrap();
    let game = dir.path().join("game");
    fs::create_dir_all(&game).unwrap();
    let zip = dir.path().join("patch.zip");
    fs::write(&zip, b"not really a zip").unwrap();
    let wrong = "0".repeat(64);
    let output = command(dir.path())
        .arg("apply")
        .arg(&game)
        .arg(&zip)
        .args(["--sha256", &wrong])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("SHA-256 mismatch"), "{stderr}");
    assert!(stderr.contains("nothing was applied"), "{stderr}");
    assert!(!game.join(".locust").exists());
    // A malformed pin is refused up front.
    let output = command(dir.path())
        .arg("apply")
        .arg(&game)
        .arg(&zip)
        .args(["--sha256", "abc"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("64 hexadecimal digits"));
    // The right pin passes the hash check; the zip itself is then rejected.
    let (digest, _) = locust_core::database::sha256_file(&zip).unwrap();
    let output = command(dir.path())
        .arg("apply")
        .arg(&game)
        .arg(&zip)
        .args(["--sha256", &digest.to_uppercase()])
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&output.stderr).contains("SHA-256 mismatch"));
}
