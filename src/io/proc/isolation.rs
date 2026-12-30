//! Run a single command against a filtered, disposable copy. No host-shell fallback.
mod stage;

use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use serde::Deserialize;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::{Ended, tree};
use crate::config::{
    limits,
    paths::Paths,
    settings::{Isolation, Settings},
};
use crate::data;
use crate::io::fs;

pub(crate) static DATA: LazyLock<Policy> = data::load!("isolation.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Policy {
    pub user_only: String,
    invalid: String,
    oversize: String,
    pub background: String,
    pub shadow: String,
    pub shell: String,
    pub note: String,
    pub failed: String,
    pub tools: Vec<String>,
    args: Vec<String>,
    script: String,
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, DATA.invalid.clone())
}

pub(crate) fn validate(config: &Isolation, paths: &Paths) -> io::Result<()> {
    let name = if cfg!(windows) {
        "docker.exe"
    } else {
        "docker"
    };
    let image = &config.image;
    if !config.docker.is_absolute()
        || !config
            .docker
            .file_name()
            .is_some_and(|s| s.eq_ignore_ascii_case(name))
        || fs::canonical(&config.docker).starts_with(fs::canonical(&paths.project))
        || !image
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !image
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"./:_@-".contains(&c))
    {
        return Err(invalid());
    }
    Ok(())
}

fn client(config: &Isolation, dir: &Path) -> Command {
    let endpoint = if cfg!(windows) {
        "npipe:////./pipe/docker_engine"
    } else {
        "unix:///var/run/docker.sock"
    };
    let mut cmd = Command::new(&config.docker);
    // Do not pick up a remote context, credential helpers or automatic proxy injection.
    cmd.env_clear()
        .current_dir(dir)
        .arg("--config")
        .arg(dir)
        .arg("--host")
        .arg(endpoint);
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        cmd.env("SystemRoot", root);
    }
    cmd
}

fn launch(
    config: &Isolation,
    dir: &Path,
    name: &str,
    line: &str,
    timeout: Duration,
) -> io::Result<Command> {
    let input = dir.join("input");
    let source = input
        .to_str()
        .filter(|s| !s.contains([',', '"', '\r', '\n']))
        .ok_or_else(invalid)?;
    let mut cmd = client(config, dir);
    cmd.args(&DATA.args)
        .arg("--name")
        .arg(name)
        .arg("--mount")
        .arg(format!(
            "type=bind,src={source},dst=/input,readonly,bind-recursive=disabled"
        ))
        .arg(&config.image)
        .args(["-s", "KILL"])
        .arg(timeout.as_secs().max(1).to_string())
        .args(["/bin/sh", "-ec", &DATA.script, "crowbot", line]);
    Ok(cmd)
}

pub(crate) async fn run(
    settings: &Settings,
    paths: &Paths,
    line: &str,
    timeout: Duration,
    cancel: &CancellationToken,
    on_output: &mut (dyn FnMut(&[u8]) + Send),
) -> io::Result<Ended> {
    let config = settings.isolation.as_ref().ok_or_else(invalid)?;
    validate(config, paths)?;
    if !super::runnable(&config.docker) {
        return Err(invalid());
    }
    let rules = settings.permission.clone();
    let paths = paths.clone();
    let staging = cancel.child_token();
    let _stop = staging.clone().drop_guard();
    let start = tokio::time::Instant::now();
    let stage = tokio::task::spawn_blocking(move || -> io::Result<_> {
        let dir = tempfile::Builder::new().prefix("crowbot-").tempdir()?;
        if fs::canonical(dir.path()).starts_with(fs::canonical(&paths.project)) {
            return Err(invalid());
        }
        let input = dir.path().join("input");
        std::fs::create_dir(&input)?;
        stage::copy(&paths, &rules, &input, &staging)?;
        Ok(dir)
    });
    let dir = tokio::select! {
        biased;
        () = cancel.cancelled() => return Ok(Ended::Cancelled),
        () = tokio::time::sleep(timeout) => return Ok(Ended::TimedOut),
        result = stage => result??,
    };
    let remaining = timeout.saturating_sub(start.elapsed());
    if remaining.is_zero() {
        return Ok(Ended::TimedOut);
    }
    let name = format!("crowbot-{:032x}", fastrand::u128(..));
    let command = launch(config, dir.path(), &name, line, remaining)?;
    let tools = &limits::get().tools;
    let result = tree::stream(
        command,
        remaining,
        tools.bash_drain_ms.ms(),
        cancel,
        on_output,
    )
    .await;
    // Killing the CLI does not necessarily stop a container owned by the daemon.
    if !matches!(result, Ok(Ended::Exited(Some(_)))) {
        let mut rm = client(config, dir.path());
        rm.args(["rm", "--force", &name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let _ = tokio::time::timeout(tools.bash_stop_ms.ms(), rm.status()).await;
    }
    tokio::task::spawn_blocking(move || dir.close()).await??;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_arguments_use_a_fixed_entrypoint_and_no_live_mount() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("repo");
        let paths = Paths::at(tmp.path().join("home"), project.clone());
        let docker = tmp.path().join(if cfg!(windows) {
            "docker.exe"
        } else {
            "docker"
        });
        let mut config = Isolation {
            docker,
            image: "example:local".into(),
        };
        validate(&config, &paths).unwrap();
        let line = "echo hello; echo --privileged";
        let cmd = launch(&config, tmp.path(), "test", line, Duration::from_secs(60)).unwrap();
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|s| s.to_str().unwrap())
            .collect();
        assert_eq!(args.last(), Some(&line));
        for flag in [
            "--network=none",
            "--pull=never",
            "--cap-drop=ALL",
            "--read-only",
            "--user=65534:65534",
            "--security-opt=no-new-privileges",
            "--entrypoint=timeout",
        ] {
            assert!(args.contains(&flag));
        }
        assert!(
            args.iter()
                .any(|s| s.ends_with("dst=/input,readonly,bind-recursive=disabled"))
        );
        assert!(!args.iter().any(|s| s.contains(project.to_str().unwrap())));
        config.image = "--privileged".into();
        assert!(validate(&config, &paths).is_err());
        config.image = "local".into();
        config.docker = project.join(config.docker.file_name().unwrap());
        assert!(validate(&config, &paths).is_err());
    }
}
