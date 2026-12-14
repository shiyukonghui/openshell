// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Process control behind a trait so lifecycle tests never spawn real
//! processes. `StdCommandRunner` is the only implementation that touches OS
//! processes; it works on both Windows and Linux.

use async_trait::async_trait;
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use tokio::process::Command;

/// Everything needed to launch one rungvx workload. Environment values are
/// passed out-of-band from argv so they never appear in command lines or logs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnRequest {
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
}

/// Result of a short-lived control or probe command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Injectable process boundary for the gvx driver.
#[async_trait]
pub trait CommandRunner: Send + Sync + std::fmt::Debug {
    /// Spawn a detached workload and return its process id.
    async fn spawn(&self, request: &SpawnRequest) -> Result<u32, String>;
    /// Whether a previously spawned process is still alive.
    async fn is_running(&self, pid: u32) -> bool;
    /// Terminate a process (best effort, idempotent).
    async fn terminate(&self, pid: u32) -> Result<(), String>;
    /// Query the gvx control plane for a sandbox status.
    async fn control_status(&self, argv: &[String]) -> Result<CommandOutput, String>;
}

/// Real process runner using tokio. Child stdout/stderr are discarded to
/// avoid unbounded pipes; the gateway observes state through the control
/// socket and process liveness instead.
#[derive(Debug, Default)]
pub struct StdCommandRunner;

impl StdCommandRunner {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl CommandRunner for StdCommandRunner {
    async fn spawn(&self, request: &SpawnRequest) -> Result<u32, String> {
        let (program, args) = request
            .argv
            .split_first()
            .ok_or_else(|| "empty rungvx argv".to_string())?;
        let mut command = Command::new(program);
        command
            .args(args)
            .envs(&request.env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = command
            .spawn()
            .map_err(|error| format!("failed to spawn rungvx: {error}"))?;
        Ok(child
            .id()
            .ok_or_else(|| "rungvx process has no id".to_string())?)
    }

    async fn is_running(&self, pid: u32) -> bool {
        #[cfg(windows)]
        {
            let output = Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .output()
                .await;
            matches!(output, Ok(output) if output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains(pid.to_string().as_str()))
        }
        #[cfg(not(windows))]
        {
            let output = Command::new("kill")
                .args(["-0", &pid.to_string()])
                .output()
                .await;
            matches!(output, Ok(output) if output.status.success())
        }
    }

    async fn terminate(&self, pid: u32) -> Result<(), String> {
        #[cfg(windows)]
        let output = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .output()
            .await;
        #[cfg(not(windows))]
        let output = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .output()
            .await;
        match output {
            Ok(output) if output.status.success() || !self.is_running(pid).await => Ok(()),
            Ok(output) => Err(format!(
                "failed to terminate rungvx pid {pid}: {}",
                String::from_utf8_lossy(&output.stderr)
            )),
            Err(error) => Err(format!("failed to terminate rungvx pid {pid}: {error}")),
        }
    }

    async fn control_status(&self, argv: &[String]) -> Result<CommandOutput, String> {
        let (program, tail) = argv
            .split_first()
            .ok_or_else(|| "empty control argv".to_string())?;
        let output = Command::new(program)
            .args(tail)
            .output()
            .await
            .map_err(|error| format!("control status failed: {error}"))?;
        Ok(CommandOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// Stage gateway-minted secrets into a bind-mounted directory. File modes are
/// tightened on Unix; on Windows callers must rely on directory ACLs (documented
/// as a known gap). Nothing is ever logged.
pub fn stage_secret(dir: &Path, name: &str, value: &[u8]) -> Result<(), String> {
    if value.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("failed to create staging directory: {error}"))?;
    let path = dir.join(name);
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| format!("failed to open staged secret: {error}"))?;
        file.write_all(value)
            .map_err(|error| format!("failed to write staged secret: {error}"))?;
    }
    #[cfg(not(unix))]
    std::fs::write(&path, value)
        .map_err(|error| format!("failed to write staged secret: {error}"))?;
    Ok(())
}
