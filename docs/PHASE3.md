# Phase 3 — 纯过滤器：被证伪的倒排索引

> 状态：已实现并实测。`cargo test` 71 项全绿，macOS/Linux/Windows 三平台 CI 通过。

## 0. 一句话结论

Phase 1 的诚实清单里，第 3 项写的是：

> **纯过滤器查询（`size:>` / `modified:` / `type:`）仍是全表扫描**。需要一个元数据倒排（大小分桶、时间分桶），这是 Phase 2 里性价比最高的一项。

**这件事没做，因为不需要做。** 先量了一条地板：在 51.9 万节点上，用最紧的循环走一遍 `size` 列是 **33 µs**（0.1 ns/节点，124 GB/s，被自动向量化）。而 `size:>1MB` 这个查询要 **1.86 ms** —— 是地板的 **56 倍**。扫描从来不是瓶颈，瓶颈是**每个节点上的求值器**：一次函数调用、一次枚举分派、一次删除位检查、一次分支。倒排索引能让扫描消失，但它本来就不贵；贵的部分它一分钱也省不掉。

于是这一阶段做的是把求值器从热路径上挪开，代价是 0 字节常驻内存、0 处格式变更：

| 指标 | Phase 2 | Phase 3 | 做法 |
|---|---|---|---|
| `size:>1MB` | 1.86 ms | **409 µs** | 列谓词先变成位图 |
| `modified:<7d` | 1.84 ms | **313 µs** | 同上 |
| `type:image` | 4.89 ms | **738 µs** | 从 13.3 万个名字出发，不是 51.9 万个节点 |
| `ext:rs` | 4.55 ms | **459 ns** | `.rs` 是三元组，`rs` 不是 |
| `ext:png` | 9.22 ms（`ext:png,mp4`） | **285 µs**（12,585 命中） | 同上 |
| 列扫描地板 | 33 µs | 33 µs | 没变，也不该变 |

顺手抓到两个真 bug：**长文件名查不到**（三元组索引只覆盖前 48 字节），和 **`path:`/`ext:` 的候选集把"构建后新增的节点"当成已证明**（假阳性）。两个都不是这一阶段引入的，是这一阶段的测量把它们照出来的。

## 1. 交付物

```
crates/core/src/eval.rs     列谓词位图预过滤（ColPred / column_candidates）
crates/core/src/eval.rs     ext:/type: 的候选生成（名字扫描 + 三元组）
crates/core/src/eval.rs     matches()：单节点求值，给暴力扫描对照用
crates/core/src/model.rs    FileType::exts()、ext_of_name()
crates/core/src/query.rs    Pattern::for_ext()：ext: 变成精确匹配
crates/core/src/index.rs    三元组索引覆盖整个名字（去掉 48 字节截断）
crates/core/src/lib.rs      导出 ext_of_name
apps/cli/src/main.rs        bench 的 column walk 行；search 区分 prefilter / full scan
.github/workflows/ci.yml    合并 test 与 smoke 为单一 job（见 §6）；新增断言
```

## 2. 先量地板，再决定要不要建索引

`fastfind bench` 现在会打印这一段：

```text
column walk                       latency    per node  bandwidth  note
----------------------------------------------------------------------------
size   (u64, 8 B/node)            33.4 µs      0.1 ns 124.5 GB/s  floor
mtime  (i64, 8 B/node)            33.4 µs      0.1 ns 124.5 GB/s  floor
attrs  (u32, 4 B/node)            16.0 µs      0.0 ns 129.5 GB/s  floor
```

124 GB/s 超过了 DRAM 带宽，说明这 4 MB 在 100 次迭代里一直待在缓存里，而且被向量化了 —— 这是一个**纯归约**循环能达到的速度，任何"每个节点还要做点判断"的循环都到不了。

对照查询本身：

| 查询 | 地板 | 查询 | 倍数 |
|---|---|---|---|
| `size:>1MB` | 33 µs | 1.86 ms | 56x |
| `modified:<7d` | 33 µs | 1.84 ms | 55x |
| `is:dir` | 16 µs | 2.27 ms | 140x |
| `type:image` | — | 4.89 ms | 名字随机访问，见 §4 |

这个比值就是判决书：**1.8 ms 里只有 33 µs 是内存，其余 1.8 ms 是软件**。一个"大小分桶 / 时间分桶"的倒排索引会把 33 µs 变成 5 µs，然后仍然要付那 1.8 ms 的每节点成本 —— 除非候选集小到能跳过大部分节点。而 `size:>1GB` 这种真正稀有的查询，候选集本来就小，索引才有意义；`size:>1MB` 有 3,252 个命中，索引能省的也就 33 µs。

所以：不建索引，改求值器。

## 3. 列谓词位图

形状很简单：从表达式的顶层 `AND` 里挑出**只读一列**的谓词（`Size`、`Time`、`Kind`），每个谓词扫一遍对应的列，往位图里置位，然后按字与起来，最后把置位的节点取出来交给求值器。

```text
size:>1MB modified:<7d
      │
      ├─ size 列  ──▶ 位图 A（3,252 位）
      ├─ mtime 列 ──▶ 位图 B（805 位）
      │
      └─ A & B ──▶ 候选（805 个）──▶ 完整表达式求值 ──▶ 打分
```

三个约束保证了正确性：

1. **只从顶层 `AND` 里取**。`OR` 下面一个谓词只是若干选项之一，`NOT` 下面是它的反面，拿它们过滤会丢掉真匹配。
2. **位图是候选集，不是答案**。取出来的节点仍然走完整求值 —— 谓词只是"必要不充分"，所以集合只会更大，不会更小。
3. **删除位在取位时检查**，而不是在位图里维护，省一个每节点分支。

代价：每次查询两块 `n/8` 的临时位图（51.9 万节点 = 65 KB × 2），用完即弃。1000 万节点上是 1.25 MB × 2 的 memset，约 100 µs —— 这是这个方法在 1000 万规模上的已知成本，写进 §7。

## 4. `ext:` / `type:`：从名字出发，不从节点出发

`ext_of(node)` 是"取名字 → 从后往前找点 → 返回切片"。名字池是 2.9 MB 的连续内存，但**按节点访问它等于随机访问**：51.9 万个节点散落在 13.3 万个名字上，缓存基本不命中。这就是 `type:image` 5 ms 的来源 —— 它要付 51.9 万次随机访问。

两条改进：

1. **从唯一名字出发**。扩展名是名字的尾巴，所以扫 13.3 万个名字（顺序读）就够，不需要 51.9 万个节点。4 倍少，而且顺序。
2. **三元组能查的时候就走倒排**。扩展名 ≥ 3 字节时它本身就是一个三元组，`type:image` 就是 15 个三元组 posting 列表的并集，然后逐条验证。

第二点对两字节扩展名本来无效（`rs` 太短）。但**扩展名前面永远有一个点**：`".rs"` 是三个字节。这条只在模式锚定在扩展名开头时成立 —— `ext:rs` 如果按子串解释（匹配 `lib.rsx`），`".rs"` 就不是必要条件。

所以顺手改了 `ext:` 的语义（见 §5.3）。

## 5. 三个顺手修掉的东西

### 5.1 长文件名查不到（真 bug，Phase 1 就有）

三元组索引原来只覆盖名字的**前 48 字节**，注释写的是"正常文件名（≤ 48 字节）完全覆盖，同时让病态名字不撑爆索引"。

代价是：一个 60 字节的名字，如果 needle 落在第 50 字节，它**没有任何对应的 posting**。候选集不再是答案的超集，查询返回空 —— 不报错，不警告，就是找不到。

```rust
// tests/engine.rs
#[test]
fn a_needle_past_the_trigram_prefix_is_still_found() { ... }
```

修法是索引整个名字。代价量出来是 **+0.6%**：

| | 48 字节截断 | 全名 |
|---|---|---|
| trigrams | 46,256 | 46,588 |
| postings | 2,700,890 | 2,717,131 |
| name index | 13.6 MB | 13.7 MB |

省下的 0.6% 换来的是"某些文件永远搜不到"。文件名长度本来就被文件系统限制在 255 字节，所以最坏情况是每个名字 253 个 posting —— 有界，不是病态。

### 5.2 候选集把"构建后新增的节点"当成已证明（真 bug）

`path:` 的候选是"名字命中 needle 的目录的整棵子树"。这个构造**证明**了路径包含 needle，所以逐候选重建路径可以跳过 —— 一个开关 `proven`。

但那个开关是给**整个 `search` 调用**设的，而 `delta`（构建后新增/改名的节点）走的是同一条 `consider` 路径。一个新文件 `/elsewhere.txt` 不在候选集里，会被当作 delta 节点单独求值 —— 而它带着 `proven = true`，于是**不求值直接进结果**。

`search "path:Documents"` 会返回 `/elsewhere.txt`。

修法是把"信任"变成每个节点的参数，而不是整个查询的开关：

```rust
let mut consider = |node, ctx, trusted: bool| { ... };
// 候选集里的节点：trusted = proven
// delta 里的节点：trusted = false，永远求值
```

`tests/engine.rs::a_node_added_after_the_build_is_not_trusted_for_a_path_seed` 钉住它。

### 5.3 `ext:rs` 不该匹配 `lib.rsx`

`ext:` 的值原来走的是通用解析器，一个裸词变成 `Substring`。于是 `ext:rs` 匹配所有扩展名**包含** rs 的文件：`lib.rs`、`lib.rsx`、`a.rsrc`。帮助里写的是"extension set"，用户理解的是"这些扩展名"。

改成精确匹配（通配符仍然有效：`ext:p*`）。三个后果，都是好的：

- 语义和名字一致；
- 两字节扩展名能进三元组（`".rs"`），`ext:rs` 从 **4.55 ms 变成 459 ns**；
- `ext:` 的候选集变成精确集合，`by_construction` 可以打开，逐候选求值也能省掉。

## 6. 实测

macOS，`/Applications`，519,518 节点（459,824 文件 + 59,694 目录），release，P50 / 100 次：

| 查询 | Phase 2 | Phase 3 | 候选集 | 执行形状 |
|---|---|---|---|---|
| `name:=chrome.exe` | 0.5 µs | 0.5 µs | 0 | 索引 |
| `chrome*` | 3.5 µs | 3.9 µs | 88 | 索引 |
| `chrome` | 10.8 µs | 11.0 µs | 219 | 索引 |
| `ext:rs` | **4.55 ms** | **459 ns** | 0 | 三元组（空） |
| `ext:png` | 9.22 ms¹ | **285 µs** | 12,585 | 三元组 |
| `path:project` | 96 µs | 96 µs | 4,922 | 子树 |
| `*.png` | 341 µs | 345 µs | 12,587 | 三元组 |
| `type:image` | **4.89 ms** | **738 µs** | 27,720 | 三元组 |
| `size:>1MB` | **1.86 ms** | **409 µs** | 3,252 | 列位图 |
| `modified:<7d` | **1.84 ms** | **313 µs** | 805 | 列位图 |
| `a` | 11.6 ms | 11.5 ms | 353,567 | 索引（1 字符） |
| `zzzz-no-such-file` | 125 ns | 125 ns | 0 | 三元组（空） |

¹ Phase 2 那次测的是 `ext:png,mp4`，两个扩展名的全表扫描。

语料在两次测量之间有过小幅变化（`*.png` 的候选从 12,474 变成 12,587），所以表里的"Phase 2"列是同一台机器、同一天、同一棵 `/Applications` 上的旧二进制结果，不是逐位相同的语料。

内存不变：

```text
nodes 519,518 · names 132,658 (arena 2.9 MB) · table 34.7 MB · name index 13.7 MB
subtrees 466 KB · total 51.7 MB · snapshot 37.9 MB · 每节点 70 B
```

`a` 仍然是 11.5 ms，因为它是 1 个字符：没有三元组，只能扫 13.3 万个名字，然后给 35.4 万个候选打分。这是这一阶段唯一没动的大数，见 §7。

## 7. 仍未做的（诚实清单）

> 第 1 项已在 Phase 4 处理，但结论和第 1 项写的相反：瓶颈不是"给不该进前 20 的候选打了分"，而是每个候选上的四件常数工作（push+pop、两次名字池访问、一次白排的排序、位图写入没向量化）。上界剪枝一分钱没省。见 `docs/PHASE4.md`。

1. **宽查询的打分成本**。`a`（35.4 万候选）11.5 ms、`ext:strings`（8.7 万命中）2.86 ms —— 时间几乎全花在给每个命中算分（`score()` 要随机访问名字池算长度，再读 mtime）。要快就得给打分排序做剪枝（先用便宜的上界筛，只对可能进前 20 的候选做完整打分），这是下一个真正的优化点。
2. ~~**列位图在 1000 万规模上的 memset**~~ —— Phase 4 把位图换成了字节掩码：掩码大了 8 倍（10M 节点下 10 MB，而不是 2 × 1.25 MB），但填充快了 7 倍（0.09 vs 0.67 ns/节点），净结果仍然是快 4 倍。缓冲区复用没做。见 `docs/PHASE4.md` §2。
3. **落盘节奏**（Phase 1 §12 第 4 项，仍未做）。默认 10 秒一次全量快照，10M 下 700 MB/次不成立，需要 delta 追加日志。
4. **Windows 的 `size`/`modified`**（Phase 1 §12 第 5 项，仍未做）。`USN_RECORD` 不带这两个字段，得裸读 `$MFT`。这也意味着 Windows 上 `size:>` 和 `modified:` 现在基本是空的。
5. **目录移动的区间增量重映射**。现在目录一移动就整棵重建（111.8 ms），可以只重排受影响的两棵子树。

## 8. 怎么跑

```bash
cargo build --release
./target/release/fastfind index /Applications --db /tmp/ffapp
./target/release/fastfind bench  --db /tmp/ffapp -n 100     # 含 column walk 地板
./target/release/fastfind search 'size:>1MB' --db /tmp/ffapp
./target/release/fastfind search 'type:image' --db /tmp/ffapp
```

`search` 的摘要行会说明执行形状：

```text
3252 hit(s) · 3252 candidate(s) (column prefilter) · search 409 µs · load 16 ms
20 hit(s) · 27720 candidate(s) · search 738 µs · load 15 ms
```

三种形状分别是：索引给出候选、列位图给出候选、以及真的全表扫描。

## 9. CI 的变化（顺带修掉的）

Phase 2 结束时，每次 push 都是"5 个绿 + 1 个 cancelled"，而 cancelled 会让整次 run 失败：`test / macos-latest` 排队 15 分钟后被 GitHub 取消。

两步处理：

1. **每个平台一个 job**（`cargo test` + release build + 三组 CLI 冒烟）。两个 macOS job 抢一个名额，第二个永远轮不到 —— 合并后 macOS 只排一次队，minutes 减半。
2. **macOS 改为每晚 + 手动**（`schedule` / `workflow_dispatch`）。合并之后仍然复现了一次：单 macOS job 排队 15 分钟被取消。这个仓库拿不到稳定的 macOS runner，而 cancelled 会判整次 run 失败 —— 于是徽章在"什么都没坏"的时候显示"坏了"。push 现在只覆盖 Linux + Windows，这两个平台永远有 runner。

macOS 本来就是这个项目的开发机，每次本地 `cargo test` 都会跑到；CI 真正不可替代的是 Windows（NTFS 后端在 macOS 上连编译都不行，只能 `cargo check --target`）。所以这不是"放弃 macOS 覆盖"，是把不稳定的那部分挪到不阻塞 push 的时间窗。

新增的冒烟断言覆盖这一阶段的三条路径：

- 68 字节长文件名的 `needle` 能搜到（§5.1）；
- `size:>5` 和 `modified:<1d`（列位图）；
- `ext:mp4 size:>1`（三元组 + 位图叠加），以及 `size:>1gb` 不匹配 6 字节文件。
