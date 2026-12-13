//! stdio 运输层 conformance（Phase 2）：经 [`StdioTransport`] 复跑关键协议场景。
//!
//! 对端是独立测试模块进程（`src/bin/echo-module-test-peer.rs`，经
//! `env!("CARGO_BIN_EXE_echo-module-test-peer")` 定位）。
//!
//! 覆盖场景：
//! 1. 握手 + 注册（Welcome + Register + Ready，贡献 = echo 工具）
//! 2. invoke 往返（文本回显；无 `text` 键时回显整个 payload）
//! 3. 超时 → Cancel（hang 不回结果 → Error{code:"timeout"}；
//!    对端回 Emit `peer/cancel` 证明 Cancel 已送达子进程）
//! 4. 崩溃 → 自动重启（`{"crash": true}` → module_crashed → 重启后再次调用成功）
//! 5. Drain 排空（Drain → 对端回 Log 后退出 → Stopped）
//! 6. 停后调用报错（Error{code:"stopped"}）
//! 7. 运输层直测：Dispose → 对端退出 → recv / send 返回 Closed；shutdown 幂等
//! 8. 分段到达容忍（对端 `--split-frames` 逐 3 字节慢写）
//! 9. 最小环境 + `with_env` 注入（子进程仅见 PATH + 显式 tag）
//! 10. shutdown 超时强杀（对端 `--stay-alive` → start_kill，类比 SIGKILL）
//!
//! 说明：inproc 套件（`tests/conformance.rs`）的脚本化模块是进程内类型直连
//! （`InprocModule`），无法直接复用于子进程；本套件为独立最小版。
//! 「同一套用例参数化跑全部运输层」留待后续演进。

use std::time::{Duration, Instant};

use echo_module_host::api::*;
use echo_module_host::stdio::StdioTransport;
use echo_module_host::supervisor::{ModuleHandle, ModuleState, ModuleSupervisor};
use echo_module_host::transport::{ModuleConnection, ModuleSpec, Transport, TransportError};
use serde_json::{json, Value};

/// 测试对端二进制路径（cargo 注入；[[bin]] 见 Cargo.toml）。
const PEER: &str = env!("CARGO_BIN_EXE_echo-module-test-peer");

// ── 辅助 ────────────────────────────────────────────────────────────────────

fn peer() -> StdioTransport {
    StdioTransport::new(PEER)
}

fn spec() -> ModuleSpec {
    ModuleSpec {
        module_id: "stdio-test".to_string(),
        config: json!({"k": 1}),
        handshake_timeout: None,
    }
}

/// 测试用调用上下文（5s 上限，防止用例卡死；超时语义单独用例验证）。
fn ctx(deadline_ms: u64) -> InvokeContext {
    InvokeContext {
        deadline_ms: Some(deadline_ms),
        ..InvokeContext::default()
    }
}

/// 启动模块并断言握手成功。
async fn start_module(transport: StdioTransport) -> ModuleHandle {
    let supervisor = ModuleSupervisor::new();
    supervisor
        .start(spec(), Box::new(transport))
        .await
        .expect("handshake should succeed")
}

/// 以 10ms 步进轮询条件，最多 `timeout`。
async fn wait_for(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if cond() {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// 收集事件直到 `event` 出现或超时；返回已收集的全部事件。
async fn wait_events(
    handle: &ModuleHandle,
    event: &str,
    timeout: Duration,
) -> Vec<(String, Value)> {
    let mut collected: Vec<(String, Value)> = Vec::new();
    let found = wait_for(timeout, || {
        let batch = handle.take_events();
        let hit = batch.iter().any(|(name, _)| name == event);
        collected.extend(batch);
        hit
    })
    .await;
    assert!(
        found,
        "expected event {event:?} within {timeout:?}; got {collected:?}"
    );
    collected
}

/// 直连握手（不经 supervisor）：Hello → Welcome/Register/Ready，断言顺序与字段。
async fn handshake_direct(conn: &dyn ModuleConnection) {
    conn.send(HostToModule::Hello(Hello {
        protocol: PROTOCOL_NAME.to_string(),
        version: PROTOCOL_VERSION,
        module_id: "stdio-test".to_string(),
        config: json!({}),
    }))
    .await
    .expect("send hello");

    let mut welcomed = false;
    let mut registered = false;
    loop {
        match conn.recv().await.expect("handshake frame") {
            ModuleToHost::Welcome(welcome) => {
                assert_eq!(welcome.protocol, PROTOCOL_NAME);
                assert_eq!(welcome.version, PROTOCOL_VERSION);
                assert_eq!(welcome.module_id, "stdio-test");
                welcomed = true;
            }
            ModuleToHost::Register(register) => {
                assert_eq!(register.contributions.len(), 1);
                registered = true;
            }
            ModuleToHost::Ready => break,
            other => panic!("unexpected handshake message: {other:?}"),
        }
    }
    assert!(welcomed, "Welcome should precede Ready");
    assert!(registered, "Register should precede Ready");
}

// ── 场景 1–6：协议核心（经 ModuleSupervisor） ──────────────────────────────

/// 1. 握手 + 注册：Ready；贡献 = echo 工具。
#[tokio::test]
async fn a_handshake_registers_echo_contribution() {
    let handle = start_module(peer()).await;
    assert_eq!(handle.state(), ModuleState::Ready);

    let contributions = handle.contributions();
    assert_eq!(
        contributions.len(),
        1,
        "expected exactly one contribution: {contributions:?}"
    );
    // 贡献的分类是**对端（宿主）自己的词汇**，协议只透传——所以断言的是
    // "它被原样搬过来"，而不是某个具体枚举变体。
    match &contributions[0] {
        Contribution::Custom {
            kind,
            name,
            payload,
        } => {
            assert_eq!(kind, "host_defined");
            assert_eq!(name, "echo");
            assert_eq!(payload["description"], "回显 payload（stdio 测试模块）");
        }
        other => panic!("expected Custom(echo), got {other:?}"),
    }
    assert_eq!(contributions[0].target_name(), Some("echo"));
}

/// 2. invoke 往返：文本回显；payload 无 `text` 键时回显整个 payload。
#[tokio::test]
async fn b_invoke_roundtrip() {
    let handle = start_module(peer()).await;

    let out = handle
        .invoke("echo", ctx(5_000), json!({"text": "hello stdio"}))
        .await;
    assert_eq!(out, InvokeOutcome::ok("hello stdio"));

    let out = handle.invoke("echo", ctx(5_000), json!({"n": 7})).await;
    assert_eq!(out, InvokeOutcome::ok("{\"n\":7}"));
}

/// 3. 超时 → Cancel：hang 不回结果 → timeout；对端回 `peer/cancel` 证明取消送达。
#[tokio::test]
async fn c_timeout_sends_cancel_to_peer() {
    let handle = start_module(peer()).await;

    let t0 = Instant::now();
    let out = handle.invoke("echo", ctx(150), json!({"hang": true})).await;
    assert!(
        matches!(&out, InvokeOutcome::Error { code, .. } if code == "timeout"),
        "expected timeout, got {out:?}"
    );
    assert!(
        t0.elapsed() >= Duration::from_millis(140),
        "timeout returned too early: {:?}",
        t0.elapsed()
    );

    let events = wait_events(&handle, "peer/cancel", Duration::from_secs(3)).await;
    let payload = events
        .iter()
        .find(|(event, _)| event == "peer/cancel")
        .map(|(_, payload)| payload)
        .expect("peer/cancel event");
    assert_eq!(
        payload["call_id"], "stdio-test:1",
        "Cancel 应关联超时调用的 call_id"
    );
}

/// 4. 崩溃 → 自动重启：crash → module_crashed；重启后再次调用成功。
#[tokio::test]
async fn d_crash_restarts_module() {
    let handle = start_module(peer()).await;
    assert_eq!(handle.restarts(), 0);

    let crashed_at = Instant::now();
    let out = handle
        .invoke("echo", ctx(5_000), json!({"crash": true}))
        .await;
    assert!(
        matches!(&out, InvokeOutcome::Error { code, .. } if code == "module_crashed"),
        "expected module_crashed, got {out:?}"
    );

    assert!(
        wait_for(Duration::from_secs(10), || handle.restarts() == 1
            && handle.state() == ModuleState::Ready)
        .await,
        "module should restart to Ready; state={:?} restarts={}",
        handle.state(),
        handle.restarts()
    );
    assert!(
        crashed_at.elapsed() >= Duration::from_millis(150),
        "restart should wait for backoff (~200ms), took {:?}",
        crashed_at.elapsed()
    );

    let out = handle
        .invoke("echo", ctx(5_000), json!({"text": "again"}))
        .await;
    assert_eq!(
        out,
        InvokeOutcome::ok("again"),
        "restarted peer should serve invokes"
    );
}

/// 5. Drain 排空：drain() → Stopped（对端收 Drain 回 Log 后退出）。
#[tokio::test]
async fn e_drain_stops_module() {
    let handle = start_module(peer()).await;
    handle
        .drain(Duration::from_secs(3))
        .await
        .expect("drain should succeed");
    assert_eq!(handle.state(), ModuleState::Stopped);
}

/// 6. 停后调用报错：Stopped 状态 invoke → Error{code:"stopped"}。
#[tokio::test]
async fn f_invoke_after_stop_returns_error() {
    let handle = start_module(peer()).await;
    handle
        .drain(Duration::from_secs(3))
        .await
        .expect("drain ok");
    let out = handle.invoke("echo", ctx(5_000), json!({})).await;
    assert!(
        matches!(&out, InvokeOutcome::Error { code, .. } if code == "stopped"),
        "expected stopped, got {out:?}"
    );
}

// ── 场景 7–10：运输层直测与进程语义 ───────────────────────────────────────

/// 7. 运输层直测：Dispose → 对端退出 → recv / send 返回 Closed；shutdown 幂等。
#[tokio::test]
async fn g_transport_closed_after_peer_exit() {
    let transport = peer();
    let conn = transport.start(spec()).await.expect("start ok");
    handshake_direct(conn.as_ref()).await;

    conn.send(HostToModule::Dispose)
        .await
        .expect("send dispose");
    // 对端退出：先 recv 到 EOF（Closed），随后 send 也必为 Closed。
    assert!(
        matches!(conn.recv().await, Err(TransportError::Closed)),
        "recv after peer exit must be Closed"
    );
    assert!(
        matches!(
            conn.send(HostToModule::Dispose).await,
            Err(TransportError::Closed)
        ),
        "send after peer exit must be Closed"
    );

    // 子进程已退出：shutdown 等待 / 重复调用均安全。
    conn.shutdown(Duration::from_secs(2))
        .await
        .expect("shutdown ok");
    conn.shutdown(Duration::from_secs(2))
        .await
        .expect("shutdown idempotent");
}

/// 8. 分段到达：对端逐 3 字节慢写（--split-frames），握手 + invoke 仍正常。
#[tokio::test]
async fn h_split_frames_tolerated() {
    let transport = peer().with_args(["--split-frames"]);
    let handle = start_module(transport).await;

    let out = handle
        .invoke("echo", ctx(5_000), json!({"text": "segmented"}))
        .await;
    assert_eq!(out, InvokeOutcome::ok("segmented"));
    handle
        .drain(Duration::from_secs(5))
        .await
        .expect("drain ok");
}

/// 9. 最小环境 + with_env：子进程只见 PATH + 显式 tag，无宿主环境泄漏。
#[tokio::test]
async fn i_minimal_env_with_explicit_tag() {
    let transport = peer().with_env("ECHO_MODULE_TEST_PEER_TAG", "stdio-ok");
    let handle = start_module(transport).await;

    let events = wait_events(&handle, "peer/env", Duration::from_secs(3)).await;
    let payload = events
        .iter()
        .find(|(event, _)| event == "peer/env")
        .map(|(_, payload)| payload)
        .expect("peer/env event");
    assert_eq!(payload["tag"], "stdio-ok");
    assert_eq!(payload["has_path"], true, "PATH should be forwarded");
    let env_count = payload["env_count"].as_u64().expect("env_count number");
    assert!(
        env_count <= 2,
        "child env should contain only PATH + explicit tag, got {env_count} vars"
    );
}

/// 10. shutdown 超时强杀：对端无视 stdin EOF（--stay-alive）→
///     shutdown 超时 start_kill + wait（类比 SIGKILL）；重复调用幂等。
#[tokio::test]
async fn j_shutdown_timeout_kills_child() {
    let transport = peer().with_args(["--stay-alive"]);
    let conn = transport.start(spec()).await.expect("start ok");
    handshake_direct(conn.as_ref()).await;

    let t0 = Instant::now();
    let res = conn.shutdown(Duration::from_millis(250)).await;
    assert!(
        matches!(res, Err(TransportError::Timeout)),
        "expected Timeout, got {res:?}"
    );
    assert!(
        t0.elapsed() >= Duration::from_millis(240),
        "shutdown returned too early: {:?}",
        t0.elapsed()
    );

    // 强杀后对端已死：recv 观察 Closed；重复 shutdown 幂等。
    assert!(
        matches!(conn.recv().await, Err(TransportError::Closed)),
        "recv after kill must be Closed"
    );
    conn.shutdown(Duration::from_secs(1))
        .await
        .expect("second shutdown should be ok");
}

/// 11. 逐模块握手超时（`ModuleSpec::handshake_timeout`）：同一个慢对端，
///     收紧后判超时、放宽后挂上。
///
/// 两条断言必须成对：只测"放宽后成功"证明不了限制真的存在，只测"收紧后
/// 失败"也证明不了配置被读到。
#[tokio::test]
async fn k_per_module_handshake_timeout_rejects_slow_peer() {
    let slow = peer().with_args(["--handshake-delay-ms", "700"]);
    let mut tight = spec();
    tight.handshake_timeout = Some(Duration::from_millis(200));

    let supervisor = ModuleSupervisor::new();
    let t0 = Instant::now();
    let error = match supervisor.start(tight, Box::new(slow)).await {
        Ok(handle) => panic!("handshake must time out, got state {:?}", handle.state()),
        Err(e) => e,
    };
    assert!(
        matches!(error, TransportError::Timeout),
        "expected Timeout, got {error:?}"
    );
    assert!(
        t0.elapsed() < Duration::from_millis(700),
        "超时应在对端应答之前触发，实际 {:?}",
        t0.elapsed()
    );
}

/// 12. 同一个慢对端（700ms 应答），放开超时后照常挂上——证明失败原因确实是
///     超时值而不是对端本身有问题。
#[tokio::test]
async fn l_per_module_handshake_timeout_accepts_slow_peer_when_raised() {
    let slow = peer().with_args(["--handshake-delay-ms", "700"]);
    let mut wide = spec();
    wide.handshake_timeout = Some(Duration::from_millis(3000));

    let supervisor = ModuleSupervisor::new();
    let handle = supervisor
        .start(wide, Box::new(slow))
        .await
        .expect("放宽后应当握手成功");
    assert_eq!(handle.state(), ModuleState::Ready);
    assert!(
        !handle.contributions().is_empty(),
        "Register 应已到达（工具表来自同一次握手）"
    );
}

/// 13. 不配超时 = 默认值（5 秒），700ms 的慢对端照常挂上——证明新字段是
///     "可选覆盖"，不是"必须配"。
#[tokio::test]
async fn m_default_handshake_timeout_unchanged() {
    let slow = peer().with_args(["--handshake-delay-ms", "700"]);
    let supervisor = ModuleSupervisor::new();
    let handle = supervisor
        .start(spec(), Box::new(slow))
        .await
        .expect("默认 5 秒超时下 700ms 应答应成功");
    assert_eq!(handle.state(), ModuleState::Ready);
}

/// 14. 宿主 → 模块事件投递：订阅了 `peer/ping` 的模块收到 `Event` 帧，
///     并回一条 `Emit`——证明帧真的穿过了进程边界，不是只到 SDK 就丢了。
#[tokio::test]
async fn n_host_event_reaches_subscribed_stdio_module() {
    let transport = peer().with_args(["--subscribe-events"]);
    let handle = start_module(transport).await;

    assert!(handle.wants_event("peer/ping"), "订阅声明应随 Register 到达");
    assert!(!handle.wants_event("other"), "没订阅的名字不该判为想收");

    assert!(
        handle
            .send_event(EventNotification {
                event: "peer/ping".to_string(),
                payload: json!({ "n": 7 }),
            })
            .await,
        "订阅过的事件应当投出去"
    );

    let ok = wait_for(Duration::from_secs(2), || !handle.take_events().is_empty()).await;
    assert!(ok, "模块应在收到事件后回 Emit");
}

/// 15. 没订阅就不发：`send_event` 返回 false，且模块不会收到任何帧。
#[tokio::test]
async fn o_host_event_is_not_sent_without_subscription() {
    let handle = start_module(peer()).await;
    assert!(!handle.wants_event("peer/ping"));
    assert!(
        !handle
            .send_event(EventNotification {
                event: "peer/ping".to_string(),
                payload: json!({}),
            })
            .await,
        "未订阅的事件不该投递"
    );
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        handle.take_events().is_empty(),
        "未订阅时模块不该有任何回音"
    );
}

/// 16. 热路径版本 `try_send_event`：同步返回、投递任务负责写，事件照样到达。
#[tokio::test]
async fn p_try_send_event_is_non_blocking_and_delivered() {
    let handle = start_module(peer().with_args(["--subscribe-events"])).await;
    assert!(
        handle.try_send_event(EventNotification {
            event: "peer/ping".to_string(),
            payload: json!({ "via": "try_send" }),
        }),
        "订阅过的事件应进队列"
    );
    let ok = wait_for(Duration::from_secs(2), || !handle.take_events().is_empty()).await;
    assert!(ok, "投递任务应把队列里的事件写出去");
    assert_eq!(handle.dropped_host_events(), 0, "正常路径不该有丢弃");
}

/// 17. 队列满时的背压语义：丢新 + 计数，绝不阻塞调用方。
///
/// 对端 `--no-stdin-read` 在握手后停止读 stdin，投递任务会卡在管道写满上；
/// 之后灌入远超队列容量的事件，`try_send_event` 必须立刻返回而非挂住。
#[tokio::test]
async fn q_try_send_event_drops_new_when_queue_is_full() {
    let handle = start_module(peer().with_args([
        "--subscribe-events",
        "--no-stdin-read",
    ]))
    .await;

    let start = Instant::now();
    let mut accepted = 0;
    for index in 0..4000 {
        if handle.try_send_event(EventNotification {
            event: "peer/ping".to_string(),
            payload: json!({ "i": index, "padding": "x".repeat(512) }),
        }) {
            accepted += 1;
        }
    }
    // 4000 条 512B 事件远大于 64KiB 管道 + 256 容量，必然有丢弃。
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "try_send_event 不得阻塞调用方，实际 {:?}",
        start.elapsed()
    );
    assert!(
        accepted < 4000,
        "队列必然满过（否则背压用例没测到东西）"
    );
    assert!(
        handle.dropped_host_events() > 0,
        "丢弃要可观测"
    );
}
