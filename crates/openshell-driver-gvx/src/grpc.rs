// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Thin tonic adapter: delegates to `GvxComputeBackend` and maps errors to
//! gRPC Status codes with explicit per-RPC semantics.

use crate::driver::{GvxComputeBackend, WatchStream};
use openshell_core::proto::compute::v1::{
    AuthenticateSandboxRequest, AuthenticateSandboxResponse, CreateSandboxRequest,
    CreateSandboxResponse, DeleteSandboxRequest, DeleteSandboxResponse, DeleteWorkspaceRequest,
    DeleteWorkspaceResponse, EnsureWorkspaceRequest, EnsureWorkspaceResponse,
    GetCapabilitiesRequest, GetCapabilitiesResponse, GetSandboxRequest, GetSandboxResponse,
    ListSandboxesRequest, ListSandboxesResponse, StartSandboxRequest, StartSandboxResponse,
    StopSandboxRequest, StopSandboxResponse, SuspendSandboxRequest, SuspendSandboxResponse,
    ValidateSandboxCreateRequest, ValidateSandboxCreateResponse, WatchSandboxesRequest,
    compute_driver_server::ComputeDriver,
};
use tonic::{Request, Response, Status};

#[derive(Debug)]
pub struct ComputeDriverService {
    backend: GvxComputeBackend,
}

impl ComputeDriverService {
    pub fn new(backend: GvxComputeBackend) -> Self {
        Self { backend }
    }
}

#[tonic::async_trait]
impl openshell_core::compute::ComputeDriver for ComputeDriverService {}

#[tonic::async_trait]
impl ComputeDriver for ComputeDriverService {
    async fn get_capabilities(
        &self,
        request: Request<GetCapabilitiesRequest>,
    ) -> Result<Response<GetCapabilitiesResponse>, Status> {
        let capabilities = self.backend.capabilities();
        openshell_core::extension_protocol::validate_gateway_metadata(
            openshell_core::extension_protocol::ExtensionFamily::Compute,
            "gvx",
            capabilities.extension.as_ref(),
            request.into_inner().gateway,
        )
        .map_err(|error| Status::failed_precondition(error.to_string()))?;
        Ok(Response::new(capabilities))
    }

    async fn authenticate_sandbox(
        &self,
        _request: Request<AuthenticateSandboxRequest>,
    ) -> Result<Response<AuthenticateSandboxResponse>, Status> {
        Err(Status::unimplemented(
            "the gvx driver does not authenticate sandbox credentials",
        ))
    }

    async fn validate_sandbox_create(
        &self,
        request: Request<ValidateSandboxCreateRequest>,
    ) -> Result<Response<ValidateSandboxCreateResponse>, Status> {
        let sandbox = request
            .into_inner()
            .sandbox
            .ok_or_else(|| Status::invalid_argument("sandbox is required"))?;
        self.backend.validate_sandbox_create(&sandbox)?;
        Ok(Response::new(ValidateSandboxCreateResponse {}))
    }

    async fn get_sandbox(
        &self,
        request: Request<GetSandboxRequest>,
    ) -> Result<Response<GetSandboxResponse>, Status> {
        let req = request.into_inner();
        if req.name.is_empty() {
            return Err(Status::invalid_argument("name is required"));
        }
        let sandbox = self
            .backend
            .get_sandbox(&req.name, &req.sandbox_id)
            .await
            .ok_or_else(|| Status::not_found(format!("sandbox {} not found", req.name)))?;
        Ok(Response::new(GetSandboxResponse {
            sandbox: Some(sandbox),
        }))
    }

    async fn list_sandboxes(
        &self,
        _request: Request<ListSandboxesRequest>,
    ) -> Result<Response<ListSandboxesResponse>, Status> {
        Ok(Response::new(ListSandboxesResponse {
            sandboxes: self.backend.list_sandboxes().await,
        }))
    }

    async fn create_sandbox(
        &self,
        request: Request<CreateSandboxRequest>,
    ) -> Result<Response<CreateSandboxResponse>, Status> {
        let sandbox = request
            .into_inner()
            .sandbox
            .ok_or_else(|| Status::invalid_argument("sandbox is required"))?;
        self.backend.create_sandbox(&sandbox).await?;
        Ok(Response::new(CreateSandboxResponse::default()))
    }

    async fn stop_sandbox(
        &self,
        request: Request<StopSandboxRequest>,
    ) -> Result<Response<StopSandboxResponse>, Status> {
        let req = request.into_inner();
        if req.name.is_empty() {
            return Err(Status::invalid_argument("name is required"));
        }
        self.backend.stop_sandbox(&req.name).await?;
        Ok(Response::new(StopSandboxResponse {}))
    }

    async fn start_sandbox(
        &self,
        request: Request<StartSandboxRequest>,
    ) -> Result<Response<StartSandboxResponse>, Status> {
        let req = request.into_inner();
        self.backend.start_sandbox(&req.name).await?;
        Ok(Response::new(StartSandboxResponse::default()))
    }

    async fn suspend_sandbox(
        &self,
        _request: Request<SuspendSandboxRequest>,
    ) -> Result<Response<SuspendSandboxResponse>, Status> {
        Err(Status::unimplemented(
            "the gvx driver does not support retained-state suspend/resume",
        ))
    }

    async fn delete_sandbox(
        &self,
        request: Request<DeleteSandboxRequest>,
    ) -> Result<Response<DeleteSandboxResponse>, Status> {
        let req = request.into_inner();
        let deleted = self
            .backend
            .delete_sandbox(&req.sandbox_id, &req.name)
            .await?;
        Ok(Response::new(DeleteSandboxResponse { deleted }))
    }

    type WatchSandboxesStream = WatchStream;

    async fn watch_sandboxes(
        &self,
        _request: Request<WatchSandboxesRequest>,
    ) -> Result<Response<Self::WatchSandboxesStream>, Status> {
        Ok(Response::new(self.backend.watch_sandboxes()))
    }

    async fn ensure_workspace(
        &self,
        _request: Request<EnsureWorkspaceRequest>,
    ) -> Result<Response<EnsureWorkspaceResponse>, Status> {
        self.backend.ensure_workspace()?;
        Ok(Response::new(EnsureWorkspaceResponse {}))
    }

    async fn delete_workspace(
        &self,
        _request: Request<DeleteWorkspaceRequest>,
    ) -> Result<Response<DeleteWorkspaceResponse>, Status> {
        self.backend.delete_workspace()?;
        Ok(Response::new(DeleteWorkspaceResponse {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GvxComputeConfig;
    use crate::driver::GvxComputeBackend;

    fn service() -> ComputeDriverService {
        ComputeDriverService::new(GvxComputeBackend::new(
            "gw",
            GvxComputeConfig {
                image: "C:/images/guest.tar".to_string(),
                ..Default::default()
            },
        ))
    }

    #[tokio::test]
    async fn suspend_is_unimplemented_without_retained_state() {
        let error = service()
            .suspend_sandbox(Request::new(SuspendSandboxRequest::default()))
            .await
            .expect_err("gvx does not implement retained-state suspend");
        assert_eq!(error.code(), tonic::Code::Unimplemented);
    }

    #[tokio::test]
    async fn authentication_is_not_supported() {
        let error = service()
            .authenticate_sandbox(Request::new(AuthenticateSandboxRequest::default()))
            .await
            .expect_err("gvx does not authenticate sandbox credentials");
        assert_eq!(error.code(), tonic::Code::Unimplemented);
    }

    #[tokio::test]
    async fn workspace_lifecycle_is_an_idempotent_no_op() {
        let service = service();
        service
            .ensure_workspace(Request::new(EnsureWorkspaceRequest::default()))
            .await
            .expect("ensure workspace");
        service
            .delete_workspace(Request::new(DeleteWorkspaceRequest::default()))
            .await
            .expect("delete workspace");
    }

    #[tokio::test]
    async fn get_requires_name() {
        let error = service()
            .get_sandbox(Request::new(GetSandboxRequest::default()))
            .await
            .expect_err("name is required");
        assert_eq!(error.code(), tonic::Code::InvalidArgument);
    }
}
