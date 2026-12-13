//! # echo-module-sdk — 模块侧运行时
//!
//! Phase 3 试点产物（见 `document/design/decoupling-plan.md`）：让模块二进制
//! **零样板**实现 [`echo_module_api`] 协议——实现 [`ModuleHandler`] 后调用
//! [`serve_stdio`]，SDK 负责：
//!
//! - **帧读写**：4 字节小端 `u32` 长度前缀 + JSON（与宿主
//!   `echo-module-host::stdio` 同一编码）；单帧上限 [`MAX_FRAME_BYTES`]，
//!   读侧以 `read_exact` 容忍分段到达；
//! - **握手**：`Hello` → 校验协议名 / 版本（[`echo_module_api::compatible`]）→
//!   `Welcome` + `Register`（[`ModuleHandler::contributions`]）+ `Ready`；
//!   不兼容时写 `Failed` 并以错误退出（模块 main 侧转 `exit(1)`）；
//! - **调用**：每个 `Invoke` 并发处理（各 spawn 一个任务），结果经内部 mpsc
//!   交由**单写者任务**串行写出——帧不会交错；
//! - **控制**：`Cancel` → [`ModuleHandler::on_cancel`]；`Drain` →
//!   [`ModuleHandler::on_drain`] 后等待在途调用完成并退出（0）；`Dispose` /
//!   stdin EOF → 中止在途任务并退出；
//! - **回呼**（P2）：`Ready` 后经 [`ModuleHandler::on_ready`] 交付
//!   [`HostClient`]，模块可随时向宿主注册的服务发起 `HostCall`
//!   （默认 30s 超时；连接断开时在途调用以 [`HostCallError::Closed`] 结束）。
//!
//! 最小模块：
//!
//! ```no_run
//! use echo_module_sdk::{
//!     async_trait, serve_stdio, Contribution, InvokeOutcome, InvokeRequest, ModuleHandler,
//! };
//!
//! struct MyModule;
//!
//! #[async_trait]
//! impl ModuleHandler for MyModule {
//!     fn contributions(&self) -> Vec<Contribution> {
//!         vec![]
//!     }
//!     async fn invoke(&self, _req: InvokeRequest) -> InvokeOutcome {
//!         InvokeOutcome::ok("ok")
//!     }
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     if let Err(e) = serve_stdio(MyModule).await {
//!         eprintln!("module exited: {e}");
//!         std::process::exit(1);
//!     }
//! }
//! ```
//!
//! 泛型核心 [`serve_io`] / [`serve_io_with`] 供测试 / 内嵌运输复用
//! （如 `tokio::io::duplex`）。
//!
//! ## 三种产物形态，同一份模块代码
//!
//! | 形态 | 入口 | 独立产物 | 崩溃隔离 |
//! |---|---|---|---|
//! | 独立进程 | [`serve_stdio`] | ✓ | ✓ |
//! | 编进宿主（builtin） | 直接构造 | ✗ | ✗ |
//! | 动态库 | [`serve_fd_blocking`]（cdylib 的 `echo_module_run`） | ✓ | ✗ |
//!
//! 三者跑的是**同一套协议**，所以模块作者只写一遍 [`ModuleHandler`]，形态由
//! 打包方式决定，不需要改代码。
//!
//! 约定：帧只走 stdout，模块自身的日志请走 stderr。

#![warn(missing_docs)]

#[cfg(unix)]
mod dylib_entry;
mod error;
mod frame;
mod serve;
#[cfg(test)]
mod tests;

pub use async_trait::async_trait;
#[cfg(unix)]
pub use dylib_entry::{serve_fd_blocking, EXIT_ERROR, EXIT_OK, EXIT_PANIC};
pub use echo_module_api;
pub use echo_module_api::{capabilities, Contribution, InvokeContext, InvokeOutcome};
pub use frame::MAX_FRAME_BYTES;
pub use serde_json;
pub use serve::{
    serve_io, serve_io_with, serve_stdio, serve_stdio_with, HostCallError, HostClient,
    DEFAULT_HOST_CALL_TIMEOUT,
};

use serde_json::Value;

/// 模块处理器：模块作者实现本 trait，[`serve_stdio`] 完成全部协议工作。
#[async_trait::async_trait]
pub trait ModuleHandler: Send + Sync + 'static {
    /// 接收宿主下发配置（`Hello.config`；`modules.toml [module.config]` 或
    /// 宿主组装的实例分配结果）。在 [`contributions`](Self::contributions)
    /// 之前调用一次；返回 `Err` = 拒绝启动（宿主收到 `Failed{invalid_config}`）。
    /// 缺省忽略配置。
    async fn configure(&self, _config: Value) -> Result<(), String> {
        Ok(())
    }

    /// 要注册的贡献集合（Hello 后经 `Register` 全量上报）。
    fn contributions(&self) -> Vec<Contribution>;

    /// 模块**自述身份**（可选；随 `Register.manifest` 上报）。
    ///
    /// 缺省 `None` = 由宿主按配置行合成一个最小身份（id + 命令 + 运输形态）。
    /// 那套合成够让面板显示一行，但**派生不了任何门控**：宿主的 persona 门控
    /// 读 `kind`，未登记的值 fail-closed 到进程级；包级启停读 `package`；
    /// 依赖排序读 `requires` / `provides`。
    ///
    /// 想做"宿主完全不知道这个模块"的独立产物，就在这里把自己的身份完整
    /// 报上去——`runtime` 与 `builtin` 不用填，那两个字段由宿主决定：
    ///
    /// ```no_run
    /// # use echo_module_api::protocol::ModuleManifestClaim;
    /// # use echo_module_sdk::{Contribution, InvokeOutcome, InvokeRequest, ModuleHandler};
    /// # struct M;
    /// # #[async_trait::async_trait]
    /// # impl ModuleHandler for M {
    /// # fn contributions(&self) -> Vec<Contribution> { vec![] }
    /// # async fn invoke(&self, _r: InvokeRequest) -> InvokeOutcome { unreachable!() }
    /// fn manifest_claim(&self) -> Option<ModuleManifestClaim> {
    ///     Some(
    ///         ModuleManifestClaim::new("acme.widget", "tool")
    ///             .with_name("小部件")
    ///             .with_package("acme.widget")
    ///             .with_requires(["acme.host.store"]),
    ///     )
    /// }
    /// # }
    /// ```
    fn manifest_claim(&self) -> Option<echo_module_api::ModuleManifestClaim> {
        None
    }

    /// 处理一次调用。
    ///
    /// SDK 已校验贡献名在 [`contributions`](Self::contributions) 之内；返回
    /// [`InvokeOutcome`] 即终结该 `call_id`（结果原样回发宿主）。
    async fn invoke(&self, req: InvokeRequest) -> InvokeOutcome;

    /// `Ready` 发出后的初始化完成通知（P2 新增；缺省空实现，老模块零改动）。
    ///
    /// SDK 在 `Welcome` + `Register` + `Ready` 入队后调用一次；模块借此保存
    /// [`HostClient`] 句柄，后续用它向宿主注册的服务发起回呼（`HostCall`）。
    /// 本方法在消息循环开始前被 await——如需在其中立即发起回呼，请自行
    /// spawn 到后台任务（直接 await 会等到读循环运行后才可能收到结果）。
    async fn on_ready(&self, _host: HostClient) {}

    /// `Cancel` 通知（尽力送达；对端可能已完成）。缺省空实现。
    async fn on_cancel(&self, _call_id: &str) {}

    /// `Drain` 排空通知（随后进程退出；`deadline_ms` 为宿主给定的排空期限）。
    /// 缺省空实现。
    async fn on_drain(&self, _deadline_ms: u64) {}

    /// 收到一条**宿主推来的事件**（已按 `subscribe` 过滤：只有声明过的名字
    /// 才会到这里）。
    ///
    /// 这是"宿主主动推"与"模块自己轮询"的分界：需要外部系统实时通知的模块
    /// （例如"有人 @ 了我这个 agent"），在这里拿到事件即可，不必把"等"
    /// 做成一个工具让模型自己去调。订阅声明走
    /// [`Contribution::Events`](echo_module_api::Contribution::Events)。
    ///
    /// 缺省空实现：不订阅的模块收不到任何事件，实现与否都不影响行为。
    /// 本方法**并发**处理——它不阻塞 `invoke`，`invoke` 也不阻塞它；实现里
    /// 要长耗时请自行 spawn，否则后续事件会排队。
    async fn on_event(&self, _event: echo_module_api::EventNotification) {}
}

/// 一次调用的请求（`Invoke` 消息的模块侧视图）。
#[derive(Debug, Clone, PartialEq)]
pub struct InvokeRequest {
    /// 调用 id（回发结果时原样带回）。
    pub call_id: String,
    /// 目标贡献名（工具名）。
    pub contribution: String,
    /// 调用上下文（会话归属等）。
    pub ctx: InvokeContext,
    /// 调用参数（JSON Schema 由贡献注册时声明）。
    pub payload: Value,
}

/// 模块自报 id：`ECHO_MODULE_ID`（非空时）否则 `"stdio-module"`。
pub fn module_id() -> String {
    match std::env::var("ECHO_MODULE_ID") {
        Ok(id) if !id.trim().is_empty() => id,
        _ => "stdio-module".to_string(),
    }
}

/// 服务选项（[`serve_stdio_with`] / [`serve_io_with`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeOptions {
    /// `Welcome` 自报模块 id。
    ///
    /// **缺省空串 = 回显宿主 Hello 的 `module_id`**（实例身份由宿主掌握，
    /// 模块零配置即可）；非空 = 显式覆盖（与宿主不一致会被宿主拒绝，
    /// 该检查用于抓配置错误）。`ECHO_MODULE_ID` 环境变量提供 `module_id()`
    /// 辅助值，供需要自主身份的模块使用。
    pub module_id: String,
    /// `Welcome` 能力列表；缺省 `["tools", "cancel", "host_call"]`（双方都声明才可用）。
    pub capabilities: Vec<String>,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            // 空 = 回显宿主 Hello 的 module_id（见字段文档）。
            module_id: String::new(),
            capabilities: vec![
                capabilities::SERVICES.to_string(),
                capabilities::CANCEL.to_string(),
                capabilities::HOST_CALL.to_string(),
            ],
        }
    }
}
