# 多窗口共享 java-analyzer（独立 daemon，传输层）

## 范围
本 PR 只做**传输层和进程生命周期**：`--shared` stdio↔Unix socket 代理、独立 `--daemon`
的启动与脱离进程组、实例锁与残留 socket 清理、最后一个客户端断开后的空闲退出。
每个窗口独立的 capabilities / `initializationOptions` / locale、根目录引用计数卸载、
共享引擎配置交接留给后续 PR。

平台相关部分集中在 `crates/java-analyzer/src/platform/`：`Stream` / `Listener` trait
（平台无关的双向连接和监听），以及 `endpoint`、`connect_once`、`connect_retry`、
`bind_daemon`、`spawn_detached_daemon`、`prepare_daemon_process` 等函数；Unix 实现在
`platform/unix.rs`，`transport` / `global_state` / `main` 不直接依赖 Unix 类型。Windows
实现按同一组类型/函数补齐即可，接口不要求 Unix socket。

不带 `--shared`（包括 `lsp`、`--daemon` 以外的现有子命令）时仍走原来的 stdio 路径，
行为不变；本 PR 的所有现有测试（149 条）保持通过。

## 使用
每个窗口让编辑器启动 `java-analyzer --shared`（`--shared` 只能配合 stdio LSP 使用）：

- 已有 daemon 时，该进程只是 stdio 与 Unix socket 之间的字节代理，不创建 `AnalysisHost`；
- 没有 daemon 时，先 `setsid` 并 `fork` 拉起脱离当前窗口进程组/会话的
  `java-analyzer --daemon`（stdio 全部指向 `/dev/null`），然后把自身变成代理；
- 所有窗口（包括第一个窗口）都通过 socket 接入 daemon，没有独占 stdio 的主客户端。

环境变量：

- `JAVA_ANALYZER_SOCKET`：daemon 的 Unix socket 路径（测试或多实例隔离使用）。默认放在
  当前用户私有目录：`$XDG_RUNTIME_DIR/java-analyzer/daemon.sock`（仅当该目录属于当前用户
  且权限为 0700），否则 `~/Library/Caches/java-analyzer/daemon.sock`（macOS）或
  `$XDG_CACHE_HOME/java-analyzer/daemon.sock`（Linux）。
- `JAVA_ANALYZER_IDLE_TIMEOUT_MS`：最后一个客户端断开后 daemon 保留已导入工程的
  空闲时长，默认 `30000` 毫秒；`0` 或非法值回退默认值。

## 安全边界
- socket 所在目录必须是当前用户独占的 0700 目录（拒绝符号链接、非本人所有、组/其他用户有
  权限的目录）；默认目录不存在时会以 0700 创建并复核。`JAVA_ANALYZER_SOCKET` 覆盖的路径
  同样校验其父目录，因此不能直接放到 `/tmp` 等共享目录，但可以放在自己 0700 的子目录。
- socket 与同目录的 `.lock` 文件都以 0600 创建；锁文件用 `O_NOFOLLOW` 打开，拒绝符号链接、
  非普通文件、非本人所有或组/其他用户可访问的锁文件。
- 重新绑定前只清理**当前用户拥有的 socket 文件**；同名普通文件、符号链接或他人文件一律
  拒绝替换并报错。daemon 退出时也只删除当前用户自己的 socket。
- 实例仍通过 `.lock` 的 `flock` 选主，输家在已有 daemon 时直接退出，不会删掉对方的 socket。

## 进程与清理
- daemon 在 `.lock` 文件上使用非阻塞 `flock` 选主；抢不到锁时若已有可连 socket
  就直接退出，不会阻塞等待锁，也不会删掉对方 socket。
- 拿到锁后先清理残留 socket 再 `bind`；退出时先由 `SocketGuard` 删除 socket，再释放
  实例锁，避免误删新 daemon 的 socket。
- 最后一个客户端断开后 daemon 不立即退出：主循环在空闲超时到点后退出并清理 socket；
  期间新窗口可重新接入同一个 daemon。
- 单个客户端的 `shutdown`/`exit` 只影响它自己：请求/响应按客户端路由，一个窗口
  退出不会拒绝或中断其他窗口正在处理的请求。根目录列表在共享会话中合并；窗口退出
  不会触发按根卸载。

## 平台接口与 Windows 待补部分
- 共享代码只依赖 `platform::Stream`（`Read + Write + Send`、`try_clone`、`shutdown`）
  和 `platform::Listener`（`accept`）；`transport::run_proxy` 只搬字节，LSP 帧解析在
  `transport::socket_reader`，`GlobalState` 不感知平台。
- 平台实现需提供：
  - `endpoint()`：当前用户私有的 IPC 端点且校验权限；`connect_once` / `connect_retry`。
  - `bind_daemon(&Endpoint)`：返回 `None` 表示已有 daemon；否则返回
    `(Box<dyn Listener>, InstanceLock)`，后者持有实例锁直到 daemon 退出。
  - `spawn_detached_daemon()`：从窗口进程拉起不共享窗口 stdio 的 daemon。
  - `prepare_daemon_process()`：`--daemon` 进程自身脱离编辑器进程树。
- Windows 实现需用仅允许当前用户的命名管道，独占文件锁或命名互斥量做实例锁，并用
  立即退出的中间进程拉起 daemon（使编辑器 `taskkill /T /F` 不会按父子进程树杀掉
  daemon）；目前**没有** Windows 实现和 Windows CI 验证，`--shared` / `--daemon` 在
  非 Unix 平台会打一条警告日志并退回普通 stdio 模式，不会直接报错退出。
- 本地只验证了 macOS 上的 Unix 实现（`cargo test -p java-analyzer` 全部通过）。

## 已知限制
- Unix 之外尚无共享 daemon 实现（见上节）；需要 Windows 的命名管道、实例锁、进程脱离
  实现及对应测试（包括 `taskkill /T /F`、断开/重连场景）。
- 本 PR 的 daemon 使用默认 `Config`，来自每个窗口 `initialize` 的 `capabilities`、
  `initializationOptions` 和 `locale` 尚未按窗口保存/应用；后续会话路由 PR 再补。
  分享模式下所有窗口共享一个工作区根目录集合，暂不做根目录引用计数卸载与引擎配置交接。
- 空闲保留期内 daemon 仍占用已加载工程的内存，调小超时或等待超时即可释放。
- 同一用户默认共享同一个 daemon：不同项目/工作区的 `--shared` 窗口会连到同一个 daemon
  （测试或多实例可用 `JAVA_ANALYZER_SOCKET` 指向另一个私有目录隔离）；不同用户各自使用
  自己的私有目录与 socket。

## 验证
- 单元/协议测试（`cargo test -p java-analyzer`，181 条全部通过：bind 157 条含 149 条既有
  测试和 8 条 `transport::tests` 安全/绑定单测，另有 `per_root_jdk` 20 条与下列集成测试）：
  - 两个客户端共用一个 daemon、共享工作区；
  - 一个客户端 `shutdown`/`exit` 后另一个客户端继续正常请求
    （`secondary_shutdown_does_not_affect_other_windows`、
    `primary_exit_keeps_shared_window_working`）；
  - 单客户端 `shutdown` 仍拒绝后续请求
    （`single_client_shutdown_still_rejects_later_requests`）；
  - 最后一个客户端断开后保留到空闲超时才退出
    （`daemon_stays_alive_until_idle_timeout_after_last_window_leaves`）；
  - 不带 `--shared` 的 stdio 模式既有测试全部通过。
- 真实进程集成测试（`cargo test -p java-analyzer --test detached_daemon`，1 passed）：
  第一个 `--shared` 窗口拉起独立 `--daemon`，daemon 脱离窗口进程组；对窗口进程组发
  `SIGKILL` 后 daemon 仍存活并服务新窗口；最后一个客户端断开后空闲超时退出并删除 socket。
- 安全回归（`cargo test -p java-analyzer --test transport_security`，3 passed）：
  默认 socket 落在用户私有目录且目录/文件权限为 0700/0600、空闲退出后清理 socket；
  `--shared` 拒绝 0755 目录和符号链接目录且不创建文件；覆盖路径同样校验父目录。

## 回滚
`--shared` 是显式参数；去掉窗口启动参数即可回到原来的每窗口 stdio 进程模式。若升级安装，
按部署流程恢复原有的 `java-analyzer-real` 二进制，并删除无运行 daemon 时残留的
`$XDG_RUNTIME_DIR/java-analyzer/` 或用户缓存目录下 `java-analyzer/` 中的 `daemon.sock`
与 `daemon.lock` 文件。
