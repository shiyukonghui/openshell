// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Operator configuration for the gvx compute driver.

use openshell_core::resource_admission::ResourceAdmissionConfig;
use serde::{Deserialize, Serialize};

/// Registered driver name.
pub const DRIVER_NAME: &str = "gvx";
/// Sentinel image advertised when no local OCI tar is configured. The gateway
/// requires a non-empty default image; the sentinel is never pullable.
pub const DEFAULT_IMAGE_SENTINEL: &str = "gvx:local-oci-tar";

/// gvx isolation backend. None lets gvx pick its platform default, which is
/// the safest cross-platform choice (WHP on Windows, systrap on Linux).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GvxBackend {
    /// Windows Hypervisor Platform. Requires the optional Windows feature.
    Whpx,
    /// Software backend. Works without WHP but is slower and less isolated.
    Systrap,
}

/// Configuration loaded from [openshell.drivers.gvx].
///
/// Secrets are never stored here: environment values are read from the
/// gateway process environment, and gateway-minted bootstrap material is
/// staged into the per-sandbox session directory at create time.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GvxComputeConfig {
    /// Permit caller-supplied driver JSON. Does not waive resource admission.
    pub allow_driver_config: bool,
    /// Operator-owned resource admission policy acknowledged to the gateway.
    pub resource_admission: ResourceAdmissionConfig,
    /// Path (or PATH entry) of the rungvx CLI.
    pub rungvx_path: String,
    /// Explicit gvx backend; unset means platform default.
    pub backend: Option<GvxBackend>,
    /// Path to a pre-staged local OCI image tar. Passed with -pull never.
    pub image: String,
    /// Path of the `OpenShell` sandbox boundary `ELF` inside the guest rootfs.
    pub boundary_elf: String,
    /// Arguments passed to the boundary ELF after the separator.
    pub boundary_args: Vec<String>,
    /// Host directory holding per-sandbox session directories.
    pub session_dir: String,
    /// Extra flags appended to the rungvx run invocation.
    pub extra_args: Vec<String>,
    /// Request gvx to pass the host CA certificates into the guest.
    pub host_ca_certs: bool,
}

impl Default for GvxComputeConfig {
    fn default() -> Self {
        Self {
            allow_driver_config: false,
            resource_admission: ResourceAdmissionConfig::default(),
            rungvx_path: "rungvx".to_string(),
            backend: None,
            image: String::new(),
            boundary_elf: "openshell-sandbox".to_string(),
            boundary_args: vec!["--session".to_string(), "/session".to_string()],
            session_dir: String::new(),
            extra_args: Vec::new(),
            host_ca_certs: false,
        }
    }
}
