#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use tempfile::TempDir;

fn fake_cargo_build_sbf(directory: &TempDir, script: &str) {
    let executable = directory.path().join("cargo-build-sbf");
    fs::write(&executable, script).unwrap();
    let mut permissions = fs::metadata(&executable).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(executable, permissions).unwrap();
}

fn surfpool_build(path: &TempDir, project: &TempDir, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_surfpool"));
    command
        .arg("build")
        .args(args)
        .current_dir(project.path())
        .env("PATH", path.path())
        .env("CARGO_HOME", path.path().join("cargo-home"));
    command.output().unwrap()
}

#[test]
fn build_runs_cargo_build_sbf_from_path_in_the_current_directory() {
    let path = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let observations = path.path().join("observations");
    fake_cargo_build_sbf(
        &path,
        &format!(
            "#!/bin/sh\npwd > '{0}'\nprintf '%s\\n' \"$@\" >> '{0}'\n",
            observations.to_string_lossy()
        ),
    );

    let output = surfpool_build(&path, &project, &["--", "--features", "extra"]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read_to_string(observations).unwrap(),
        format!("{}\n--features\nextra\n", project.path().display())
    );
}

#[test]
fn build_reports_a_cargo_build_sbf_failure() {
    let path = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    fake_cargo_build_sbf(&path, "#!/bin/sh\nexit 42\n");

    let output = surfpool_build(&path, &project, &[]);

    assert_eq!(output.status.code(), Some(42));
}

#[test]
fn build_reports_when_cargo_build_sbf_is_not_on_path() {
    let path = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();

    let output = surfpool_build(&path, &project, &[]);

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cargo-build-sbf was not found in PATH"),
        "{output:?}"
    );
    assert!(
        stderr.contains("cargo install cargo-build-sbf --force --locked"),
        "{output:?}"
    );
}

#[test]
fn build_finds_cargo_build_sbf_in_cargo_home_without_updating_path() {
    let path = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let cargo_bin = path.path().join("cargo-home/bin");
    fs::create_dir_all(&cargo_bin).unwrap();
    let cargo_home = TempDir::new_in(path.path()).unwrap();
    fake_cargo_build_sbf(&cargo_home, "#!/bin/sh\nexit 0\n");
    fs::rename(
        cargo_home.path().join("cargo-build-sbf"),
        cargo_bin.join("cargo-build-sbf"),
    )
    .unwrap();

    let output = surfpool_build(&path, &project, &[]);

    assert!(output.status.success(), "{output:?}");
}

#[test]
fn terminating_surfpool_build_terminates_the_builder() {
    let path = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let pid_file = path.path().join("builder.pid");
    fake_cargo_build_sbf(
        &path,
        &format!(
            "#!/bin/sh\ntrap 'exit 0' TERM\necho $$ > '{}'\nwhile :; do :; done\n",
            pid_file.display()
        ),
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_surfpool"))
        .arg("build")
        .current_dir(project.path())
        .env("PATH", path.path())
        .env("CARGO_HOME", path.path().join("cargo-home"))
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let builder_pid = loop {
        if let Ok(contents) = fs::read_to_string(&pid_file)
            && contents.ends_with('\n')
            && let Ok(pid) = contents.trim_end().parse::<u32>()
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "builder did not start");
        thread::sleep(Duration::from_millis(10));
    };

    let surfpool_pid = child.id();
    assert!(
        Command::new("/bin/kill")
            .args(["-TERM", &surfpool_pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "surfpool build did not terminate"
        );
        thread::sleep(Duration::from_millis(10));
    }

    let builder_is_running = Command::new("/bin/kill")
        .args(["-0", &builder_pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    if builder_is_running {
        let _ = Command::new("/bin/kill")
            .args(["-KILL", &builder_pid.to_string()])
            .status();
    }

    assert_eq!(builder_pid, surfpool_pid, "builder was not exec'd in place");
    assert!(!builder_is_running, "builder survived SIGTERM");
}
