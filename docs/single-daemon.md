# Shared multi-window java-analyzer (standalone daemon, transport layer)

## Scope
This PR implements only the **transport layer and process lifecycle**: the `--shared`
stdio-to-Unix-socket proxy, starting and detaching the standalone `--daemon`, the instance
lock and stale-socket cleanup, and idle exit after the last client disconnects. Per-window
capabilities / `initializationOptions` / locale, reference-counted root unloading, and
shared engine configuration handoff are left to the follow-up session-routing PR.

Platform-specific code is confined to `crates/java-analyzer/src/platform/`: the `Stream` /
`Listener` traits (platform-independent bidirectional connections and listeners), plus
`endpoint`, `connect_once`, `connect_retry`, `bind_daemon`, `spawn_detached_daemon`, and
`prepare_daemon_process`. The Unix implementation lives in `platform/unix.rs`; `transport`,
`global_state`, and `main` do not depend on Unix types directly. A Windows implementation
only needs to provide the same types and functions; the interface does not require Unix
sockets.

Without `--shared` (including `lsp` and existing subcommands other than `--daemon`), the
original stdio path is used and behavior is unchanged; all pre-existing tests continue to
pass.

## Usage
The editor starts `java-analyzer --shared` for each window (`--shared` is only valid with
stdio LSP):

- If a daemon is already running, the process is only a byte proxy between stdio and the
  Unix socket; it does not create an `AnalysisHost`.
- If no daemon is running, the process first starts `java-analyzer --daemon` with `setsid`
  and `fork`, so the daemon leaves the window's process group and session (its stdio is
  connected to `/dev/null`), and then turns itself into a proxy.
- All windows (including the first) connect to the daemon over the socket; there is no
  primary client owning stdio.

Environment variables:

- `JAVA_ANALYZER_SOCKET`: path of the daemon's Unix socket (for tests or isolating
  multiple instances). By default it lives in a private per-user directory:
  `$XDG_RUNTIME_DIR/java-analyzer/daemon.sock` when that directory belongs to the current
  user and has mode 0700, otherwise `~/Library/Caches/java-analyzer/daemon.sock` on macOS or
  `$XDG_CACHE_HOME/java-analyzer/daemon.sock` on Linux.
- `JAVA_ANALYZER_IDLE_TIMEOUT_MS`: how long the daemon keeps loaded projects after the last
  client disconnects, in milliseconds; default `30000`; `0` or invalid values fall back to
  the default.

## Security boundary
- The socket directory must be a 0700 directory owned exclusively by the current user;
  symlinks, directories not owned by the user, and group/world-accessible directories are
  rejected. A missing default directory is created with 0700 and re-validated. Paths set
  through `JAVA_ANALYZER_SOCKET` have their parent directory validated as well, so the
  socket cannot be placed directly in a shared directory such as `/tmp`, but can live in a
  private 0700 subdirectory.
- The socket and the `.lock` file in the same directory are created with mode 0600. The
  lock file is opened with `O_NOFOLLOW`; symlinks, non-regular files, files not owned by
  the user, and group/world-accessible lock files are rejected.
- Before rebinding, only a **socket file owned by the current user** is removed. A regular
  file, symlink, or another user's file at the same path is refused with an error. On
  exit, the daemon likewise removes only its own socket.
- Instances are still elected with `flock` on the `.lock` file. When a daemon already
  exists, the losing process exits immediately and does not delete the winner's socket.

## Process and cleanup
- The daemon takes a non-blocking `flock` on the `.lock` file to elect a leader. If it
  cannot take the lock and an existing socket accepts connections, the losing process
  exits immediately without waiting for the lock, and does not delete the other daemon's
  socket.
- After acquiring the lock, stale socket files are removed before `bind`. On exit,
  `SocketGuard` removes the socket before the instance lock is released, so a new daemon's
  socket cannot be removed by mistake.
- After the last client disconnects, the daemon does not exit immediately: the main loop
  exits and removes the socket once the idle timeout expires. New windows can reconnect to
  the same daemon during that period.
- A client's `shutdown`/`exit` only affects that client: requests and responses are routed
  per client, and closing one window neither rejects nor cancels requests in flight in
  other windows. Workspace roots are shared across the session; closing a window does not
  trigger per-root unloading in this PR.

## Platform interface and Windows work
- Shared code only depends on `platform::Stream` (`Read + Write + Send`, `try_clone`,
  `shutdown`) and `platform::Listener` (`accept`). `transport::run_proxy` only moves bytes;
  LSP framing lives in `transport::socket_reader`, and `GlobalState` is platform-agnostic.
- Platform implementations provide:
  - `endpoint()`: a current-user-private IPC endpoint with permission checks;
    `connect_once` / `connect_retry`.
  - `bind_daemon(&Endpoint)`: returns `None` when a daemon already exists; otherwise
    returns `(Box<dyn Listener>, InstanceLock)`, where `InstanceLock` holds the instance
    lock until the daemon exits.
  - `spawn_detached_daemon()`: starts a daemon from a window process without sharing the
    window's stdio.
  - `prepare_daemon_process()`: detaches the `--daemon` process itself from the editor's
    process tree.
- A Windows implementation will need a named pipe restricted to the current user, an
  exclusive file lock or named mutex for the instance lock, and an intermediate process
  that exits immediately to launch the daemon so that the editor's `taskkill /T /F` does
  not kill the daemon through the process tree. There is currently **no** Windows
  implementation or Windows CI coverage; on non-Unix platforms, `--shared` / `--daemon`
  log a warning and fall back to plain stdio instead of failing.
- Local verification currently covers the Unix implementation on macOS only
  (`cargo test -p java-analyzer` passes).

## Known limitations
- No shared-daemon implementation outside Unix (see above); Windows named pipes, instance
  locking, process detach, and corresponding tests (including `taskkill /T /F`,
  disconnect/reconnect scenarios) are still needed.
- The daemon in this PR uses the default `Config`: `capabilities`,
  `initializationOptions`, and `locale` from each window's `initialize` are not stored or
  applied per window yet. All windows also share one set of workspace roots, with no
  reference-counted root unloading or engine configuration handoff; the follow-up
  session-routing PR adds these.
- During the idle timeout the daemon still holds memory for loaded projects; lower the
  timeout or wait for it to expire to release that memory.
- By default, all `--shared` windows of the same user share one daemon: windows for
  different projects/workspaces connect to the same daemon (use `JAVA_ANALYZER_SOCKET` to
  point tests or extra instances at another private directory). Different users have
  separate private directories and sockets.

## Validation
- Unit/protocol tests (`cargo test -p java-analyzer`, 181 passed in total: 157 in the
  `java-analyzer` binary, including 8 platform socket/lock security tests, plus 20
  `per_root_jdk` tests and the integration tests below):
  - two clients share one daemon and workspace;
  - after one client sends `shutdown`/`exit`, another client keeps serving requests
    (`secondary_shutdown_does_not_affect_other_windows`,
    `primary_exit_keeps_shared_window_working`);
  - a single client's `shutdown` still rejects later requests
    (`single_client_shutdown_still_rejects_later_requests`);
  - after the last client disconnects, the daemon stays alive until the idle timeout
    (`daemon_stays_alive_until_idle_timeout_after_last_window_leaves`);
  - all pre-existing stdio tests pass unchanged.
- Real-process integration test (`cargo test -p java-analyzer --test detached_daemon`, 1
  passed): the first `--shared` window starts a standalone `--daemon` in a different
  process group; after `SIGKILL` to the window's process group, the daemon remains alive
  and serves a new window; after the last client disconnects, the daemon exits on the idle
  timeout and removes the socket.
- Security regression (`cargo test -p java-analyzer --test transport_security`, 3 passed):
  the default socket is placed in a private per-user directory with 0700/0600 modes and is
  removed after idle exit; `--shared` rejects a 0755 directory and a symlinked directory
  without creating files; an overridden socket path has its parent directory validated
  too.

## Rollback
`--shared` is explicit: remove it from the window launch arguments to return to the
original per-window stdio process model. For an upgraded installation, restore the
original `java-analyzer-real` binary according to the deployment procedure, and remove any
`daemon.sock` and `daemon.lock` left in `$XDG_RUNTIME_DIR/java-analyzer/` or the
`java-analyzer/` directory under the user cache directory when no daemon is running.
