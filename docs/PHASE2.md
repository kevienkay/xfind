# Phase 2 — 停机追赶与 `path:` 子树

> 状态：已实现并实测。`cargo test` 64 项全绿，macOS/Linux/Windows 三平台 CI 通过。

## 0. 一句话结论

Phase 1 的索引活了起来，但它只在**进程活着**的时候活。这一阶段补上两件让产品真正成立的事：

1. **停机追赶**：重启不再等于全量扫描。51.9 万节点的语料，冷启动 **129 ms** 端到端确认索引仍然有效（进程内探测 77 ms，全量扫描 8.65 s），有变更时 **~150 ms** 落定。
2. **`path:` 不再是全表扫描**：从 **61 ms 降到 102 µs**（600 倍），代价是每个目录 8 字节，51.9 万节点下 466 KB。

| 指标 | Phase 1 | Phase 2 |
|---|---|---|
| 重启后可用 | 8.65 s 全量扫描 | **129 ms**（探测 77 ms） |
| 重启后有变更 | 8.65 s + 83 ms 重建 | **~150 ms**（含落盘） |
| `path:project` | 61 ms（全表扫描） | **102 µs** |
| 子树索引内存 | — | 466 KB（59,694 目录 × 8 B） |
| 索引总内存 | 59.6 MB | **51.7 MB**（更小了，见 §6） |

## 1. 交付物

```
crates/core/src/catchup.rs     新增：目录差异（diff_dir）、恢复策略
crates/core/src/table.rs       新增：dfs_layout / apply_layout（DFS 重编号）
crates/core/src/engine.rs      Snapshot 增加 dir_end；subtree / is_under；rebuild 时重编号
crates/core/src/eval.rs        path: 的候选生成（组件名 → 子树展开）
crates/core/src/live.rs        目录移动触发重建；search_rows（单锁解析）
crates/core/src/snapshot.rs    格式 v3：dir_end 段；列式分块写入
crates/platform/src/walk.rs    新增：catch_up（按目录 mtime 探测）
apps/cli/src/main.rs           新增：catchup 命令；watch 启动即追赶；bench 的 resume 行
```

## 2. 问题一：重启

索引在磁盘上，进程不在。中间发生的事情没有任何人记录。三种选择：

| 策略 | 代价 | 适用 |
|---|---|---|
| 回放变更日志 | O(变更数) | Windows（USN Journal） |
| 探测目录 mtime | O(目录数) | macOS / Linux |
| 全量重扫 | O(文件数) | 兜底 |

第三种就是"每次开机等 9 秒"，在 1000 万文件上是几分钟。第一种在 Windows 上已经有了（`plan_recovery` 在 Phase 0 就写好了，判定逻辑有单元测试），这一阶段把它接到了活索引上。

真正需要设计的是第二种。

## 3. 两个只有实测才能发现的坑

### 3.1 一个被证伪的假设（对方案的第五处修正）

我最初的想法是：

> 目录 mtime 变了说明目录里的东西变了；没变就说明整棵子树没变。于是一个 `lstat` 可以跳过一整棵子树，代价 O(变化的目录数)。

**前半句对，后半句错。** 目录的 mtime 只反映**直接子项**的增删改名。`a/b/c/d.txt` 被修改，`a` 的 mtime 不变，`a/b` 不变，只有 `a/b/c` 变。所以：

- 可以跳过的：这个目录的 `read_dir` 和它每个子项的 `lstat`；
- **不能**跳过的：它下面每个子目录的 mtime 检查。

结论是代价 O(目录数)，不是 O(变化的目录数)。这个区别不小 —— 我在实现的第一版里真的写了"mtime 没变就 `continue` 整棵子树"，被自己的集成测试当场抓住（`keep/` 被跳过，但 `keep/` 下面本该被看见的变更消失了）。

修正后的算法：

```text
栈 = [root]
while 目录 d:
    st = lstat(d)
    若 d 的身份变了:          删除旧身份（连带整棵旧子树），强制重读
    若 d.mtime == 索引里的值 且 d.mtime < 构建时刻-2s:
        # 子项列表与索引完全一致，无需 read_dir
        for 索引里 d 的每个子目录 c:  栈.push(c)     # 仍然要下探
        continue
    read_dir(d) → 逐项 lstat → 与索引比对 → 产生 upsert / remove
    for 每个新子目录: 栈.push
```

`-2s` 是时间戳只有秒精度带来的必要保守：和上一次核对同一秒被改过的目录，看起来"没变"。

这里踩过一个坑，值得记下来。fence 一开始取的是**索引构建时刻**，于是"构建之后被改过"的目录永远落在 fence 之后，永远不被信任 —— 每次启动都重读一遍，而且这些目录的 mtime 被刷新后仍然大于构建时刻，**永不收敛**。正确的 fence 是**上一次核对成功的时刻**（`checkpoint.saved_at`）：只有"在我们看过之后又被写"的目录才需要重读，而它在下一次核对时自然就落到 fence 之前了。实测连续三次 `catchup`：

```text
run1: 2 readdir (变更所在目录)      820 ms   ← 冷启动，含落盘
run2: 2 readdir (fence 窗口内的目录) 236 ms
run3: 0 readdir                    129 ms   ← 收敛
```

**代价的诚实说法**：519,518 节点 / 59,694 目录，全量扫描 8.65 s（550k 次 syscall），探测 77 ms（60k 次 `lstat`）。**112 倍**。这已经足够让"打开即用"成立，但它不是 O(1) —— 真正的 O(变更数) 只有日志能给，而那需要 FSEvents 的持久化事件 id（macOS 有，但 `notify` 不暴露，要自己接 `FSEventsStream`）。

### 3.2 inode 复用：同一批次里的删除与新建

CI 上 Linux 的 smoke 挂了一次，而 macOS 和本地全绿。日志：

```text
dir .../ff-catch      fresh=3 +1 -0
dir .../ff-catch/sub  fresh=2 +2 -1
dir .../ff-catch/keep fresh=1 +0 -0
dir .../ff-catch/later node=None fresh=1 +1 -0
re-walked changed directories only · +4 -1 · 6 nodes
```

四个目录的差异全对，`later/deep.txt` 也生成了变更，但最终索引里只有 6 个节点 —— `deep.txt` 不见了。

原因：批次里有 `rm old.txt` 和 `mkdir later`，而 **ext4 会立刻回收 inode**，于是 `later` 拿到的正是 `old.txt` 的 inode。变更列表因此同时包含「把 FRN X 改名为 later」和「删除 FRN X」。`Remove` 作用于目录时会连带 tombstone 整棵子树，所以先改名、再删除，`later` 连同它刚插入的 `deep.txt` 一起消失。

这不是实现错误，是**身份模型的边界**：FRN 是身份，那么"同一个 FRN 既被删除又存在"就是自相矛盾的输入。正确解只有一条 —— 如果这个身份在批次结束时仍然存在，就**没有东西需要删除**，节点只是被复用了。

```rust
// catchup::drop_reused_removals
changes.retain(|c| !matches!(c, Change::Remove { frn } if alive.contains(frn)));
```

`alive` 必须是**整棵树**的（不是单个目录的）：`old.txt` 在 `sub/` 里被删，`later` 在根下新建，两个目录的 `diff_dir` 各自只看自己，跨目录的复用只有全局集合能看见。这条过滤同时加在了停机追赶和实时监听（`reconcile_batch`）两条路径上 —— 实时路径有完全相同的暴露面，只是事件按路径到达，顺序掩盖了它。

APFS 不会这么快回收 inode，所以本地永远复现不出来。**这个 bug 只有 CI 能抓到**，而 CI 抓它的前提是脚本真的做了 `rm` + `mkdir` + 查询结果。

**不承诺的东西**（写在代码注释和 README 里，不藏在文档角落）：

- 探测命中的目录里，文件的 `size`/`mtime` 可能是旧的 —— 改文件内容不动父目录 mtime。**名字永远准确**，这对一个文件搜索引擎是正确取舍。
- `fastfind index` 会刷新全部元数据。

## 4. 问题二：`path:` 是全表扫描

`path:` 要对每个候选拼出完整路径再匹配。519k 节点下 61 ms —— 比"能用"慢，比"不能用"快，最难受的位置。

朴素解法是给每个节点存 `tin`/`tout`（DFS 序 + 子树区间），8 字节/节点，1000 万文件下 80 MB。这跟"低内存"的目标正面冲突，Phase 1 的文档里我把它记成了"需要先想清楚值不值"。

两个观察让这个问题消失了：

**观察一：子树可以是一段连续区间，不需要每个节点两个数。**
把表按前序 DFS 重编号，目录 `d` 的整棵子树就是 `d..end(d)`。`end` 只需要给**目录**存，目录占 6% —— 51.9 万节点下 466 KB，1000 万下 ~5 MB，而不是 80 MB。

代价是重编号会让所有 `NodeId` 失效，所以只能在重建时做（delta 溢出或压缩时，每几万次变更一次）。增量插入的新节点落在表尾，落在所有区间之外 —— 这没问题，因为它们在 `delta` 里，而查询本来就并集 `delta`。**唯一的例外是目录被移动**：它的子孙不在 delta 里，区间会指向错误的位置。所以目录移动会强制一次重建（实测 111.8 ms @519k）。目录移动很少见，用一次重建换掉一整套增量重映射逻辑，划算。

**观察二：路径子串不必对整条路径建索引。**
一个不跨分隔符的路径子串，必然落在**某一个路径组件**里。除了最后一段，每个组件都是目录名；最后一段是文件名。两者都已经在名字索引里了。所以：

```text
名字含 needle 的目录  ──▶ 展开它的整棵子树   （祖先命中）
名字含 needle 的节点  ──▶ 它自己             （叶子命中）
```

零新索引、零新内存。跨分隔符的 needle（`path:a/b`）退回全表扫描 —— 这种情况既少，答案也必须正确，所以宁可慢。

还有一个额外收益：`path:foo` 单独出现时，候选集是**由构造保证**满足该谓词的，所以可以跳过每候选的路径重建（省掉 200 ns × 子树大小）。这一条由一个布尔量控制，只有在种子确实来自路径展开时才生效 —— 第一版忘了这个条件，`path:Downloads/test`（走全表扫描）把整张表都当成了命中，测试立刻报 `12 != 1`。

## 5. 顺手修掉的三个数

Phase 1 的"51.9 万节点 59.6 MB"是错的 —— 不是测错，是**算错**，而且漏掉了真实的浪费：

1. **`FrnMap::heap_bytes` 把两个不同宽度的列当成一样宽**：`(keys.capacity() + vals.capacity()) * 8`，而 `vals` 是 `u32`。虚报 4 MB。
2. **`reserve` 会翻倍**：加载后为了给增量留 1.5% 余量调了 `Vec::reserve`，而 `reserve` 允许翻倍扩容 —— 519k 行的表从 23.4 MB 变成 46.8 MB，为了 365 KB 的余量。换成 `reserve_exact`。
3. **`FrnMap::with_capacity` 按 2 倍开**：`insert` 在 70% 装载率才扩容，2 倍是纯浪费。改 1.5 倍，519k 下省 12 MB，1000 万下省 200 MB。

再加上快照写入的**列式分块序列化**（原来每个元素一次 `write`，420 万次 syscall，37 MB 落盘 200 ms；现在 64 KB 一块，warm 下 60 ms），以及 `save` 不再为了写盘而重建索引（delta 本来就是格式的一部分，读回来会恢复）。

净结果：**59.6 MB → 51.7 MB，同时多了子树索引**。每节点 70 字节（不含名字池）。

## 6. 实测

macOS，`/Applications`，519,518 节点（459,824 文件 + 59,694 目录）：

```text
scan 8.65 s · build 83 ms · names 132,658 (arena 2.9 MB) · snapshot 37.8 MB
table 34.7 MB · name index 13.6 MB · subtrees 466 KB · total 51.7 MB
```

重启（无变更，稳态）：

```text
re-walked changed directories only · +0 -0 · 59,694 dir(s) probed (0 readdir, 59,694 skipped) · 519,520 nodes · 129 ms
```

进程内只算探测（`fastfind bench` 的 resume 行）：

```text
catch-up (verify clean)   77 ms   1 µs/dir   0 changes   59,694 dir(s), 0 readdir, 59,694 skipped
```

重启（新建一个目录和文件）：端到端 **~150 ms**，其中 ~60 ms 是 37.8 MB 全量落盘。

查询（P50，200 次）：

| 查询 | Phase 1 | Phase 2 |
|---|---|---|
| `name:=chrome.exe` | 0.5 µs | 0.5 µs |
| `chrome*` | 3.5 µs | 3.5 µs |
| `chrome` | 10.8 µs | 10.9 µs |
| `path:project` | **61 ms** | **102 µs** |
| `*.png` | 277 µs | 299 µs |
| `ext:rs` | 4.6 ms | 4.6 ms |
| `type:image` | 4.9 ms | 5.0 ms |

`path:project` 的候选集从 519,518（全表）降到 4,922。

增量（不变）：

| 批次 | 延迟 |
|---|---|
| 单条变更 | 2 µs |
| 10,000 条 | 1.11 ms |
| 触发重建（33k 条） | 111.8 ms（含 DFS 重编号，比 Phase 1 多 ~20 ms） |
| 重启探测（59,694 目录） | 77 ms（1.3 µs/目录） |

## 7. 仍未做的（诚实清单）

1. **`ext:` / `type:` / `size:` / `modified:` 纯过滤器仍是全表扫描**（4.6 / 5.0 / 1.9 / 1.9 ms）。这是现在最慢的一类查询，也是最容易修的：位图预过滤（`is_dir` / `size` 分桶 / 时间分桶），n 个 bit 一个谓词，519k 下 65 KB。
2. **macOS 没有真正的 O(变更数) 追赶**。FSEvents 有持久化事件 id，可以从 `sinceWhen` 回放 —— 这需要绕开 `notify` 直接接 `FSEventsStream`，是下一个能把这 97 ms 变成几毫秒的东西。
3. **目录移动触发全量重建**（111.8 ms @519k）。可以把区间增量重映射，但复杂度换来的收益太小，暂时不做。
4. **落盘仍是全量 37.8 MB**。1000 万文件下是 700 MB 一次，需要改成"追加变更日志 + 定期合并"。
5. **Windows 的 `size`/`modified`** 依然缺失（`USN_RECORD` 不带这两个字段），需要裸读 `$MFT`。

## 8. 怎么跑

```bash
cargo build --release

./target/release/fastfind index   ~/Documents --db ~/.fastfind
./target/release/fastfind catchup ~/Documents --db ~/.fastfind   # 停机期间的变化
./target/release/fastfind search  path:project
./target/release/fastfind bench                                  # 含 resume 行

# watch 启动时会先追赶，再开始监听（--no-catchup 跳过，--deep 强制全扫）
./target/release/fastfind watch ~/Documents
```
