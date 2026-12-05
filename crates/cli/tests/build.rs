#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::{Command, Output},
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
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("cargo-build-sbf failed with exit status: 42"),
        "{output:?}"
    );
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
