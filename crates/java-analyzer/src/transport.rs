//! 多客户端传输层。
//!
//! 每个编辑器窗口都通过 stdin/stdout 启动一个本程序。为了让所有窗口共享一份
//! 分析状态（尤其是 JDK 索引），独立的 daemon 进程在 Unix socket 上监听
//! （不占用任何窗口的 stdio、也不在同一进程组/会话里），各窗口进程只把自己
//! stdin/stdout 上的字节原样转发给这个 socket（proxy）。第一个窗口发现没有
//! daemon 时用 `setsid` 拉起一个脱离自己进程组的 `--daemon` 子进程。
//!
//! daemon 为 socket 上的每条连接起一对读写线程：读线程把 LSP 消息转成
//! [`Inbound`] 送进主循环，写线程把主循环发给该客户端的消息按帧写回去。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(unix)]
use std::fs::OpenOptions;
#[cfg(unix)]
use std::io::{BufReader, BufWriter, Read as _, Write as _};
#[cfg(unix)]
use std::net::Shutdown;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use crossbeam_channel::unbounded;
use crossbeam_channel::Sender;
use lsp_server::Message;

/// 客户端编号。0 是 stdio 上的主连接，socket 上的连接从 1 开始编号。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClientId(pub u64);

/// 进入主循环的事件：转发的 LSP 消息，或某条连接已断开。
pub enum Inbound {
    /// 某条连接转发的 LSP 消息。
    Message(ClientId, Message),
    /// 某条连接已断开。
    Closed(ClientId),
}

/// 客户端编号到"发回该客户端"的通道的映射。
pub type ClientMap = Arc<Mutex<HashMap<ClientId, Sender<Message>>>>;

/// socket 文件名。权限控制到本人，临时目录在 macOS 上是每用户的。
/// 测试或多实例隔离可用 `JAVA_ANALYZER_SOCKET` 覆盖。
pub fn socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("JAVA_ANALYZER_SOCKET") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    // 默认固定放 /tmp，方便跨窗口（以及排查时）命中同一个文件
    PathBuf::from("/tmp/java-analyzer-daemon.sock")
}

#[cfg(unix)]
/// 进程退出时删掉 socket 文件，避免留下连不上的残骸。
pub struct SocketGuard(pub PathBuf);

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(unix)]
/// 立刻尝试连接一次；没有 daemon 时用于避免白等重试。
pub fn connect_once(path: &Path) -> std::io::Result<UnixStream> {
    UnixStream::connect(path)
}

#[cfg(unix)]
/// daemon 已经起来、但还没开始 accept 时，连接会得到 ECONNREFUSED；
/// 在竞态窗口里多试几次。
pub fn connect_retry(path: &PathBuf) -> std::io::Result<UnixStream> {
    let mut last = None;
    for _ in 0..120 {
        match UnixStream::connect(path) {
            Ok(stream) => return Ok(stream),
            Err(err) => last = Some(err),
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "java-analyzer daemon socket")
    }))
}

#[cfg(unix)]
/// 已有 daemon 时返回 `None`；否则清理残留 socket 并绑定一个新的监听 socket。
///
/// 用同目录下的 `.lock` 文件加 `flock`，避免多个窗口同时拉起 daemon 时互相删掉
/// 对方刚绑定的 socket。
pub fn bind_daemon(path: &Path) -> std::io::Result<Option<(UnixListener, std::fs::File)>> {
    let lock_path = path.with_extension("lock");
    if let Some(parent) = lock_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    // 用非阻塞加锁并在等待期间探测 socket：多个窗口同时拉起 daemon 时，
    // 输家看到已有 daemon 就立刻退出，不能一直阻塞到赢家空闲退出。
    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    loop {
        let rc = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() != std::io::ErrorKind::WouldBlock {
            return Err(err);
        }
        // 另一个 daemon 正持有锁；它若已经在监听就直接复用，绝不删它的 socket。
        if UnixStream::connect(path).is_ok() {
            return Ok(None);
        }
        if std::time::Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20));
    }
    // 再探一次：可能另一个 daemon 刚拿到锁并绑定好了 socket
    if UnixStream::connect(path).is_ok() {
        return Ok(None);
    }
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    // 返回锁文件句柄：调用方必须把它保留到 daemon 退出，否则 `flock` 会随 File
    // 被释放，别的窗口再拉起 daemon 时会删掉正在用的 socket。
    UnixListener::bind(path).map(|listener| Some((listener, lock)))
}

#[cfg(unix)]
/// 拉起一个完全脱离当前窗口进程组/会话的独立 daemon 进程。
///
/// `setsid` 让 daemon 不随窗口退出（编辑器关窗口时会向窗口的进程组发信号），
/// stdin/stdout/stderr 都重定向到 `/dev/null`，不占用窗口的 LSP 管道。
pub fn spawn_detached_daemon() -> anyhow::Result<()> {
    let exe = std::env::current_exe().map_err(anyhow::Error::from)?;
    let mut cmd = Command::new(exe);
    cmd.arg("--daemon");
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
    // SAFETY: `setsid` 是 async-signal-safe 的，在 fork 后 exec 前调用；
    // 失败时返回错误，子进程不会执行。
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    // 由后台线程回收；daemon 正常会存活到窗口全部退出之后
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(unix)]
/// 在 daemon 里为每条 socket 连接起接收线程，把消息汇入主循环。
pub fn spawn_accept(listener: UnixListener, inbound: Sender<Inbound>, clients: ClientMap) {
    thread::spawn(move || {
        let mut next = ClientId(1);
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let id = next;
            next.0 += 1;
            let inbound = inbound.clone();
            let clients = clients.clone();
            thread::spawn(move || socket_reader(stream, id, inbound, clients));
        }
    });
}

#[cfg(unix)]
/// 一条 socket 连接：写线程把发往该客户端的消息写回去，当前线程负责读。
fn socket_reader(stream: UnixStream, id: ClientId, inbound: Sender<Inbound>, clients: ClientMap) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let write_half = stream;
    let (out_tx, out_rx) = unbounded::<Message>();
    clients.lock().unwrap().insert(id, out_tx);

    let writer = thread::spawn(move || {
        let mut writer = BufWriter::new(write_half);
        for message in out_rx {
            if message.write(&mut writer).is_err() {
                break;
            }
            if writer.flush().is_err() {
                break;
            }
        }
        let _ = writer.get_ref().shutdown(Shutdown::Write);
    });

    let mut reader = BufReader::new(read_half);
    loop {
        match Message::read(&mut reader) {
            Ok(Some(message)) => {
                if inbound.send(Inbound::Message(id, message)).is_err() {
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    let _ = reader.get_ref().shutdown(Shutdown::Read);
    let _ = inbound.send(Inbound::Closed(id));
    clients.lock().unwrap().remove(&id);
    let _ = writer.join();
}

#[cfg(unix)]
/// proxy 模式：把 stdin/stdout 的字节原样接到 daemon 的 socket 上。
///
/// 不解析 LSP 帧：daemon 那一侧本来就是按帧读的，这里只搬字节。
pub fn run_proxy(stream: UnixStream) -> anyhow::Result<()> {
    let mut socket_in = stream.try_clone()?;
    let socket_out = stream;

    let up = thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut locked = stdin.lock();
        let _ = std::io::copy(&mut locked, &mut socket_in);
        let _ = socket_in.shutdown(Shutdown::Write);
    });

    let down = thread::spawn(move || {
        let stdout = std::io::stdout();
        let mut locked = stdout.lock();
        let mut reader = BufReader::new(socket_out);
        let mut buf = [0u8; 65536];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => {
                    // daemon 关闭：proxy 已无用，直接退出（不能只 break，否则会卡在 up.join）
                    eprintln!("[proxy] daemon 连接关闭，proxy 退出");
                    std::process::exit(0);
                }
                Ok(n) => {
                    if locked.write_all(&buf[..n]).is_err() || locked.flush().is_err() {
                        std::process::exit(0);
                    }
                }
            }
        }
    });

    let _ = up.join();
    let _ = down.join();
    Ok(())
}
