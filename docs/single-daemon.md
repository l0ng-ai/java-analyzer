# 多窗口共享 java-analyzer（独立 daemon，传输层）

## 范围
本 PR 只做**传输层和进程生命周期**：`--shared` stdio↔Unix socket 代理、独立 `--daemon`
的启动与脱离进程组、实例锁与残留 socket 清理、最后一个客户端断开后的空闲退出。
每个窗口独立的 capabilities / `initializationOptions` / locale、根目录引用计数卸载、
共享引擎配置交接留给后续 PR。

不带 `--shared`（包括 `lsp`、`--daemon` 以外的现有子命令）时仍走原来的 stdio 路径，
行为不变；本 PR 的所有现有测试（149 条）保持通过。

## 使用
每个窗口让编辑器启动 `java-analyzer --shared`（`--shared` 只能配合 stdio LSP 使用）：

- 已有 daemon 时，该进程只是 stdio 与 Unix socket 之间的字节代理，不创建 `AnalysisHost`；
- 没有 daemon 时，先 `setsid` 并 `fork` 拉起脱离当前窗口进程组/会话的
  `java-analyzer --daemon`（stdio 全部指向 `/dev/null`），然后把自身变成代理；
- 所有窗口（包括第一个窗口）都通过 socket 接入 daemon，没有独占 stdio 的主客户端。

环境变量：

- `JAVA_ANALYZER_SOCKET`：daemon 的 Unix socket 路径，默认
  `/tmp/java-analyzer-daemon.sock`（测试或多实例隔离使用）。
- `JAVA_ANALYZER_IDLE_TIMEOUT_MS`：最后一个客户端断开后 daemon 保留已导入工程的
  空闲时长，默认 `30000` 毫秒；`0` 或非法值回退默认值。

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

## 已知限制
- 仅支持 Unix（`cfg(unix)`）；Windows 上 `--shared` / `--daemon` 会打一条警告日志并
  退回普通 stdio 模式，不会直接报错退出（本地只验证了 macOS 编译，未交叉编译 Windows）。
- 本 PR 的 daemon 使用默认 `Config`，来自每个窗口 `initialize` 的 `capabilities`、
  `initializationOptions` 和 `locale` 尚未按窗口保存/应用；后续会话路由 PR 再补。
  分享模式下所有窗口共享一个工作区根目录集合，暂不做根目录引用计数卸载与引擎配置交接。
- 空闲保留期内 daemon 仍占用已加载工程的内存，调小超时或等待超时即可释放。
- daemon 按用户全局 socket 共享，同一用户下不同项目/工作区的 `--shared` 窗口会连到
  同一个 daemon（测试可用 `JAVA_ANALYZER_SOCKET` 隔离）。

## 验证
- 单元/协议测试（`cargo test -p java-analyzer --bin java-analyzer`，149 passed）：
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

## 回滚
`--shared` 是显式参数；去掉窗口启动参数即可回到原来的每窗口 stdio 进程模式。若升级安装，
按部署流程恢复原有的 `java-analyzer-real` 二进制，并删除无运行 daemon 时残留的
`/tmp/java-analyzer-daemon.sock` 与 `.lock` 文件。
