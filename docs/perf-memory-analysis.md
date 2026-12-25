# `perf_memory` 性能与内存 A/B 实测分析

## 1. 标题与核心结论（Executive Summary）

- **对比基线**：`main`（`f111e00`，代码等同 `72ae06d`） vs `perf_memory`（`47a2f8a`，`fix: perf memory`）。
- **一句话结论**：两处改动均带来真实可测的内存收益与小幅 Maven 导入加速，且行为 100% 等价。
- **核心指标速览**：
  - Maven 导入峰值堆内存下降 **64.1%–68.0%**（真实项目节省 47–51 MB；合成 BOM 下降 94.8%），CLI `classpath` 进程 RSS 下降 **48.1%**（102.9 MB → 53.4 MB），导入耗时提速 **4.3%–5.9%**。
  - `ClassPath` 常驻活堆下降 **19.1%–23.9%**（节省 13.5–17.2 MB）。
  - 端到端 `analysis-stats`（`spring-ai-alibaba`，`mimalloc`）峰值 RSS 下降 **~20.2 MB（-3.7%）**。
  - 微基准下热缓存 `ClassPath::build` 耗时增加约 1–10 ms（+2%–14%），但在真实 `mimalloc` 端到端测试中未见回归。

## 2. 改动概览与优化机制

- `crates/project-model/src/maven.rs`：
  - 将有效 POM 的 `<dependencyManagement>` 从单个 `FxHashMap` 拆成 `ManagedTable { own: FxHashMap<...>, imported: Arc<FxHashMap<...>> }`，其中 `own` 保存当前 POM（含继承链）自己声明的条目，`imported` 保存按顺序导入的 BOM 合并表，查找时 `own` 优先。
  - 新增 `Resolver::imported_managed`，以“按顺序解析出的 BOM 路径列表 `Vec<PathBuf>`”为键缓存合并后的 `Arc<FxHashMap<...>>`；导入同一组 BOM 的模块共享同一张只读表，不再为每个 POM 复制上千条受管依赖及其 `String` 键。
- `crates/classfile/src/lib.rs`：
  - `ClassPath::build` 先统计各容器索引结果的总长度，通过 `summaries.reserve_exact(total)` 预留上限容量，结束后 `summaries.shrink_to_fit()` 收回被遮蔽类留下的多余容量，消除 `Vec::push` 按 2 倍增长的容量浪费。
  - `ClassPath::add_summaries` 复用已有 `SmolStr` 键：`shadowed` 复用 `self.classes` 中的键，`super_name` / `interfaces` 在 `self.subtypes` 命中 `Entry::Occupied` 时用表中已有键替换（`*parent = entry.key().clone()`），避免同一父类型名的重复 `Arc<str>` 堆分配；`Entry::Vacant` 使用 `vec![summary_idx]` 精确初始化子类列表。

## 3. 测试方法与正确性校验

- **工具链与构建配置**：rustc 1.99.0、cargo 1.99.0；基准程序与工作区使用一致的 release 配置：`opt-level = 3`、`lto = "thin"`、`codegen-units = 16`、`debug = 1`。
- **三层验证**：
  1. **单元测试与等价性**：在 `perf_memory` 上运行 `cargo test -p classfile -p project-model`，`classfile` **22/22** 通过、`project-model` **131/131** 通过（含新增的 `managed_versions_prefer_own_then_earlier_boms`）。四个 Maven 基准输入的工程图结构哈希与消息哈希在两分支间完全一致；两个真实项目的 `ClassPath` 摘要哈希一致（`ruoyi-vue-pro` `defb5e90074dfbc5`，`spring-ai-alibaba` `2209502b692d9360`）；CLI `classpath` 输出逐字节相同（`ruoyi-vue-pro` 7,979 行，`spring-ai-alibaba` 2,053 行）。
  2. **独立精确堆/耗时计数**：两个独立的 release 基准 crate 分别以路径依赖指向 `main` 与 `perf_memory` 的 `classfile` / `project-model` / `base-db`，使用包装 `std::alloc::System` 的自定义 `GlobalAlloc`（`Relaxed` 原子计数）统计 `live_bytes`、阶段峰值、累计分配字节数与分配调用次数；Maven 导入显式使用离线参数 `maven_use_cli = false`、`gradle_allow_run = false` 以排除 `mvn` 外部进程的干扰。每项先跑 1 次预热，再计时 5 次，并在所有结果释放后做一次干净的单独分配测量。
  3. **真实 Release 二进制**：使用带 `mimalloc` 的 `--release` `java-analyzer` 二进制，配合 `/usr/bin/time -v` 采集墙钟时间、Max RSS，以及 `classpath` / `analysis-stats` 输出。
- **输入状态说明**：最终所有基准与 CLI 实测均在本地 Maven 仓库稳定后执行，两分支看到完全相同的输入。静态导入结果为：`ruoyi-vue-pro` 60 个模块 / 607 个库 / 3 条消息（JDK 8），`spring-ai-alibaba` 12 个模块 / 588 个库 / 0 条消息（JDK 17）。

## 4. 实测结果

### 4.1 Maven 工程导入（`project_model::load_projects`）

运行条件：`LoadOptions { maven_use_cli: false, gradle_allow_run: false, jdk_home: None }`，1 次预热 + 5 次计时。工程规模：

| 用例 | 模块数 | 库数 | 消息数 | 说明 |
|---|---:|---:|---:|---|
| `ruoyi-vue-pro` | 60 | 607 | 3 | 真实多模块 Spring Boot 工程，JDK 8 |
| `spring-ai-alibaba` | 12 | 588 | 0 | 真实多模块 Spring Boot + Spring AI 工程，JDK 17 |
| `synth-bom` | 61 | 300 | 0 | 合成工程：根父 POM 导入 2 个 BOM 共 1,500 条受管依赖，60 个子模块各声明 5 个无版本依赖 |
| `synth-control` | 61 | 300 | 0 | 对照组：根父 POM 直接声明 1,500 条 `<dependencyManagement>`，无 `<scope>import</scope>` |

完整耗时（毫秒，中位数与最小–最大）：

| 用例 | main 中位数（最小–最大） | perf 中位数（最小–最大） | Δ 中位数 | Δ% |
|---|---:|---:|---:|---:|
| `ruoyi-vue-pro` | 3210.415（3188.525–3564.248） | 3072.695（3050.022–3138.052） | -137.720 | -4.29% |
| `spring-ai-alibaba` | 1337.493（1334.896–1340.268） | 1277.995（1272.059–1278.559） | -59.498 | -4.45% |
| `synth-bom` | 47.111（46.632–58.422） | 13.799（13.724–14.030） | -33.312 | -70.71% |
| `synth-control` | 163.481（163.032–164.152） | 162.746（162.124–163.291） | -0.735 | -0.45% |

精确堆分配（释放此前所有结果后的单次干净测量）：

| 用例 | 指标 | main | perf | Δ | Δ% |
|---|---|---:|---:|---:|---:|
| `ruoyi-vue-pro` | `peak_delta_bytes` | 73,357,177 | 26,307,613 | -47,049,564 | -64.14% |
| | `retained_delta_bytes` | 412,172 | 412,172 | 0 | 0.00% |
| | `total_alloc_bytes` | 2,123,425,665 | 1,760,798,613 | -362,627,052 | -17.08% |
| | `total_alloc_count` | 18,203,238 | 16,082,942 | -2,120,296 | -11.65% |
| `spring-ai-alibaba` | `peak_delta_bytes` | 74,563,405 | 23,833,893 | -50,729,512 | -68.04% |
| | `retained_delta_bytes` | 247,264 | 247,264 | 0 | 0.00% |
| | `total_alloc_bytes` | 849,668,703 | 675,396,386 | -174,272,317 | -20.51% |
| | `total_alloc_count` | 6,803,643 | 5,905,615 | -898,028 | -13.20% |
| `synth-bom` | `peak_delta_bytes` | 53,422,366 | 2,777,355 | -50,645,011 | -94.80% |
| | `retained_delta_bytes` | 190,680 | 190,680 | 0 | 0.00% |
| | `total_alloc_bytes` | 114,647,641 | 16,892,003 | -97,755,638 | -85.27% |
| | `total_alloc_count` | 912,172 | 192,183 | -719,989 | -78.93% |
| `synth-control` | `peak_delta_bytes` | 94,327,080 | 94,350,368 | +23,288 | +0.02% |
| | `retained_delta_bytes` | 194,800 | 194,800 | 0 | 0.00% |
| | `total_alloc_bytes` | 418,421,181 | 418,464,965 | +43,784 | +0.01% |
| | `total_alloc_count` | 4,377,743 | 4,378,585 | +842 | +0.02% |

进程 Max RSS 对比（Maven 基准进程整体，`/usr/bin/time`）：

| 用例 | main Max RSS | perf Max RSS | Δ | Δ% |
|---|---:|---:|---:|---:|
| `ruoyi-vue-pro` | 101,548 KB | 44,864 KB | -56,684 KB | -55.82% |
| `spring-ai-alibaba` | 102,308 KB | 42,304 KB | -60,004 KB | -58.65% |
| `synth-bom` | 77,156 KB | 8,204 KB | -68,952 KB | -89.37% |
| `synth-control` | 131,684 KB | 131,308 KB | -376 KB | -0.29% |

说明与边界：

- `retained_delta_bytes` 为 0 变化，是因为 `Resolver`（含缓存的有效 POM 与共享的 BOM 受管表）只在导入过程中存在，导入结束后全部释放；返回的 `ProjectGraph` 布局与内容在两分支间完全相同（如 `ruoyi-vue-pro` 的 412,172 字节、`spring-ai-alibaba` 的 247,264 字节来自图结构本身）。
- 共享 BOM 场景收益显著：`synth-bom` 峰值堆下降 94.8%、累计分配下降 85.3%、耗时下降 70.7%；真实项目峰值堆下降 64.1%–68.0%，累计分配下降 17.1%–20.5%。
- 边界确认：`synth-control` 中子模块仍通过继承的 `<dependencyManagement>` 各自构造 1,500 条 `own` 条目，无法共享 BOM 表，因此指标基本中性（峰值、字节数、次数 +0.01%–0.02%，耗时 -0.45%）。

### 4.2 类路径索引构建（`classfile::ClassPath::build`）

运行条件：`project_model::build_class_path(&graph)`，先执行 1 次预热构建并丢弃（使磁盘索引缓存与线程池热启动），再计时 5 次；另做一次反序 10 次复测验证稳定性。

完整耗时（毫秒，中位数与最小–最大）：

| 用例（类数；容器数） | main 中位数（最小–最大） | perf 中位数（最小–最大） | Δ 中位数 | Δ% |
|---|---:|---:|---:|---:|
| `ruoyi-vue-pro`（184,094 类；625 容器，含 JDK 8） | 76.931（73.572–77.602） | 78.194（76.592–84.484） | +1.263 | +1.64% |
| `spring-ai-alibaba`（155,241 类；589 容器，含 JDK 17） | 75.098（74.446–79.361） | 85.489（81.419–90.329） | +10.391 | +13.84% |
| `ruoyi-vue-pro` 复测（10 次，perf 先跑） | 68.838（66.955–74.114） | 77.760（76.673–80.851） | +8.922 | +12.96% |
| `spring-ai-alibaba` 复测（10 次，perf 先跑） | 75.051（69.167–93.182） | 81.476（75.597–84.927） | +6.425 | +8.56% |

精确堆分配（测量时 `ClassPath` 仍存活；基线为已加载的 `ProjectGraph`）：

| 用例 | 指标 | main | perf | Δ | Δ% |
|---|---|---:|---:|---:|---:|
| `ruoyi-vue-pro` | `retained_delta_bytes`（`ClassPath` 活堆） | 71,045,699 | 57,498,155 | -13,547,544 | -19.07% |
| | `peak_delta_bytes` | 74,545,835 | 65,850,175 | -8,695,660 | -11.66% |
| | `total_alloc_bytes` | 195,695,504 | 184,721,740 | -10,973,764 | -5.61% |
| | `total_alloc_count` | 749,652 | 765,410 | +15,758 | +2.10% |
| `spring-ai-alibaba` | `retained_delta_bytes`（`ClassPath` 活堆） | 72,197,536 | 54,953,836 | -17,243,700 | -23.88% |
| | `peak_delta_bytes` | 75,275,856 | 67,741,712 | -7,534,144 | -10.01% |
| | `total_alloc_bytes` | 202,618,465 | 189,028,357 | -13,590,108 | -6.71% |
| | `total_alloc_count` | 790,953 | 805,934 | +14,981 | +1.89% |

结构诊断（两分支的 `summaries()` 结构与计数完全一致）：

| 项目 | `summaries.len()` | `size_of::<ClassSummary>()` | `next_pow2` | `Vec::push` 理论容量浪费 | 父类型/接口总条目 | `len <= 23` 内联条目 | `len > 23` 堆条目（出现次数） | `len > 23` 唯一字符串数 | 重复出现次数 | 可省负载字节 | 估算可省 `Arc` 分配字节 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `ruoyi-vue-pro` | 184,094 | 80 | 262,144 | 6,244,000 | 259,392 | 120,052 | 139,340 | 31,082 | 108,258 | 4,566,914 | 6,685,928 |
| `spring-ai-alibaba` | 155,241 | 80 | 262,144 | 8,552,240 | 219,290 | 98,077 | 121,213 | 31,259 | 89,954 | 4,288,202 | 6,041,240 |

记忆节省来源说明（三者叠加后与实测常驻活堆下降 13.5–17.2 MB 吻合）：

1. **`summaries` 精确容量**：`Vec::push` 增长到 `next_pow2 = 262,144` 容量时，`ClassSummary` 大小 80 字节，理论冗余分别为 6.24 MB（`ruoyi-vue-pro`）与 8.55 MB（`spring-ai-alibaba`）；`reserve_exact(total)` 与 `shrink_to_fit()` 消除了这部分浪费。
2. **>23 字节父类型/接口名的 `SmolStr` 去重**：`SmolStr` 对长度 ≤23 字节的字符串内联存储、0 堆分配；超过 23 字节时使用 `Arc<str>`（16 字节头 + 负载，8 字节对齐）。两个项目分别有 139,340 与 121,213 次堆字符串出现，只有 31,082 与 31,259 个唯一值，重复 108,258 与 89,954 次；按 `Arc<str>` 实际分配大小估算共节省约 **6.69 MB** 与 **6.04 MB** 堆分配（仅负载字节为 4.57 MB 与 4.29 MB）。`shadowed` 路径同样复用 `self.classes` 已有键，避免被遮蔽类名的重复字符串。
3. **`Entry::Vacant` 初始容量与剩余差额**：`vec![summary_idx]` 初始容量为 1（此前 `Vec::new()` 首次 `push` 直接分配到容量 4），对子类很少的父类型减少了 `subtypes` 中各 `Vec<u32>` 的容量冗余。实测常驻堆总节省比“第 1 项 + 第 2 项”理论值之和还多约 0.6 MB（`ruoyi-vue-pro`）至 2.65 MB（`spring-ai-alibaba`），量级与该项贡献一致。其代价是 `Vec` 从容量 1 向后增长时会多触发若干次小分配/重分配，导致 `total_alloc_count` 上升约 2%（+2.10% / +1.89%）。
4. **耗时解释**：在 `System` + 原子计数分配器的微基准下，热构建耗时略慢几毫秒（+1.3–10.4 ms，约 +2%–14%，10 次反序复测结论一致），主要来自额外的 `reserve_exact` / `shrink_to_fit` 工作、上述更多的小分配，以及计数分配器的原子操作/多线程竞争放大开销；`total_alloc_bytes` 仍下降 5.6%–6.7%。在真实 `mimalloc` 端到端测试中未观察到该回归（见 4.3，`Class path` 阶段反而略快但存在噪声，整体墙钟时间持平）。

### 4.3 端到端 Release CLI（`mimalloc`）

#### `java-analyzer classpath`

- `spring-ai-alibaba`（每分支 3 次，无 `mvn` 调用、0 条告警）：

| 分支 | 墙钟时间（3 次） | 墙钟中位数 | Max RSS（3 次） | RSS 中位数 |
|---|---|---|---:|---:|
| main | 1.31 s / 1.25 s / 1.26 s | 1.26 s | 93,004 / 102,992 / 102,860 KB | 102,860 KB |
| perf | 1.19 s / 1.19 s / 1.20 s | 1.19 s | 53,676 / 53,428 / 53,436 KB | 53,436 KB |
| Δ（main → perf） | — | -0.07 s（-5.56%） | — | **-49,424 KB（-48.05%）** |

两分支标准输出逐字节一致（2,053 行）。

- `ruoyi-vue-pro`：由于本地 Maven 仓库缺少 `yudao-module-*-api:2.2.0-jdk8-snapshot` 等构件，CLI 默认配置（`maven_use_cli = true`）在两分支上都会触发 `mvn` 兜底且解析失败（各 4 条 WARN、输出 9 条提示），耗时受外部 `mvn` 进程主导（main 9.10 s / 696,712 KB，perf 8.88 s / 705,528 KB，RSS 含 `mvn` 子进程），因此不做 3 次计时统计；两分支标准输出仍逐字节一致（7,979 行）。不计 `mvn` 外部干扰的纯静态导入数据见 4.1。

#### `java-analyzer analysis-stats spring-ai-alibaba`

每分支各运行 2 次，单次墙钟约 21.5–22.2 s；功能输出完全一致（588 个库、155,241 个类、564 个文件 / 100,689 行、8,202 个符号、0 个语法错误、2 个语义错误、表达式类型已知率 99.7%，各类诊断计数相同）。

| 指标 | main 第 1 / 第 2 次 | perf 第 1 / 第 2 次 | 中位数 Δ（main → perf） |
|---|---|---:|
| `Project` 导入阶段耗时 | 1.31 s / 1.25 s | 1.22 s / 1.19 s | -0.075 s（-5.86%） |
| `Class path` 阶段耗时 | 89.61 / 84.58 ms | 74.46 / 78.55 ms | -10.59 ms（-12.16%，噪声较大） |
| 总墙钟时间 | 21.91 / 21.65 s | 21.48 / 22.23 s | +0.075 s（+0.34%，基本持平） |
| `/usr/bin/time -v` Max RSS | 546,712 / 536,152 KB | 517,576 / 524,960 KB | **-20,164 KB（-3.72%）** |
| 进程内打印的内存峰值 | 534 / 524 MB | 505 / 513 MB | **-20 MB（-3.78%）** |
| 补全命中率采样耗时 | 4.65 / 4.55 s | 4.42 / 4.38 s | -0.20 s（-4.3%） |
| 编辑后延迟阶段耗时 | 14.37 / 14.29 s | 14.30 / 15.10 s | 基本持平 / 噪声内 |

在 `mimalloc` 端到端分析中，内存收益与组件微基准一致（约减少 20 MB 峰值 RSS），耗时为噪声水平，未见 `ClassPath::build` 微基准中几毫秒量级的回归。

## 5. 后续可继续优化方向

- `crates/classfile/src/lib.rs`：
  - `subtypes` 插入时复用 `self.classes` 已有的 `SmolStr` 键（可再消去约 3.1 万跨表重复键，并减少 `entry(parent.clone())` 带来的 `Arc` 引用计数抖动）。
  - 为 `self.classes` 预留容量（目前仅 `summaries` 做了 `reserve_exact`）。
- `crates/project-model/src/maven.rs`：
  - 针对非 BOM 的大型 `<parent>` `<dependencyManagement>` 继承场景（对照组峰值约 94 MB），在子模块未覆盖相关属性时可考虑复用父级 `own` 表。

## 6. Salsa 缓存内存归因与 P0 / P1 / P2 优化

### 6.1 测量方法与工程规模

除前文的 Maven / `ClassPath` 基准外，另外用一个独立的 release 分析程序（包装 `std::alloc::System` 的计数 `GlobalAlloc` 统计精确 `live_bytes` / `peak_bytes`，并读取 `/proc/self/status` 的 `VmRSS` / `VmHWM`）把一次完整全量分析拆成 Stage 0–11，在每个阶段前后记录活堆。被分析的两个真实工程：

| 项目 | 构建 / 依赖 | 工作区源码 | 声明 / 体 / 表达式 / 诊断 |
|---|---|---|---|
| `spring-ai-alibaba` | Maven；12 个模块、588 个库；JDK 17；类路径 155,241 个类 | 564 个文件、100,689 行 | 1,057 个类 ID、5,748 个方法、2,335 个字段；7,002 个体、100,442 个表达式（99.7% 类型已知）、1,093 条诊断 |
| `elasticsearch` | Gradle；418 个模块、647 个库；JDK 21；类路径 306,323 个类 | 26,642 个文件、5,220,063 行 | 45,521 个类 ID、317,936 个方法、106,327 个字段；378,779 个体、7,280,799 个表达式（99.6% 类型已知）、51,370 条诊断 |

Stage 定义：Stage 0 进程基线；1 `load_projects`；2 `build_class_path`；3 加载源码 + `Vfs` + `AnalysisHost.apply_change`；4 全量 `item_tree_and_map`；5 `prime_caches`；6 工作区签名（`class_data` / `supertypes` / 成员签名）；7 全体推断（`body_source` / `infer_tracked` / `infer_located`）；8 `body_tree_tracked`；9 `ide_diagnostics::diagnostics`；10 触发 salsa LRU 淘汰（`AnalysisHost::trigger_lru_eviction()`，不推进 revision）；11 释放全部分析状态做泄漏检查。

### 6.2 Stage 0–11 内存归因摘要（P0 + P1 之后）

| Stage | `spring-ai-alibaba` 阶段增量（字节） | `elasticsearch` 阶段增量（字节） | 说明 |
|---|---:|---:|---|
| 0 进程基线 | 3,115 | 3,111 | 接近 0 |
| 1 `load_projects` | 247,301 | 1,313,670 | 峰值在一次性构建工程模型时短暂达到 ~23.8 MB / ~42.9 MB |
| 2 `build_class_path` | 55,044,756 | 108,166,134 | `ClassPath` 常驻 |
| 3 源码 + `Vfs` + `apply_change` | 7,448,762 | 475,125,553 | |
| 4 `item_tree_and_map` | 8,020,360 | 430,195,792 | |
| 5 `prime_caches` | 47,140,752 | 168,021,424 | 符号 / 类型 / 二进制索引 |
| 6 工作区签名 | 14,914,129 | 396,654,496 | `ClassData` / `MethodSig` / `FieldSig` |
| 7 全体推断 | **74,297,292** | **3,763,301,997** | 见 6.4：相对 Pre-P0 已压缩约 11.0% / 13.7% |
| 8 `body_tree_tracked` | 5,982,068 | 302,359,228 | 每体第二份 `GreenNode` |
| 9 诊断 | 19,412,733 | 957,612,786 | 文件 / 体级检查结果与辅助查询 |
| 10 `trigger_lru_eviction()` | **-11,480,784** | **-3,047,847,591** | 本轮活堆：**221,030,400** / **3,554,906,498**；释放 Stage 9 的 4.94% / 46.16% |
| 11 释放全部状态 | -220,915,200 | -3,554,791,274 | 残留 115,200 B / 115,224 B，无泄漏；耗时 16.4 ms / 2,843.4 ms |

### 6.3 三部分优化内容

**P0：Salsa LRU 上限（11 个体 / 诊断级查询）**

为全量分析后才需要一次性常驻的查询加 `#[salsa::tracked(lru = ...)]`：

- `lru = 2048`（7 个）：`body_source`、`infer_located`、`infer_tracked`（`hir-ty`）；`body_tree_tracked`（`hir-ty`）；`body_basic`、`body_full`（`ide-diagnostics`）；`file_contains`（`ide-diagnostics`）。
- `lru = 256`（4 个）：`bodies_tracked`、`known_type_names`、`default_diagnostics`（`ide-diagnostics`）；`method_ref_names`（`ide-diagnostics`）。

**P1：紧凑 `BodyInference` 与零克隆 `InferenceResult`**

- 推断过程改用 `BodyInferenceBuilder` 持有可变 `FxHashMap<TextRange, T>` 和 `Vec`；推断结束时 `finish()` 把每张哈希表经 `freeze_map` 转成 `Vec<(TextRange, T)>`、按 `(start, end)` 排序并收成 `Box<[(TextRange, T)]>`，`locals` / `diagnostics` 也 `into_boxed_slice()`。`lookup_range` 对有序切片做 `binary_search_by_key`。
- `InferenceResult` 从“`Arc<BodyInference>` + 复制并平移过的 `Vec<LocalData>` + `Vec<InferDiagnostic>`”缩减为仅 `{ offset: TextSize, data: Arc<BodyInference> }`；`InferenceResult::new` 不再分配任何 `Vec`。`LocalData::decl_range` 改为 `pub(crate)`，对外通过 `local_decl_range` / `local_with_range` / `locals_with_ranges` 按偏移即时换算；`diagnostics()` 返回零堆分配的 `(TextRange, &InferDiagnosticKind)` 迭代器；`locals()` / `local()` 保持零拷贝。
- `size_of::<InferenceResult>()` 从 **64 B 降到 16 B（-75%）**；`LocalData` 72 B、`InferDiagnostic` 88 B 不变，但每个体的存储不再带哈希表桶 / 稀疏容量，且 `infer_located` 不再复制 locals 与 diagnostics。

**P2：LSP 空闲 / `didClose` 触发 Salsa LRU 回收**

- `ide::AnalysisHost::trigger_lru_eviction(&mut self)` 直接调用 `salsa::Database::trigger_lru_eviction`：不推进 revision、不使未超限缓存失效。
- `java-analyzer::GlobalState` 增加 `lru_gc_at` 计时器：`didCloseTextDocument` 安排 5 秒后回收，每次回复 LSP 请求安排 30 秒后回收（保留更早的截止时间）；到点时若正在预热 / 导入、存在 `pending_opens` 或 `library_scans`，或 `host.trigger_lru_eviction()` 返回 `false`（仍有活跃快照，`is_only_handle()` 为假），则 5 秒后再检查且绝不打断活跃工作；否则执行 LRU 淘汰并调用 `release_idle_worker_memory()` 把 mimalloc 空闲页还给系统。若已安排 `release_replaced_results`，空闲回收不会取消它。

### 6.4 精确堆对比：Pre-P0 vs P0 vs P0 + P1

`size_of`：`InferenceResult` 64 B → 16 B；Stage 10 本轮用 `trigger_lru_eviction()`（不推进 revision、零分配）完成，P0 列用一次 1 文件低耐久度编辑推进 revision 触发淘汰。

#### `spring-ai-alibaba`（564 文件 / 7,002 体）

| 指标 | Pre-P0 | P0 | P0 + P1 | P0+P1 相对 Pre-P0 | P0+P1 相对 P0 |
|---|---:|---:|---:|---:|---:|
| Stage 7 推断增量 | 83,469,660 B（83.47 MB） | 83,908,520 B（83.91 MB） | **74,297,292 B（74.30 MB）** | **-9,172,368 B（-10.99%）** | -9,611,228 B（-11.45%） |
| Stage 7 平均每体 | 11,920.8 B | 11,983.5 B | **10,610.9 B** | -1,309.9 B | -1,372.6 B |
| Stage 9 活堆 | 241,249,269 B（241.25 MB） | 242,365,577 B（242.37 MB） | **232,511,184 B（232.51 MB）** | -8,738,085 B（-3.62%） | -9,854,393 B（-4.07%） |
| Stage 10 淘汰后活堆 | 237,973,117 B（237.97 MB） | 228,212,223 B（228.21 MB） | **221,030,400 B（221.03 MB）** | **-16,942,717 B（-7.12%）** | -7,181,823 B（-3.15%） |
| Stage 9 → 10 净释放 | 3,276,152 B（1.36%） | 14,153,354 B（5.84%） | **11,480,784 B（4.94%）** | +8,204,632 B | -2,672,570 B |

#### `elasticsearch`（26,642 文件 / 378,779 体）

| 指标 | Pre-P0 | P0 | P0 + P1 | P0+P1 相对 Pre-P0 | P0+P1 相对 P0 |
|---|---:|---:|---:|---:|---:|
| Stage 7 推断增量 | 4,358,517,320 B（4,358.52 MB） | 4,401,189,370 B（4,401.19 MB） | **3,763,301,997 B（3,763.30 MB）** | **-595,215,323 B（-13.66%）** | -637,887,373 B（-14.49%） |
| Stage 7 平均每体 | 11,506.8 B | 11,619.4 B | **9,935.4 B** | -1,571.4 B | -1,684.1 B |
| Stage 9 活堆 | 7,163,924,506 B（7,163.92 MB） | 7,240,270,541 B（7,240.27 MB） | **6,602,754,089 B（6,602.75 MB）** | -561,170,417 B（-7.83%） | -637,516,452 B（-8.81%） |
| Stage 10 淘汰后活堆 | 6,862,917,479 B（6,862.92 MB） | 3,587,766,080 B（3,587.77 MB） | **3,554,906,498 B（3,554.91 MB）** | **-3,308,010,981 B（-48.20%）** | -32,859,582 B（-0.92%） |
| Stage 9 → 10 净释放 | 301,007,027 B（4.20%） | 3,652,504,461 B（50.45%） | **3,047,847,591 B（46.16%）** | +2,746,840,564 B | -604,656,870 B |

说明：

- Stage 7 增量直接体现 P1 的压缩效果（体推断结果在所有体上不再使用哈希表和重复 `Vec`）：spring-ai-alibaba -11.0%，elasticsearch -13.7%（相对 Pre-P0），两者平均每体推断内存从 ~11.5–11.9 KB 降到 ~9.9–10.6 KB。
- Stage 10 是 P0 + P1 叠加后的结果：spring-ai-alibaba 相对 Pre-P0 减少 16.94 MB（-7.12%）；elasticsearch 相对 Pre-P0 减少 3.31 GB（-48.20%）。相对 P0，elasticsearch Stage 10 只再降 32.86 MB（-0.92%），因为 378,779 个体远超 2,048 的 LRU 上限，P0 的淘汰已经释放了大部分体查询值，P1 在淘汰后的主要收益集中在前述 Stage 7 活堆和 Stage 9 峰值上。

### 6.5 端到端 Release CLI（`mimalloc`）

#### `java-analyzer analysis-stats spring-ai-alibaba`（每次 2 轮）

功能输出一致（588 个库、155,241 个类、564 个文件 / 100,689 行、8,202 个符号、0 个语法错误、2 个语义错误、99.7% 表达式类型已知、诊断计数相同）。各编辑类型的重新推断体数量完全一致（例如方法体内插入/删除字符、插入语句、改局部变量名均为当前文件 33 / 589、依赖文件 0 / 195）。

| 指标 | Pre-P0 第 1 / 第 2 次 | P0 第 1 / 第 2 次 | P0 + P1 第 1 / 第 2 次 | 中位数 Δ（Pre-P0 → P0+P1） |
|---|---|---|---|---:|
| 总墙钟时间 | 21.48 / 22.23 s | 22.54 / 22.46 s | 23.23 / 23.81 s | +1.66 s（+7.6%） |
| `/usr/bin/time -v` Max RSS | 521,268 KB 中位（517,576 / 524,960） | 520,742 KB（520,536 / 520,948） | **504,286 KB（507,552 / 501,020）** | **-16,982 KB（-3.26%）** |
| 进程内打印内存峰值 | 505 / 513 MB | 508 / 509 MB | **496 / 489 MB** | **-16.5 MB（-3.24%）** |
| 工程导入阶段 | 1.22 / 1.19 s | 1.26 / 1.23 s | 1.33 / 1.24 s | +0.08 s |
| 类路径阶段 | 74.46 / 78.55 ms | 79.04 / 80.93 ms | 78.35 / 82.32 ms | +6.83 ms |
| 全量推断阶段 | 451.98 / 456.18 ms | 502.38 / 466.26 ms | 517.49 / 510.47 ms | +60 ms（+13.2%） |
| 补全命中率采样耗时 | 4.42 / 4.38 s | 4.72 / 4.76 s | 4.75 / 4.89 s | +0.42 s（+9.5%） |
| 编辑后延迟阶段 | 14.30 / 15.10 s | 14.91 / 14.91 s | 15.51 / 16.05 s | +1.08 s（+7.3%） |

请求延迟（热缓存 p50）保持同一量级：补全 110.17 / 104.68 µs（Pre-P0）→ 106.86 / 104.84 µs（P0+P1）；悬停 5.81 / 5.55 → 5.54 / 5.42 µs；跳转 4.08 / 4.00 → 3.95 / 3.91 µs；代码操作 90.43 / 87.87 → 88.51 / 87.02 µs；查找引用 503.76 / 501.17 → 498.08 / 458.00 µs；重命名 10.63 / 10.34 → 10.18 / 10.16 µs。端到端内存峰值下降约 16–17 MB，推断阶段排序 / 冻结与编辑延迟有约 5–13% 的小幅上升（部分落在历史基线波动范围内）。

#### `java-analyzer analysis-stats elasticsearch`（热缓存单轮）

| 指标 | Pre-P0 热缓存 | P0 + P1 热缓存 | 变化 |
|---|---:|---:|---:|
| `/usr/bin/time -v` Max RSS | 7,865,096 KB | **7,123,860 KB** | **-741,236 KB（-9.42%）** |
| 进程内打印内存峰值 | 7,681 MB | **6,957 MB** | **-724 MB（-9.43%）** |
| 总墙钟时间 | 3:17.37 | 3:28.37 | +11.00 s（+5.57%） |
| 工程导入 / 类路径 | 1.93 s / 166.15 ms | 1.96 s / 165.67 ms | 基本持平 |
| 符号索引 | 6.18 s | 6.33 s | +0.15 s |
| 全量推断 | 38.41 s | 41.68 s | +3.27 s（+8.51%） |
| 补全命中率采样 | 40.77 s | 43.06 s | +2.29 s（+5.62%） |
| 编辑后延迟阶段 | 85.89 s | 92.11 s | +6.22 s（+7.24%） |
| 补全请求 p50 / 悬停 p50 / 跳转 p50 | 176.08 / 8.92 / 5.08 µs | 177.80 / 9.03 / 5.21 µs | +1% ~ +2.6% |

功能输出一致：34 个语法错误、3,144 条语义错误、99.6% 类型已知率、诊断计数相同。P1 在端到端 `mimalloc` 进程中带来约 724 MB 峰值 RSS 下降（-9.4%），代价是全量推断和编辑阶段约 5–8% 的额外耗时，主要来自推断结束时对哈希表排序冻结为连续数组。

### 6.6 架构说明：Salsa 0.23 的 `evict_value_from_memo_for` 与全仓扫描的残留内存

Salsa 0.23 的 LRU 淘汰在 `function/memo.rs::evict_value_from_memo_for` 中只把 `memo.value = None`，并不删除 `Memo` 条目、`QueryRevisions`（含记录的 `QueryEdge` 依赖边列表）以及查询键 / interner 键；这些结构要到数据库释放或相关失效时才回收。因此：

- 在全仓一次扫完 378,779 个体后，即使 LRU 把体级值淘汰干净，依赖图边、查询 / interner 键，以及未加 LRU 的按文件 / 按类签名缓存（`ClassData`、`body_tree` 等非体级缓存）仍会在 Stage 10 后留下约 3.55 GB（其中 Stage 6 之前约 1.58 GB，剩余约 1.97 GB 是体 / 诊断阶段的依赖与键开销）。这部分不是泄漏（Stage 11 回落到 ~115 KB），但解释了为什么 P0 在全仓扫描上最多只能释放约 50% 活堆，而 P1 的 Stage 7 压缩收益会在 Stage 10 淘汰后部分被“释放得少”抵消。
- 在 LSP 增量使用场景中，每次 revision 只计算打开文件及其邻域的体，LRU 上限（256 个文件 / 2,048 个体）把工作集限制在有界范围内，依赖边也主要来自近期计算过的少量体；P2 在空闲 30 秒或 `didClose` 后 5 秒调用不推进 revision 的 `trigger_lru_eviction()` 及时释放值，再用 `release_idle_worker_memory()` 让 mimalloc 归还空闲页，因此比全仓一次性扫描更能体现 LRU 的内存收益，也不会因推进 revision 使未超限缓存失效或打断用户输入。

### 6.7 测试验证

- `cargo test --workspace` 全量通过，0 失败（仅 `decompiler` 1 个既有 ignored），共 **1,700 passed**（当前 `bd022c7`）：`ide` **443**（含新增 `incremental_tests::trigger_lru_eviction_keeps_cached_queries_valid`，验证 `trigger_lru_eviction()` 后缓存查询与高耐久度查询零重算、编辑后仍只重推断受影响的一个体）、`ide_diagnostics` **459**、`ide_completion` **205**、`ide_db` **40**、`java_analyzer` **144**、`classfile` 23、`project_model` 154、`hir_def` 36、`hir` 2、`base_db` 7、`dap` 96、`parser` 16、`vfs` 14、`syntax` 23、`xtask` 4、`evals` 21、`decompiler` 9、`test-fixture` 4。
- 修改文件编译零警告；端到端 `analysis-stats` 在 `spring-ai-alibaba` 和 `elasticsearch` 上的语法错误、语义错误、类型已知率与诊断计数均与优化前完全一致。

### 6.8 外部统计工具 `ja-mem-stats`

仓库内的 `crates/mem-stats`（bin `ja-mem-stats`）以独立进程统计内存，不进入 `java-analyzer` 二进制：自定义 `GlobalAlloc` 包 `System`，按 `Relaxed` 原子计数记录 `alloc_bytes` / `free_bytes` / `live` / `peak` 及分配、释放、重分配次数，并按 `load_projects` → `build_class_paths` → `load_sources` → `apply_change` → `prime_caches` → `diagnostics` → `lru_eviction` → `release_all` 分阶段打印增量；结束时校验 `alloc - free == live`。

```text
cargo run --release -p mem-stats -- --offline <工程目录>
```

`--offline` 禁止调用 `mvn` / `gradle` 外部命令，便于在不同分支上复现同一输入；需要绝对可比的 RSS 时再用 `/usr/bin/time -v` 或 Linux 下工具打印的 `VmRSS` / `VmHWM`。

自动化 A/B：`scripts/mem-ab.py --runs 2 <工程目录>` 会为 `--baseline`（默认 `origin/main`）创建临时 worktree、把当前 `crates/mem-stats` 注入旧基线并用 `--no-default-features` 构建，共享临时 target 目录构建两版二进制后以 `--json --offline` 运行，输出分阶段 `delta_live` / `peak` / `alloc_bytes` / `free_bytes` / 次数 / 耗时的 baseline-perf-delta 对比表。`elapsed_ms` 受计数分配器原子计数在多线程下的争用影响，只能粗略参考，性能计时仍以不带插桩的 `analysis-stats` 为准。
