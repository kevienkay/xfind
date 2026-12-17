# 产品交互与 UI 验收（2026-12-16，2026-12-17 重测见下）

本轮对应规划中第 3 项「完整产品交互」和第 4 项「兼容性与性能验收」。功能实现与本机自动验证已完成；真实输入法候选窗、屏幕阅读器、多屏/缩放和三平台实机验收单独记录，不以模拟测试代替。2026-12-18 在本机 macOS 上补做了真实窗口、真实拼音输入法和无障碍树验收（见「真实环境验收记录」），仍未完成的项目列在其后。

## 2026-12-17 重测（P0，当前版本 `21568e0` / UI 侧 `735e53c`）

按「重测当前版本并更新状态文档」执行，覆盖文件名、宽查询、正文和连续输入，并分开记录 UI 与 daemon 内存。

**状态：daemon / 引擎侧与 UI 窗口侧均已完成。** daemon 侧于 2026-12-17 22:45 测完；当时这台 Mac
处于锁屏（`CGSSessionScreenIsLocked=Yes`），GPUI 窗口锁屏不出帧，UI 侧推迟到 2026-12-18 00:58 解锁后补测。
UI 二进制由当前 HEAD `735e53c` 构建：相对 `21568e0` 的改动只在 Windows/Linux 平台分支与快捷键模块重构，
macOS 的渲染与搜索路径未变。

### 测量条件

- Apple M4、16 GiB、macOS，主显示器 2560×1440；测量使用独立的私有数据库与独立服务进程，用户自己的 `fastfind-ui` 与 `fastfind serve` 仍在运行。
- 冻结快照副本：**3,318,397 节点**（2,883,350 文件 / 436,569 目录），313,465,621 字节，复制自
  `~/.fastfind/root/native-index/snapshot.bin`（2026-12-17 22:45）。
- 正文索引：`~/.fastfind/root/content-index`，由冻结服务以 `ContentEngine::open_read_only` 只读挂载
  （不加锁、不创建文件，不修改用户索引）；它是用户正在使用的索引，不是冻结副本，测量期间守护进程仍可能写入。
- 被测服务：`target/release/examples/ui_baseline_service`（无窗口、无文件系统追赶），经与窗口相同的
  Unix socket 换行 JSON 协议查询。
- 口径：`engine_ms` 为服务端 `SearchResponse.took_ms`；`ipc_ms` 为客户端从发出请求到读到回复的墙钟时间
  （含引擎、序列化与 IPC）。每类 101 轮，去掉预热第 0 轮，保留 100 个样本；页大小 200。

### 结果（daemon / IPC）

| 用例 | 模式 | 候选数 | 行数 | engine P50 | engine P95 | IPC P50 | IPC P95 |
|---|---|---:|---:|---:|---:|---:|---:|
| `chrome` | filename | 87,188 | 200 | 1.00 ms | 1.04 ms | 1.10 ms | 1.13 ms |
| `a`（宽查询） | filename | 2,146,866 · unranked | 200 | 11.39 ms | 12.25 ms | 11.50 ms | 12.37 ms |
| `ab` | filename | 214,139 | 200 | 7.49 ms | 7.70 ms | 7.59 ms | 7.81 ms |
| `co` | filename | 856,022 | 200 | 18.51 ms | 18.73 ms | 18.60 ms | 18.84 ms |
| `report` | filename | 89,367 | 200 | 1.14 ms | 1.18 ms | 1.23 ms | 1.29 ms |
| `path:project` | filename | 443,067 | 200 | 4.26 ms | 4.34 ms | 4.33 ms | 4.42 ms |
| `size:>1MB` | filename | 23,595 | 200 | 1.06 ms | 1.16 ms | 1.14 ms | 1.24 ms |
| `chrome` | fulltext + 片段 | 0 | 200 | 17.43 ms | 18.01 ms | 17.60 ms | 18.18 ms |
| `report` | fulltext + 片段 | 0 | 200 | 13.26 ms | 13.73 ms | 13.43 ms | 13.91 ms |

在引擎 / IPC 口径下，全部 9 个用例的 P95 都不超过 18.84 ms：最慢的是两字符 `co`（18.84 ms）和正文
`chrome`（18.18 ms），宽查询 `a` 为 12.37 ms。按「普通查询 ≤50 ms、宽查询 ≤100 ms」的目标，daemon 侧
已有余量；UI 的 input→paint 数字见下面「连续输入与 UI 端到端」一节。

### 内存（UI 与 daemon 分开）

daemon（冻结服务，挂只读正文索引，预热 101 轮后）：

| 进程 / 状态 | RSS | macOS footprint | 峰值 footprint |
|---|---:|---:|---:|
| 冻结服务 daemon，预热后 | 415.77 MiB | 269.80 MiB | 492.60 MiB |
| 空闲 2 秒后 | 415.77 MiB | 269.80 MiB | 492.60 MiB |

RSS 含映射的 postings 页与正文索引 reader 的驻留页；footprint 小于 RSS，两者都列出。与 2026-12-16
的 211.14 MiB RSS / 310.30 MiB footprint 不可直接比较：索引规模不同，这次还只读挂载了正文索引。

引擎分配器（`memory_search` example，同一冻结快照 + 只读正文索引，100 次/组，见
[engine-2026-12-17-memory-search.txt](benchmarks/engine-2026-12-17-memory-search.txt)）：

| 项目 | 分配器记录的存活字节 |
|---|---:|
| 核心结构（v8 快照） | 382,952,822 B ≈ 365.20 MiB |
| 打开正文只读引擎后的额外分配 | 5,718,950 B ≈ 5.45 MiB |

`memory_search` 的引擎延迟与 daemon 表一致（`chrome` P95 0.759 ms、`a` 11.765 ms、`co` 18.058 ms、
正文 `chrome` 15.588 ms / `report` 13.220 ms）。本轮**没有**做新的内存压缩：现有索引上的分配器存活
字节是 365.2 MiB（核心）+ 5.45 MiB（正文只读）；是否继续压缩等 UI / daemon 完整重测后再决定。

**UI 内存**（与 daemon 分开）：21 轮延迟运行预热后 UI RSS **83.84 MiB** / footprint **88.80 MiB**
（峰值 footprint 90.60 MiB），空闲 2 秒后 83.92 / 88.90 MiB；100 轮连续输入运行的 5 次检查点见下节，
200 → 1,000 次查询 RSS 只多 0.17 MiB、footprint 从第 400 次起不再变化。2026-12-16 的 UI 数字
（87.72 MiB RSS / 89.20 MiB footprint）对应旧版列表布局，不与本轮合并比较。

### 连续输入与 UI 端到端（2026-12-18 00:58 解锁后补测）

**口径**：`bench-ui.py` 启动私有服务与真实 `fastfind-ui` 窗口（独立 db，不影响用户的 `fastfind-ui`），
探针逐用例写入查询并等待绘制完成，记 `input_to_paint`（按键 → 结果帧绘制完成）、`input_to_frame`、
`input_to_reply` 与 `engine`。10 个用例与 `apps/ui/src/probe.rs` 的 `CASES` 一一对应：7 个文件名 / 过滤、
2 个正文（FullText + 片段）、1 个逐字符输入（`chrome` 每 25 ms 一键，共 7 键，测最后一键到绘制完成，
中间请求像真实输入一样被最新查询取代）。页大小 200，`rows_min = 200` 表示每次结果都满页。

**延迟（21 轮，第 0 轮预热不计，每类 20 个样本）**：

| 用例 | 模式 | engine P95 | IPC P95 | input_to_reply P95 | input_to_frame P95 | input_to_paint P50 | input_to_paint P95 |
|---|---|---:|---:|---:|---:|---:|---:|
| `chrome` | filename | 2.19 ms | 2.57 ms | 2.57 ms | 31.81 ms | 12.37 ms | **15.84 ms** |
| `a`（宽查询） | filename | 23.12 ms | 23.37 ms | 23.39 ms | 48.84 ms | 32.99 ms | **35.02 ms** |
| `ab` | filename | 13.53 ms | 13.79 ms | 13.81 ms | 45.55 ms | 29.07 ms | 30.56 ms |
| `co` | filename | 29.67 ms | 29.87 ms | 29.89 ms | 49.19 ms | 31.42 ms | 33.92 ms |
| `report` | filename | 1.95 ms | 2.19 ms | 2.21 ms | 32.61 ms | 14.42 ms | 16.83 ms |
| `path:project` | filename | 7.28 ms | 7.46 ms | 7.47 ms | 32.48 ms | 14.66 ms | 16.84 ms |
| `size:>1MB` | filename | 2.41 ms | 2.64 ms | 2.66 ms | 32.45 ms | 14.36 ms | 17.67 ms |
| `chrome` | fulltext + 片段 | 32.43 ms | 32.77 ms | 32.79 ms | 63.33 ms | 46.22 ms | **48.63 ms** |
| `report` | fulltext + 片段 | 31.85 ms | 32.14 ms | 32.15 ms | 63.31 ms | 46.87 ms | **48.09 ms** |
| `chrome`（连续输入） | filename | 1.84 ms | 2.11 ms | 2.13 ms | 32.57 ms | 16.81 ms | 17.24 ms |

**验收线**：普通查询 `input_to_paint` P95 ≤ 50 ms —— 文件名 / 过滤与连续输入为 15.84–17.67 ms（连续输入
17.24 ms），**正文两例 48.63 / 48.09 ms，通过但只剩约 1.4 ms 余量**，是当前最紧的一档；宽查询 `a` P95
35.02 ms ≤ 100 ms。拆开看，`chrome` 的回复 2.57 ms 到绘制 15.84 ms 之间约 13 ms 是提交与帧呈现；
正文用例回复 32.79 ms、绘制 48.63 ms，查询本身占了大头，帧呈现仍约 16 ms。

**连续输入与内存（100 轮 × 10 用例 = 1,000 次查询，每 20 轮采一次内存）**：

| 检查点 | UI RSS | UI footprint | UI 峰值 footprint |
|---|---:|---:|---:|
| 200 次查询 | 88.78 MiB | 89.70 MiB | 91.20 MiB |
| 400 次查询 | 88.91 MiB | 89.80 MiB | 91.20 MiB |
| 600 次查询 | 88.94 MiB | 89.80 MiB | 91.20 MiB |
| 800 次查询 | 88.94 MiB | 89.80 MiB | 91.20 MiB |
| 1,000 次查询 | 88.95 MiB | 89.80 MiB | 91.20 MiB |
| 空闲 2 秒后 | 88.97 MiB | 89.80 MiB | 91.20 MiB |

200 → 1,000 次查询 RSS 只增加 0.17 MiB，footprint 从第 400 次起完全持平，没有持续增长。同一轮 soak 里
daemon RSS 406.09 MiB / footprint 288.20 MiB（峰值 470.60 MiB）。注意 soak 是另一个进程：它的 200 次
检查点（88.78 MiB）比 21 轮运行的预热值（83.84 MiB）高约 5 MiB，两者查询量级相同，差异来自两次进程
运行的基线（字形 / 图集等一次性分配），所以增长要看同一进程内的检查点序列。

同一 soak 的 1,000 次查询里各用例 `input_to_paint` P95（99 样本）：`chrome` 16.30、`a` 34.83、`ab` 30.46、
`co` 33.81、`report` 16.80、`path:project` 17.19、`size:>1MB` 17.29、正文 `chrome` 48.95、正文 `report`
47.91、连续输入 19.34 ms —— 与 21 轮运行一致。

复现（窗口会自行激活并占用焦点约 1 分钟；out 必须是新目录）：

```sh
cargo build --release -p fastfind-ui
cargo build --release -p fastfind-app --example ui_baseline_service

# 延迟（21 轮 × 10 用例 = 210 次查询，第 0 轮预热不计）
python3 scripts/bench-ui.py --snapshot /tmp/ff-p0-2026-12-17/snapshot.bin \
  --content-dir ~/.fastfind/root/content-index --rounds 21 --out /tmp/ui-check
# 连续输入与内存（100 轮 × 10 用例 = 1,000 次查询，每 200 次采一次内存）
python3 scripts/bench-ui.py --snapshot /tmp/ff-p0-2026-12-17/snapshot.bin \
  --content-dir ~/.fastfind/root/content-index --rounds 100 --memory-checkpoints --out /tmp/ui-memory-check
```

### 附件

- [daemon 查询统计](benchmarks/daemon-2026-12-17-queries.csv)
- [daemon 结果与内存](benchmarks/daemon-2026-12-17-results.json)
- [引擎分配器与延迟](benchmarks/engine-2026-12-17-memory-search.txt)
- [UI 查询统计（21 轮）](benchmarks/ui-product-2026-12-17-queries.csv)
- [UI 结果与内存（21 轮）](benchmarks/ui-product-2026-12-17-results.json)
- [UI 连续输入与内存检查点（100 轮）](benchmarks/ui-product-2026-12-17-soak.json)
- [UI 连续输入查询统计（100 轮）](benchmarks/ui-product-2026-12-17-soak-queries.csv)

## 已实现的产品流程

- 类型、大小、修改时间、目录筛选可组合，使用 daemon 已有的结构化过滤 API。空输入时也可仅靠筛选查看结果；清除筛选保留查询文字。
- 目录选择使用系统文件夹对话框。过滤目录追加平台分隔符，避免把相邻的同前缀目录一起选入；这是搜索范围，不改变索引范围。
- 结果旁提供「Show in folder」「Copy path」；鼠标、键盘均使用当前选中行，旧查询或离线结果不会被快捷操作误用。
- Tab / Shift+Tab 正常遍历，Enter / Space 激活按钮，Ctrl+Tab 切换搜索模式。设置页和首次引导可全程使用键盘，小窗口会滚动显示焦点，失败聚焦重试，索引完成后聚焦搜索框。
- 输入法组合态期间把按键交还输入组件，并保护整次按键事件，防止组件取消组合态后继续匹配外层 Escape 等绑定。普通 Enter 打开当前文件。
- 首次索引和设置维护共享进度读取、取消与工作进程回收。文件名索引显示实际文件/目录数，正文索引显示实际已读/总数；停止后保留已保存的索引，维护任务结束后重新连接服务。
- 维护失败或停止后可重试任务；首次正文失败可接着重试正文，或直接搜索已保存的名字索引。运行中禁止重复提交及修改任务范围。
- 按钮和复选框使用支持键盘与可访问语义的控件；状态和错误使用 Status / Alert 角色。选中行的次要文字也检查对比度。

| 快捷键 | 行为 |
|---|---|
| Tab / Shift+Tab | 下一个 / 上一个控件 |
| Ctrl+Tab | 文件名 / 文件内容模式 |
| ↑ / ↓、PageUp / PageDown | 搜索框中选择和翻页 |
| Enter | 打开当前结果；输入法组合态由输入组件处理 |
| ⌘F / Ctrl+F | 回到搜索框 |
| ⌘, / Ctrl+, | 打开或返回设置 |
| ⌘Enter / Ctrl+Enter | 在文件管理器定位当前结果 |
| ⌘Shift+C / Ctrl+Shift+C | 复制当前结果路径 |
| Escape | 返回搜索；搜索界面隐藏窗口。组合态优先处理，任务运行中不退出设置 |

## 自动验证

本机 UI **60 项**、后端 **345 项**测试通过，后端 Windows 全目标类型检查通过。Desktop UI CI 在 macOS、Windows、Ubuntu 上构建 UI 并运行无头测试：截至 `735e53c` 的 run，`ubuntu-24.04` 与 `windows-latest` 通过，`macos-latest` 因 runner 排队未完成（本机 macOS 构建与 60 项测试另行通过）。UI 的 Windows/Linux 真实运行仍需实机验证；macOS 真实窗口验收见下一节。

新增覆盖包括：

- 真实 IPC 上的「空查询 + 筛选」与清除筛选，键盘打开菜单并选择文档。
- Tab / Enter / Space、设置返回、首次引导复选框、重试与完成后的焦点恢复；560×320 窗口中的焦点滚动。
- 输入协议的中文预编辑、确认、取消及快捷键保护；普通 Enter 的文件打开请求。测试不启动真实文件关联应用。
- 560 / 760 / 1200 逻辑像素宽度与 1 / 1.25 / 1.5 / 2 倍缩放变化，长中文路径、重音字符和 emoji 的布局。
- 浅深色正文、次要文字与选中状态的对比度检查，采用普通文字 4.5:1 阈值。[W3C 对比度说明](https://www.w3.org/WAI/WCAG22/Understanding/contrast-minimum.html)
- 无进度输出的进程也能停止并回收；进度先于退出被读取；非零退出不被当成成功；诊断采样最多保留 128 条。

## 测量方法

Apple M4、16 GiB、macOS，冻结 v8 索引 **3,381,712 节点**。原生 GPUI 窗口 760×520；使用真正的 IPC、200 条结果页与默认私有 mmap。独立只读服务不做文件系统追赶，不修改用户索引。参考 UI 为本轮前的 `9ff45df` 构建。本节数值对应 `68a25ea` 的列表布局，作为后续 32 px 紧凑单行调整前的基线。

每类查询 21 轮，去掉预热第 0 轮，保留每类 20 次；采样只记录阶段耗时、行数、固定基准用例编号，不记录用户查询文本或结果路径。基线和新版窗口均确认已渲染并处于前台；后台帧节流和可回收图形内存会显著改变数字，未激活窗口的探索记录不作为验收数据。

三个时间口径分开：

1. `engine_ms`：服务端搜索，不含 IPC 和界面。
2. `input_to_paint_ms`：输入状态变更到结果树 CPU 绘制完成，包含排队、IPC、解码和 UI 布局绘制。
3. `input_to_frame_ms`：该次绘制后的 GPUI 回调，通常额外跨一个刷新周期。它是保守的软件代理，不代表 GPU 完成或显示器扫描输出。

界面底栏的 `ms to draw` 使用第 2 项；物理按键和真实输入法处理发生在采样起点之前。不能将上述软件代理宣称为硬件端到端延迟。

本机前台窗口的最终构建结果如下。每格 P95 来自每类 20 个样本，作为本次回归基准，不代表所有硬件和运行压力下的上限。

| 查询 | CPU 绘制 P50 | CPU 绘制 P95 | 绘制后回调 P95 |
|---|---:|---:|---:|
| `chrome` | 14.98 ms | 17.92 ms | 32.48 ms |
| `a` | 31.97 ms | 34.02 ms | 49.06 ms |
| `ab` | 14.11 ms | 17.01 ms | 32.41 ms |
| `co` | 31.53 ms | 33.39 ms | 48.90 ms |
| `report` | 14.52 ms | 16.82 ms | 32.62 ms |
| `path:project` | 14.80 ms | 16.81 ms | 32.46 ms |
| `size:>1MB` | 13.48 ms | 15.34 ms | 30.85 ms |

详细结果、UI/daemon 内存和测量数据见下列附件：

- [查询统计](benchmarks/ui-product-2026-12-16-queries.csv)
- [结果与内存](benchmarks/ui-product-2026-12-16-results.json)
- [连续查询内存](benchmarks/ui-product-2026-12-16-soak.json)

| 进程 / 状态 | RSS | macOS footprint |
|---|---:|---:|
| 基线 UI，预热后 | 69.89 MiB | 88.70 MiB |
| 新版 UI，预热后 | 87.72 MiB | 89.20 MiB |
| 新版 UI，空闲 2 秒后 | 87.72 MiB | 89.20 MiB |
| 独立只读 daemon，预热后 | 211.14 MiB | 310.30 MiB |

本轮 macOS 以 footprint 检查 15 MiB 新增占用预算，并同时报告 RSS。最终受控对比 footprint 增加 **0.50 MiB**，满足这一口径的预算；RSS 增加 **17.83 MiB**，未满足相同数值的 RSS 预算。不同运行中的可回收图形内存和系统压力会影响读数，不能声称所有内存口径都达标。daemon 单独报告，不能把 UI 的约 90 MiB 当成整个产品占用。

700 次连续查询独立运行的 UI 采样如下。达到每个阈值后从外部读取进程内存，查询仍会继续执行。该运行启用周期 vmmap 采样，其延迟数据不用于上面的性能结论。

| 完成查询数采样阈值 | UI RSS | UI footprint |
|---:|---:|---:|
| 140 | 87.52 MiB | 86.20 MiB |
| 280 | 87.58 MiB | 86.30 MiB |
| 420 | 87.59 MiB | 86.30 MiB |
| 560 | 87.59 MiB | 86.30 MiB |
| 700 | 87.59 MiB | 86.30 MiB |

从第 140 次到第 700 次，UI footprint 增长约 **0.10 MiB**，第 280 次起保持稳定，未观察到 UI 持续增长。此轮 daemon 最终 RSS 为 **314.55 MiB**、footprint 为 **312.00 MiB**；mmap 页驻留会随查询变化。这是短时连续查询验证，不能代替长期运行和内存压力测试。

## 真实环境验收记录（2026-12-18，macOS）

**环境**：macOS 26.6.2（25G83）、Apple M4、16 GiB、单屏 Redmi 27 NQ 2560×1440 @60 Hz、界面缩放 1.0（非 Retina）。系统启用的输入源为 `ABC` 与「拼音 – 简体」（SCIM `com.apple.inputmethod.SCIM.ITABC`）。

**被测对象**：`e0b5ca5` 的 `target/release/fastfind-ui` 与 `fastfind`（macOS 代码路径与 `735e53c` 相同），独立 HOME `/tmp/ff-accept/home`（46 个夹具文件：长中文名、日/韩/阿/带重音/emoji 文件名、`report-01..30` 等）和独立数据库 `/tmp/ff-accept/db`。用户自己的 `fastfind-ui`/`fastfind serve` 与 `~/.fastfind` 全程未被修改。

**方法**：真实窗口。用 macOS Accessibility API（`AXUIElement`）读取无障碍树并执行 `AXPress`（VoiceOver 使用的同一接口），用 `CGEvent` 经 WindowServer 发送真实键盘/鼠标事件，用 `TIS` 与系统 `Ctrl+Space` 切换输入源，用 `screencapture -l` 抓取窗口核对渲染。

| 项目 | 结果 | 观察 |
|---|---|---|
| 首次启动面板 | 通过 | 无障碍树包含 `My files`、`The whole disk`、`Also search inside files`（复选框 value=0）、`Build the index`、状态 `Nothing indexed yet.`；`AXPress` `Build the index` 后索引落盘、守护进程启动，面板被搜索界面替换，焦点在搜索框 |
| 键盘输入与结果 | 通过 | `CGEvent` 键入 `report` → 搜索框 value=`report`，可见 10 行结果，每行有可访问名称与完整路径 help；`↓`×2 选中 `report-01.txt`；`⌘Shift+C` 复制选中路径，`pbpaste` 得到 `/private/tmp/ff-accept/home/Documents/reports/report-01.txt` |
| 焦点遍历与控件 | 通过 | `Tab` 依次聚焦 `File names` → `File contents` → `Settings`；`Space` 打开设置（焦点落在 `Back to search`）；`Escape` 返回搜索并恢复输入框焦点，查询保留；`Ctrl+Tab` 切到文件内容模式显示 `Set up file contents…`，再切回恢复 10 行 |
| 设置页与主题 | 通过 | 无障碍树列出 `System` / `Light` / `Dark`、语言下拉、索引目录、热键输入框、`Save preferences` 等；真实鼠标点击 `Dark` 后窗口立即深色并写入 `theme = "dark"`；结束进程重启后仍为深色 |
| 语言切换与阿拉伯语 | 通过 | 点击语言下拉列出 10 种语言与系统项（`AXMenuItem`）；选 `العربية` 后设置页全部标签与托盘菜单（`إظهار FastFind` / `إنهاء FastFind`）即时变为阿拉伯语，写入 `language = "ar"`；布局仍按 LTR（GPUI 无文本方向属性），文本无裁切或重叠 |
| 中文拼音输入法（真实候选窗） | 通过 | 拼音输入源下输入 `nihao`：搜索框显示带下划线的组合文本 `ni hao`，SCIM 候选窗（`AXDialog` / `InputMethodCandidateList`）列出 `你好`、`👋`、`你好吗`、`你号`、`你`…；`↓` 展开候选列表并把高亮移到下一候选 `你哈`，应用结果选择未动；`Escape` 取消组合、候选窗关闭、窗口**不隐藏**且保持焦点、输入清空；输入 `zhongwen` + `Space` 提交 `中文`，查询返回长中文文件名；输入 `zhongwen` + `Enter` 提交原始字母 `zhongwen`，**未打开**已选文件（窗口仍在前台）；组合结束后 `Escape` 才隐藏窗口。运行中用系统 `Ctrl+Space` 切到拼音后同样能组合 |
| 多语言、长文本与字体 | 通过 | 粘贴搜索 `日本語` / `한국어` / `مستند` / `café` / `🚀` 均命中对应文件；超过 60 字的中文文件名在结果行、路径列和底部详情都按省略号截断，命中 `中文` 高亮，无溢出或重叠；阿拉伯语文件名按 bidi 规则显示；emoji 彩色渲染；拉丁、中日韩、阿拉伯字形均无豆腐块 |
| 托盘 / 菜单栏 | 通过 | 无障碍树包含 `AXMenuBar` → 状态菜单 `FastFind`，菜单项 `Show FastFind` / `Quit FastFind`（切换语言后随之本地化）；点击窗口关闭按钮后窗口 `onscreen=false`，执行 `Show FastFind` 后恢复显示；应用不出现在 Dock |
| 全局快捷键 | 通过 | 以 `--hotkey ctrl+alt+shift+k` 启动（避开已安装实例占用的 `cmd+shift+space`），真实按键第一次隐藏窗口、第二次恢复并聚焦；默认快捷键被占用时状态栏显示 `Cannot register cmd+shift+space: Hotkey already registered …` |
| 单实例交接 | 通过 | 运行 `fastfind-ui --db … --query handoff`，第二个进程立即以 0 退出，原窗口输入框变为 `handoff` 并保持前台 |
| 窗口与缩放 | 部分 | 真实窗口 760×552（含标题栏）在 2560×1440 @1x 单屏上渲染正常；本机没有 Retina/多屏，真实 HiDPI、跨屏拖动与热插拔未验证，560×320 与 1/1.25/1.5/2 倍缩放仍只有自动测试覆盖 |
| 屏幕阅读器 | 部分 | 已核对 VoiceOver 所依赖的无障碍树（角色、名称、值、help、焦点、`AXPress` 动作）和托盘菜单；未实际启动 VoiceOver 听读，语音顺序与打断行为未验证 |
| 日文输入法 | 未验证 | 本机只启用 ABC 与简体拼音输入源；组合协议由自动测试覆盖，需在装有日文输入法的机器上补测 |

**阿拉伯语 RTL 边界**：界面文案（含托盘菜单、设置、首次启动面板）已翻译并在真实窗口正确渲染，但 GPUI 目前没有文本方向属性，界面布局仍按 LTR 排布（标签左对齐、按钮文字靠左、省略号位置按 LTR 计算）；结果里的阿拉伯语文件名本身由文本排版按 bidi 规则显示为从右到左。这一点与 README、[UI-EXPERIENCE.md](UI-EXPERIENCE.md) 的说明一致，不在本轮改动范围。

**验收过程中的一个测试方法记录**：用 `TISSelectInputSource` 从外部进程把输入源从 ABC 切回拼音时，已运行的窗口没有立刻按拼音组合（重新启动或以系统 `Ctrl+Space` 切换后正常），所以输入法验收以系统快捷键切换或带拼音输入源启动为准。

## 仍需真实环境验收的项目

本机检测到一块 Redmi 27 NQ 显示器（2560×1440、60 Hz、缩放 1.0）。缩放测试是 GPUI 的模拟事件，未完成真实跨屏移动、热插拔或 Retina 缩放。

| 环境 | 待验收操作 | 通过条件 |
|---|---|---|
| 日文输入法 | 输入假名候选，方向键、Enter、Escape、切换模式 | 确认/取消不打开文件、不隐藏窗口、不打断候选；提交后查询正确（本机无日文输入源，未测） |
| VoiceOver 实际听读 | 遍历筛选、选择结果、定位和复制；读取进度和错误 | 名称、状态、焦点和动作目标一致，进度提示不反复打断输入（无障碍树已核对，语音未听） |
| Windows 100/125/150/200% | 打开、缩放、跨屏拖动、中文输入、Narrator、托盘/热键/关闭/系统打开 | 无裁切、模糊或焦点丢失，系统操作针对正确文件 |
| Linux X11 / Wayland | 系统字体、中文输入、键盘操作、Orca、X11 隐藏状态、Portal 快捷键确认/取消 | 渲染与输入正确，权限/桌面能力不足时可恢复 |
| 双屏及拔屏 / HiDPI | 不同缩放显示器间移动，拔掉窗口所在屏幕后唤出，Retina 屏 | 窗口可见、坐标正确、输入焦点恢复 |
| 长期压力 | 大索引持续搜索、索引任务、内存压力并发 | 与基准分别记录 UI 和 daemon 的占用与尾延迟，不能用 1,000 次查询代替全天运行 |
| Windows / Linux 预发布包 | 按 [RELEASE-PACKAGING.md](RELEASE-PACKAGING.md) 的清单在实机走全新安装、首次索引、升级保留、卸载 | 每步有实机记录；目前只有 CI 裸二进制，没有安装包 |

Windows/Linux 托盘、隐藏/恢复、全局快捷键和系统打开（规划第 2 项 P1）代码已落地，由 Desktop UI CI 编译，待实机走通。macOS 安装包、首次索引、升级保留配置与索引、卸载已验证并脚本化，见 [RELEASE-PACKAGING.md](RELEASE-PACKAGING.md)；Windows/Linux 安装包仍待补。

## 复现

```sh
cargo test -p fastfind-ui --bin fastfind-ui --offline
cargo +stable test --workspace --exclude fastfind-ui --all-targets --offline
cargo +stable build --release -p fastfind-app --example ui_baseline_service --offline
cargo build --release -p fastfind-ui --offline

# 无窗口的 daemon / IPC 基准：不需要图形会话，解锁与否都能跑。
python3 scripts/bench-daemon.py --snapshot /path/to/private-snapshot.bin \
  --content-dir ~/.fastfind/root/content-index --rounds 101 --out /tmp/daemon-check

# 需要真实图形会话且屏幕未锁定。out 必须是新目录；基线可选。
python3 scripts/bench-ui.py --snapshot /path/to/private-snapshot.bin \
  --content-dir ~/.fastfind/root/content-index \
  --baseline-ui /path/to/9ff45df-fastfind-ui --rounds 21 --control --out /tmp/ui-check
# --control 暂停时确认基线窗口已激活且显示结果，再在终端回车。

# 单独的内存持续查询测试；vmmap 采样可能干扰个别查询，不拿它做延迟验收。
python3 scripts/bench-ui.py --snapshot /path/to/private-snapshot.bin \
  --content-dir ~/.fastfind/root/content-index \
  --rounds 100 --memory-checkpoints --out /tmp/ui-memory-check
```

普通运行不设置 `FASTFIND_UI_BENCH_ROUNDS`。需要本地诊断日志时显式设置 `FASTFIND_UI_METRICS=/path/to/samples.jsonl`；日志线程不会阻塞 UI。
