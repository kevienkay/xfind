# Phase 5 — 第二个引擎：全文搜索

> 状态：已实现并实测。`cargo test` 115 项全绿（含 3 项文档测试），macOS 实测，Windows/Linux 走 CI。

## 0. 一句话结论

全文搜索没有做进原生索引，而是接了一个 Tantivy 索引，两者只共享**文件身份**。3,000 个 Rust 源文件（32.3 MB 文本）索引 445 ms、索引体积 9.1 MB、查询约 300 µs。三个 bug 都是"查询静默返回空"，没有一个会报错。

## 1. 为什么必须是第二个引擎

原生索引的每节点成本是 71 字节（含 trigram 倒排），它的设计目标是"52 万个文件名，4 ms 内给出前 20 条"。全文索引的每文档成本是**词数**的函数，语料是 GB 级文本，还要 BM25、段合并、mmap。把两者塞进一个结构里，只会让文件名查询替全文的写放大买单。

方案的判断是对的：`Native Search` 与 `Content Search` 分离，用 `FileIdentity` 连接。

连接方式值得强调：**内容索引存的是 `frn` / `st_ino`，不是内部 `NodeId`**。原生索引每次重建都会把 `NodeId` 重新编号（DFS 序），如果内容索引存 `NodeId`，一次重建就会让所有全文文档指向错误的文件——而且不会有任何报错。

## 2. Schema 与"不存正文"

| 字段 | 类型 | 用途 |
|---|---|---|
| `file_id` | u64, indexed+stored+fast | 平台身份，删除/更新按它定位 |
| `name` | TEXT（cjk 分词） | 文件名参与评分，2x boost |
| `extension` | STRING（raw）+ fast | 类型过滤 |
| `content` | TEXT（cjk 分词），**不 stored** | 正文倒排 |
| `modified_at` | i64 fast | 时间过滤 |
| `file_size` | u64 fast | 大小过滤 |

正文不存，摘要按需读文件生成（只对结果页那 20 行）。这样索引体积只跟词表有关，不跟原文重复一份。

## 3. 中文：bigram，不引入词典

```
南京长江大桥 → 南 京 长 江 大 桥（unigram）
               南京 京长 长江 江大 大桥（bigram）
```

- 任意两字以上的查询本身就是 bigram 序列，不需要知道词边界。
- 没有 5 MB 词典、没有词典版本、没有"词典更新要重建索引"。
- 代价：纯中文语料索引约 2 倍；查询要求所有 bigram 同时出现（AND），精度比 OR 高。

拉丁文按连续字母数字成词（`chrome.exe` → `chrome` + `exe`），中英混排不会互相吞并（`Rust语言` → `rust` + `语` + `言` + `语言`）。

## 4. 三个静默 bug

这三个都不会报错，只会"搜不到"。

### 4.1 `QueryParser` 把多 token 字面量变成了短语查询

第一版用 `QueryParser::parse_query("长江")`。它把字面量分出的多个 token 组合成 **phrase query**，要求位置相邻。而 bigram + unigram 的位置是交错的：

```
文档：南(0) 京(1) 南京(2) 长(3) 京长(4) 江(5) 长江(6)
查询：长(0) 长江(1) 江(2)  →  短语要求 长 与 江 相邻，实际隔着一个 京长
```

结果：所有两字中文查询返回空，单字查询正常（单字只有一个 token，不构成短语）。`南京` 恰好因为 unigram 相邻而"看起来能用"，掩盖了问题。

修法：不用 `QueryParser`，用同一个 tokenizer 分词后手工构造 `BooleanQuery`（每个词项 `Must`，跨 `name`/`content` 取 `Should`）。副作用是查询语法也消失了——`c++`、`foo:bar`、`(2024)` 都按字面搜，这正是搜索框该有的行为。

### 4.2 查询没有做与索引相同的大小写折叠

索引端 analyzer 是 `CjkBigramTokenizer` + `LowerCaser`；查询端手工分词后直接拿原词去查 term。于是 `Everything` 查不到 `everything`。

在真实语料上发现的：README 里有 "Everything 级"，`--mode fulltext` 返回 0。修法：构造 term 前 `to_lowercase()`，并加了一条大小写测试。

### 4.3 过滤器只约束了原生引擎

`--filter ext:md` 编进了原生查询，但内容命中根本没经过原生求值器。结果：`--filter ext:md` 仍然返回 `.txt` 的内容命中。

修法：把过滤器编译成一个 `Expr`，用 `fastfind_core::eval::eval_node` 对内容命中逐行复核。一处实现，两个引擎同一个语义。

### 4.4 附带发现：`--limit` 数的是"访问过的文件"

`content . --limit 500` 的前 500 个访问全在 `.git` 里（几乎全是二进制），README 一个都没索引到。修法：跳过 `.git` / `node_modules` / `target` 等噪声目录（子树是连续区间，跳过是一次 `node = subtree_end` 跳跃），并且 `--limit` 只数**文本候选**。

## 5. 提取流水线

三道门（`crates/content/src/extract.rs`）：

1. **扩展名**：P0 文本格式（代码、Markdown、JSON/YAML/TOML、CSV/LOG、HTML/CSS）。PDF/DOCX/XLSX/PPTX 单列为 `PARSER_EXTS`，跳过时能说清"需要 P1 解析器"。
2. **大小**：文件 > 20 MB 不读；文本保留前 2 MB。截断按 UTF-8 字符边界回退，不会留下半个汉字。
3. **二进制嗅探**：前 8 KB 有 NUL 即拒绝。扩展名会说谎，NUL 不会。

提取与写入解耦：`extract_text` 不接触 Tantivy，一个损坏文件或慢挂载拖不住 writer。

## 6. 提交与可见性

- 2 万文档或 10 秒提交一次（方案 §6.4），`maybe_commit` 在循环里调用。
- `ReloadPolicy::Manual` + commit 后显式 `reload`：commit 返回即可搜到。`OnCommitWithDelay` 会让测试和 UI 都变成竞态。
- 状态表 `content-state.bin`：`file_id → (hash, size, mtime, extractor_version, tokenizer_version, status)`。大小+时间做快速门，哈希做诚实门，版本变化使全部记录失效。

## 7. 实测

| 场景 | 结果 |
|---|---|
| 3,000 个 Rust 文件（32.3 MB 文本） | 445 ms，≈6,700 文件/s，73 MB/s（热缓存） |
| 索引体积 | 9.1 MB（原文 28%） |
| `borrow` 查询（3,000 文档，取 5 条） | 250–385 µs |
| 仓库自身 48 个文档 | 208 ms |
| 二次运行（无变化） | 4.5 ms，全部 `unchanged` |
| 中文 `索引` / `明月` / `长江` | 均命中，摘要正确 |

## 8. 未做

- 内容文档的 GC（原生删除后文档残留，查询时被 identity 解析挡掉，但占磁盘）。
- 过滤条件下推到 Tantivy fast field（现在先取页再复核，过滤很严时页会偏短）。
- PDF / Office 提取器。
- 多语言停用词、词干化：中文不需要，英文暂用整词。
- 增量监听直接驱动内容索引（现在 `content` 是显式的一次扫描）。
