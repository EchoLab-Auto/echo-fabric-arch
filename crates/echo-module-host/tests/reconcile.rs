//! 模块集对账（[`ModuleSet::reconcile`]）conformance：
//!
//! 覆盖：
//! a. 新增条目启动；重复对账幂等（unchanged，不动任何进程）；
//! b. 只改 `config` → 热替换（`hot_replaces()` +1，新实例 `show_config` 回显新值）；
//! c. 改启动形态（`args`）→ 停旧起新（`restarted`，旧实例退出）；
//! d. 期望集里去掉条目 → 排空并移除（`stopped`，句柄没了）；
//! e. 启动失败（命令不存在）→ 报告 failed，下次对账带正确命令会重试并成功；
//! f. `hot_upgrade_config_changes = false` → 改配置也走停旧起新。
//!
//! 经 `env!("CARGO_BIN_EXE_echo-module-test-peer")` 使用测试对端。

use std::collections::BTreeMap;
use std::time::Duration;

use echo_module_host::api::*;
use echo_module_host::bootstrap::{LaunchKind, LaunchSpec};
use echo_module_host::reconcile::{ModuleSet, ReconcileAction, ReconcileOptions};
use echo_module_host::supervisor::{ModuleHandle, ModuleState};
use echo_module_host::ModuleSupervisor;
use serde_json::{json, Value};

const PEER: &str = env!("CARGO_BIN_EXE_echo-module-test-peer");

fn spec(id: &str, config: Value) -> LaunchSpec {
    LaunchSpec {
        module_id: id.to_string(),
        kind: LaunchKind::Stdio,
        command: PEER.to_string(),
        socket: None,
        args: Vec::new(),
        env: BTreeMap::new(),
        config,
        limits: None,
        handshake_timeout: None,
    }
}

fn options() -> ReconcileOptions {
    ReconcileOptions {
        drain_timeout: Duration::from_secs(5),
        ..ReconcileOptions::default()
    }
}

fn ctx(deadline_ms: u64) -> InvokeContext {
    InvokeContext {
        deadline_ms: Some(deadline_ms),
        ..InvokeContext::default()
    }
}

/// 经 `echo` 的 `show_config` 通道取当前实例握手时的 config。
async fn invoke_config(handle: &ModuleHandle) -> Value {
    let out = handle
        .invoke("echo", ctx(5_000), json!({"show_config": true}))
        .await;
    match out {
        InvokeOutcome::Ok { text, .. } => serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("config echo should be JSON: {text:?} ({e})")),
        other => panic!("expected Ok, got {other:?}"),
    }
}

#[tokio::test]
async fn a_start_new_then_reconcile_again_is_noop() {
    let mut set = ModuleSet::new(ModuleSupervisor::new());
    let desired = vec![spec("rec-a", json!({"k": 1}))];
    let report = set.reconcile(desired.clone(), &options()).await;
    assert_eq!(report.started, vec!["rec-a".to_string()]);
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(set.handles().len(), 1);
    let handle = set.handle("rec-a").expect("handle").clone();
    assert_eq!(invoke_config(&handle).await, json!({"k": 1}));

    // 同一份期望集再来一次：全 unchanged、无动作。
    let report = set.reconcile(desired, &options()).await;
    assert!(report.is_noop(), "{report:?}");
    assert_eq!(report.unchanged, vec!["rec-a".to_string()]);
    // 还是同一个实例（句柄代际没变、进程没被换）。
    assert_eq!(
        handle.generation(),
        set.handle("rec-a").unwrap().generation()
    );

    set.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn b_config_only_change_hot_upgrades() {
    let mut set = ModuleSet::new(ModuleSupervisor::new());
    let report = set
        .reconcile(vec![spec("rec-b", json!({"k": 1}))], &options())
        .await;
    assert_eq!(report.started, vec!["rec-b".to_string()]);
    let old = set.handle("rec-b").expect("handle").clone();
    assert_eq!(invoke_config(&old).await, json!({"k": 1}));

    let report = set
        .reconcile(vec![spec("rec-b", json!({"k": 2}))], &options())
        .await;
    assert_eq!(report.upgraded, vec!["rec-b".to_string()], "{report:?}");
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    let new = set.handle("rec-b").expect("handle").clone();
    assert_eq!(new.hot_replaces(), 1, "热替换计数 +1");
    assert_eq!(invoke_config(&new).await, json!({"k": 2}), "新实例接管");

    set.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn c_launch_shape_change_restarts() {
    let mut set = ModuleSet::new(ModuleSupervisor::new());
    let report = set
        .reconcile(vec![spec("rec-c", json!({"k": 1}))], &options())
        .await;
    assert_eq!(report.started, vec!["rec-c".to_string()]);
    let old = set.handle("rec-c").expect("handle").clone();
    assert_eq!(old.state(), ModuleState::Ready);

    // 改启动形态（args）→ 停旧起新（不是热替换）。
    let mut changed = spec("rec-c", json!({"k": 1}));
    changed.args = vec!["--split-frames".to_string()];
    let report = set.reconcile(vec![changed], &options()).await;
    assert_eq!(report.restarted, vec!["rec-c".to_string()], "{report:?}");
    assert!(report.upgraded.is_empty());
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    // 旧句柄已被排空（不再就绪），新句柄在服务且不是热替换。
    assert_ne!(old.state(), ModuleState::Ready);
    let new = set.handle("rec-c").expect("handle").clone();
    assert_eq!(new.state(), ModuleState::Ready);
    assert_eq!(new.hot_replaces(), 0, "停旧起新不走热替换计数");
    assert_eq!(invoke_config(&new).await, json!({"k": 1}));

    set.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn d_removed_from_desired_is_stopped() {
    let mut set = ModuleSet::new(ModuleSupervisor::new());
    set.reconcile(vec![spec("rec-d", json!({}))], &options())
        .await;
    assert!(set.handle("rec-d").is_some());

    let report = set.reconcile(Vec::new(), &options()).await;
    assert_eq!(report.stopped, vec!["rec-d".to_string()], "{report:?}");
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert!(set.handle("rec-d").is_none());
    assert!(set.handles().is_empty());

    set.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn e_start_failure_is_reported_and_retried_on_next_reconcile() {
    let mut set = ModuleSet::new(ModuleSupervisor::new());
    let mut bad = spec("rec-e", json!({}));
    bad.command = "/nonexistent/echo-module-peer".to_string();
    let report = set.reconcile(vec![bad], &options()).await;
    assert!(report.started.is_empty());
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(report.failed[0].module_id, "rec-e");
    assert_eq!(report.failed[0].action, ReconcileAction::Start);
    assert!(set.handle("rec-e").is_none());
    let errors = set.errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].0, "rec-e");

    // 下次对账带正确命令：重试并成功（不因上次失败而永久跳过）。
    let report = set
        .reconcile(vec![spec("rec-e", json!({}))], &options())
        .await;
    assert_eq!(report.started, vec!["rec-e".to_string()], "{report:?}");
    assert!(set.errors().is_empty());

    set.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn f_config_change_restarts_when_hot_upgrade_disabled() {
    let mut set = ModuleSet::new(ModuleSupervisor::new());
    set.reconcile(vec![spec("rec-f", json!({"k": 1}))], &options())
        .await;

    let opts = ReconcileOptions {
        drain_timeout: Duration::from_secs(5),
        hot_upgrade_config_changes: false,
        preserve_contributions: true,
    };
    let report = set
        .reconcile(vec![spec("rec-f", json!({"k": 2}))], &opts)
        .await;
    assert_eq!(report.restarted, vec!["rec-f".to_string()], "{report:?}");
    assert!(report.upgraded.is_empty());
    let handle = set.handle("rec-f").unwrap();
    assert_eq!(handle.hot_replaces(), 0, "走的是停旧起新，不是热替换");
    assert_eq!(invoke_config(handle).await, json!({"k": 2}));

    set.shutdown(Duration::from_secs(5)).await;
}
