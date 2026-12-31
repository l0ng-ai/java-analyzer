# Shared multi-window java-analyzer (standalone daemon)

## Overview
When multiple editor windows run with `--shared`, they share one **standalone** analysis
daemon: each window process is only a byte proxy between stdin/stdout and the daemon's
Unix socket (a named pipe on Windows); no window doubles as the daemon. Closing or killing a window (including
process-group termination) does not take down the daemon or interrupt service for other
windows.

The feature ships in two PRs: the transport layer and standalone daemon lifecycle come
first; this PR adds per-client session routing, capabilities/configuration/locale
isolation, reference-counted workspace-root unloading, and shared engine configuration
handoff. Without `--shared`, the existing stdio path and behavior are unchanged.

## Usage
Start each window with `java-analyzer --shared` (only valid with stdio LSP):

- If a daemon is already running, the process only proxies;
- If no daemon is running, the process starts the standalone `java-analyzer --daemon`
  detached from the window (its stdio points to the null device), then turns itself into a
  proxy. On Unix the daemon leaves the window's process group and session with `setsid` +
  `fork`; on Windows it is started by an intermediate process that exits at once, so
  `taskkill /T` on the window does not reach it;
- All windows (including the first) connect to the daemon over a Unix socket or a Windows
  named pipe; there is no primary client owning stdio.

Environment variables:

- `JAVA_ANALYZER_SOCKET`: overrides the daemon's endpoint (for tests or isolating multiple
  instances).
  - On Unix it is a socket path. The default is `daemon-<version>.sock` in a private
    per-user directory: `$XDG_RUNTIME_DIR/java-analyzer/` when available, otherwise
    `java-analyzer/daemon/` in the user cache directory (`~/Library/Caches` on macOS). The
    directory must be 0700 and owned by the current user, and the socket and the `.lock` file
    next to it must be 0600; otherwise the daemon refuses to use them.
  - On Windows it is a pipe name; any other string, such as a file path, is turned into one.
    The default contains the version and the current user's SID. Only the current user can
    open the pipe, and a window refuses a pipe that another user created.
  - The version is part of the default name because editors bundle different versions: a
    window never connects to a daemon of another version.
- `JAVA_ANALYZER_IDLE_TIMEOUT_MS`: how long the daemon keeps loaded projects after the
  last client disconnects, in milliseconds; default `30000`; `0` or invalid values fall
  back to the default.

## Process and cleanup
- On Unix the daemon uses a non-blocking `flock` on the `.lock` file to elect a leader. If it
  cannot take the lock and an existing socket accepts connections, the losing process
  exits immediately without waiting for the lock and does not delete the other daemon's
  socket. After taking the lock it removes any stale socket before listening; on exit it
  deletes the socket before releasing the lock. On Windows the first instance of the pipe
  plays the role of the lock, and nothing is left behind on disk.
- After the last client disconnects, the daemon does not exit immediately: it keeps loaded
  projects until the idle timeout expires, then exits and removes the socket; new windows
  can reuse the same daemon during that period.
- A client's `shutdown`/`exit` only affects that client; closing one window neither
  rejects nor cancels requests in flight in other windows.
- Open files are recorded per owner in `open_by`: `didOpen` registers the client;
  `didClose`, window disconnect, `shutdown`, and `exit` (including exits without
  `didClose`) call `remove_client` to release every open entry for that client. Only when
  the last owner leaves is the editor overlay cleared and the file restored to its disk
  content, so unsaved text still open in another window is not discarded.

## Per-client session state
- The daemon stores `capabilities`, `initializationOptions` (parsed into `Config`), and
  `locale` separately for each client:
  - `serverCapabilities` in the `initialize` response are generated from that client's
    configuration;
  - completion / codeLens / new-file template / applyEdit / snippets and so on follow that
    client's configuration;
  - progress notifications, dynamic capability registration, pull diagnostics,
    `diagnostics.refresh`, etc. are capability-filtered and sent to the target client;
  - language is stored per client in thread-local storage (`base_db::LANG` is
    thread-local); diagnostic cache keys include the language so windows with different
    locales do not contaminate each other.
- Every import covers the roots of all windows, and all of them show its progress. Its warnings go
  to the window with the project: after an import or a background Maven run each window gets those
  of its own projects that it has not been shown yet, unless another import follows at once. When
  its own change starts an import (a build file in one of its folders, its folders, the settings in
  use or a Gradle refresh), it gets all of them again. Projects of several windows can share a Maven
  run, and the first error of that run is shown with each of them.
- Shared project import uses one "engine configuration": the first client to complete
  `initialize`. Configuration changes from the current engine client update the engine
  configuration and reload projects when needed; `didChangeConfiguration` from other
  windows affects only their own requests/notifications.
- When the engine window disconnects, engine ownership automatically passes to the
  online, initialized client with the smallest `ClientId`. If its project-model options
  (JDK, encoding, Maven, Gradle, etc.) differ from the old engine, projects are reimported.
  Connections that have not completed `initialize` are never selected as engine.
- Workspace roots declared by each client are unioned and reference-counted: when a window
  closes or `didChangeWorkspaceFolders` removes a root, its project is unloaded only after
  the last client referencing that root leaves. When the last client disconnects from the
  daemon, projects are kept until the idle timeout; a reconnect declaring the same root
  can reuse them, while declaring different roots unloads the old roots and imports the
  new ones.
- Modules are linked by coordinates (`group:artifact`) only between roots opened in the same
  window. Another window may have a different version of a dependency open; each window sees
  its projects the way it would in a process of its own.

## What each window sees
All windows share one database, so its files, modules and class path are the union of what
the windows have open. A request that lists things by name gets the scope of its window
(`base_db::WindowScope`) and filters by it before cutting the list to its limit:

- A module belongs to the windows whose roots brought it in during the import, wherever its
  directory is: a module aggregated from `../lib` belongs only to the windows that import it,
  and a project opened inside another window's folder belongs to the outer window only if the
  outer import includes it. The same folder open in two windows belongs to both.
- A source directory belongs to every window with a module that declares it or a directory
  above it.
- A file outside every module belongs to the windows whose roots contain it. Any file also
  belongs to the windows that have it open.
- A `/path` search combines the routes of interfaces and superclasses from the types of the
  window only, so another checkout with the same types does not add its routes.
  This combined list is built per window by the first such search and kept: about 5 MB for a
  project of 100 modules.
- Library classes are listed when the jar is on the class path the window has in a process of
  its own, even if another window has the module that the jar was built from open; and JDK
  classes when they are in the JDK of one of its modules. Static members of library classes
  are offered when a file of the window imports the class (or it is a well-known one), and
  are those of the version the window depends on.
- The scope changes as soon as a window joins, changes its folders or disconnects, without
  waiting for the projects to be imported again.

Per window now: `workspace/symbol` (classes, members and `/path` endpoints, sources and
libraries), completion of types and static members that are not imported yet, the import
quick fixes, `workspace/diagnostic` with its 3000-file limit, references, find usages,
implementations, subtypes, incoming calls, code lens counts, endpoint navigation and hover,
and rename and the other refactorings.

A refactoring only changes files of the window that asked. If a project that uses the renamed
declaration is open only in another window, its files are left alone, as with a process per
window. If the declaration itself is in such a project, the refactoring is refused.

Diagnostics and Spring navigation follow the file instead of the request, because their results
are cached per file and shared by the windows: a file sees what the windows that have its module
open have open (`base_db::WindowGroup`). This covers Spring beans, events, AOP and configuration
keys, the `@NullMarked` defaults behind null diagnostics, the module graph
(`module-info.java`), and the resolution of files outside every module, which belong to the
windows whose roots contain them. If two windows share a module and one of them has more
projects open, the shared module sees those too. A file outside every root still sees the
projects of all windows. When source directories of two windows overlap, a file in both
belongs to only one of them here.

`crates/java-analyzer/src/tests/scope_guard.rs` lists every request, and the enumerations of
the whole database that it recognises, with their state, and fails when a new one is missing.

One completion result changes on purpose: when a window depends on a module that is not
installed as a jar and is open only in another window, its classes are no longer offered. A
process of its own would not find them either.

Without `--shared` a process serves one window and nothing is filtered.

## Memory and performance
- A reload that only adds roots, or re-imports the open ones, keeps the analysis database, so
  files that did not change are not parsed and indexed again. Removing a root starts from a
  fresh `AnalysisHost`, because salsa never frees the inputs of deleted files. Every reload
  releases idle memory after the index/replacement results
  are ready: the `mimalloc` purge delay is shortened to 1 ms on both the stdio and daemon
  startup paths (an explicit `MIMALLOC_PURGE_DELAY` is preserved); `release_idle_worker_memory`
  trims the mimalloc heaps of the main thread, rayon threads, and every worker of the task
  thread pool. The task pool broadcasts through each worker's private queue, so every
  thread is covered.
- Background tasks (project loading, library-usage plans, decompiled stubs, index
  priming, source downloads, etc.) use the originating client's language for user-visible
  messages; per-body diagnostic caches include `Lang` in the cache key, so clients with
  different locales do not receive diagnostics in another language. Inference-cache
  diagnostic arguments and reasons (e.g., argument mismatch, cannot infer variable type,
  invalid method reference) are stored in every language when computed, and the
  final diagnostics pick the current client's language, so background inference on
  rayon/task-pool threads is independent of the thread's current language.
- macOS comparison requested by the maintainers (2026-12-23, same release build `47c7f6d`,
  binary SHA-256 `d99fd56d62898a451923a13322ba96b0c00c0ce60322747bb9b363aac3d081f5`):
  macOS 13.6 x86_64 (iMacPro1,1, AMD Ryzen 9 3950X 16-core / 32 GB; default OpenJDK 23.0.2,
  with 8/11/17/18/21 also installed and no JDK 25. The Linux reviewer data used JDK 25, so
  platform and JDK differ). The workload was the eight projects open at the time:
  promotion-engine, vega, voucher-engine, marketing-calculate-engine, marketing-dal,
  coupon-engine, excel-springboot-starter, and ic-unexadmin; all had previously been
  loaded by OpenIDEA's bundled stock java-analyzer (0.3.32), so disk and dependency caches
  were warm. Two runs per mode, with a fixed project order: `per_process` and `--shared`
  started the next window only after the previous one was idle, while `single_all` passed
  all eight roots in one `initialize`. Each project opened the five largest `.java` files
  under `src/main/java` (40 total) and requested diagnostics with `textDocument/diagnostic`
  one by one. Idle means `java-analyzer/load`, `java-analyzer/maven` and `java-analyzer/index` all finished and
  no messages arrived for 2 seconds; available means `workspace/symbol` first returned a
  symbol under that root. Each mode sums all java-analyzer processes it started (the stock
  analyzer bundled with OpenIDEA ran throughout the test but belonged to no test mode and
  was excluded). macOS has no PSS, so both `footprint -f bytes`'s `phys_footprint` (closer
  to Activity Monitor's "Memory" column) and `ps` RSS were recorded, summed by process
  (shared pages are double-counted across processes, not deduplicated). Units are MiB:

  | Mode | footprint idle | footprint after diagnostics | RSS idle | RSS after diagnostics |
  |---|---:|---:|---:|---:|
  | One process per project | 1464.19 / 1460.32 | 1912.62 / 1914.09 | 2581.61 / 2603.84 | 2710.09 / 2728.12 |
  | `--shared` | 459.57 / 490.61 | 1039.20 / 1051.48 | 1073.74 / 1054.50 | 1134.98 / 1116.55 |
  | One process for all roots | 431.82 / 445.94 | 758.76 / 761.49 | 670.93 / 675.37 | 791.69 / 796.09 |

  Two-run means (idle / after diagnostics): footprint 1462.26 / 1913.36, 475.09 / 1045.34
  and 438.88 / 760.12; RSS 2592.73 / 2719.11, 1064.12 / 1125.76 and 673.15 / 793.89.
  Compared with one process per project, `--shared` uses 67.5% less footprint and 59.0%
  less RSS at idle, and 45.4% / 58.6% less after diagnostics. Compared with one process
  for all roots, it is 8.2% (footprint) / 58.1% (RSS) higher at idle, and 37.5% / 41.8%
  higher after diagnostics. The `--shared` process group is one daemon plus eight proxies:
  at idle the daemon footprint is 448.56 / 479.61 MB, the eight proxies total
  11.00 / 10.99 MB, and proxy RSS totals about 20 MB. Total wall time per round: one
  process per project 56.30 / 51.03 s, `--shared` 83.47 / 84.10 s, one process for all
  roots 24.18 / 22.18 s.
- Time for a later window from launch to available (`workspace/symbol` returning a symbol
  for its root): `--shared` 1.67–6.51 s (14 window samples); under the same order
  `per_process` took 0.86–2.56 s; `single_all`, with all roots given at once, took
  5.91 / 7.13 s from launch to available.
- Diagnostic consistency: for 38 of 40 files, normalized diagnostics matched exactly
  across the three modes. In `voucher-engine`, `VoucherOperationServiceImpl.java`
  (`per_process` 37, `--shared` and `single_all` 38) and `VoucherOperationReposotory.java`
  (70 vs 85) had extra unresolved imports/methods in shared-root modes. At the time,
  modules were also linked across windows: `voucher-engine` depends on
  `com.baozun.marketing:voucher-dal-sdk`, which was linked to the `marketing-dal` source of
  another window that lacks the corresponding DTOs and methods. `--shared` no longer links
  across windows.
- These numbers cannot be mixed directly with the earlier RSS-only observations on four
  local projects: project sets, sizes, builds, and metrics differ. In the Linux reviewer
  data (`d34bfa9`, JDK 25, four and seven small open-source projects), `--shared` saved
  only about 8%–12% RSS compared with one process per project and was still about 44%–59%
  higher than one process for all roots; the shape here is the same: `--shared` saves 59%
  RSS compared with per-project processes and is still 37.5% (footprint) / 41.8% (RSS)
  higher than all-roots after diagnostics—clearly lower than separate processes per
  window, but still short of the all-roots lower bound. Importing only
  the newly added root was not attempted: every reload still imports all roots.

## Known limitations
- The project model (`ProjectGraph`) maintains one merged result: when windows have
  different `jdkHome` values, the same multi-root project cannot be indexed separately
  with each JDK, and the engine window's configuration wins. Project-model options that
  cannot be isolated per client (such as different JDKs) do not take effect per window.
  Choosing a new engine with different options triggers a project reload.
- During the default 30-second idle period, the daemon still holds memory for loaded
  projects (adjust with `JAVA_ANALYZER_IDLE_TIMEOUT_MS`).
- The daemon is shared per user, not isolated per project: `--shared` windows for
  different projects/workspaces under the same user connect to the same daemon's private
  socket (use `JAVA_ANALYZER_SOCKET` in tests to isolate instances).
- In the shared VFS, unsaved edits from live windows are visible to other windows and
  participate in their analysis and rename/diagnostics computations; unsaved text is not
  isolated per window. Leftover overlays after a window disconnects are fixed by `open_by`
  ownership cleanup, but sharing unsaved text between live windows remains an
  architectural limitation.
- Results with the same name and score are ordered by the class path of the whole daemon, so
  library classes that tie can come in another order than in a process of their own, and at
  the limit of a list other ones of the tie are cut.
- When windows have different versions of a jar, the lists take whether a class is public,
  its kind and its nested classes from the first copy on the class path of the whole daemon.
  A class that is public only in the later version is not listed, for example. The same goes
  for a class of another JDK and for imports of a nested class whose outer class has the same
  name in another window.
- Names in code are still resolved in the merged project. When another window has a module
  open together with one it depends on, a class that only the jar of that dependency has, and
  not its source, is found by `workspace/symbol` but not offered by completion or import
  fixes.
- The jars of all projects of a window count together. When its projects use different JDKs
  and different versions of a jar, and another window uses the one jar on the JDK of the
  other, members that only the right version has can be missing from static completion.
- A library source that is still open after its project was removed can be shown for the class
  of the same name in another window's version of the jar.
- A window left with, or opened on, a single Maven module whose siblings are not imported
  yet makes the daemon import the projects once more to find them.

## Rollback
Removing `--shared` from the window launch arguments restores the per-window stdio
process model. For an upgraded installation, restore the original `java-analyzer` binary
according to the deployment flow. When no daemon is running, a stale `.sock` / `.lock`
file may remain in the default private directory on Unix and can be removed
manually; it is not a fixed path under `/tmp`.
