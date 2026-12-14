// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Pure argv construction for rungvx. Kept separate from process execution
//! so it can be unit-tested without spawning anything.

use crate::config::{DEFAULT_IMAGE_SENTINEL, GvxBackend, GvxComputeConfig};
use openshell_core::proto::compute::v1::DriverSandboxSpec;
use std::path::Path;

/// Environment variable names to forward with -e. Values are supplied through
/// the child process environment, never through argv or logs.
pub fn forwarded_env_keys(spec: &DriverSandboxSpec) -> Vec<String> {
    let mut keys: Vec<String> = spec.environment.keys().cloned().collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Local OCI tar to boot, falling back to the advertised sentinel.
pub fn boot_image(config: &GvxComputeConfig) -> &str {
    if config.image.is_empty() {
        DEFAULT_IMAGE_SENTINEL
    } else {
        &config.image
    }
}

fn backend_flag(backend: Option<GvxBackend>) -> Option<&'static str> {
    match backend {
        Some(GvxBackend::Whpx) => Some("whpx"),
        Some(GvxBackend::Systrap) => Some("systrap"),
        None => None,
    }
}

/// Build the full `rungvx run` argument vector. The returned vector includes
/// the executable as element zero. Secrets appear only as environment variable
/// names (-e KEY); their values stay in SpawnRequest.env.
pub fn build_run_argv(
    config: &GvxComputeConfig,
    spec: &DriverSandboxSpec,
    control_socket: &Path,
    session_dir: &Path,
) -> Vec<String> {
    let mut argv = vec![
        config.rungvx_path.clone(),
        "run".to_string(),
        "-image".to_string(),
        boot_image(config).to_string(),
        "-pull".to_string(),
        "never".to_string(),
    ];
    if let Some(backend) = backend_flag(config.backend) {
        argv.push("-backend".to_string());
        argv.push(backend.to_string());
    }
    argv.push("-bin".to_string());
    argv.push(config.boundary_elf.clone());
    // `-control` is a boolean flag that requires `--name`; the path form is
    // `-control-socket` (verified against rungvx 0.40.x).
    argv.push("-control-socket".to_string());
    argv.push(control_socket.to_string_lossy().into_owned());
    argv.push("-mount".to_string());
    argv.push(format!(
        "type=bind,src={},dst=/session",
        session_dir.display()
    ));
    argv.push("-w".to_string());
    argv.push("/session".to_string());
    for key in forwarded_env_keys(spec) {
        argv.push("-e".to_string());
        argv.push(key);
    }
    if config.host_ca_certs {
        argv.push("-host-ca-certs".to_string());
    }
    argv.extend(config.extra_args.iter().cloned());
    argv.push("--".to_string());
    argv.extend(config.boundary_args.iter().cloned());
    argv
}

/// Build the control-plane status query for a sandbox control socket.
pub fn build_status_argv(config: &GvxComputeConfig, control_socket: &Path) -> Vec<String> {
    // Global flags before a subcommand are consumed by `run`; the status
    // subcommand takes the socket after itself via `-S` (verified against 0.40.x).
    vec![
        config.rungvx_path.clone(),
        "status".to_string(),
        "-S".to_string(),
        control_socket.to_string_lossy().into_owned(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn spec_with_env(entries: &[(&str, &str)]) -> DriverSandboxSpec {
        let environment: HashMap<String, String> = entries
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        DriverSandboxSpec {
            environment,
            ..Default::default()
        }
    }

    #[test]
    fn argv_runs_local_oci_tar_with_pull_disabled() {
        let config = GvxComputeConfig {
            image: "C:/images/guest.tar".to_string(),
            ..Default::default()
        };
        let argv = build_run_argv(
            &config,
            &spec_with_env(&[]),
            Path::new("C:/ctl/gvx.sock"),
            Path::new("C:/sessions/s1"),
        );
        let joined = argv.join(" ");
        assert_eq!(argv[0], "rungvx");
        assert!(joined.contains("run -image C:/images/guest.tar -pull never"));
        assert!(joined.contains("type=bind,src=C:/sessions/s1,dst=/session"));
        assert!(joined.contains("-w /session"));
        assert!(joined.contains("-- --session /session"));
        // `-control` is boolean and requires `--name`; the path form must be used.
        assert!(
            argv.windows(2)
                .any(|w| w == ["-control-socket", "C:/ctl/gvx.sock"])
        );
        assert!(!argv.iter().any(|a| a == "--control"));
    }

    #[test]
    fn env_values_never_appear_in_argv() {
        let config = GvxComputeConfig::default();
        let spec = spec_with_env(&[("API_KEY", "super-secret-value"), ("ZZZ", "last")]);
        let argv = build_run_argv(
            &config,
            &spec,
            Path::new("/tmp/ctl.sock"),
            Path::new("/tmp/s1"),
        );
        assert!(argv.contains(&"-e".to_string()));
        assert!(argv.contains(&"API_KEY".to_string()));
        assert!(argv.contains(&"ZZZ".to_string()));
        assert!(!argv.iter().any(|a| a.contains("super-secret-value")));
        let e_positions: Vec<usize> = argv
            .iter()
            .enumerate()
            .filter_map(|(i, a)| (a == "-e").then_some(i))
            .collect();
        assert_eq!(e_positions, vec![e_positions[0], e_positions[0] + 2]);
    }

    #[test]
    fn explicit_backend_and_extra_flags_are_included() {
        let config = GvxComputeConfig {
            backend: Some(GvxBackend::Systrap),
            host_ca_certs: true,
            extra_args: vec!["-verbose".to_string()],
            ..Default::default()
        };
        let argv = build_run_argv(
            &config,
            &spec_with_env(&[]),
            Path::new("/tmp/ctl.sock"),
            Path::new("/tmp/s1"),
        );
        assert!(argv.windows(2).any(|w| w == ["-backend", "systrap"]));
        assert!(argv.contains(&"-host-ca-certs".to_string()));
        assert!(argv.contains(&"-verbose".to_string()));
        assert_eq!(argv.last().map(String::as_str), Some("/session"));
    }

    #[test]
    fn status_argv_uses_control_socket() {
        let argv = build_status_argv(&GvxComputeConfig::default(), Path::new("C:/ctl.sock"));
        assert_eq!(argv, vec!["rungvx", "status", "-S", "C:/ctl.sock"]);
    }
}
