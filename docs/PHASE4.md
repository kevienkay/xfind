# Phase 4 — 宽查询：候选循环的常数项

> 状态：已实现并实测。`cargo test` 75 项全绿，`cargo check --target x86_64-pc-windows-msvc` 通过。

## 0. 一句话结论

Phase 3 的结尾写了下一步该做什么：

> **宽查询的打分成本**：`a`（35.4 万候选）11.5 ms、`ext:strings`（8.7 万命中）2.86 ms，时间几乎全花在逐命中 `score()` 上。需要上界剪枝。

**"上界剪枝"这个判断是错的。** 剪枝假设瓶颈是"给不该进前 20 的候选打了一个分"，所以只要少打几个分就好。实测下来，`a` 的 11.76 ms 里没有一秒花在"分数算得太多"上，而是四件与排序无关的事：

1. **每个候选都做了一次 `push` 加一次 `pop`** —— 即使它连前 20 都进不去。堆只有 20 个元素，但 35 万个候选每个都走了两趟 sift。
2. **每个候选把名字池查了两次** —— 一次判断"是不是精确/前缀命中"，一次取长度加分。同一个地址，两次依赖加载。
3. **名字池之外还有一个 1.4 MB 的排序** —— 35.4 万个 `NodeId` 排序 + 去重，只为了让 delta 能二分查找；而 delta 在刚建好的快照上是空的。`path:` 更糟：它对 9.8 万个 id 排了一次序，只为把重叠的子树区间去重。
4. **列扫描的位图写入没被向量化** —— 这条是纯过滤器的问题，但根因和上面三条一样：循环体里有编译器搬不动的东西。

改完之后：

| 查询 | 之前 | 现在 | 候选 | 主要来源 |
|---|---|---|---|---|
| `a` | 11.76 ms | **3.85 ms** | 353,567 | ①②③ |
| `*.png` | 293 µs | **122 µs** | 12,587 | ①② |
| `ext:png` | 260 µs | **94 µs** | 12,585 | ①② |
| `type:image` | 747 µs | **361 µs** | 27,720 | ①② |
| `size:>1MB` | 428 µs | **108 µs** | 3,252 | ④ |
| `modified:<7d` | 315 µs | **100 µs** | 740 | ④ |
| `path:project` | 96 µs | **39 µs** | 4,922 | ①②③⑥ |
| `path:node_modules` | 1.71 ms | **405 µs** | 98,193 | ⑥ |
| `chrome` | 6.5 µs | **4.6 µs** | 219 | ⑤ |

顺带，一个测试抓到了一个**一直存在的排序 bug**：`--limit 1` 和 `--limit 10` 会给出不同的"最匹配文件"。根因是深度加分只加在幸存的 20 个上，而不是加在决定谁能幸存的键里。修法是给 `FileTable` 加一列 `depth`（1 字节/节点），代价 519 KB、快照格式 v4。

## 1. 交付物

```
crates/core/src/eval.rs     floor 剪枝：进堆之前先和"当前最差"比一次
crates/core/src/eval.rs     consider 只查一次名字池，长度与匹配级别共用
crates/core/src/eval.rs     短 needle 的名字扫描本身就是证明（by_construction）
crates/core/src/eval.rs     列掩码改字节 + 比较解析挪到循环外（ColPred::mark）
crates/core/src/eval.rs     score() 收下 depth，深度进入排序键
crates/core/src/table.rs    FileTable.depth 列；apply_layout 一遍前序算出深度
crates/core/src/engine.rs   depth_of() 读列，不再走父链
crates/core/src/live.rs     增量路径维护 depth；父节点迟到时强制一次重建
crates/core/src/snapshot.rs 格式 v4（多一列 depth）
crates/core/src/checkpoint.rs INDEX_VERSION 4
crates/core/src/index.rs    collect_nodes_unsorted()：只有 delta 合并需要有序
apps/cli/src/main.rs        bench 增加"三种写法"的列扫描对比；verify 增加深度不变量
crates/core/tests/engine.rs 4 个新测试（见 §6、§7）
```

## 2. 位图 vs 字节：0.70 ns 和 0.09 ns 的差别

Phase 3 的列预过滤用位图：`bits[i >> 6] |= 1 << (i & 63)`。它跑 519,518 个节点要 **460 µs**，而同样一列上的纯归约只要 **33 µs**。13 倍。当时的结论是"位图写入没法向量化，就这样吧"。

`bench` 现在把三种写法并排放，因为它决定了设计：

```text
column walk                       latency    per node  bandwidth  note
----------------------------------------------------------------------------
size   (u64, 8 B/node)            33.3 µs      0.1 ns 124.7 GB/s  floor
compare only, counted             32.7 µs      0.1 ns 127.1 GB/s  floor
compare -> bitmap                346.0 µs      0.7 ns  12.0 GB/s  floor
compare -> bytes                  44.2 µs      0.1 ns  94.1 GB/s  floor
```

同一份比较，只是把结果放到不同的地方：计数 0.06 ns/节点，位图 0.67 ns/节点，字节 0.09 ns/节点。**位图慢 8 倍，字节几乎免费。**

原因是两条 LLVM 的硬约束，不是玄学：

- `dst[i] = (cond) as u8` 是**无分支的定长写**，会被向量化成一条比较加一条窄化移动。`bits[i >> 6] |= 1 << (i & 63)` 有**变量移位**和**读-改-写**，两条都挡住了向量化。
- 代价转移到了提取：字节掩码是 8 倍的字节数，要扫 519 KB 而不是 65 KB。用 8 字节一组读成 `u64`、非零才展开，稀疏命中下 99.99% 的迭代只是一次比较 —— 20 µs。**付 20 µs 换 300 µs。**

### 2.1 循环里的 `match` 比循环本身还贵

改完字节掩码，`size:>1MB` 只从 428 µs 降到 468 µs。同一个循环单独测是 44 µs，放进查询里是 640 µs —— **15 倍**，而且连跑两遍都一样，不是冷缓存。

差别在于 `mark()` 里的 `op.test_u64(s, want)` 和 `spec.test(ts, now)`：`CmpOp` 和 `TimeSpec` 是运行时枚举，那个 `match` 在循环体里。LLVM **不做**这个循环不变量外提（loop unswitching），于是每个节点都要为一个循环内不变的值分一次支，循环也就退回标量。

修法是把分派提到循环外面：

```rust
match op {
    CmpOp::Lt => set::<FIRST, _>(acc, &t.size, |s| s != SIZE_UNKNOWN && s < want),
    ...
}
```

`set` 是泛型函数，闭包按每个分支单态化，比较就成了常量。**468 µs → 108 µs。**

这条比位图那条更值得记住：一个"看起来只是稍微多一点点工作"的枚举分派，在每节点上乘以 51.9 万，就是 8 倍的差距。

## 3. 候选循环：把"不做什么"挪到堆前面

`consider` 原来的结尾是：

```rust
heap.push(Reverse((s, node)));
if heap.len() > limit { heap.pop(); }
```

在 35 万个候选、limit 20 的情况下，这是 35 万次 push 和 35 万次 pop，其中 99.99% 的候选从来没有可能进前 20。改成先比一次：

```rust
if let Some(f) = floor { if key <= f { return; } }
```

`floor` 是"当前堆里最差的那个键"，堆满之前是 `None`，所以候选集小的查询一分钱不付。这一条单独就让 `*.png` 从 293 µs 掉到 155 µs。

同时把名字池的两次查询合并成一次。`consider` 原来先 `names.get(...)` 判断"是不是精确命中 / 前缀命中"，`score()` 里再 `names.get(...)` 一次取长度。同一个地址两次依赖加载，在宽查询上是 35 万次。现在名字取一次，长度和匹配级别都用它。

## 4. 排序：为了一个空列表排了 35 万个元素

`collect_nodes` 排完序、去完重，注释写着"给 delta 合并二分查找用"。但 `delta` 只在活索引里非空；刚建好的快照、`search` 的绝大多数调用，它都是空的。

`a` 的种子构造因此有 2.3 ms 花在：扫 132,658 个唯一名字（其中 97,647 个含 `a`），把 353,567 个节点 id 推进一个 `Vec`，然后排序去重。

现在只有 `delta` 非空时才排：

```rust
fn sorted_if_needed(snap: &Snapshot, mut nodes: Vec<NodeId>) -> Vec<NodeId> {
    if snap.delta.is_empty() { return nodes; }
    nodes.sort_unstable(); nodes.dedup(); nodes
}
```

**2.3 ms → 1.9 ms**，剩下的部分是"74% 的名字都含 a"这件事本身，没有算法能绕过。

### 4.1 短 needle 的候选集就是答案

`a`（1 字节）和 `ch`（2 字节）太短，没有三元组，走的是扫唯一名字 + `contains_fold`。而求值器对 `Pattern::Substring` 做的**正是** `contains_fold`。所以候选集里每一个节点都必然匹配，逐候选再求值一遍是纯粹的浪费。

`Seed.by_construction` 现在按 pattern 形状给：`Exact` 和 `Prefix` 的索引查找是精确的，长度 < 3 的 `Substring` 是名字扫描，两者都成立；`Suffix` 长度 < 3 时走的也是名字扫描，但扫的是 `contains`，比 `ends_with` 弱，所以不算。

## 4.2 `path:`：区间是合并的，不是排序的

`path:node_modules` 匹配 98,193 个节点 —— 17 个 `node_modules` 目录和它们的整棵子树。旧做法是把这些 id 全推进一个 `Vec`，然后 `sort_unstable` + `dedup`（因为一个名字命中的节点可能正好落在另一个名字命中的目录子树里）。

但子树本来就是**连续区间**。所以：

```text
命中目录 → 它的 subtree 区间
区间按起点排序、合并重叠与相邻
顺序 emit 每个区间 → 天然有序、天然去重
名字命中的文件 → 二分查一下是否已在某个区间里，不在才插入
```

98,193 个元素的排序换成 17 个区间的合并。**1.71 ms → 405 µs。**

顺带这也是唯一能保证"不重复"的地方：重复的候选会被打两次分，如果两份都过了 floor，结果列表里就会出现同一个文件两次。区间合并从构造上排除了这件事，而不是靠事后去重。

## 5. 排序 bug：`--limit 1` 和 `--limit 10` 答案不同

写 `the_top_n_heap_returns_the_same_prefix_as_a_full_sort` 这个测试时，`path:Documents` 在 `limit=1` 下返回 `/Users/Kevin/Documents`，而 `limit=10` 的第一条是 `test.txt`。

原因不是堆写错了，是**深度加分加在了错误的位置**：

```rust
// 旧代码：先按不含深度的分数选出前 20，再给这 20 个加深度分
for h in &mut hits { h.score += (10 - snap.depth_of(h.node).min(10) as i32) * 6; }
```

`Documents`（深度 3）不含深度的分是 609，`test.txt`（深度 4）是 612。`limit=1` 选 `test.txt`；`limit=10` 时两个都在堆里，加上深度分后 `Documents` 651 > `test.txt` 648，于是 `Documents` 排第一。

**"先选后调"和"选的时候就算进去"不是同一个排序。** 用户看到的现象是"我要 1 条和我要 10 条，第一条不是同一个文件"。

修法是把深度放进键里。但 `depth_of` 是父链行走（约 10 次依赖加载），35 万候选就是 350 万次，比整个查询还贵。所以给表加一列 `depth`：

- 1 字节/节点，51.9 万节点 = **519 KB**，常驻内存 51.7 MB → 52.2 MB；
- 在 `apply_layout` 里一遍前序算出（DFS 保证父在子前，`depth[new] = depth[parent] + 1`）；
- `depth_of` 变成一次数组读；
- 增量路径：插入时从父节点算，文件移动只改自己，目录移动本来就触发重建（`structure_dirty`），重建顺手重算整列；
- **父节点迟到的批次**（事件乱序）强制一次重建 —— 那种情况下子节点是以 root 身份落下的，整棵子树的深度都是错的，而这是唯一能便宜地修好的地方。

顺带的好处：`chrome` 6.5 µs → 4.6 µs，`chrome*` 2.3 µs → 1.6 µs。最后那趟"给 20 个幸存者走父链"本来也不便宜。

## 6. 未知时间戳：我自己差点写进去的假阳性

把时间谓词从 `TimeSpec::test` 搬进闭包时，第一版是这么写的：

```rust
let a = if ts == TIME_UNKNOWN { i64::MAX } else { now - ts };
a < secs   // 看起来对：未知 → 无穷老 → 不满足 "< 7d"
```

对 `<` 是对的。对 `>` 是**灾难**：`i64::MAX > secs` 恒真，于是 `modified:>7d` 会匹配每一条扫不到时间戳的记录 —— 在 NTFS 路径上就是**全部记录**。而 Phase 0 的"元数据缺口"正是这个形状。

正确的写法是每个比较都显式拒绝未知值：

```rust
CmpOp::Gt => set::<FIRST, _>(acc, col, |ts| ts != TIME_UNKNOWN && v(ts) > bound),
```

测试 `an_undated_file_fails_both_directions_of_a_time_filter` 把两个方向都钉住了。这个 bug 从没进过 commit，但它是"用一个哨兵值代表未知"这个念头的必然结果，值得留在文档里。

## 7. 数字

`/Applications`，519,518 节点，132,658 个唯一名字，macOS / APFS，`-n 300` 取 p50：

```text
query                            p50       p95       min candidates     hits
chrome                        4.6 µs   10.0 µs    4.5 µs        219       20
name:=chrome.exe              375 ns    375 ns    333 ns          0        0
chrome*                       1.6 µs    1.8 µs    1.5 µs         88       20
*.png                       122.4 µs  145.2 µs  110.0 µs     12,587       20
ext:png                      93.7 µs  103.9 µs   86.0 µs     12,585       20
path:project                 38.8 µs   41.1 µs   35.6 µs      4,922       20
path:node_modules           405.0 µs  427.6 µs  373.5 µs     98,193       20
size:>1MB                   108.2 µs  128.1 µs  107.1 µs      3,252       20
modified:<7d                 99.9 µs  120.5 µs   99.5 µs        740       20
type:image                  360.9 µs    1.1 ms  337.8 µs     27,720       20
a                            3.76 ms   4.40 ms   3.40 ms    353,567       20
```

内存：`total RAM 52.2 MB`，每节点 71 B（Phase 3 是 51.7 MB / 70 B，多出来的就是 `depth` 列）。快照 38.4 MB。

`a` 的 3.85 ms 拆开是：种子 1.9 ms（扫 13.3 万个名字、物化 35.4 万个 id）+ 打分 1.9 ms（35.4 万 × 5.4 ns）。

## 8. 仍未做

- **单字符查询的种子**：74% 的名字都含 `a`，所以"扫名字"本身就是要扫 13.3 万条、物化 35 万个 id。唯一的进一步办法是把打分融进名字扫描（名字在手，省掉 35 万次随机访问），代价是种子和排序两个阶段的边界被打破。收益估计 2 倍，不值得现在做。
- **`type:image` 的 300 µs 种子**：10 个扩展名的三元组 posting 先并集再排序去重。按扩展名分别 retain 再拼接可以省掉那次排序，但只有当一个名字不可能同时命中两个扩展名时才成立。
- 落盘仍是全量快照（10M 规模下 700 MB/次），需要追加日志。
- Windows 的 `size`/`modified` 仍缺（`USN_RECORD` 不带），需要裸读 `$MFT`。
- 目录移动仍触发全量重建（111.8 ms @51.9 万节点），可以改成区间重映射。

## 9. 怎么跑

```bash
cargo test                       # 75 项
cargo build --release
./target/release/fastfind index /Applications --db /tmp/ffapp
./target/release/fastfind bench --db /tmp/ffapp -n 300
./target/release/fastfind verify --db /tmp/ffapp   # 现在也校验 depth 列
```
