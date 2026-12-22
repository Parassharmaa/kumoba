use std::{
    process::{Command, Stdio},
    time::Duration,
};

fn fatal_line(args: &[&str], env: &[(&str, &str)]) -> (serde_json::Value, i32) {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_kumobad"))
        .args(args)
        .env_clear()
        .env("HOME", home.path())
        .env("KUMOBA_HOME", home.path())
        .envs(env.iter().copied())
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    let mut lines = stderr.lines();
    let line = serde_json::from_str(lines.next().unwrap_or_default())
        .unwrap_or_else(|_| panic!("the first line is not JSON: {stderr:?}"));
    assert_eq!(lines.next(), None, "{stderr:?}");
    (line, output.status.code().unwrap())
}

#[test]
fn a_daemon_that_cannot_start_says_why_in_an_error_line() {
    let (line, code) = fatal_line(&[], &[]);
    assert_eq!(code, 1);
    assert_eq!(line["type"], "kumobad");
    assert_eq!(line["event"], "fatal");
    assert_eq!(line["level"], "error");
    assert!(line["error"].as_str().unwrap().contains("no images"));
}

#[test]
fn hostname_proxy_mode_fails_at_startup() {
    let home = tempfile::tempdir().unwrap();
    let images = home.path().join("images");
    std::fs::create_dir(&images).unwrap();
    std::fs::write(images.join("test.raw"), b"test").unwrap();
    let worker = home.path().join("worker");
    std::fs::write(&worker, b"").unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_kumobad"))
        .env_clear()
        .env("HOME", home.path())
        .env("KUMOBA_HOME", home.path())
        .env("KUMOBAD_WORKER", &worker)
        .env("KUMOBAD_UPSTREAM_PROXY", "http://127.0.0.1:3128")
        .env("KUMOBAD_UPSTREAM_PROXY_CONNECT", "host")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut exited = false;
    for _ in 0..100 {
        if child.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if !exited {
        child.kill().unwrap();
        let _ = child.wait();
        panic!("kumobad accepted unsafe hostname proxy mode");
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let line: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(line["event"], "fatal");
    assert!(
        line["error"]
            .as_str()
            .unwrap()
            .contains("KUMOBAD_UPSTREAM_PROXY_CONNECT=host")
    );
}

#[test]
fn a_fleet_that_cannot_start_says_why_in_an_error_line() {
    for args in [&[][..], &["serve"][..]] {
        let mut fleet = vec!["fleet"];
        fleet.extend_from_slice(args);
        let (line, code) = fatal_line(&fleet, &[("KUMOBA_FLEET_POLL_MS", "1")]);
        assert_eq!(code, 1);
        assert_eq!(line["type"], "kumobad");
        assert_eq!(line["event"], "fatal");
        assert_eq!(line["level"], "error");
        assert!(
            line["error"]
                .as_str()
                .unwrap()
                .contains("KUMOBA_FLEET_POLL_MS")
        );
    }
}

#[test]
fn a_fleet_command_still_prints_its_failure_as_text() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_kumobad"))
        .args(["fleet", "nonsense"])
        .env_clear()
        .env("HOME", home.path())
        .env("KUMOBA_HOME", home.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.starts_with("kumobad fleet: unknown fleet command"),
        "{stderr}"
    );
}
