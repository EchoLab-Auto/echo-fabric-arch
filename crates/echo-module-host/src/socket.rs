//! socket 运输层：模块**自己 listen** 一个 unix socket，宿主连上去。
//!
//! ## 它解决什么
//!
//! stdio 是**独占**的：一个进程同时只能对宿主说一种协议。而模块协议
//! （4 字节 LE 长度前缀 + JSON）与 MCP 的 stdio 传输（按行 JSON-RPC）写进同一
//! 个 stdout 会互相污染。于是"既想做 EchoAgent 模块、又想做 MCP server"的进程
//! 必须拆成两个。
//!
//! socket 形态把**传输**与**协议**解耦：模块照旧讲模块协议的帧，只是载体换成
//! 一条 unix socket；它的 stdout 就可以留给别的协议（MCP / CLI 输出）。
//!
//! ```text
//! 宿主                                   模块进程
//! SocketTransport { socket: /run/…/x.sock }
//!   UnixStream::connect ──────────────▶  UnixListener::bind /run/…/x.sock
//!   frames::encode/decode（与 stdio 逐位一致）◀── serve_io(handler, read, write)
//! ```
//!
//! **帧层零新增**：编解码复用 [`crate::dylib`] 那套 [`crate::dylib::WriteState`] /
//! [`crate::dylib::ReadState`]（同一份状态机，第二个使用者，不是第三份拷贝）。
//! 模块侧也用现成的 `echo_module_sdk::serve_io`——它对"任意 AsyncRead +
//! AsyncWrite"都成立，**模块代码零改动**。
//!
//! ## 两种启动/连接约定
//!
//! | 行配置 | 语义 |
//! |---|---|
//! | `kind = "socket"` + `socket = "…"` + `command = "…"` | 宿主先 spawn 这个进程，再连它 listen 的 socket |
//! | `kind = "socket"` + `socket = "…"`（无 `command`） | **只连已有进程**（模块可以先起、宿主后起） |
//!
//! 就绪判定统一用**重试到握手预算耗尽**：socket 文件出现有延迟（模块要 `bind`
//! 完才算），所以连接失败不是立刻判死，而是在 `connect_budget` 内重试。
//! 这套预算与逐模块的 `handshake_timeout_ms` 是同一条纪律——「进程起来没有」
//! 的等待不该硬编码成 5 秒。
//!
//! ## 已知边界
//!
//! - **只管 unix**：Windows 需要 named pipe，是另一套实现（dylib 同理，框架
//!   本来就只有 unix）。
//! - **stale socket 不替模块清**：清了就等于替模块决定"那个文件是废弃的"，
//!   可能踩到另一个正在启动的实例。连接失败时把"文件存在但连不上"的观察写进
//!   错误信息，由人判断（通常是模块崩溃留下的）。
//! - **不强制 0600**：socket 权限由模块 `bind` 时决定（`$XDG_RUNTIME_DIR`
//!   天生就是 0700 目录）。

use std::ffi::OsString;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use tokio::net::UnixStream;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::api::{HostToModule, ModuleToHost};
use crate::dylib::{ReadState, WriteState};
use crate::stdio::{self, ResourceLimits};
use crate::transport::{ModuleConnection, ModuleSpec, Transport, TransportError};

/// 默认连接重试窗口：socket 文件从"进程起来"到"listen 就绪"之间的空窗。
///
/// 取值与 [`crate::supervisor`] 的握手超时同量级：它等的是"文件出现"，
/// 真正的协议握手还在后面（那一段有 `handshake_timeout_ms`）。
const DEFAULT_CONNECT_BUDGET: Duration = Duration::from_secs(5);

/// 重试间隔：短到不浪费整块预算，长到不把 CPU 打满。
const CONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// socket 运输层（每次 [`Transport::start`] 连一个模块自己 listen 的 socket）。
#[derive(Debug, Clone)]
pub struct SocketTransport {
    socket: PathBuf,
    /// `Some` = 先 spawn 这个可执行文件，再连它。`None` = 只连已有进程。
    program: Option<PathBuf>,
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    cwd: Option<PathBuf>,
    limits: ResourceLimits,
    connect_budget: Duration,
}

impl SocketTransport {
    /// 只连已有进程（不 spawn）。
    pub fn connect(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            program: None,
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
            limits: ResourceLimits::default(),
            connect_budget: DEFAULT_CONNECT_BUDGET,
        }
    }

    /// 先 spawn 再连（进程由本运输层负责关停）。
    pub fn spawn(socket: impl Into<PathBuf>, program: impl Into<PathBuf>) -> Self {
        Self {
            program: Some(program.into()),
            ..Self::connect(socket)
        }
    }

    /// 追加命令行参数（链式；仅对 spawn 模式有意义）。
    pub fn with_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// 追加一个子进程环境变量（宿主环境默认不继承，仅透传 `PATH`）。
    pub fn with_env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// 子进程工作目录。
    pub fn with_cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    /// 子进程资源限额（仅 spawn 模式）。
    pub fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    /// 连接重试窗口（缺省 5 秒）。
    pub fn with_connect_budget(mut self, budget: Duration) -> Self {
        self.connect_budget = budget;
        self
    }

    /// socket 路径。
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// 在 `budget` 内反复尝试连接，直到成功或预算耗尽。
    ///
    /// 预算耗尽的错误里带上"文件在不在"这一观察：**文件存在但连不上**几乎
    /// 总是模块崩溃留下的 stale socket（或者在 listen 前就退出了），与"文件
    /// 都没出现"（模块没起来 / 路径写错）是两种完全不同的排查方向。
    async fn connect_with_retry(&self) -> Result<UnixStream, TransportError> {
        let deadline = Instant::now() + self.connect_budget;
        let mut last;
        loop {
            match UnixStream::connect(&self.socket).await {
                Ok(stream) => return Ok(stream),
                Err(error) => {
                    last = Some(error.to_string());
                }
            }
            if Instant::now() >= deadline {
                let hint = if self.socket.exists() {
                    "socket 文件存在但连不上——通常是模块崩溃留下的 stale socket，\
                     或它还没 listen 就退出了"
                } else {
                    "socket 文件始终没出现——检查路径是否正确、模块是否真的在监听"
                };
                return Err(TransportError::Io(format!(
                    "connect {} failed within {:?}: {hint}（最后一次错误：{}）",
                    self.socket.display(),
                    self.connect_budget,
                    last.unwrap_or_else(|| "unknown".to_string())
                )));
            }
            tokio::time::sleep(CONNECT_RETRY_INTERVAL).await;
        }
    }
}

#[async_trait]
impl Transport for SocketTransport {
    async fn start(&self, _spec: ModuleSpec) -> Result<Box<dyn ModuleConnection>, TransportError> {
        // 1) 需要时先拉起进程。stdio 的 `command()` 组装（最小环境 / 进程组 /
        //    限额）在这里**复用**，不重新发明一遍——两种形态的子进程纪律必须
        //    一致，否则"同一个模块换个运输层就漏环境变量"这种差异没人解释得清。
        let child = match &self.program {
            Some(program) => {
                let mut command = stdio::module_command(
                    program,
                    &self.args,
                    &self.env,
                    self.cwd.as_deref(),
                    &self.limits,
                );
                Some(command.spawn().map_err(|error| {
                    TransportError::Io(format!("spawn {}: {error}", program.display()))
                })?)
            }
            None => None,
        };

        // 2) 连（带重试）。spawn 失败已经把 child 交给上面了；连接失败要把
        //    它收掉，否则会留一个不说话的孤儿进程。
        let stream = match self.connect_with_retry().await {
            Ok(stream) => stream,
            Err(error) => {
                if let Some(mut child) = child {
                    let _ = child.start_kill();
                }
                return Err(error);
            }
        };

        let (read_half, write_half) = stream.into_split();
        Ok(Box::new(SocketConnection {
            writer: Mutex::new(WriteState::new(write_half)),
            reader: Mutex::new(ReadState::new(read_half)),
            child: Mutex::new(child),
        }))
    }
}

/// 宿主侧 socket 连接：读写各一把锁 + 共享的帧状态机。
pub struct SocketConnection {
    writer: Mutex<WriteState>,
    reader: Mutex<ReadState>,
    /// spawn 模式下的子进程；`connect` 模式为 `None`（进程归别人管）。
    child: Mutex<Option<tokio::process::Child>>,
}

#[async_trait]
impl ModuleConnection for SocketConnection {
    async fn send(&self, msg: HostToModule) -> Result<(), TransportError> {
        self.writer.lock().await.write_frame(&msg).await
    }

    async fn recv(&self) -> Result<ModuleToHost, TransportError> {
        self.reader.lock().await.read_frame().await
    }

    /// 关停：有界地关写方向（模块读到 EOF 自行退出）→ 等子进程 → 超时强杀。
    ///
    /// `connect` 模式（没有子进程）只做前半段：**关 socket 就是全部能做
    /// 的事**，进程归它的启动者管（这与 dylib 的"没有可杀的对象"同构）。
    async fn shutdown(&self, deadline: Duration) -> Result<(), TransportError> {
        let started = Instant::now();
        // 拿不到写锁 = 有 send 卡在对端不读上；别等，直接进入等待阶段。
        if let Ok(mut writer) = tokio::time::timeout(deadline, self.writer.lock()).await {
            writer.close_write(deadline).await;
        }

        let Some(mut child) = self.child.lock().await.take() else {
            return Ok(());
        };
        let remaining = deadline.saturating_sub(started.elapsed());
        match tokio::time::timeout(remaining, child.wait()).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(TransportError::Io(format!("wait child: {error}"))),
            Err(_) => {
                // 排空超时：强杀 + 有界收尸（与 stdio 同一条纪律）。
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
                Err(TransportError::Timeout)
            }
        }
    }
}

impl Drop for SocketConnection {
    fn drop(&mut self) {
        // 不主动等子进程（drop 是同步的）。fd 由两个半句柄的 Drop 关闭，
        // 模块见到 EOF 后自行退出；`kill_on_drop(true)` 兜住不退出的那种。
        if let Ok(mut child) = self.child.try_lock() {
            drop(child.take());
        }
    }
}

/// spawn 模式是否支持（`StdUnixStream` 只用来在编译期确认平台是 unix）。
#[allow(dead_code)]
fn _assert_unix() -> Option<StdUnixStream> {
    None
}
