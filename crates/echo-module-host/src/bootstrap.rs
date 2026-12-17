//! 启动封装：把 `modules.toml` 合成出的模块树翻译成宿主启动动作
//! （解耦计划 P3/P4）。
//!
//! 职责划分：
//! - [`launch_specs`]：从 [`echo_module_loader::LoadedTree`] 中筛选
//!   `enabled == true` 且**有外部产物**（`kind` 为 `stdio` 或 `dylib`）的条目，
//!   转成 [`LaunchSpec`]；builtin / wasm（非本运输层）与 disabled 条目连同
//!   原因进入第二个返回值（人可读，供日志 / 诊断）。
//! - [`start_modules`]：**best-effort** 逐个启动——单个模块失败（spawn 失败 /
//!   握手超时等）不阻断其余模块，失败记入 [`StartedModules::errors`]。
//! - [`start_from_file`]：`load(path)` + [`start_modules`] 一步到位。
//! - [`StartedModules::shutdown`]：统一排空。
//!
//! 工具 / 实例的**适配**（`RemoteTool` / `RemoteInstance`）在
//! `echo-module-adapter`：本 crate 领域中立，不引用 `echo-defs`。
//!
//! 语义要点：
//! - `config` 原样透传（[`ModuleSpec::config`] → `Hello.config`）；
//! - `env` 逐条注入（stdio 运输层默认不继承宿主环境，仅透传 `PATH`）；
//! - shutdown 对每个句柄 `drain(deadline)`，单点错误只记 debug 日志。

use std::collections::BTreeMap;
use std::path::Path;

use std::time::Duration;

use serde_json::Value;

use echo_module_loader::{EntryKind, LoadedTree};

use crate::dylib::DylibTransport;
use crate::socket::SocketTransport;
use crate::stdio::{ResourceLimits, StdioTransport};
use crate::supervisor::{ModuleHandle, ModuleSupervisor};
use crate::transport::{ModuleSpec, Transport};

/// 模块以什么运输层接入：独立产物跑在子进程里，还是插入本进程。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchKind {
    /// 独立可执行文件（`serve_stdio`）：有崩溃隔离，代价是每模块一个进程。
    Stdio,
    /// 动态库（`serve_fd_blocking`）：独立产物**且**同进程，没有崩溃隔离。
    Dylib,
    /// 独立进程 + **模块自己 listen 的 unix socket**（帧协议走 socket，
    /// stdout 留给模块自己讲别的协议，例如 MCP）。
    Socket,
}

/// 一个可启动的外部模块实例（由 `modules.toml` 的一个条目翻译而来）。
///
/// `PartialEq` 用于[对账](crate::reconcile)：两份 `LaunchSpec` 相等 = 这个
/// 条目没有变化，对账时原样跳过。
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchSpec {
    /// 宿主侧模块实例 id（Hello/Welcome 握手比对；同一棵树内唯一）。
    pub module_id: String,
    /// 运输层形态（由 `kind` 决定）。
    pub kind: LaunchKind,
    /// 启动产物路径：stdio 是可执行文件，dylib 是 `.so`，socket 形态是
    /// **可选**的（空串 = 只连已在运行的进程）。
    pub command: String,
    /// unix socket 路径（`kind = "socket"` 必有；其它形态为空）。
    pub socket: Option<String>,
    /// 追加命令行参数。
    pub args: Vec<String>,
    /// 注入子进程的环境变量（宿主环境默认不继承，仅透传 `PATH`）。
    pub env: BTreeMap<String, String>,
    /// 模块配置（原样进 [`ModuleSpec::config`]）。
    pub config: Value,
    /// 子进程资源限额（`modules.toml` 的 `[module.limits]`；None = 不限制）。
    pub limits: Option<echo_module_loader::ModuleLimits>,
    /// 握手总超时覆盖（`modules.toml` 的 `handshake_timeout_ms`；None = 默认）。
    pub handshake_timeout: Option<std::time::Duration>,
}

/// 从合成树中筛选可启动的外部模块实例（`stdio` 与 `dylib`）。
///
/// 返回 `(specs, skipped)`：`skipped` 是跳过原因（人可读），形如
/// `"websearch: kind builtin skipped"` / `"x: disabled"` /
/// `"y: stdio without command skipped"`。
///
/// 缺 `command` 不应出现（loader 已校验），如遇手工构造的树则跳过并记录。
pub fn launch_specs(tree: &LoadedTree) -> (Vec<LaunchSpec>, Vec<String>) {
    let mut specs = Vec::new();
    let mut skipped = Vec::new();
    for entry in &tree.entries {
        if !entry.enabled {
            skipped.push(format!("{}: disabled", entry.id));
            continue;
        }
        let kind = match entry.kind {
            EntryKind::Stdio => LaunchKind::Stdio,
            EntryKind::Dylib => LaunchKind::Dylib,
            EntryKind::Socket => LaunchKind::Socket,
            other => {
                skipped.push(format!("{}: kind {} skipped", entry.id, other.as_str()));
                continue;
            }
        };
        // socket 形态的 `command` 是可选的（不填 = 只连已有进程）；其余形态
        // 仍然必须有产物路径。
        let command_required = !matches!(entry.kind, EntryKind::Socket);
        let command = entry
            .command
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty());
        let Some(command) = command.or(if command_required { None } else { Some("") }) else {
            // 防御性分支：loader 校验过的树不会走到这里。
            skipped.push(format!(
                "{}: {} without command skipped",
                entry.id,
                entry.kind.as_str()
            ));
            continue;
        };
        specs.push(LaunchSpec {
            module_id: entry.id.clone(),
            kind,
            command: command.to_string(),
            socket: entry.socket.clone(),
            args: entry.args.clone(),
            env: entry.env.clone(),
            config: entry.config.clone(),
            limits: entry.limits,
            handshake_timeout: entry
                .handshake_timeout_ms
                .filter(|ms| *ms > 0)
                .map(std::time::Duration::from_millis),
        });
    }
    (specs, skipped)
}

/// 启动结果：成功握手的句柄 + 单点失败记录。
pub struct StartedModules {
    /// 成功完成握手的模块句柄（顺序与 `specs` 一致，失败的被跳过）。
    pub handles: Vec<ModuleHandle>,
    /// 启动失败的模块：`(module_id, 错误描述)`。
    pub errors: Vec<(String, String)>,
}

impl StartedModules {
    /// 逐个排空（`drain(deadline)`）；单点错误只记 debug 日志，不影响其余。
    pub async fn shutdown(&self, deadline: Duration) {
        for handle in &self.handles {
            if let Err(error) = handle.drain(deadline).await {
                tracing::debug!(
                    module = %handle.module_id(),
                    %error,
                    "module drain failed"
                );
            }
        }
    }
}

/// 配置侧限额（MiB / 秒的**人读单位**）→ 运行时限额（字节）。
///
/// 单位换算是刻意分开的：配置文件里人写 `memory_mb = 512`，运行时
/// `setrlimit` 要字节数——换算只在这一处发生，避免两套单位在各层漂移。
fn resource_limits(limits: echo_module_loader::ModuleLimits) -> ResourceLimits {
    const MIB: u64 = 1024 * 1024;
    ResourceLimits {
        cpu_seconds: limits.cpu_seconds,
        memory_bytes: limits.memory_mb.map(|mb| mb.saturating_mul(MIB)),
        file_size_bytes: limits.file_size_mb.map(|mb| mb.saturating_mul(MIB)),
        open_files: limits.open_files,
        processes: limits.processes,
    }
}

/// 一份 [`LaunchSpec`] → 握手用的 [`ModuleSpec`]（id + 配置 + 握手超时）。
pub(crate) fn module_spec(spec: &LaunchSpec) -> ModuleSpec {
    ModuleSpec {
        module_id: spec.module_id.clone(),
        config: spec.config.clone(),
        handshake_timeout: spec.handshake_timeout,
    }
}

/// 一份 [`LaunchSpec`] → 对应的运输层（stdio / socket / dylib）。
///
/// 启动与[对账](crate::reconcile)共用这一处构造，避免两套参数各自漂移。
pub(crate) fn build_transport(spec: &LaunchSpec) -> Box<dyn Transport> {
    match spec.kind {
        LaunchKind::Stdio => {
            let mut transport = StdioTransport::new(&spec.command).with_args(&spec.args);
            for (key, value) in &spec.env {
                transport = transport.with_env(key, value);
            }
            if let Some(limits) = spec.limits {
                transport = transport.with_limits(resource_limits(limits));
            }
            Box::new(transport)
        }
        LaunchKind::Socket => {
            // `command` 为空 = 只连已有进程（模块先起、宿主后起）。
            let socket = spec.socket.clone().unwrap_or_default();
            let mut transport = if spec.command.trim().is_empty() {
                SocketTransport::connect(&socket)
            } else {
                let spawned = SocketTransport::spawn(&socket, &spec.command).with_args(&spec.args);
                spec.env.iter().fold(spawned, |transport, (key, value)| {
                    transport.with_env(key, value)
                })
            };
            if let Some(limits) = spec.limits {
                transport = transport.with_limits(resource_limits(limits));
            }
            if let Some(timeout) = spec.handshake_timeout {
                // 连接重试窗口与握手预算同源：一个慢模块的"起来"和"应答"
                // 不该各有一套硬编码等待。
                transport = transport.with_connect_budget(timeout);
            }
            Box::new(transport)
        }
        LaunchKind::Dylib => {
            // `args` / `env` / `limits` 对 dylib 无意义：模块不是子进程，没有
            // 自己的命令行与环境，也没有可施加 rlimit 的独立进程。配置了也
            // 不报错（同一份配置要能在两种形态间切换），但要说出来——
            // 静默忽略会让人以为限额生效了。
            if !spec.args.is_empty() || !spec.env.is_empty() || spec.limits.is_some() {
                tracing::warn!(
                    module = %spec.module_id,
                    "dylib module ignores `args` / `env` / `[module.limits]` (it is not a process)"
                );
            }
            Box::new(DylibTransport::new(&spec.command))
        }
    }
}

/// 逐个启动（best-effort）：`start` 失败记录到 [`StartedModules::errors`]
/// 并继续启动其余模块。
///
/// 一次性启动入口（启动期用）。运行期改配置后的「与期望集看齐」走
/// [`ModuleSet::reconcile`](crate::reconcile::ModuleSet::reconcile)。
pub async fn start_modules(
    supervisor: &ModuleSupervisor,
    specs: Vec<LaunchSpec>,
) -> StartedModules {
    let mut handles = Vec::new();
    let mut errors = Vec::new();
    for spec in specs {
        match supervisor
            .start(module_spec(&spec), build_transport(&spec))
            .await
        {
            Ok(handle) => {
                tracing::info!(module = %handle.module_id(), "module started");
                handles.push(handle);
            }
            Err(error) => {
                tracing::warn!(module = %spec.module_id, %error, "module start failed");
                errors.push((spec.module_id, error.to_string()));
            }
        }
    }
    StartedModules { handles, errors }
}

/// `load(path)` 失败原样返回 [`echo_module_loader::LoadError`]；成功则
/// best-effort [`start_modules`]。
pub async fn start_from_file(
    path: &Path,
    supervisor: &ModuleSupervisor,
) -> Result<StartedModules, echo_module_loader::LoadError> {
    let tree = echo_module_loader::load(path)?;
    let (specs, _skipped) = launch_specs(&tree);
    Ok(start_modules(supervisor, specs).await)
}
