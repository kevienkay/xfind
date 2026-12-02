# Phase 1 — 让索引活起来

> 状态：已实现并实测。`cargo test` 46 项全绿，macOS/Linux/Windows 三平台 CI 通过。

## 0. 一句话结论

Phase 0 的索引是**一次性快照**：建完就冻住了。这一阶段把它变成了**活索引**——文件增删改名在毫秒内可见，而**代价与语料规模无关**。

关键数字（macOS，51.9 万节点）：

| 操作 | 延迟 |
|---|---|
| 单条变更可见 | **2 µs** |
| 100 条批次 | ~150 µs |
| 10,000 条批次 | **1.1 ms**（0.11 µs/条） |
| 删除 5,000 条 | 93 µs |
| 触发一次索引重建 | 91 ms（每 ~3.3 万次变更才发生一次） |

## 1. 交付物

```
crates/core/src/live.rs        新增：Change / Mutator / LiveIndex
crates/platform/src/watch.rs   新增：FSEvents / ReadDirectoryChangesW / inotify 统一封装
crates/core/src/engine.rs      Snapshot 增加 delta + tombs；find_child / resolve_path / compact
crates/core/src/eval.rs        候选集 = 索引 ∪ delta
crates/core/src/snapshot.rs    格式 v2：delta 落盘
apps/cli/src/main.rs           fastfind watch（交互式查询循环）+ 增量基准
```

## 2. 问题：不能每次重建

名字索引的构建是 O(n log n)。51.9 万节点 66 ms，按 1000 万推算 ~1.3 s。

如果一个 `touch` 就要 1.3 秒才能被搜到，这个产品就不成立。而如果**不**重建索引，新建的文件根本不在 postings 里——搜不到，比慢更糟。

## 3. 关键洞察：索引只是候选生成器

这是整个设计的支点。看 `eval.rs` 的执行顺序：

```
query ──▶ 索引给候选 ──▶ 对每个候选完整求值表达式 ──▶ 打分取 top-N
```

**正确答案不来自索引，来自第二步的完整求值。** 索引只负责把候选集压小。

由此可以推出一条很窄但足够的正确性条件：

> 候选集必须是真实匹配集的**超集**。

于是"陈旧"和"缺失"的代价完全不对称：

| 状态 | 后果 |
|---|---|
| postings 里有已删除/已改名的节点 | 求值时被过滤掉，**零代价** |
| postings 里**缺**一个新建的节点 | 永远搜不到，**错误答案** |

所以增量更新只需要记录**索引不可能知道的东西**：自上次构建以来被插入的节点、以及名字被改过的节点。这就是 `Snapshot::delta`。

一个批次做完，delta 是几十到几千个 `u32`；查询时多扫一遍它，代价可以忽略（实测 11k 的 delta 让一次查询多花 110 µs）。

## 4. delta 的不变量

```
delta = { node | node 在 index 构建之后被插入，或其 name_id 被改写 }
```

由此推得：

- **删除不进 delta**。删除只是打墓碑，`eval` 用 `is_deleted` 过滤。postings 里的残留是免费的。
- **元数据变更不进 delta**。`touch`（改大小/时间）不动名字，索引仍然能找到它；而大小和时间是查询时从 table 直接读的，所以立刻生效。
- **改名必须进 delta**。旧名字的 postings 还在（无害），新名字的 postings 不存在（致命）。
- **重建索引清空 delta**，因为此时索引已经覆盖全量。

这条不变量让 delta 的增长速率只跟"新建 + 改名"有关，而文件系统的绝大多数事件是内容修改。

## 5. 四类变更

| 事件 | 操作 | 复杂度 |
|---|---|---|
| 新建 | `upsert`：intern 名字 → push 一行 → 挂父节点 → delta | O(1) |
| 改名/移动 | `upsert` 同一个 FRN：改 `name` / `parent`，node id 不变 | O(1) |
| 删除 | 打 `FLAG_DELETED`；若是目录，批次末尾一次性标记整棵子树 | O(1) / 批次 O(n) |
| 内容修改 | 改 `size` / `mtime` | O(1) |

改名不需要特殊处理，这是 Phase 0 那个"FRN 作主键"的设计在这里兑现的红利：`mv a b` 在索引里就是同一行改两个字段。

## 6. 删除：没有 inode 怎么定位

删除事件只给一个路径，而文件已经没了——`stat` 拿不到 inode，无法反查 FRN。

常见做法是维护 `HashMap<PathBuf, FileId>`。在 1000 万文件上这是**一个 GB 级的内存结构**，正好抵消掉 Everything 那种"低成本装下全量文件"的优势。

这里用的是另一条路：

```
path ──▶ 逐级 find_child ──▶ NodeId ──▶ FRN
         (父节点, 名字)
```

`find_child(parent, name)` 就是"名字索引一次查找 + 父节点比较"：

```rust
let nid = names.lookup(name)?;
index.nodes_with_name(nid).iter()
     .find(|n| table.parent[n] == parent)
```

路径解析的代价是 `depth` 次查找——深度通常 5~10，微秒级，而且只发生在事件路径上。

**收益**：不存任何路径映射。10M 文件下省下约 1 GB。

顺带这个原语还解决了两件事：`fastfind watch` 判断"这个快照是不是这个根的"，以及未来 `path:` 优化的基础。

## 7. 事件模型：只看终态，不解析事件类型

三种平台的事件语义差异很大：

- FSEvents 会**合并**事件，也可能在目录级别上报
- inotify 会**重复**上报（create + modify + attrib）
- 改名的两半（`From` / `To`）上报顺序没有保证

如果按事件类型写 `match`，就要为每个平台写一套特例。

这里换成一个更笨但更稳的模型：**把事件当成"这个路径可能变了"，然后 stat 它的终态。**

```
path 存在   → upsert（FRN 稳定，所以改名自动就是"原地改"）
path 不存在 → 解析 (parent, name) → 打墓碑
```

- 改名 = 旧路径消失 + 新路径出现，两者共享同一个 FRN → 天然正确
- 合并/重复事件 = 幂等
- 事件顺序无关 —— 只要同一批里**先处理删除再处理新增**（否则改名的旧半会把新半删掉）

实测那一轮 `mv chrome.exe chrome-beta.exe` 的输出就是 `+0 ~1 -1`：一次删除加一次更新，节点 id 不变。

## 8. 批次与摊销

- **去抖**：首批事件到达后，等到文件系统安静 120 ms（上限 400 ms）再提交。一次 `mkdir -p a/b/c` 或一次 `git checkout` 会合并成一批。
- **深度排序**：同一批内按路径深度升序提交。`mkdir -p a/b` 有可能先上报子目录；父节点先入表，链接一次就够。仍然缺失的父节点进 `pending`，批次末尾重试一次。
- **重建阈值**：`delta > n/16`（且至少 4096）或墓碑 > 25% 时，重建一次索引 / 压实一次。所以重建成本被摊销到几万次变更上——实测 3.3 万条触发一次，91 ms。

## 9. 并发：诚实说明取舍

```rust
pub struct LiveIndex { snap: RwLock<Snapshot> }
```

查询持读锁，批次持写锁。

Phase 0 文档里写的是 `Arc<Snapshot>` 双缓冲 + 原子切换、查询完全无锁。这一版**没有**那么做，原因很直接：`Snapshot` 的表是扁平的 `Vec`，双缓冲意味着每个批次要复制整张表——10M 文件下是 450 MB 一次，比"等 20 µs"糟糕几个数量级。

真实的阻塞窗口是批次的耗时：单条 2 µs，1 万条 1.1 ms。代价明确、可测量，也写在文档里。

真正的无锁方案不是双缓冲，而是把表做成可追加的段（append-only segments）+ 少量不可变段引用计数。那是 Phase 2 的事，现在做只会拖慢正确性验证。

## 10. 实测

### 10.1 实时会话（真实文件系统）

```
$ fastfind watch /tmp/fflive --db /tmp/ffdb3
loaded  4 nodes · generation 0
ready   /private/tmp/fflive  (4 nodes)  — type a query, :quit to exit

# 另开一个终端：建 2 个文件、建 2 层目录、改名、删除
  00:42:15  +2 ~0 -0  purged 0  delta 2  apply 6 µs
  00:42:15  +3 ~0 -0  purged 0  delta 5  apply 3 µs
  00:42:15  +0 ~1 -1  purged 0  delta 6  apply 3 µs     ← 改名
  00:42:16  +0 ~0 -1  purged 0  delta 6  apply 0 µs     ← 删除
```

落盘后 `verify` 通过（8 节点 / 1 根 / 所有父链终止 / postings 一致），`search chrome` 找到改名后的 `chrome-beta.exe`，`search notes` 返回 0。

### 10.2 增量延迟（51.9 万节点）

```
incremental batch                 latency  per item    delta  note
----------------------------------------------------------------------------
first batch (cold)                 259 µs         -        1  one-time
insert 1                             2 µs      2 µs        2
insert 100                         179 µs      1 µs      102
insert 1000                        548 µs      0 µs     1102
insert 10000                      1.10 ms      0 µs    11102
search (delta 11k)                 110 µs         -    11102  1 hit(s), index + delta
delete 5000                         93 µs      0 µs    11102
insert 33164 (threshold)         91.62 ms      2 µs        0  index rebuilt
search (delta flushed)             732 µs         -        5  index only
```

几点必须说清楚：

- **单条 2 µs，1 万条 1.1 ms**。每条 0.11 µs——这是稳态成本。
- 100 条那行是 1.8 µs/条，比 1 万条那行高一个数量级：小批次由固定的每批开销主导（一次名字 intern、8 个列的写入、delta 排序）。**不要用 100 条那行推算大批次。**
- `first batch (cold)` 259 µs 是加载后的第一次写入，属于一次性成本（各列首页缺页）。所以基准里把它单独列出来，而不是让它污染其他行。
- 阈值批次 91 ms 是**重建索引**，不是"一次更新的成本"。

### 10.3 查询延迟（未受影响的基线）

| 查询 | p50 | 候选数 |
|---|---|---|
| `name:=chrome.exe` | 292 ns | 0 |
| `chrome*` | 2.3 µs | 88 |
| `chrome` | 6.5 µs | 219 |
| `*.png` | 265 µs | 12,474 |
| `a` | 11.9 ms | 353,567 |
| `path:project` | **61.7 ms** | 全表扫描 |

delta 为空时（刚建完索引、或刚重建过）查询路径与 Phase 0 完全一致——`if !snap.delta.is_empty()` 一个分支的事。

## 11. 这一阶段修掉的两个坑

### 11.1 加载后 `capacity == len`，第一次插入重分配 40 MB

`read_snapshot` 用 `Vec::with_capacity(n)` 精确分配，于是第一次 `push` 让 8 个列全部扩容——51.9 万节点约 40 MB 的拷贝，单次 259~430 µs。

修法：加载后预留 `n/64 + 1024` 的行（约 1.5%，519k 下 365 KB）。首次批次降到与稳态同量级。

### 11.2 两个线程同时写快照

最初退出时主线程和写线程都调 `save()`，而两者用的是同一个 `snapshot.bin.tmp` 路径——一次崩溃恢复就可能发布半个文件。

修法：只有写线程落盘。主线程置一个 `AtomicBool`，写线程 200 ms 轮询一次，退出前保存并 `join`。**持久化只有一个所有者**。

### 11.3 `| head` 会 panic

CI 第一次跑挂了，原因不是测试写错：`bench` 现在输出变长，而 `bench | grep -q` 里 grep 命中第一行就退出，写端拿到 EPIPE。Rust 默认忽略 `SIGPIPE`，于是 `println!` 变成

```
thread 'main' panicked at library/std/src/io/stdio.rs: failed printing to stdout: Broken pipe
```

`fastfind search chrome | head` 同样会 panic——这是产品缺陷，不是测试缺陷。修法是在 `main` 开头把 `SIGPIPE` 恢复成 `SIG_DFL`，让进程像所有标准 Unix 工具一样安静退出（141）。CI 里的断言也一并改成"先落文件再 grep"，因为 `pipefail` 会把 141 当成失败。

## 12. 仍未做的（诚实清单）

> 第 1、2 项已在 Phase 2 解决（`docs/PHASE2.md`）：停机追赶 97 ms，`path:` 102 µs。
> 第 3 项在 Phase 3 处理了，但结论和第 3 项写的相反：不需要元数据倒排，需要的是把求值器挪出热路径（`docs/PHASE3.md`）。
> 以下保留原文，作为当时的记录。

1. **停机追赶**。Windows 有 USN Journal 可以回放（`plan_recovery` 已实现且已测），但还没接到 `LiveIndex` 上。macOS/Linux 关掉再打开就丢掉了停机期间的变化——只能重建，或者做一次"重扫 + 差异比对"。这是下一个必须做的功能，否则用户每次开机都要等全量扫描。
2. **`path:` 仍是 61 ms**。要快就得有子树区间（DFS 序 + tin/tout），代价是 8~12 字节/节点。10M 下是 80~120 MB，与"低内存"目标冲突，需要先想清楚值不值。
3. **纯过滤器查询（`size:>` / `modified:` / `type:`）仍是全表扫描**。需要一个元数据倒排（大小分桶、时间分桶），这是 Phase 2 里性价比最高的一项。
4. **落盘节奏**。默认 10 秒一次，每次都要重建索引再写 37 MB。10M 下这个策略不成立，需要 delta 追加日志（写增量、定期合并）。
5. **Windows 的 `size`/`modified`**。Phase 0 的元数据缺口还在，`USN_RECORD` 不带这两个字段，得裸读 `$MFT`。

## 13. 对原方案的第四处修正

原方案说"搜索永远不能被索引阻塞"，隐含用不可变快照 + 原子交换。这条在 1000 万文件规模上，如果按"每批复制整张表"去实现，会把内存带宽吃光。

正确的表述应该是：**搜索不被索引的 O(n) 工作阻塞**。增量批次的 O(k) 阻塞是可以接受的，前提是 k 有界（这里是去抖后的单批变更数）。

## 14. 怎么跑

```bash
cargo build --release

# 建索引
./target/release/fastfind index ~/Documents

# 保持索引活跃，并在同一进程里查询（无重载开销）
./target/release/fastfind watch ~/Documents
> chrome
> size:>100MB ext:mp4
> :stats
> :quit

# 单批次模式（CI 用：来一批就退出）
./target/release/fastfind watch ~/Documents --once --timeout 25

# 增量延迟基准
./target/release/fastfind bench
```
