# 产品交互与 UI 验收（2026-12-16，2026-12-17 重测见下）

本轮对应规划中第 3 项「完整产品交互」和第 4 项「兼容性与性能验收」。功能实现与本机自动验证已完成；真实输入法候选窗、完整屏幕阅读器和三平台硬件验收单独保留，不以模拟测试代替。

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

本机 UI **51 项**、后端 **343 项**测试通过，后端 Windows 全目标类型检查通过。UI 的 Windows/Linux 原生构建、真实运行仍需三平台 CI 与实机验证。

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

## 仍需真实环境验收的项目

本机检测到一块 Redmi 27 NQ 显示器（2560×1440、60 Hz）。缩放测试是 GPUI 的模拟事件，未完成真实跨屏移动或热插拔。

| 环境 | 待验收操作 | 通过条件 |
|---|---|---|
| macOS 中文拼音 / 日文输入法 | 输入候选，方向键、Enter、Escape、切换模式 | 确认/取消不打开文件、不隐藏窗口、不打断候选；提交后查询正确 |
| VoiceOver | 遍历筛选、选择结果、定位和复制；读取进度和错误 | 名称、状态、焦点和动作目标一致，进度提示不反复打断输入 |
| Windows 100/125/150/200% | 打开、缩放、跨屏拖动、中文输入、Narrator | 无裁切、模糊或焦点丢失，系统操作针对正确文件 |
| Linux X11 / Wayland | 系统字体、中文输入、键盘操作、Orca | 渲染与输入正确，权限/桌面能力不足时可恢复 |
| 双屏及拔屏 | 不同缩放显示器间移动，拔掉窗口所在屏幕后唤出 | 窗口可见、坐标正确、输入焦点恢复 |
| 长期压力 | 大索引持续搜索、索引任务、内存压力并发 | 与基准分别记录 UI 和 daemon 的占用与尾延迟，不能用 700 次查询代替全天运行 |

Windows/Linux 托盘、原生窗口唤醒和 Wayland Portal 快捷键属于规划第 2 项，尚未在本轮完成。安装、签名、升级和卸载属于第 5 项。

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
