# FastFind 架构：方案对照与落地

本文把《astFind 技术方案与系统架构设计》v1.0 与仓库里的实现逐条对齐。结论先说：

- **分层保留**：文件名搜索与全文搜索是两个引擎，通过 File Identity 与 Unified Search API 整合。这一点方案是对的，实现也照做了。
- **三处做了不同的选择**，都有测量依据：扩展名不单独建列、元数据不建倒排索引、快照仍是单文件。
- **补齐了三层**：`FileIdentity`、`Tantivy` 内容索引、`Unified Search API`。
- **换了一处做法**：桌面 UI 没有用 Tauri + Svelte，用的是 **GPUI**（见 `docs/PHASE7.md`–`PHASE10.md`）。理由是延迟和依赖：这个产品的卖点是「按一次热键，4 ms 出结果」，而 WebView 起一个窗口、过一次 JS 桥的时间比查询本身大两个数量级。`search --json` 这个契约仍然在，只是 UI 不走它，走的是 IPC。
- **这份文档是一份快照**，写于「两个引擎 + 统一 API」那一轮。此后代码又走了很多轮（见 `docs/ROADMAP.md`），下面凡是与现状不符的地方以 ROADMAP 为准 —— 尤其 §6 的阶段表和 §7 的缺口清单，保留原样是为了留下当时的判断。

---

## 1. 模块映射

| 方案模块 | 实现位置 | 状态 |
|---|---|---|
| Desktop UI（Tauri 2 + Svelte） | `apps/ui`（GPUI，不是 Tauri） | 已换做法，见 PHASE7–10 |
| Application API | `crates/app` | 本轮新增 |
| Unified Search API | `crates/app`（`SearchRequest` / `SearchResponse`） | 本轮新增 |
| Native Search | `crates/core`（table / index / eval / live / catchup） | Phase 0–4 已完成 |
| Content Search（Tantivy） | `crates/content` | 本轮新增 |
| File Identity | `crates/core/src/identity.rs` | 本轮新增 |
| Platform Backend | `crates/platform`（NTFS / POSIX / watch） | 已有，本轮补 `FilesystemIndexer` trait |
| Content Extractor | `crates/content/src/extract.rs` | 本轮新增 |
| Storage | `<db>/<volume>/native-index/`、`<db>/<volume>/content-index/` | 本轮调整 |
| Task Scheduler | CLI 的 `watch` / `content` 循环 | 部分，见 §7 |

数据流与方案一致，只是把"文件身份"画在了两引擎之间：

```text
                     crates/app  (mode / filters / RRF)
                              │
              ┌───────────────┴────────────────┐
              │                                │
       crates/core                       crates/content
    table + trigram 索引                Tantivy 倒排索引
   （候选生成 + 完整求值）              （BM25 + 段合并）
              │                                │
              └──────── FileIdentity ──────────┘
                    (volume, frn/st_ino)
```

---

## 2. 与方案不同的三个决定

### 2.1 没有 `extension_id` 列

方案的 `FileRecord` 里有 `extension_id`。实现里扩展名是从名字**派生**的（`ext_of_name`），没有单独存储。

- 名字已经驻留（`NamePool`），扩展名是它最后一段字节；多一列是 4 B/节点 ≈ 2 MB @52 万，10M 时 40 MB。
- 更要紧的是**一致性**：改名要同时改 `name_id` 和 `extension_id`，改一处漏一处就是静默的错误结果。派生值不可能漂移。
- 性能上不需要它：`ext:` / `type:` 从唯一名字表扫尾部，52 万节点 **459 ns**（`docs/PHASE3.md`）。

### 2.2 没有元数据倒排索引

方案 §3.2 建议比较 HashMap / BTreeMap / Radix / Trie / FST / n-gram 倒排。实测结论（`docs/PHASE3.md`）：**纯过滤器不需要倒排索引**。

- `size:>1MB`、`modified:<7d`、`is:dir` 这类查询没有名字项，走的是列位图 + 字节掩码的全表扫描。
- 52 万节点：`size:>1MB` **113 µs**、`modified:<7d` **136 µs**，其中 33 µs 是读一列 8 字节/节点的地板（125 GB/s 带宽）。
- 建倒排索引的代价是写放大和内存，而收益是一个已经在地板附近的扫描。

真正需要索引的是**名字**，那个已经有了（trigram，作为候选生成器）。

### 2.3 快照仍是单文件

方案 §8.1 列了 `metadata.bin` / `file-table.bin` / `string-pool.bin` / `name-index.bin` / `path-tree.bin`。

实现保留了单个 `snapshot.bin`，但把**目录**分开了：

```text
<db>/<volume>/
├── native-index/
│   ├── snapshot.bin        # 单文件，原子替换
│   └── checkpoint.bin
└── content-index/
    ├── tantivy/            # Tantivy 自己管理
    ├── content-state.bin   # 身份 → 内容哈希 / 状态
    └── volume.bin          # 卷标识，防止跨卷混用
```

理由：多文件需要 manifest 和多次 fsync，还会出现"五个 section 互不一致"的窗口；单文件 + 一次 `rename` 是原子的。按列拆文件的价值在 mmap 每一列，那是后续优化，现在拆只会增加崩溃恢复的状态机。

**目录分开是有价值的**：`content-index/` 可以整个删掉重建，不影响原生索引（方案 §8.3 的要求）。

---

## 3. 新增的三层

### 3.1 File Identity（`crates/core/src/identity.rs`）

```rust
pub struct FileIdentity { pub volume: VolumeId, pub platform: PlatformId }
```

- `platform` 在 Windows 是 MFT file reference number，在 POSIX 是 `st_ino`；`volume` 是卷序列号 / `st_dev`。没有它，inode 42 在每块 ext4 上都存在。
- 内部 `NodeId` 是稠密 `u32`，会被 DFS 重排、压缩、重建改号；**内容索引只存 `platform`，不存 `NodeId`**，所以原生重建不会让一条全文文档失效。
- 反向解析 `node_by_identity` 是一次哈希查找，只对结果页那几十行做。

### 3.2 Content Engine（`crates/content`）

| 项 | 决定 |
|---|---|
| Schema | `file_id`(u64, indexed+stored+fast)、`name`(TEXT)、`extension`(STRING+fast)、`content`(TEXT)、`modified_at`(i64 fast)、`file_size`(u64 fast) |
| 正文 | **不存储**。摘要按需从文件读（方案 §4.2） |
| 分词 | CJK bigram + 拉丁词，自己实现，不依赖词典 |
| 查询 | 手工构造布尔查询（AND 词项，跨 name/content 取 OR，name 2x boost） |
| 提交 | 2 万文档或 10 秒，先到先提交（方案 §6.4） |
| 可见性 | `ReloadPolicy::Manual` + 显式 `reload`，commit 返回即可搜到 |

中文分词为什么不用 jieba / cang-jie：词典分词要带一份 5 MB 词典、一个版本号，词典更新就得重建索引；bigram 不需要任何外部数据，任意两字查询天然命中。代价是纯中文语料索引大约 2 倍。这个取舍写在 `tokenizer.rs` 顶部。

### 3.3 Unified Search API（`crates/app`）

```rust
pub struct SearchRequest { query, mode, filters, limit, offset, snippets }
pub enum SearchMode { Filename, FullText, Combined }
```

三件策略放在这一层，而不是引擎里：

1. **过滤器只有一处实现**。`SearchFilter::Ext/Size/Modified/...` 编译成与查询语言相同的 `Expr`；原生查询用它缩候选集，内容命中用它逐行复核（`eval_node`）。这是本轮修掉的一个真实 bug：过滤器只编进了原生查询，`--filter ext:md` 仍然返回 `.txt` 的内容命中。
2. **融合用 RRF，不用分数加权**。原生分数是整数启发式（精确 > 前缀 > 子串，减深度），内容是 BM25，两者没有校准。`1/(60+rank)` 相加只依赖名次（方案 §10 说"不能直接比较未经校准的原始分数"，这是它的落地）。
3. **降级要出声**。没有内容索引时 `FullText` 返回空并给出 `warnings`，`Combined` 退化为文件名搜索并说明原因。

---

## 4. 一致性模型

| 问题 | 做法 |
|---|---|
| 原生索引的正确性 | 索引只是**候选生成器**：候选集必须是真实匹配集的超集，正确性来自对完整表达式的重新求值 |
| 增量更新 | 只记录 `delta`（新增/改名的节点），查询时 `index ∪ delta`；delta 超过语料一定比例才重建 |
| 内容索引的新旧 | 以 identity 为键；`size + mtime` 做快速门，内容哈希做诚实门；extractor/tokenizer 版本变化使全部记录失效 |
| 两引擎不同步 | 内容命中解析不到原生节点就**丢弃**——宁可少一行，不显示没有路径的幽灵 |
| 崩溃恢复 | 原生：临时文件 + fsync + 原子 rename；内容：Tantivy 自己的 commit，状态表同样原子替换；内容索引损坏可独立重建 |

已知缺口：**原生删除不会立刻删内容文档**。查询时会被 identity 解析挡掉（不显示），但磁盘上的文档要等下一次 `content` 重建或后续的 GC。10M 规模下需要补一个按状态表清理的 pass，见 §7。

---

## 5. 实测

原生（`/Applications`，524,751 节点，57 MB）：

| 查询 | 延迟 | 候选 |
|---|---|---|
| `chrome` | 64 µs | 222 |
| `path:node_modules` | 529 µs | 100,913 |
| `size:>1MB` | 113 µs | 3,301 |
| `modified:<7d` | 136 µs | 6,576 |
| `type:image` | 373 µs | 27,743 |
| `a`（最坏情况） | 4.01 ms | 356,228 |
| `a --offset 100` | 5.38 ms | 356,228 |

内容（`~/.cargo/registry/src`，3,000 个 Rust 源文件，32.3 MB 文本）：

| 指标 | 数值 |
|---|---|
| 索引吞吐 | 3,000 文件 / 445 ms（≈6,700 文件/s，73 MB/s，热缓存） |
| 索引体积 | 9.1 MB（原文 32.3 MB，28%） |
| 查询 `borrow` | 250–385 µs |
| 仓库自身 48 个文档 | 208 ms（含打开/读取/分词/写入） |

对照方案 §12 的目标：搜索 P50 < 1 ms —— 除单字符查询外都满足；单字符仍是最坏情况（74% 的名字都含 `a`），这是候选集大小的下界，不是实现缺陷。

---

## 6. 路线图映射

| 方案阶段 | 仓库对应 |
|---|---|
| Phase 0 Windows 原生索引 PoC | `docs/PHASE0.md`（NTFS MFT + USN，含 POSIX 回退） |
| Phase 1 Native Search Engine | `docs/PHASE1.md`（活索引，单条变更 2 µs 可见） |
| Phase 2 性能优化 | `docs/PHASE2.md`（停机追赶、`path:` 子树切片）、`PHASE3.md`、`PHASE4.md` |
| Phase 3 Tantivy 全文 | `docs/PHASE5.md`（本轮） |
| Phase 4 桌面 UI | `docs/PHASE7.md`–`PHASE10.md`（GPUI：窗口、虚拟列表、热键、单实例） |
| Phase 5 跨平台 | 已有（macOS/Linux/Windows 同一引擎，平台层分离） |
| Phase 6 Pro 功能 | 未开始（重复文件、大文件分析、保存搜索） |

方案里的 Phase 3 与 Phase 4 之间，本轮先把"两个引擎 + 统一 API"做完，因为 UI 的形状取决于 API 的形状，反过来不成立。

---

## 7. 已知缺口

1. ~~**UI**~~。已做，且没有走 Tauri —— 见上面第二条。
2. **内容文档的 GC**。见 §4。
3. ~~**10M 落盘**~~。已做：普通变更加进 `delta.bin`（一条几百字节），攒到 60,000 条或 4 MB 才写一次快照；一次重建之后立刻发布基线并清空日志。1,000 个新文件只写 64 KB。
4. ~~**Windows 的 `size`/`modified` 缺口**~~。已补：索引从 `$MFT` 的 FILE 记录读这两列，不是从 `USN_RECORD`。见 `docs/CROSS-PLATFORM.md` §4.1。
5. **P1 提取器**。PDF / DOCX / XLSX / PPTX 需要真正的解析器；`extract.rs` 已把这类扩展名单独列出来，跳过时能说清原因。
6. **分页与过滤的相互作用**。内容命中先取 `offset + limit` 条再按过滤器复核，过滤很严时某一页可能偏短；精确做法是把过滤条件下推到 Tantivy（ext/size/mtime 都是 fast field，可以做）。
