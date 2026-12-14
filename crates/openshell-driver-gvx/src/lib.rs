// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Experimental in-process `OpenShell` compute driver backed by `gvx`.
//!
//! The driver shells out to `rungvx` and runs the `OpenShell` sandbox boundary
//! ELF inside the guest. It advertises a deliberately small capability set:
//! no sandbox credential authentication, no suspend/resume, and no
//! self-reported runtime readiness (the gateway waits for the supervisor).
//!
//! Both Windows and Linux are supported: gvx needs neither Docker Desktop
//! nor a WSL2 distribution on Windows, and needs neither root nor a
//! hypervisor on Linux. Platform-specific process control lives behind
//! `CommandRunner` so the lifecycle can be unit-tested without real processes.

#![allow(clippy::result_large_err)]

mod argv;
mod config;
mod driver;
mod grpc;
mod runner;

pub use config::{DRIVER_NAME, GvxBackend, GvxComputeConfig};
pub use driver::{GvxComputeBackend, WatchStream};
pub use grpc::ComputeDriverService;
pub use runner::{CommandOutput, CommandRunner, SpawnRequest, StdCommandRunner};

/// Version reported through the extension protocol.
pub const DRIVER_VERSION: &str = env!("CARGO_PKG_VERSION");
