//! 平台相关的共享 daemon IPC 接口。
//!
//! 所有 LSP 消息转发、客户端生命周期和 daemon 主循环都在平台无关的
//! `transport` / `global_state` 里。需要各平台自己实现的部分集中在这里：
//!
//! - 连接与监听：Unix 用用户私有的 Unix domain socket；Windows 需实现为只允许
//!   当前用户访问的命名管道（见 `Stream` / `Listener`）。
//! - 防止重复启动：Unix 用同目录 `.lock` 文件的 `flock`；Windows 用独占文件锁或
//!   命名互斥量（由 `bind_daemon` 返回的 `InstanceLock` 持有到 daemon 退出）。
//! - 脱离窗口进程：Unix 用 `setsid` + 二次 fork；Windows 由立即退出的中间进程
//!   拉起 daemon（`spawn_detached_daemon` / `prepare_daemon_process`），使编辑器关闭
//!   窗口时执行 `taskkill /T /F` 不会按父子关系杀掉 daemon。
//!
//! Unix 实现见 `unix` 模块；Windows 实现应提供同名类型和函数并在这里按平台
//! 重导出。共享代码只依赖下面的 `Stream` / `Listener` trait 和 `Endpoint`。
//!
//! 非 Unix 平台暂未接入共享 daemon，先保留这套接口，等 Windows 平台补全。
#![cfg_attr(not(unix), allow(dead_code))]

use std::io::{self, Read, Write};
use std::net::Shutdown;

/// 一条双向字节流：Unix domain socket 或 Windows 命名管道。
pub trait Stream: Read + Write + Send {
    /// 复制一个指向同一连接的句柄，用于拆成读线程和写线程。
    ///
    /// 返回的两个句柄必须支持同时读写：一个线程阻塞在读上时，另一个线程仍要能写入。
    /// Windows 实现需使用 overlapped I/O；同步命名管道句柄会让挂起的读阻碍写操作。
    fn try_clone(&self) -> io::Result<Box<dyn Stream>>;
    /// 关闭连接；允许直接关闭整条连接，用于向对端传递 EOF。
    ///
    /// Windows 命名管道不支持半关闭（只关写方向后继续读），实现可以忽略 `how` 并关闭
    /// 整条连接。共享代码不能依赖“关闭写方向后还能继续读”；当前调用点（proxy 的
    /// stdin 结束、daemon 的写线程结束）在调用时该方向的会话均已完成。
    fn shutdown(&self, how: Shutdown) -> io::Result<()>;
}

/// daemon 监听端。每次 `accept` 返回一条新的客户端连接。
pub trait Listener: Send {
    fn accept(&self) -> io::Result<Box<dyn Stream>>;
}

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;
