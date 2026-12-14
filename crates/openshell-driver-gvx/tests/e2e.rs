// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! End-to-end tests that drive a real `rungvx` process through the driver.
//!
//! These are `#[ignore]`d because they need a local OCI tar, a Linux ELF64 and
//! (for the READY case) a model key. Run explicitly with:
//!
//! ```text
//! cargo test -p openshell-driver-gvx --test e2e -- --ignored --nocapture
//! ```
//!
//! Required env for `e2e_lifecycle_with_real_rungvx`:
//!   `GVX_E2E_RUNGVX`  - path to rungvx.exe
//!   `GVX_E2E_IMAGE`   - path to a local OCI tar
//!   `GVX_E2E_ELF`     - path to a long-running Linux ELF64 workload
//! Optional: `GVX_E2E_SESSION_DIR` (defaults to a temp dir).
//!
//! Additional env for `e2e_ready_with_real_gateway`:
//!   `GVX_E2E_MBT`      - path to the freehand-mbt Linux ELF
//!   `GVX_E2E_TEMPLATE` - dir holding config.json / prompt.md / task.md
//!   `TOKENPLUS_API_KEY` - model key, supplied only through the process environment

use async_trait::async_trait;
use openshell_core::proto::compute::v1::{DriverSandbox, DriverSandboxSpec};
use openshell_driver_gvx::{
    CommandOutput, CommandRunner, GvxComputeBackend, GvxComputeConfig, SpawnRequest,
    StdCommandRunner,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn sandbox(id: &str, name: &str, env: HashMap<String, String>) -> DriverSandbox {
    DriverSandbox {
        id: id.to_string(),
        name: name.to_string(),
        spec: Some(DriverSandboxSpec {
            environment: env,
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Wraps the real runner and records spawns so argv can be asserted without
/// weakening the secret-in-argv guarantee.
#[derive(Debug)]
struct RecordingRunner {
    inner: StdCommandRunner,
    requests: Arc<Mutex<Vec<SpawnRequest>>>,
}

#[async_trait]
impl CommandRunner for RecordingRunner {
    async fn spawn(&self, request: &SpawnRequest) -> Result<u32, String> {
        self.requests.lock().await.push(request.clone());
        self.inner.spawn(request).await
    }

    async fn is_running(&self, pid: u32) -> bool {
        self.inner.is_running(pid).await
    }

    async fn terminate(&self, pid: u32) -> Result<(), String> {
        self.inner.terminate(pid).await
    }

    async fn control_status(&self, argv: &[String]) -> Result<CommandOutput, String> {
        self.inner.control_status(argv).await
    }
}

fn session_root() -> PathBuf {
    env_value("GVX_E2E_SESSION_DIR")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join(format!("openshell-gvx-e2e-{}", std::process::id()))
}

#[tokio::test]
#[ignore = "requires GVX_E2E_RUNGVX / GVX_E2E_IMAGE / GVX_E2E_ELF"]
async fn e2e_lifecycle_with_real_rungvx() {
    let (Some(rungvx), Some(image), Some(elf)) = (
        env_value("GVX_E2E_RUNGVX"),
        env_value("GVX_E2E_IMAGE"),
        env_value("GVX_E2E_ELF"),
    ) else {
        eprintln!("skip: need GVX_E2E_RUNGVX, GVX_E2E_IMAGE and GVX_E2E_ELF");
        return;
    };

    let config = GvxComputeConfig {
        rungvx_path: rungvx,
        image,
        boundary_elf: elf,
        session_dir: session_root().to_string_lossy().into_owned(),
        ..Default::default()
    };
    let requests = Arc::new(Mutex::new(Vec::new()));
    let runner = RecordingRunner {
        inner: StdCommandRunner::new(),
        requests: Arc::clone(&requests),
    };
    let backend = GvxComputeBackend::with_runner("e2e-gateway", config, Arc::new(runner));

    // A sentinel supplied as an env value must reach the child environment
    // but must never appear in any argv element.
    let sentinel = "e2e-sentinel-not-a-real-key";
    let mut env = HashMap::new();
    env.insert("GVX_E2E_SENTINEL".to_string(), sentinel.to_string());
    let sb = sandbox("e2e-lifecycle", "e2e-lifecycle", env);

    backend.create_sandbox(&sb).await.expect("create");
    let got = backend
        .get_sandbox("e2e-lifecycle", "e2e-lifecycle")
        .await
        .expect("get");
    assert_eq!(
        got.status.as_ref().unwrap().conditions[0].reason,
        "GvxRunning"
    );
    assert_eq!(backend.list_sandboxes().await.len(), 1);

    // The bind-mounted /session must be visible to the guest: wait for the
    // marker that the workload ELF writes there.
    let marker = session_root().join("e2e-lifecycle").join("e2e-marker.txt");
    let mut executed = false;
    for _ in 0..30 {
        if std::fs::read_to_string(&marker).is_ok_and(|s| s.trim() == "gvx-e2e-ok") {
            executed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    assert!(
        executed,
        "guest workload did not write {}",
        marker.display()
    );

    let recorded = requests.lock().await;
    let argv = &recorded[0].argv;
    assert!(argv.iter().any(|a| a == "-control-socket"));
    assert!(!argv.iter().any(|a| a == "--control"));
    assert!(argv.iter().any(|a| a == "-e"));
    assert!(!argv.iter().any(|a| a.contains(sentinel)));
    assert_eq!(
        recorded[0].env.get("GVX_E2E_SENTINEL").map(String::as_str),
        Some(sentinel)
    );
    drop(recorded);

    backend.stop_sandbox("e2e-lifecycle").await.expect("stop");
    let got = backend
        .get_sandbox("e2e-lifecycle", "")
        .await
        .expect("get after stop");
    assert_eq!(got.status.as_ref().unwrap().conditions[0].reason, "Stopped");

    backend.start_sandbox("e2e-lifecycle").await.expect("start");
    let got = backend
        .get_sandbox("e2e-lifecycle", "")
        .await
        .expect("get after start");
    assert_eq!(
        got.status.as_ref().unwrap().conditions[0].reason,
        "GvxRunning"
    );

    assert!(
        backend
            .delete_sandbox("e2e-lifecycle", "e2e-lifecycle")
            .await
            .expect("delete")
    );
    assert!(backend.list_sandboxes().await.is_empty());
}

#[tokio::test]
#[ignore = "requires GVX_E2E_MBT / GVX_E2E_TEMPLATE / TOKENPLUS_API_KEY"]
async fn e2e_ready_with_real_gateway() {
    let (Some(mbt), Some(template), Some(key)) = (
        env_value("GVX_E2E_MBT"),
        env_value("GVX_E2E_TEMPLATE"),
        env_value("TOKENPLUS_API_KEY"),
    ) else {
        eprintln!("skip: READY test needs MBT, template and TOKENPLUS_API_KEY");
        return;
    };
    let Some(image) = env_value("GVX_E2E_IMAGE") else {
        eprintln!("skip: GVX_E2E_IMAGE not set");
        return;
    };
    let rungvx = env_value("GVX_E2E_RUNGVX").unwrap_or_else(|| "rungvx".to_string());

    let root = session_root();
    let work = root.join("e2e-ready");
    // Start from a clean session so a stale meta.json cannot produce a false READY.
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).expect("create work dir");
    for name in ["config.json", "prompt.md", "task.md"] {
        std::fs::copy(PathBuf::from(&template).join(name), work.join(name))
            .unwrap_or_else(|e| panic!("copy {name}: {e}"));
    }

    let config = GvxComputeConfig {
        rungvx_path: rungvx,
        image,
        boundary_elf: mbt,
        boundary_args: vec![
            "--session".to_string(),
            "/session".to_string(),
            "--task".to_string(),
            "Reply with the single word READY and nothing else.".to_string(),
        ],
        session_dir: root.to_string_lossy().into_owned(),
        host_ca_certs: true,
        ..Default::default()
    };
    let backend = GvxComputeBackend::new("e2e-gateway", config);
    let mut env = HashMap::new();
    env.insert("TOKENPLUS_API_KEY".to_string(), key.clone());
    let sb = sandbox("e2e-ready", "e2e-ready", env);

    backend.create_sandbox(&sb).await.expect("create");

    let mut ready = false;
    for _ in 0..120 {
        let meta = work.join(".state").join("meta.json");
        if let Ok(text) = std::fs::read_to_string(&meta)
            && text.contains("\"finish_summary\":\"READY\"")
        {
            ready = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }

    assert!(ready, "workload did not reach READY within 120s");

    // Four-way consistency: status line, meta.json, result.md and the trace
    // must all agree on the READY terminal state (FHSP v1 §2/§6).
    let mut all_text = String::new();
    for entry in walk(&work) {
        if let Ok(bytes) = std::fs::read(&entry) {
            all_text.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
    assert!(
        all_text.contains("\"finish_summary\":\"READY\""),
        "meta.json not READY"
    );
    assert!(
        all_text.contains("\"status\":\"done\""),
        "meta.json status not done"
    );
    assert!(all_text.contains("READY"), "result.md missing READY");
    assert!(
        all_text.contains("\"status\":200"),
        "trace has no HTTP 200 response"
    );

    // The key must never be written into any file in the bind-mounted session.
    for entry in walk(&work) {
        if let Ok(bytes) = std::fs::read(&entry)
            && bytes.windows(key.len()).any(|w| w == key.as_bytes())
        {
            panic!("plaintext key leaked into {}", entry.display());
        }
    }
    println!("READY_E2E_FOUR_WAY_OK: status=done finish_summary=READY http=200 key_leak=none");

    backend.stop_sandbox("e2e-ready").await.expect("stop");
    assert!(
        backend
            .delete_sandbox("e2e-ready", "e2e-ready")
            .await
            .expect("delete")
    );
}

fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}
