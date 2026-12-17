//! 模块集**对账**（reconcile）：让运行中的模块进程集合与一份期望的
//! [`LaunchSpec`] 列表保持一致。
//!
//! [`bootstrap::start_modules`](crate::bootstrap::start_modules) 只在启动时
//! 把所有条目启动一遍——它没有「拿着新配置回来改现状」的入口。运行期改了
//! 配置、想不重启宿主就生效，需要的是**对账**：把新期望集与当前持有的句柄
//! 表比对，算出要启动 / 停止 / 热替换 / 重启的条目并逐条执行。
//!
//! ## 比对规则
//!
//! | 情形 | 动作 | 报告字段 |
//! |---|---|---|
//! | 期望里有、当前没有 | 启动 | [`ReconcileReport::started`] |
//! | 当前有、期望里没有 | 排空并移除 | [`ReconcileReport::stopped`] |
//! | 两边都有、[`LaunchSpec`] 完全相等、句柄在 | 跳过 | [`ReconcileReport::unchanged`] |
//! | 两边都有、只有 `config` 变了、且允许热替换 | 热替换（新实例握手成功才切流量） | [`ReconcileReport::upgraded`] |
//! | 两边都有、启动形态变了（`kind` / `command` / `socket` / `args` / `env` / `limits` / `handshake_timeout`）或不允许热替换 | 停旧起新 | [`ReconcileReport::restarted`] |
//! | 任一步失败 | 记下原因，继续其余条目 | [`ReconcileReport::failed`] |
//!
//! 之前启动失败的条目（没有句柄）在下次对账时**会再试**：对账的语义是「让
//! 现实向期望看齐」，失败不是终态。
//!
//! ## 执行顺序
//!
//! 一次对账按**先停（被删的）→ 再重启（换启动形态的）→ 再启动（新增 /
//! 上次失败的）→ 最后热替换（只改配置的）** 执行：先腾出名字与端口，再拉
//! 新的。停或重启失败不会中断其余条目。
//!
//! ## 失败时的现状
//!
//! - 热替换失败：旧实例继续服务（[`ModuleHandle::upgrade`] 的���失败保老」），
//!   记录里的 spec 仍是旧的那份——下次对账会再试一次；
//! - 重启 / 启动失败：该条目留在集合里（没有句柄）并记下错误，
//!   [`ModuleSet::errors`] 可读，下次对账重试；
//! - 排空失败：按 [`ModuleHandle::drain`] 的契约，`Err(Timeout)` 表示已强制
//!   结束，条目照旧移除。

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;

use crate::bootstrap::{build_transport, module_spec, LaunchSpec};
use crate::supervisor::{ModuleHandle, ModuleSupervisor};

/// 对账时发生了什么——失败记录里的动作标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileAction {
    /// 启动一个新条目（或重试之前启动失败的条目）。
    Start,
    /// 排空并移除一个不再需要的条目。
    Stop,
    /// 热替换（只改配置）。
    Upgrade,
    /// 停旧起新（启动形态变了，或不允许热替换）。
    Restart,
}

impl ReconcileAction {
    /// 线上 / 日志用的短名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Upgrade => "upgrade",
            Self::Restart => "restart",
        }
    }
}

/// 一条对账失败：哪个模块、哪一步、什么原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileFailure {
    /// 模块 id。
    pub module_id: String,
    /// 失败的那一步。
    pub action: ReconcileAction,
    /// 失败原因（原样来自 `ModuleHandle` / supervisor 的错误文本）。
    pub error: String,
}

/// 一次对账的结果（按类分组，都是模块 id）。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileReport {
    /// 新启动的（含上次启动失败、这次成功的）。
    pub started: Vec<String>,
    /// 排空并移除的。
    pub stopped: Vec<String>,
    /// 热替换成功的。
    pub upgraded: Vec<String>,
    /// 停旧起新成功的。
    pub restarted: Vec<String>,
    /// 完全没动的。
    pub unchanged: Vec<String>,
    /// 失败的（逐条带动作与原因）。
    pub failed: Vec<ReconcileFailure>,
}

impl ReconcileReport {
    /// 是否一处都没动（全是 unchanged 且无失败）。
    pub fn is_noop(&self) -> bool {
        self.started.is_empty()
            && self.stopped.is_empty()
            && self.upgraded.is_empty()
            && self.restarted.is_empty()
            && self.failed.is_empty()
    }
}

/// 对账策略。
#[derive(Debug, Clone)]
pub struct ReconcileOptions {
    /// 排空期限：停止 / 重启旧实例、热替换后旧实例的优雅退出预算。
    pub drain_timeout: Duration,
    /// 只有 `config` 变了时是否走热替换（`false` = 一律停旧起新）。
    pub hot_upgrade_config_changes: bool,
    /// 热替换是否要求新实例的贡献集与旧实例完全一致
    /// （[`ModuleHandle::upgrade_preserving_contributions`]）。
    ///
    /// 宿主若在启动期把贡献物化进自己的表（注册表条目等），贡献变化就必须
    /// 走宿主级重装配——这种情况下设 `true`：贡献不一样的替换会被拒，旧实例
    /// 继续服务。
    pub preserve_contributions: bool,
}

impl Default for ReconcileOptions {
    fn default() -> Self {
        Self {
            drain_timeout: Duration::from_secs(5),
            hot_upgrade_config_changes: true,
            preserve_contributions: true,
        }
    }
}

/// 一个受管条目：当前生效的启动规格 + 句柄（`None` = 尚未启动成功）。
#[derive(Clone)]
struct Managed {
    spec: LaunchSpec,
    handle: Option<ModuleHandle>,
    error: Option<String>,
}

/// 受管模块集：持有 supervisor 与每个条目的句柄，能按期望集对账。
///
/// 对账串行执行（`&mut self`）——同一时刻只能有一次对账；并发调用由调用方
/// 用锁 / 队列串行化。
pub struct ModuleSet {
    supervisor: ModuleSupervisor,
    modules: BTreeMap<String, Managed>,
}

impl ModuleSet {
    /// 以一个 supervisor 建空集（期望集由第一次 [`Self::reconcile`] 给出）。
    pub fn new(supervisor: ModuleSupervisor) -> Self {
        Self {
            supervisor,
            modules: BTreeMap::new(),
        }
    }

    /// 只读借用底层的 supervisor（需要拿 `host_services` 时用）。
    pub fn supervisor(&self) -> &ModuleSupervisor {
        &self.supervisor
    }

    /// 当前在跑的句柄（按 id 排序；启动失败的条目不在其中）。
    pub fn handles(&self) -> Vec<ModuleHandle> {
        self.modules
            .values()
            .filter_map(|managed| managed.handle.clone())
            .collect()
    }

    /// 按 id 取句柄（`None` = 不在集合里或没有句柄）。
    pub fn handle(&self, id: &str) -> Option<&ModuleHandle> {
        self.modules.get(id).and_then(|m| m.handle.as_ref())
    }

    /// 按 id 取当前生效的启动规格。
    pub fn spec(&self, id: &str) -> Option<&LaunchSpec> {
        self.modules.get(id).map(|m| &m.spec)
    }

    /// 集合里的全部 id（含启动失败、暂无句柄的）。
    pub fn ids(&self) -> Vec<String> {
        self.modules.keys().cloned().collect()
    }

    /// 启动失败的原因（id → 原因）。
    pub fn errors(&self) -> Vec<(String, String)> {
        self.modules
            .iter()
            .filter_map(|(id, m)| m.error.clone().map(|e| (id.clone(), e)))
            .collect()
    }

    /// 启动一个条目（内部用）：成功给句柄，失败给错误文本。
    async fn spawn(&self, spec: &LaunchSpec) -> Result<ModuleHandle, String> {
        self.supervisor
            .start(module_spec(spec), build_transport(spec))
            .await
            .map_err(|error| error.to_string())
    }

    /// 让集合适配期望集：逐条算出动作并执行（见模块文档「比对规则」）。
    ///
    /// `desired` 里同 id 重复时取最后一个（与配置合成「按 id 定位、整行替换」
    /// 同语义）。
    pub async fn reconcile(
        &mut self,
        desired: Vec<LaunchSpec>,
        options: &ReconcileOptions,
    ) -> ReconcileReport {
        let mut report = ReconcileReport::default();
        let desired: BTreeMap<String, LaunchSpec> = desired
            .into_iter()
            .map(|spec| (spec.module_id.clone(), spec))
            .collect();

        // ── 1) 先分类：只看现状与期望，不改任何东西 ──
        enum Plan {
            Stop,
            Start(LaunchSpec),
            Restart(LaunchSpec),
            Upgrade { config: Value },
            Unchanged,
        }
        let mut plans: BTreeMap<String, Plan> = BTreeMap::new();
        for (id, managed) in &self.modules {
            let Some(want) = desired.get(id) else {
                plans.insert(id.clone(), Plan::Stop);
                continue;
            };
            if managed.handle.is_none() {
                // 之前启动失败（或从未成功）：这次再试。
                plans.insert(id.clone(), Plan::Start(want.clone()));
                continue;
            }
            if &managed.spec == want {
                plans.insert(id.clone(), Plan::Unchanged);
            } else if same_launch_shape(&managed.spec, want) && options.hot_upgrade_config_changes {
                plans.insert(
                    id.clone(),
                    Plan::Upgrade {
                        config: want.config.clone(),
                    },
                );
            } else {
                plans.insert(id.clone(), Plan::Restart(want.clone()));
            }
        }
        for (id, want) in &desired {
            if !self.modules.contains_key(id) {
                plans.insert(id.clone(), Plan::Start(want.clone()));
            }
        }

        // ── 2) 停（被删的）──
        for (id, plan) in &plans {
            if !matches!(plan, Plan::Stop) {
                continue;
            }
            let Some(managed) = self.modules.remove(id) else {
                continue;
            };
            match managed.handle {
                Some(handle) => match handle.drain(options.drain_timeout).await {
                    Ok(()) => report.stopped.push(id.clone()),
                    Err(error) => {
                        // `drain` 超时即已强制结束：进程不在了，条目照旧移除，
                        // 只是没能优雅收尾，如实记一笔。
                        report.failed.push(ReconcileFailure {
                            module_id: id.clone(),
                            action: ReconcileAction::Stop,
                            error: error.to_string(),
                        });
                    }
                },
                None => report.stopped.push(id.clone()),
            }
        }

        // ── 3) 重启（启动形态变了 / 不允许热替换）──
        for (id, plan) in &plans {
            let Plan::Restart(want) = plan else { continue };
            if let Some(managed) = self.modules.get_mut(id) {
                if let Some(handle) = managed.handle.take() {
                    if let Err(error) = handle.drain(options.drain_timeout).await {
                        tracing::warn!(
                            module = %id,
                            %error,
                            "old instance drain reported an error during restart; continuing"
                        );
                    }
                }
            }
            match self.spawn(want).await {
                Ok(handle) => {
                    self.record_started(id, want, handle);
                    report.restarted.push(id.clone());
                }
                Err(error) => {
                    self.record_failed(id, want, &error);
                    report.failed.push(ReconcileFailure {
                        module_id: id.clone(),
                        action: ReconcileAction::Restart,
                        error,
                    });
                }
            }
        }

        // ── 4) 启动（新增 / 上次失败的）──
        for (id, plan) in &plans {
            let Plan::Start(want) = plan else { continue };
            match self.spawn(want).await {
                Ok(handle) => {
                    self.record_started(id, want, handle);
                    report.started.push(id.clone());
                }
                Err(error) => {
                    self.record_failed(id, want, &error);
                    report.failed.push(ReconcileFailure {
                        module_id: id.clone(),
                        action: ReconcileAction::Start,
                        error,
                    });
                }
            }
        }

        // ── 5) 热替换（只改配置）──
        for (id, plan) in &plans {
            let Plan::Upgrade { config } = plan else {
                continue;
            };
            let Some(managed) = self.modules.get(id) else {
                continue;
            };
            let Some(handle) = managed.handle.as_ref() else {
                continue;
            };
            let outcome = if options.preserve_contributions {
                handle
                    .upgrade_preserving_contributions(config.clone(), options.drain_timeout)
                    .await
            } else {
                handle.upgrade(config.clone(), options.drain_timeout).await
            };
            match outcome {
                Ok(()) => {
                    if let Some(managed) = self.modules.get_mut(id) {
                        managed.spec.config = config.clone();
                        managed.error = None;
                    }
                    report.upgraded.push(id.clone());
                }
                Err(error) => {
                    // 失败保老：句柄与已生效的 spec 都不动，下次对账会再试。
                    report.failed.push(ReconcileFailure {
                        module_id: id.clone(),
                        action: ReconcileAction::Upgrade,
                        error: error.to_string(),
                    });
                }
            }
        }

        for (id, plan) in plans {
            if matches!(plan, Plan::Unchanged) {
                report.unchanged.push(id);
            }
        }
        report
    }

    /// 记账：启动成功（覆盖旧记录，清掉错误）。
    fn record_started(&mut self, id: &str, spec: &LaunchSpec, handle: ModuleHandle) {
        self.modules.insert(
            id.to_string(),
            Managed {
                spec: spec.clone(),
                handle: Some(handle),
                error: None,
            },
        );
    }

    /// 记账：启动失败（保留该条目，下次对账重试）。
    fn record_failed(&mut self, id: &str, spec: &LaunchSpec, error: &str) {
        self.modules.insert(
            id.to_string(),
            Managed {
                spec: spec.clone(),
                handle: None,
                error: Some(error.to_string()),
            },
        );
    }

    /// 排空全部句柄并清空集合（宿主关停时用；不可再对账）。
    pub async fn shutdown(&mut self, deadline: Duration) {
        let modules = std::mem::take(&mut self.modules);
        for (id, managed) in modules {
            if let Some(handle) = managed.handle {
                if let Err(error) = handle.drain(deadline).await {
                    tracing::debug!(module = %id, %error, "module drain failed");
                }
            }
        }
    }
}

/// 两份 [`LaunchSpec`] 的**启动形态**是否一致（除 `config` 外的字段全相等）。
///
/// 一致 → 只有配置变了 → 可以热替换；不一致 → 必须停旧起新。
fn same_launch_shape(a: &LaunchSpec, b: &LaunchSpec) -> bool {
    a.module_id == b.module_id
        && a.kind == b.kind
        && a.command == b.command
        && a.socket == b.socket
        && a.args == b.args
        && a.env == b.env
        && a.limits == b.limits
        && a.handshake_timeout == b.handshake_timeout
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(id: &str, config: Value) -> LaunchSpec {
        LaunchSpec {
            module_id: id.to_string(),
            kind: crate::bootstrap::LaunchKind::Stdio,
            command: "/bin/true".to_string(),
            socket: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            config,
            limits: None,
            handshake_timeout: None,
        }
    }

    #[test]
    fn same_shape_ignores_only_config() {
        let a = spec("x", serde_json::json!({"k": 1}));
        let b = spec("x", serde_json::json!({"k": 2}));
        assert!(same_launch_shape(&a, &b));
        let mut c = spec("x", serde_json::json!({"k": 1}));
        c.args = vec!["--verbose".into()];
        assert!(!same_launch_shape(&a, &c));
        let mut d = spec("x", serde_json::json!({"k": 1}));
        d.handshake_timeout = Some(Duration::from_secs(9));
        assert!(!same_launch_shape(&a, &d));
    }

    #[test]
    fn empty_report_is_noop() {
        assert!(ReconcileReport::default().is_noop());
        let report = ReconcileReport {
            unchanged: vec!["a".into()],
            ..Default::default()
        };
        assert!(report.is_noop());
        let report = ReconcileReport {
            started: vec!["a".into()],
            ..Default::default()
        };
        assert!(!report.is_noop());
    }
}
