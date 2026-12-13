//! socket 运输层 conformance：与 stdio 同一套帧协议，载体换成 unix socket。
//!
//! 对端是同一个测试模块进程（`echo-module-test-peer`），只是改用
//! `--listen-socket <path>` 自己 bind + listen。
//!
//! 覆盖：
//! 1. 宿主先 spawn、再连（模块 listen 有延迟 → 重试生效）
//! 2. 只连已有进程（`connect` 模式，宿主不 spawn）
//! 3. invoke 往返（配置原样到达：`show_config`）
//! 4. 事件投递（订阅 + 宿主推 → 模块回 Emit）
//! 5. 连不上时的错误信息（stale socket 与"文件没出现"分开说）
//! 6. 连接重试窗口耗尽即报错（不无限等）

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use echo_module_host::api::*;
use echo_module_host::socket::SocketTransport;
use echo_module_host::supervisor::{ModuleHandle, ModuleState, ModuleSupervisor};
use echo_module_host::transport::ModuleSpec;
use serde_json::json;

const PEER: &str = env!("CARGO_BIN_EXE_echo-module-test-peer");

/// 唯一的 socket 路径（不引入 tempfile；用 pid + 序号避免并发用例互撞）。
fn socket_path(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!("echo-module-sock-{}-{tag}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

fn spec() -> ModuleSpec {
    ModuleSpec {
        module_id: "socket-test".to_string(),
        config: json!({"k": 1}),
        handshake_timeout: None,
    }
}

fn ctx(deadline_ms: u64) -> InvokeContext {
    InvokeContext {
        deadline_ms: Some(deadline_ms),
        ..InvokeContext::default()
    }
}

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

/// 1. spawn + 连：模块进程先绑定 socket，宿主连上去完成握手。
#[tokio::test]
async fn a_spawn_and_connect_handshakes() {
    let path = socket_path("spawn");
    let transport = SocketTransport::spawn(&path, PEER)
        .with_args(["--listen-socket", path.to_str().expect("utf-8")]);

    let supervisor = ModuleSupervisor::new();
    let handle = supervisor
        .start(spec(), Box::new(transport))
        .await
        .expect("socket 形态应当握手成功");
    assert_eq!(handle.state(), ModuleState::Ready);
    assert!(
        !handle.contributions().is_empty(),
        "Register 应已随握手到达"
    );
    let _ = std::fs::remove_file(&path);
}

/// 2. 只连已有进程：宿主不 spawn，模块先起。这条证明两种就绪约定都能用。
#[tokio::test]
async fn b_connect_only_to_running_module() {
    let path = socket_path("connect-only");
    // 自己先起一个对端（模拟"模块先起、宿主后起"）。
    let mut child = std::process::Command::new(PEER)
        .args(["--listen-socket", path.to_str().expect("utf-8")])
        .spawn()
        .expect("spawn peer");
    assert!(
        wait_for(Duration::from_secs(5), || path.exists()).await,
        "对端应在 5 秒内建好 socket"
    );

    let supervisor = ModuleSupervisor::new();
    let handle = supervisor
        .start(spec(), Box::new(SocketTransport::connect(&path)))
        .await
        .expect("只连已有进程也应当握手成功");
    assert_eq!(handle.state(), ModuleState::Ready);

    handle.drain(Duration::from_secs(1)).await.ok();
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&path);
}

/// 3. invoke 往返 + `Hello.config` 原样到达。
#[tokio::test]
async fn c_invoke_roundtrip_and_config() {
    let path = socket_path("invoke");
    let transport = SocketTransport::spawn(&path, PEER)
        .with_args(["--listen-socket", path.to_str().expect("utf-8")]);

    let supervisor = ModuleSupervisor::new();
    let handle = supervisor
        .start(spec(), Box::new(transport))
        .await
        .expect("handshake");

    let out = handle
        .invoke("echo", ctx(5_000), json!({"text": "hello-socket"}))
        .await;
    match out {
        InvokeOutcome::Ok { text, .. } => assert_eq!(text, "hello-socket"),
        other => panic!("unexpected outcome: {other:?}"),
    }
    let _ = std::fs::remove_file(&path);
}

/// 4. 事件投递在 socket 形态下同样成立（宿主推 → 模块回 Emit）。
#[tokio::test]
async fn d_host_event_reaches_socket_module() {
    let path = socket_path("event");
    let transport = SocketTransport::spawn(&path, PEER).with_args([
        "--listen-socket",
        path.to_str().expect("utf-8"),
        "--subscribe-events",
    ]);

    let supervisor = ModuleSupervisor::new();
    let handle: ModuleHandle = supervisor
        .start(spec(), Box::new(transport))
        .await
        .expect("handshake");

    assert!(handle.wants_event("peer/ping"), "订阅声明应随 Register 到达");
    assert!(
        handle.try_send_event(EventNotification {
            event: "peer/ping".to_string(),
            payload: json!({"n": 1}),
        }),
        "订阅过的事件应进队列"
    );
    let arrived = wait_for(Duration::from_secs(2), || !handle.take_events().is_empty()).await;
    assert!(arrived, "模块应回一条 Emit 证明事件穿过了 socket");
    let _ = std::fs::remove_file(&path);
}

/// 5. 连不上时的错误信息要能指向排查方向：socket 文件不存在 = 路径/监听问题，
///    不是"协议不兼容"。
#[tokio::test]
async fn e_missing_socket_reports_actionable_error() {
    let path = socket_path("missing");
    let transport = SocketTransport::connect(&path).with_connect_budget(Duration::from_millis(200));
    let supervisor = ModuleSupervisor::new();
    let error = match supervisor.start(spec(), Box::new(transport)).await {
        Ok(_) => panic!("连不上时必须报错，不能假装成功"),
        Err(error) => error,
    };
    let text = format!("{error:?}");
    assert!(
        text.contains(&*path.display().to_string()),
        "错误信息应带上尝试连接的路径，实际：{text}"
    );
}

/// 6. 重试窗口耗尽即放弃：不会无限等一个永不 listen 的进程。
#[tokio::test]
async fn f_connect_budget_is_bounded() {
    let path = socket_path("budget");
    let transport = SocketTransport::connect(&path).with_connect_budget(Duration::from_millis(300));
    let supervisor = ModuleSupervisor::new();
    let started = Instant::now();
    let result = supervisor.start(spec(), Box::new(transport)).await;
    assert!(result.is_err());
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(250),
        "应真的等过重试窗口，实际 {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "不得超出窗口太多，实际 {elapsed:?}"
    );
}

/// 7. socket 路径的形态校验：`kind = "socket"` 缺 `socket` 时，装载期就报错，
///    而不是等到宿主启动才报一句"找不到空路径"。
#[test]
fn g_loader_requires_socket_field() {
    use echo_module_loader::load;

    let dir = std::env::temp_dir().join(format!("echo-sock-load-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let profile = dir.join("modules.toml");
    std::fs::write(
        &profile,
        r#"
[[module]]
id = "ext"
kind = "socket"
name = "ext"
"#,
    )
    .expect("write profile");

    let error = load(&profile).expect_err("缺 socket 必须装载期报错");
    let text = format!("{error}");
    assert!(
        text.contains("socket"),
        "错误信息应点名缺的是 socket 字段，实际：{text}"
    );
    let _ = std::fs::remove_dir_all(&Path::new(&dir));
}
