# 多窗口共享 java-analyzer（独立 daemon）

## 概述
多个编辑器窗口使用 `--shared` 时共用一个**独立**分析 daemon：各窗口进程只是
stdin/stdout 与 Unix socket 之间的字节代理，不再由某个窗口兼任 daemon。
关闭/杀掉某个窗口（包括按进程组清理）不会带走 daemon 或其他窗口的服务。

本功能分两步落地：传输层与独立 daemon 生命周期在前一个 PR；本 PR 增加按客户端的
会话路由、能力/配置/locale 隔离、根目录引用计数卸载，以及共享引擎配置交接。
不带 `--shared` 时仍走原有 stdio 路径，行为不变。

## 使用
让每个窗口以 `java-analyzer --shared` 启动（只能配合 stdio LSP 使用）：

- 已有 daemon 时，进程只做代理；
- 没有 daemon 时，以 `setsid` + `fork` 拉起脱离窗口进程组/会话的独立
  `java-analyzer --daemon`（stdio 指向 `/dev/null`），再把自身变成代理；
- 所有窗口（包括第一个）都通过 Unix socket 接入 daemon，不再有独占 stdio 的主客户端。

环境变量：

- `JAVA_ANALYZER_SOCKET`：daemon 的 Unix socket 路径，默认
  `/tmp/java-analyzer-daemon.sock`（测试或多实例隔离使用）。
- `JAVA_ANALYZER_IDLE_TIMEOUT_MS`：最后一个客户端断开后 daemon 保留已导入工程的
  空闲时长，默认 `30000` 毫秒；`0` 或非法值回退默认值。

非 Unix 平台（Windows）上 `--shared` / `--daemon` 会打一条警告日志并退回普通
stdio 模式，不会直接报错退出。

## 进程与清理
- daemon 在 `.lock` 文件上使用非阻塞 `flock` 选主；抢不到锁时若已有可连 socket
  就直接退出，不会阻塞等待锁，也不会删掉对方 socket。拿到锁后清掉残留 socket 再监听；
  退出时先删除 socket 再释放锁。
- 最后一个客户端断开后 daemon 不立即退出：保留已加载工程，等空闲超时再退出并清理
  socket；期间新窗口可复用同一个 daemon。
- 单个客户端的 `shutdown`/`exit` 只影响它自己；一个窗口退出不会拒绝或中断其他窗口
  正在处理的请求。

## 按客户端的会话状态
- daemon 为每个客户端单独保存 `capabilities`、`initializationOptions`（解析为
  `Config`）和 `locale`：
  - `initialize` 响应的 `serverCapabilities` 按该客户端配置生成；
  - completion / codeLens / 新文件模板 / applyEdit / snippet 等按该客户端配置；
  - 进度通知、动态注册监听器、pull diagnostics、`diagnostics.refresh` 等按能力过滤
    并按客户端发送；
  - 语言按客户端线程局部保存（`base_db::LANG` 为 thread-local）；诊断缓存键包含
    语言，避免不同 locale 窗口互相污染。
- 共享工程导入使用一份“引擎配置”：取第一个完成 `initialize` 的客户端。当前引擎
  客户端的配置变更会更新引擎配置并在需要时重载工程；其他窗口的
  `didChangeConfiguration` 只影响自己的请求/通知行为。
- 引擎窗口断开后，自动把引擎交给仍在线的、已完成 `initialize` 的最小 `ClientId`；
  若其工程模型相关选项（JDK、编码、Maven、Gradle 等）与旧引擎不同则重新导入。
  尚未 `initialize` 的连接不会被选为引擎。
- 每个客户端声明的工作区根目录做并集并引用计数：窗口关闭或
  `didChangeWorkspaceFolders` 移除根时，只有最后一个引用该根的客户端离开才卸载
  对应工程；daemon 中最后一个客户端断开时先保留工程等待空闲超时，期间重连同根可
  直接复用，声明不同根时才卸载旧根并导入新根。

## 内存与性能
- 每次工程重载（根目录增减、引擎配置变更等）都从新的 `AnalysisHost` 重新开始，
  并在索引/替换结果完成后整理空闲内存：`mimalloc` 的 purge delay 在 stdio 和
  daemon 两条启动路径上都缩短为 1ms（保留 `MIMALLOC_PURGE_DELAY` 的显式设置）；
  `release_idle_worker_memory` 会同时整理主线程、rayon 线程和任务线程池各工作线程的
  mimalloc 堆，其中任务线程池通过每个 worker 的私有队列广播，保证每个线程都被覆盖。
- 后台任务（工程加载、库用法计划、反编译桩、索引预热、源码下载等）处理用户可见
  文案时沿用发起该工作的客户端语言；按体缓存的诊断结果把 `Lang` 纳入缓存键，避免
  不同 locale 的客户端读到另一种语言的诊断文案。
- 按维护者要求完成的 macOS 完整对比（2026-12-23，同一 release 构建 `47c7f6d`，
  binary sha256 `d99fd56d62898a451923a13322ba96b0c00c0ce60322747bb9b363aac3d081f5`）：
  macOS 13.6 x86_64（iMacPro1,1，AMD Ryzen 9 3950X 16 核 / 32GB；环境默认 OpenJDK
  23.0.2，另有 8/11/17/18/21，未安装 JDK 25。Linux 评审数据用的是 JDK 25，平台与
  JDK 不同）。测试对象是当时打开的 8 个工程：promotion-engine、vega、voucher-engine、
  marketing-calculate-engine、marketing-dal、coupon-engine、excel-springboot-starter、
  ic-unexadmin；这些工程此前已由 OpenIDEA 内置原版 java-analyzer（0.3.32）加载过，
  磁盘与依赖缓存已预热。每种方式两轮，顺序固定为上述 8 个工程；`per_process` 和
  `--shared` 在上一窗口静止后才启动下一窗口，`single_all` 在 `initialize` 时一次给出
  全部 8 个根。每个项目打开 `src/main/java` 下最大的 5 个 `.java` 文件（共 40 个），
  逐个用 `textDocument/diagnostic` 取诊断。静止 = `java-analyzer/load` 与
  `java-analyzer/index` 均结束且 2 秒内无消息；可用 = `workspace/symbol` 首次返回该根
  下的符号。所有模式均统计各自启动的全部 java-analyzer 进程之和（测试期间
  OpenIDEA 自带的原版 analyzer 进程常驻，但不属于任何测试方式，未计入）。macOS 无
  PSS，同时记录 `footprint -f bytes` 的 `phys_footprint`（更接近活动监视器的“内存”
  列）与 `ps` RSS，二者都按进程相加（共享页会跨进程重复计入，不是去重口径）。单位
  MiB：

  | 方式 | footprint 空闲 | footprint 诊断后 | RSS 空闲 | RSS 诊断后 |
  |---|---:|---:|---:|---:|
  | 每个项目一个进程 | 1464.19 / 1460.32 | 1912.62 / 1914.09 | 2581.61 / 2603.84 | 2710.09 / 2728.12 |
  | `--shared` | 459.57 / 490.61 | 1039.20 / 1051.48 | 1073.74 / 1054.50 | 1134.98 / 1116.55 |
  | 一个进程给全部根 | 431.82 / 445.94 | 758.76 / 761.49 | 670.93 / 675.37 | 791.69 / 796.09 |

  两轮均值（空闲 / 诊断后）：footprint 依次为 1462.26 / 1913.36、475.09 / 1045.34、
  438.88 / 760.12；RSS 依次为 2592.73 / 2719.11、1064.12 / 1125.76、673.15 / 793.89。
  `--shared` 相对每项目一进程，按 footprint 少 67.5%（空闲）和 45.4%（诊断后），按
  RSS 少 59.0% 和 58.6%；相对一次给全部根，空闲高 8.2%（footprint）/ 58.1%（RSS），
  诊断后高 37.5% / 41.8%。`--shared` 进程组为 1 个 daemon + 8 个代理：空闲时 daemon
  footprint 448.56 / 479.61 MB，8 个代理合计 11.00 / 10.99 MB，代理 RSS 合计约
  20 MB。整轮总耗时：每项目一进程 56.30 / 51.03 秒，`--shared` 83.47 / 84.10 秒，
  一次给全部根 24.18 / 22.18 秒。
- 后加入窗口从启动到可服务（`workspace/symbol` 返回该根符号）的时间：`--shared`
  1.67–6.51 秒（14 个窗口样本）；同样顺序下 `per_process` 为 0.86–2.56 秒；
  `single_all` 从启动到可服务为 5.91 / 7.13 秒（同时给出全部根）。
- 诊断一致性：40 个文件中 38 个的规范化诊断在三种方式下完全一致；`voucher-engine`
  的 `VoucherOperationServiceImpl.java`（`per_process` 37 条，`--shared` 与
  `single_all` 38 条）和 `VoucherOperationReposotory.java`（70 条 vs 85 条）在共享
  根模式下多出未解析 import/方法。原因是“已知限制”里的 `link_modules_by_coordinates`
  忽略版本并跨根链接：`voucher-engine` 依赖的 `com.baozun.marketing:voucher-dal-sdk`
  被链到工作区 `marketing-dal` 源码，而该源码缺少对应 DTO/方法；`--shared` 与
  `single_all` 完全一致，同一方式两轮也一致。本次未改动该链接逻辑。
- 这组数据不能与早先 4 个本地工程的 RSS-only 观测直接混用：项目集、规模、构建和
  指标均不同。Linux 评审数据（`d34bfa9`、JDK 25、4 个和 7 个小型开源工程）中
  `--shared` 相对每项目一进程的 RSS 只省约 8%–12%，相对一次给全部根仍高约 44%–59%；
  这里的结构相同：`--shared` 相对每项目一进程的 RSS 省 59%，相对一次给全部根在
  诊断后高 37.5%（footprint）/ 41.8%（RSS），即 `--shared` 比每窗口独立进程明显省，
  但离一次给全部根的下限仍有距离。逐步加入根时反复整体重载带来的分配峰值与
  allocator 保留页仍是主要差距来源（与 audichuang 在 #691 的结论一致），没有通过
  “只导入新增根”进一步缩小。

## 已知限制
- 仅 Unix/macOS（依赖 Unix socket、`flock`、`setsid`/`fork`）；Windows 上仅回退
  普通 stdio 并打日志，未实现原生传输。
- 工程模型（`ProjectGraph`）只维护一份合并结果：不同窗口 `jdkHome` 不同时无法
  同时按各自 JDK 索引同一份多根工程，实际以引擎窗口配置为准；其他客户端无关的
  工程模型选项（如各窗口不同的 JDK）不能同时生效。新引擎选项不同时会触发工程重载。
- 空闲保留期默认 30 秒内 daemon 仍占用已加载工程的内存（可用
  `JAVA_ANALYZER_IDLE_TIMEOUT_MS` 调整）。
- daemon 按用户全局 socket 共享，同一用户下不同项目/工作区的 `--shared` 窗口会
  连到同一个 daemon（测试可用 `JAVA_ANALYZER_SOCKET` 隔离）。
- 已知的会话隔离边界：窗口断开后，它编辑过但未保存的文件文本仍留在共享 VFS 中；
  不同窗口里相同坐标的模块在链接时未按客户端/版本隔离（`link_modules_by_coordinates`）。
  这两项是现有共享分析引擎的架构限制，本 PR 未改动。

## 验证
- `cargo test -p java-analyzer --bin java-analyzer`：162 passed。
  覆盖：
  - 两个客户端共用一个 daemon、共享工作区，响应路由回对应客户端；
  - 一个客户端 `shutdown`/`exit` 不影响其他窗口、单客户端 shutdown 拒绝后续请求；
  - 最后一个客户端断开后等待空闲超时才退出、空闲期内重连复用/切换根；
  - 每个窗口独立的 `initializationOptions`（codeLens 命令不同）、capabilities
    （snippet 能力不同）和 locale（诊断消息语言互不污染）；
  - 引擎窗口断开后新引擎按自己的编码重载、新引擎改配置触发重载；
  - 非引擎窗口改配置不污染引擎配置（stdio+shared 与独立 daemon 模式）；
  - `didChangeWorkspaceFolders` 按根卸载/共享根保留、最后一个窗口关闭卸载其文件；
  - 非引擎客户端断开移除根后的重载使用引擎配置、未初始化窗口不阻塞引擎交接；
  - thread-local 语言与按语言分键的诊断缓存回归；
  - 后台（rayon/任务线程池）生成反编译桩沿用请求客户端语言、同一数据库切换语言时
    按体诊断分别产出中英文文案；
  - 原有单客户端 stdio 模式回归。
- `cargo test -p java-analyzer --test detached_daemon`：1 passed（Unix 真实进程）。
  覆盖：第一个 `--shared` 窗口拉起独立 `--daemon`、daemon 脱离窗口进程组、对窗口
  进程组发 `SIGKILL` 后 daemon 仍存活并服务新窗口、最后一个客户端断开后空闲超时
  退出并删除 socket。
- `cargo test -p base-db`（7 passed）与 `cargo test -p ide-diagnostics`
  （465 passed）；`cargo test -p java-analyzer --test per_root_jdk`（20 passed）；
  `cargo check --workspace --all-targets` 通过。

## 回滚
去掉窗口启动参数中的 `--shared` 即回到每窗口独立 stdio 进程模式；升级安装时按部署
流程恢复原有的 `java-analyzer` 二进制，并删除无运行 daemon 时残留的
`/tmp/java-analyzer-daemon.sock` 与 `.lock` 文件。
