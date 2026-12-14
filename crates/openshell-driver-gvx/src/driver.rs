// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-process lifecycle backend. Maps the `OpenShell` `ComputeDriver` contract
//! onto local rungvx processes. All platform interaction goes through
//! `CommandRunner` so the state machine is testable without real processes.

use crate::argv::{build_run_argv, build_status_argv, forwarded_env_keys};
use crate::config::{DEFAULT_IMAGE_SENTINEL, DRIVER_NAME, GvxComputeConfig};
use crate::runner::{CommandRunner, SpawnRequest, StdCommandRunner, stage_secret};
use futures::Stream;
use openshell_core::proto::compute::v1::{
    DriverCondition, DriverSandbox, DriverSandboxStatus, GetCapabilitiesResponse,
    WatchSandboxesDeletedEvent, WatchSandboxesEvent, WatchSandboxesSandboxEvent,
    watch_sandboxes_event,
};
use openshell_core::resource_admission::DriverAdmissionConfig;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::{Mutex, broadcast};
use tracing::{info, warn};

/// Version reported through extension negotiation.
const DRIVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Observable lifecycle state of one gvx workload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxState {
    Starting,
    Running,
    Stopped,
    Failed(String),
}

impl SandboxState {
    fn condition(&self) -> DriverCondition {
        let (status, reason, message) = match self {
            Self::Starting => ("False", "Starting", "gvx workload starting"),
            Self::Running => ("True", "GvxRunning", "gvx workload running"),
            Self::Stopped => ("False", "Stopped", "gvx workload stopped"),
            Self::Failed(message) => ("False", "GvxFailed", message.as_str()),
        };
        DriverCondition {
            r#type: "Ready".to_string(),
            status: status.to_string(),
            reason: reason.to_string(),
            message: message.to_string(),
            transition_time: None,
        }
    }
}

#[derive(Debug, Clone)]
struct SandboxEntry {
    base: DriverSandbox,
    spec_env: HashMap<String, String>,
    state: SandboxState,
    pid: Option<u32>,
    control_socket: PathBuf,
    session_dir: PathBuf,
}

impl SandboxEntry {
    fn observed(&self) -> DriverSandbox {
        let mut sandbox = self.base.clone();
        sandbox.status = Some(DriverSandboxStatus {
            name: self.base.name.clone(),
            instance_id: self.pid.map_or_else(String::new, |pid| pid.to_string()),
            conditions: vec![self.state.condition()],
            deleting: false,
            ..Default::default()
        });
        sandbox
    }
}

/// Stream of platform observations emitted on every lifecycle change.
pub type WatchStream =
    Pin<Box<dyn Stream<Item = Result<WatchSandboxesEvent, tonic::Status>> + Send + 'static>>;

/// Backend shared by the in-process gRPC service.
pub struct GvxComputeBackend {
    config: GvxComputeConfig,
    gateway_name: String,
    runner: Arc<dyn CommandRunner>,
    entries: Arc<Mutex<HashMap<String, SandboxEntry>>>,
    events: broadcast::Sender<WatchSandboxesEvent>,
}

impl std::fmt::Debug for GvxComputeBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GvxComputeBackend")
            .field("gateway_name", &self.gateway_name)
            .field("image", &self.config.image)
            .finish_non_exhaustive()
    }
}

impl GvxComputeBackend {
    /// Build with the real process runner.
    pub fn new(gateway_name: impl Into<String>, config: GvxComputeConfig) -> Self {
        Self::with_runner(gateway_name, config, Arc::new(StdCommandRunner::new()))
    }

    /// Build with an injected runner (used by offline tests).
    pub fn with_runner(
        gateway_name: impl Into<String>,
        config: GvxComputeConfig,
        runner: Arc<dyn CommandRunner>,
    ) -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            config,
            gateway_name: gateway_name.into(),
            runner,
            entries: Arc::new(Mutex::new(HashMap::new())),
            events,
        }
    }

    /// Assemble the advertised capability set. Deliberately omits suspend,
    /// sandbox authentication and self-reported runtime readiness.
    pub fn capabilities(&self) -> GetCapabilitiesResponse {
        GetCapabilitiesResponse {
            resource_admission_policy: DriverAdmissionConfig {
                allow_driver_config: self.config.allow_driver_config,
                resource_admission: self.config.resource_admission.clone(),
            }
            .acknowledgement(),
            driver_name: DRIVER_NAME.to_string(),
            driver_version: DRIVER_VERSION.to_string(),
            default_image: if self.config.image.is_empty() {
                DEFAULT_IMAGE_SENTINEL.to_string()
            } else {
                self.config.image.clone()
            },
            // The driver owns its local processes; the gateway must not stop
            // them on its behalf during graceful shutdown.
            gateway_manages_lifecycle: false,
            supports_sandbox_authentication: false,
            // The OpenShell boundary ELF runs inside the guest, so the
            // gateway must wait for the supervisor session as well.
            driver_reports_runtime_readiness: false,
            resource_capabilities: None,
            // Local OCI tars are staged by the operator, not by the gateway.
            rootfs_tar_staging_dir: String::new(),
            rootfs_tar_max_bytes: 0,
            extension: Some(openshell_core::extension_protocol::extension_metadata(
                openshell_core::extension_protocol::ExtensionFamily::Compute,
                "openshell/gvx",
                openshell_core::VERSION,
                [],
            )),
        }
    }

    /// Validate a create request before any process or filesystem work.
    pub fn validate_sandbox_create(&self, sandbox: &DriverSandbox) -> Result<(), tonic::Status> {
        let spec = sandbox
            .spec
            .as_ref()
            .ok_or_else(|| tonic::Status::invalid_argument("sandbox.spec is required"))?;
        if self.config.image.is_empty() {
            return Err(tonic::Status::failed_precondition(
                "gvx image is not configured; set drivers.gvx.image to a local OCI tar",
            ));
        }
        if let Some(requirements) = &spec.resource_requirements
            && requirements.gpu.is_some()
        {
            return Err(tonic::Status::invalid_argument(
                "the gvx driver does not support GPU sandboxes",
            ));
        }
        if spec.isolation_backend.is_some() {
            return Err(tonic::Status::unimplemented(
                "the gvx driver does not implement external isolation backends",
            ));
        }
        if let Some(driver_config) = &spec
            .template
            .as_ref()
            .and_then(|template| template.driver_config.as_ref())
            && !driver_config.fields.is_empty()
            && !self.config.allow_driver_config
        {
            return Err(tonic::Status::invalid_argument(
                "caller driver_config is not allowed for the gvx driver",
            ));
        }
        Ok(())
    }

    fn paths_for(&self, sandbox: &DriverSandbox) -> (PathBuf, PathBuf) {
        let safe_name: String = sandbox
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let root = if self.config.session_dir.is_empty() {
            std::env::temp_dir().join("openshell-gvx")
        } else {
            PathBuf::from(&self.config.session_dir)
        };
        let session_dir = root.join(safe_name);
        let control_socket = session_dir.join("control.sock");
        (session_dir, control_socket)
    }

    async fn launch(&self, entry: &SandboxEntry) -> Result<u32, tonic::Status> {
        let spec = entry
            .base
            .spec
            .as_ref()
            .ok_or_else(|| tonic::Status::internal("missing sandbox spec on launch"))?;
        let argv = build_run_argv(
            &self.config,
            spec,
            &entry.control_socket,
            &entry.session_dir,
        );
        let env: BTreeMap<String, String> = forwarded_env_keys(spec)
            .into_iter()
            .filter_map(|key| spec.environment.get(&key).map(|value| (key, value.clone())))
            .collect();
        self.runner
            .spawn(&SpawnRequest { argv, env })
            .await
            .map_err(tonic::Status::internal)
    }

    /// Stage gateway-minted credentials into the bind-mounted session dir.
    fn stage_credentials(sandbox: &DriverSandbox, dir: &Path) -> Result<(), tonic::Status> {
        let spec = sandbox
            .spec
            .as_ref()
            .ok_or_else(|| tonic::Status::internal("missing sandbox spec on stage"))?;
        stage_secret(dir, "sandbox_token", spec.sandbox_token.as_bytes())
            .map_err(tonic::Status::internal)?;
        stage_secret(dir, "launch_auth", &spec.launch_authentication)
            .map_err(tonic::Status::internal)?;
        Ok(())
    }

    /// Provision a sandbox: stage secrets, spawn rungvx, and record state.
    pub async fn create_sandbox(&self, sandbox: &DriverSandbox) -> Result<(), tonic::Status> {
        self.validate_sandbox_create(sandbox)?;
        let mut entries = self.entries.lock().await;
        if entries.contains_key(&sandbox.id) {
            return Err(tonic::Status::already_exists(format!(
                "sandbox {} already exists",
                sandbox.id
            )));
        }
        let (session_dir, control_socket) = self.paths_for(sandbox);
        Self::stage_credentials(sandbox, &session_dir)?;
        let spec = sandbox.spec.as_ref().expect("validated spec");
        let entry = SandboxEntry {
            base: sandbox.clone(),
            spec_env: spec
                .environment
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            state: SandboxState::Starting,
            pid: None,
            control_socket,
            session_dir,
        };
        let pid = self.launch(&entry).await?;
        let entry = SandboxEntry {
            pid: Some(pid),
            state: SandboxState::Running,
            ..entry
        };
        info!(sandbox = %sandbox.name, pid, gateway = %self.gateway_name, "gvx sandbox created");
        let observed = entry.observed();
        entries.insert(sandbox.id.clone(), entry);
        drop(entries);
        self.publish(observed);
        Ok(())
    }

    /// Refresh process liveness for all entries and return observed snapshots.
    async fn observe_all(&self) -> Vec<DriverSandbox> {
        let mut entries = self.entries.lock().await;
        let mut changed = Vec::new();
        for entry in entries.values_mut() {
            if matches!(entry.state, SandboxState::Running)
                && let Some(pid) = entry.pid
                && !self.runner.is_running(pid).await
            {
                entry.state = SandboxState::Failed("gvx process exited".to_string());
                entry.pid = None;
                changed.push(entry.observed());
            }
        }
        let snapshots = entries
            .values()
            .map(SandboxEntry::observed)
            .collect::<Vec<_>>();
        drop(entries);
        for snapshot in changed {
            self.publish(snapshot);
        }
        snapshots
    }

    fn lookup_by_name(entries: &HashMap<String, SandboxEntry>, name: &str) -> Option<String> {
        entries
            .iter()
            .find(|(_, entry)| entry.base.name == name)
            .map(|(id, _)| id.clone())
    }

    /// Get one sandbox by name, optionally checking the stable id.
    pub async fn get_sandbox(&self, name: &str, sandbox_id: &str) -> Option<DriverSandbox> {
        let snapshots = self.observe_all().await;
        let found = snapshots.into_iter().find(|sandbox| sandbox.name == name);
        found.filter(|sandbox| sandbox_id.is_empty() || sandbox.id == sandbox_id)
    }

    pub async fn list_sandboxes(&self) -> Vec<DriverSandbox> {
        self.observe_all().await
    }

    /// Idempotent stop: terminate the process and mark the entry stopped.
    pub async fn stop_sandbox(&self, name: &str) -> Result<(), tonic::Status> {
        let mut entries = self.entries.lock().await;
        let id = Self::lookup_by_name(&entries, name)
            .ok_or_else(|| tonic::Status::not_found(format!("sandbox {name} not found")))?;
        let mut changed = None;
        if let Some(entry) = entries.get_mut(&id) {
            if let Some(pid) = entry.pid.take() {
                self.runner
                    .terminate(pid)
                    .await
                    .map_err(tonic::Status::internal)?;
            }
            if entry.state != SandboxState::Stopped {
                entry.state = SandboxState::Stopped;
                changed = Some(entry.observed());
            }
        }
        drop(entries);
        if let Some(snapshot) = changed {
            self.publish(snapshot);
        }
        Ok(())
    }

    /// Idempotent start: relaunch a stopped sandbox, reuse a running one.
    pub async fn start_sandbox(&self, name: &str) -> Result<(), tonic::Status> {
        let mut entries = self.entries.lock().await;
        let id = Self::lookup_by_name(&entries, name)
            .ok_or_else(|| tonic::Status::not_found(format!("sandbox {name} not found")))?;
        let changed = if let Some(entry) = entries.get_mut(&id)
            && entry.state == SandboxState::Stopped
        {
            // Restore the environment captured at create time; the
            // persisted session directory carries the workload state.
            let mut base = entry.base.clone();
            if let Some(spec) = base.spec.as_mut() {
                spec.environment.clone_from(&entry.spec_env);
            }
            let relaunch = SandboxEntry {
                base,
                state: SandboxState::Starting,
                pid: None,
                ..entry.clone()
            };
            let pid = self.launch(&relaunch).await?;
            entry.pid = Some(pid);
            entry.state = SandboxState::Running;
            Some(entry.observed())
        } else {
            None
        };
        drop(entries);
        if let Some(snapshot) = changed {
            self.publish(snapshot);
        }
        Ok(())
    }

    /// Idempotent delete: stop the workload, remove state, drop the entry.
    pub async fn delete_sandbox(
        &self,
        sandbox_id: &str,
        name: &str,
    ) -> Result<bool, tonic::Status> {
        let mut entries = self.entries.lock().await;
        let id = if sandbox_id.is_empty() {
            Self::lookup_by_name(&entries, name)
                .ok_or_else(|| tonic::Status::not_found(format!("sandbox {name} not found")))?
        } else {
            sandbox_id.to_string()
        };
        let Some(entry) = entries.remove(&id) else {
            return Ok(false);
        };
        if let Some(pid) = entry.pid {
            self.runner
                .terminate(pid)
                .await
                .map_err(tonic::Status::internal)?;
        }
        if entry.session_dir.exists()
            && let Err(error) = std::fs::remove_dir_all(&entry.session_dir)
        {
            warn!(sandbox = %name, %error, "failed to remove gvx session directory");
        }
        // Best-effort control-plane cleanup; absence of the binary must not
        // block deletion of driver-owned state.
        let _ = self
            .runner
            .control_status(&build_status_argv(&self.config, &entry.control_socket))
            .await;
        drop(entries);
        self.events
            .send(WatchSandboxesEvent {
                payload: Some(watch_sandboxes_event::Payload::Deleted(
                    WatchSandboxesDeletedEvent { sandbox_id: id },
                )),
            })
            .ok();
        Ok(true)
    }

    fn publish(&self, sandbox: DriverSandbox) {
        self.events
            .send(WatchSandboxesEvent {
                payload: Some(watch_sandboxes_event::Payload::Sandbox(
                    WatchSandboxesSandboxEvent {
                        sandbox: Some(sandbox),
                    },
                )),
            })
            .ok();
    }

    /// Subscribe to lifecycle observations.
    pub fn watch_sandboxes(&self) -> WatchStream {
        let receiver = self.events.subscribe();
        let stream = futures::stream::unfold(receiver, |mut receiver| async move {
            loop {
                match receiver.recv().await {
                    Ok(event) => return Some((Ok(event), receiver)),
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        });
        Box::pin(stream)
    }

    /// gvx sandboxes share no driver-owned workspace resource.
    pub fn ensure_workspace(&self) -> Result<(), tonic::Status> {
        Ok(())
    }

    pub fn delete_workspace(&self) -> Result<(), tonic::Status> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::CommandOutput;
    use async_trait::async_trait;
    use openshell_core::extension_protocol::{COMPUTE_SUSPEND_RESUME, has_capability};
    use openshell_core::proto::compute::v1::{
        DriverSandboxSpec, GpuResourceRequirements, ResourceRequirements,
    };
    use std::collections::HashSet;

    #[derive(Debug, Default)]
    struct FakeState {
        next_pid: u32,
        running: HashSet<u32>,
        spawns: usize,
        terminations: usize,
    }

    #[derive(Debug, Default)]
    struct FakeRunner {
        state: Arc<Mutex<FakeState>>,
    }

    #[async_trait]
    impl CommandRunner for FakeRunner {
        async fn spawn(&self, _request: &SpawnRequest) -> Result<u32, String> {
            let mut state = self.state.lock().await;
            state.next_pid += 1;
            let pid = state.next_pid;
            state.running.insert(pid);
            state.spawns += 1;
            Ok(pid)
        }

        async fn is_running(&self, pid: u32) -> bool {
            self.state.lock().await.running.contains(&pid)
        }

        async fn terminate(&self, pid: u32) -> Result<(), String> {
            let mut state = self.state.lock().await;
            state.running.remove(&pid);
            state.terminations += 1;
            Ok(())
        }

        async fn control_status(&self, _argv: &[String]) -> Result<CommandOutput, String> {
            Ok(CommandOutput::default())
        }
    }

    fn config() -> GvxComputeConfig {
        GvxComputeConfig {
            image: "C:/images/guest.tar".to_string(),
            ..Default::default()
        }
    }

    fn sandbox(id: &str, name: &str) -> DriverSandbox {
        DriverSandbox {
            id: id.to_string(),
            name: name.to_string(),
            spec: Some(DriverSandboxSpec::default()),
            ..Default::default()
        }
    }

    fn backend() -> (GvxComputeBackend, Arc<Mutex<FakeState>>) {
        let runner = Arc::new(FakeRunner::default());
        let state = Arc::clone(&runner.state);
        (
            GvxComputeBackend::with_runner("gw", config(), runner),
            state,
        )
    }

    fn ready_condition(sandbox: &DriverSandbox) -> &DriverCondition {
        &sandbox.status.as_ref().expect("status").conditions[0]
    }

    #[test]
    fn capabilities_declare_contract_without_suspend_or_self_readiness() {
        let (backend, _) = backend();
        let caps = backend.capabilities();
        assert_eq!(caps.driver_name, "gvx");
        assert_eq!(caps.default_image, "C:/images/guest.tar");
        assert!(!caps.supports_sandbox_authentication);
        assert!(!caps.driver_reports_runtime_readiness);
        assert!(!caps.gateway_manages_lifecycle);
        assert!(caps.resource_capabilities.is_none());
        assert_eq!(caps.rootfs_tar_max_bytes, 0);
        let extension = caps.extension.expect("extension");
        let version = extension.protocol_version.expect("protocol version");
        assert_eq!((version.major, version.minor), (1, 0));
        assert!(has_capability(
            &extension.supported_capabilities,
            "openshell.compute.contract"
        ));
        assert!(!has_capability(
            &extension.supported_capabilities,
            COMPUTE_SUSPEND_RESUME
        ));
    }

    #[tokio::test]
    async fn validation_rejects_unsupported_requests() {
        let (backend, _) = backend();
        let mut no_spec = sandbox("id", "name");
        no_spec.spec = None;
        assert_eq!(
            backend
                .validate_sandbox_create(&no_spec)
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );

        let mut gpu = sandbox("id", "name");
        gpu.spec.as_mut().unwrap().resource_requirements = Some(ResourceRequirements {
            gpu: Some(GpuResourceRequirements::default()),
        });
        assert_eq!(
            backend.validate_sandbox_create(&gpu).unwrap_err().code(),
            tonic::Code::InvalidArgument
        );

        let mut iso = sandbox("id", "name");
        iso.spec.as_mut().unwrap().isolation_backend =
            Some(openshell_core::proto::compute::v1::IsolationBackendRegistration::default());
        assert_eq!(
            backend.validate_sandbox_create(&iso).unwrap_err().code(),
            tonic::Code::Unimplemented
        );
    }

    #[tokio::test]
    async fn validation_requires_configured_image() {
        let runner = Arc::new(FakeRunner::default());
        let backend = GvxComputeBackend::with_runner("gw", GvxComputeConfig::default(), runner);
        let error = backend
            .validate_sandbox_create(&sandbox("id", "name"))
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn lifecycle_is_idempotent_and_reports_states() {
        let (backend, state) = backend();
        let sb = sandbox("id-1", "sandbox-one");

        backend.create_sandbox(&sb).await.expect("create");
        let got = backend
            .get_sandbox("sandbox-one", "id-1")
            .await
            .expect("get");
        assert_eq!(ready_condition(&got).reason, "GvxRunning");
        assert_eq!(state.lock().await.spawns, 1);
        assert_eq!(
            backend.create_sandbox(&sb).await.unwrap_err().code(),
            tonic::Code::AlreadyExists
        );

        backend.stop_sandbox("sandbox-one").await.expect("stop");
        let got = backend
            .get_sandbox("sandbox-one", "")
            .await
            .expect("get after stop");
        assert_eq!(ready_condition(&got).reason, "Stopped");
        backend
            .stop_sandbox("sandbox-one")
            .await
            .expect("stop is idempotent");
        assert_eq!(state.lock().await.terminations, 1);

        backend.start_sandbox("sandbox-one").await.expect("start");
        let got = backend
            .get_sandbox("sandbox-one", "")
            .await
            .expect("get after start");
        assert_eq!(ready_condition(&got).reason, "GvxRunning");
        backend
            .start_sandbox("sandbox-one")
            .await
            .expect("start is idempotent");
        assert_eq!(state.lock().await.spawns, 2);

        assert_eq!(backend.list_sandboxes().await.len(), 1);
        assert!(
            backend
                .delete_sandbox("id-1", "sandbox-one")
                .await
                .expect("delete")
        );
        assert!(
            !backend
                .delete_sandbox("id-1", "sandbox-one")
                .await
                .expect("delete again")
        );
        assert!(backend.list_sandboxes().await.is_empty());
    }

    #[tokio::test]
    async fn exited_process_is_observed_as_failed() {
        let (backend, state) = backend();
        backend
            .create_sandbox(&sandbox("id-2", "sandbox-two"))
            .await
            .expect("create");
        state.lock().await.running.clear();
        let got = backend.get_sandbox("sandbox-two", "").await.expect("get");
        assert_eq!(ready_condition(&got).reason, "GvxFailed");
    }

    #[tokio::test]
    async fn missing_sandbox_returns_not_found() {
        let (backend, _) = backend();
        assert_eq!(
            backend.stop_sandbox("missing").await.unwrap_err().code(),
            tonic::Code::NotFound
        );
        assert_eq!(
            backend.start_sandbox("missing").await.unwrap_err().code(),
            tonic::Code::NotFound
        );
        assert!(backend.get_sandbox("missing", "").await.is_none());
    }
}
