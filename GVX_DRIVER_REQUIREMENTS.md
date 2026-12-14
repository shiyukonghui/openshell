# OpenShell gvx compute driver — 实现需求（交接文档）

> 用途：交给新会话实现。本文区分「已验证事实」与「待定决策/建议」，实现者不得把建议当既定决定。
> 目标仓库：`F:\moonbitProject\openshell`（当前 checkout 只有 `main` 分支）。

## 1. 背景与已验证事实

用户场景：`freehand-console`（Rust+egui 调度器）经 OpenShell 网关管理沙箱，工作负载为 MoonBit native 产物 `freehand-mbt.exe`。当前底座是 WSL2 + Docker Desktop，新机器安装过重。已在 Windows 原生侧验证 gvx 可替代该底座：

- `rungvx v0.40.10002026120704`（windows-amd64，Go 1.27.5，cgo=0）可运行；`platform=whpx`，宿主 Build 26100。
- Docker Hub 从 Windows 直连超时；把 WSL 里已有的 `fmbprobe:latest` 用 `docker save` 导出为本地 OCI tar（33MB）后，用 `-image <tar> -pull never` 跑通。
- 已跑通 READY 终态的完整命令（端到端实测）：

```powershell
rungvx run -image <fmbprobe.tar> -pull never `
  -bin <freehand-mbt.exe> `          # 该文件经 file 核实是 ELF64 PIE，不是 PE
  -mount "type=bind,src=<session>,dst=/session" -w /session `
  -e TOKENPLUS_API_KEY -host-ca-certs `
  -- --session /session --task "Reply with the single word READY and nothing else."
```

输出：`{"kind":"result","status":"done","summary":"READY","model_calls":1}`；`result.md` 与 `.state/meta.json` 一致。密钥经宿主环境变量传入（`config.json` 只含变量名 `api_key_env`），测试目录内无明文落盘。

gvx 官方信息：单进程、无守护进程、无内核驱动；CLI `rungvx` + Go SDK `pkg/gvx`；支持 OCI 镜像与本地 ELF64；控制面 `-S/--control` 与子命令 `exec/status/stats/top/dmesg/events/pause/unpause/kill/stop/port add/mount add`；Windows 需 WHP 或 `--backend=systrap` + `-allow-unconfined-systrap`；SDK 是 Go，非 Rust。

## 2. 目标与非目标

**目标**：在 OpenShell 增加名为 `gvx` 的 compute driver，使网关可通过既有 `ComputeDriver` gRPC 契约创建/查询/停止/启动/删除 gvx 沙箱，从而让 `freehand-console` 零代码改动即可切换底座、去掉 WSL/Docker Desktop。

**非目标**：不重写 gvx；不把 Go SDK 链进 Rust（可先子进程驱动）；不在本次实现完整 OCI 镜像拉取/工具链兼容矩阵；不追求生产级安全认证。

## 3. 必须先定的三个决策（不要擅自替用户决定）

1. **驱动形态**：
   - A. 网关内建 Rust driver，直接 `std::process::Command` 驱动 `rungvx.exe`（最短路径；需解决 supervisor/boundary 如何进入 gvx）。
   - B. 网关拉起子进程 driver（沿用 docker/podman/vm 的 `driver-launcher` 模式），新增 `openshell-driver-gvx` 二进制，实现 `Launch`/`Configure`/`Deferred`。
   - C. 在 gvx guest 内实现完整 `IsolationBackend` + Sandbox Protocol（最完整、工作量最大）。
   建议从 A 或 B 起步，C 作为后续。
2. **目标平台**：Windows 原生是本次诉求（gvx 在 Windows 无需 WSL）；Linux 可顺带支持（gvx 在 Linux 也无需 root/hypervisor）。注意 Windows 上网关当前把 `docker/podman/vm/kubernetes` 注册为 `UnsupportedWindowsFactory`，只有 mxc 是真实实现且维护在 `windows` 分支。
3. **supervisor/boundary 归属**：OpenShell 沙箱的凭据注入、策略、网络代理由 `openshell-supervisor` + boundary 承担。gvx 里跑的必须是 OpenShell 的 sandbox boundary ELF（guest rootfs 中放 `openshell-sandbox`），而不是直接跑 `freehand-mbt.exe`。若选择「直接跑业务 ELF」则等于绕过网关安全模型，必须显式标注为实验性且不得宣称等价隔离。

## 4. 契约与接入点（源码已核实）

- `proto/compute_driver.proto`：`ComputeDriver` service 共 13 个 RPC — `GetCapabilities`、`AuthenticateSandbox`、`ValidateSandboxCreate`、`GetSandbox`、`ListSandboxes`、`CreateSandbox`、`StopSandbox`、`StartSandbox`、`SuspendSandbox`、`DeleteSandbox`、`WatchSandboxes`(stream)、`EnsureWorkspace`、`DeleteWorkspace`；另有可选 `ComputeDriverAppEndpoints`、`ComputeDriverConfigurationUpdates`。
- `crates/openshell-core/src/compute.rs`：`pub trait ComputeDriver: compute_driver_server::ComputeDriver`，附加可选的 `update_sandbox_configuration`（默认 `UNIMPLEMENTED`）。
- `crates/openshell-server/src/lib.rs`：`ComputeDriverFactory` 的 `validate_config(ComputeDriverConfigContext)` 必须确定、不得起进程/连 socket；`build(ComputeDriverBuildContext)` 返回 `ComputeDriverInstance::{InProcess, ManagedRemote}`；`context.driver_config::<T>()` 解析 `[openshell.drivers.<name>]`。
- `GetCapabilitiesResponse` 必填要点：`extension` 中声明 protocol 1.0 且 `supported_capabilities` 含 `openshell.compute.contract`；`driver_name`；`default_image`；`resource_capabilities`；`resource_admission_policy`；`rootfs_tar_staging_dir`/`rootfs_tar_max_bytes`（若支持 rootfs tar）。
- `crates/openshell-gateway/src/lib.rs`：`install_default_compute_drivers()` 用 `ComputeDriverRegistry::new()` + `ComputeDriverRegistration::new(name, priority, None, factory)` + `registry.install(...)`；Windows 下 `install_unsupported_windows_compute_drivers()` 列出不支持的驱动名。新增 gvx 必须同时处理这两处，避免 Windows 上被注册成 unsupported。
- `crates/openshell-gateway/src/{docker,podman,vm,launcher,local_driver}.rs`：仅 `all(not(windows), feature="driver-launcher")` 编译；`LocalDriver { name, drop_legacy_keys, retry_unavailable }` + `detect(context)`；driver 子进程拥有自己的 TOML 表，网关把其余 TOML 文本经 stdin 转发。
- `crates/openshell-driver-launch/src/lib.rs`：`Launch`/`Configure`/`Shutdown` 协议，`PROTOCOL_VERSION=1`，`Deferred` 在 `Configure` 成功前返回 `UNAVAILABLE`，`decode_configure_request` 限制 1MB。
- `proto/isolation_backend.proto`：EXPERIMENTAL；driver 需把 `gateway_id` 与 `launch_authentication` 中的 `verification_keys` 配置给 backend；supervisor 经认证端点连接；`Describe`/`OpenBoundary`/`SuspendBoundary` 等。

## 5. 实现分解（按阶段，含文件路径）

**阶段 0 — 决策与 spike（先做）**：确认第 3 节三个决策；在目标机器跑 gvx 能力探测（WHP / systrap）；确认 guest rootfs 中能放 `openshell-sandbox` ELF 且能与控制面连通。

**阶段 1 — 驱动骨架**：
1. 新增 crate `crates/openshell-driver-gvm/`（命名由实现者定，建议 `openshell-driver-gvx`）与 `src/lib.rs`、`src/grpc.rs`。
2. 实现 `ComputeDriverService`（`tonic`），`impl openshell_core::compute::ComputeDriver`（空实现即可，除非支持配置更新）。
3. 定义 `GvxComputeConfig`（默认 serde）：`rungvx_path`、`backend`、`image`/`rootfs_tar` 路径、`session_dir`、`extra_args` 等。
4. `GetCapabilities`：声明 protocol 1.0 + `openshell.compute.contract`；`supports_sandbox_authentication=false`；`driver_reports_runtime_readiness=false`（让网关等 supervisor）；**不要**声明 `openshell.compute.suspend-resume`（gvx 的 pause/unpause 不等价于 OpenShell 保留内存状态的 suspend）。
5. 网关注册：在 `crates/openshell-gateway/src/lib.rs` 增加 feature gate 与 factory；Windows 下不要落入 unsupported 列表；接入 telemetry category（`TelemetryComputeDriver::anonymous_category("gvx")`）。

**阶段 2 — 生命周期映射**（每个 RPC 都要有明确语义与错误码）：
- `CreateSandbox`：校验 spec；准备本地 OCI tar / rootfs；把 gateway-minted JWT 与 bootstrap 通过 bind mount 注入；启动 `rungvx run`（建议长驻 workload 以便 stop/start，如 boundary 或 `sleep infinity`）；记录 sandbox id → 进程/控制 socket 映射。
- `GetSandbox`/`ListSandboxes`/`WatchSandboxes`：从进程表 + 控制 socket `status` 生成 `DriverSandbox`/`DriverSandboxStatus`；Watch 用周期轮询或事件流。
- `StopSandbox`：发 SIGTERM/控制面 stop；`StartSandbox`：重新启动并复用持久化状态；两者必须幂等。
- `DeleteSandbox`：停止 + 清理 mount/volume/控制 socket，幂等。
- `SuspendSandbox`：**返回 `UNIMPLEMENTED`**，除非实现真正的 retained-state 交接。
- `EnsureWorkspace`/`DeleteWorkspace`：无共享资源时可直接成功；若用命名卷需按 workspace 前缀隔离。
- `AuthenticateSandbox`：返回 `UNIMPLEMENTED`（能力位为 false）。

**阶段 3 — 平台与构建**：
- `crates/openshell-gateway/Cargo.toml` 增加 `compute-driver-gvx` feature 与可选依赖；处理 Windows/Linux target gating（现有 `driver-launcher` 仅 non-windows，别照搬限制）。
- 根 `Cargo.toml` 的 `[workspace.dependencies]` 与 `members` 同步。
- `Cargo.lock` 更新；`cargo fmt` / `cargo clippy -- -D warnings` / `cargo test` 必须通过。

**阶段 4 — 测试与文档**：
- 离线单测：spec → rungvx argv 转换；能力声明；生命周期状态机；错误码；不调用真实模型 API、不起真实进程（可注入 CommandRunner trait）。
- 可选 E2E（`#[ignore]` 或独立脚本）：真实网关 + gvx + `freehand-mbt.exe` 跑出 READY；密钥只经环境变量；断言无明文落盘。
- 文档：新增 driver 配置示例（TOML）、capability 表、Known gaps（尤其隔离与 suspend 限制）。不修改 `prompt.md` 等模型可见内容（项目规则）。

## 6. 关键风险与未验证项

- gvx 与 OpenShell supervisor/boundary 的集成方式未验证：控制面转发、端口发布、凭据注入路径都需要 spike。直接跑业务 ELF 会绕过网关安全边界，只能标实验性。
- gvx 单进程、无守护进程，与 OpenShell 「running sandbox」模型的映射（长驻进程 vs 一次性 run）是设计难点。
- Docker Hub 在 Windows 不可达，镜像需预置为本地 OCI tar；生产化需解决镜像获取。
- gvx 项目仅 2 个月、版本 0.4x、Go SDK 非 Rust；syscall 兼容性未对 MoonBit native 产物做全量验证（只有 READY 冒烟通过）。
- WHP 需要管理员启用并重启；systrap 回退未验证。

## 7. 验收标准

1. `cargo build`/`cargo test`/clippy/fmt 全绿。
2. 网关以 `compute_driver = "gvx"` 启动，`GetCapabilities` 通过协议协商。
3. 通过 OpenShell SDK/CLI 可 create/list/get/stop/start/delete 一个 gvx 沙箱；无 WSL、无 Docker Desktop 守护进程。
4. 在 Windows 上用 `freehand-mbt.exe` + 本地 OCI tar 跑出 READY 终态，密钥不明文落盘。
5. 文档明确标注未实现/实验性的能力，不夸大隔离保证。

## 8. 参考

- gvx：<https://github.com/gfire-sigs/gvx> · <https://gvx.gfire.dev/> · CLI <https://gvx.gfire.dev/docs/cli> · SDK <https://pkg.go.dev/z.gfire.dev/gvx/pkg/gvx>
- 已验证的本地产物与会话：`F:\moonbitProject\gvx-test`、`F:\moonbitProject\freehand-mbt\docs\openshell-e2e.md`。
