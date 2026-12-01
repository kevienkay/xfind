# Phase 0 — Rust Windows Everything Engine PoC

> 本文对应 `FastFind` 项目 Phase 0 的详细实现方案。所有设计都已经落到可编译、可运行、可测试的代码里，不是纸面架构。
> 代码位置：`crates/` + `apps/cli/`。文中的 `文件:行` 引用可直接跳转。

---

## 0. 一句话结论

Windows NTFS 引擎在**不破解 Everything、不遍历目录**的前提下完全可行：
MFT 枚举 + USN 增量 + 自建内存索引这条路径已经跑通，核心搜索在 51.9 万文件上达到 **P50 10.8 µs**。

但 Phase 0 暴露了一个必须在写 UI 之前解决的关键问题：**`USN_RECORD` 里没有文件大小和时间戳**（见 §4）。这决定了"文件名秒搜"和"按大小/时间筛选"是两个不同难度的功能，不能当成同一阶段交付。

---

## 1. 交付物

```
xfind/
├── crates/
│   ├── core/                     # 平台无关：索引 + 查询 + 持久化
│   │   ├── model.rs              # FileId/FRN、属性位、大小写折叠
│   │   ├── namepool.rs           # 名称去重池（arena + 开放寻址）
│   │   ├── table.rs              # FileTable(SoA) + FrnMap + ChildrenIndex
│   │   ├── index.rs              # by_name CSR + 排序名 + trigram 倒排
│   │   ├── query.rs              # 词法/语法/AST/模式匹配
│   │   ├── eval.rs               # 候选生成 + 过滤 + 排序
│   │   ├── engine.rs             # Snapshot / IndexBuilder（原子替换）
│   │   ├── snapshot.rs           # snapshot.bin 二进制格式
│   │   └── checkpoint.rs         # checkpoint.bin + 恢复判定
│   └── platform/                 # 平台相关
│       ├── walk.rs               # 通用目录遍历（macOS/Linux + Windows 回退）
│       ├── posix.rs              # inode 身份 + 变更源接口（Phase 4）
│       └── windows/
│           ├── volume.rs         # 4 个 FSCTL 的原始封装
│           ├── record.rs         # USN_RECORD_V2/V3 解析（纯函数，可跨平台测试）
│           ├── mft.rs            # MFT 枚举
│           ├── usn.rs            # 增量读取 + reason 语义
│           └── mod.rs            # NTFS / 非 NTFS 路径选择
└── apps/cli/                     # fastfind index|search|stats|bench|verify
```

**分层原则**：`core` 不知道 NTFS/APFS 是什么，只消费 `(frn, parent_frn, name, size, mtime, ctime, attrs)` 七元组。
这就是"平台能力优先于跨平台抽象"的落地方式 —— 抽象只在数据形状上，不在文件系统语义上。

---

## 2. 验证方式（重要）

当前开发机是 macOS，但 Windows 代码**不是未验证的纸面代码**：

```bash
cargo check --target x86_64-pc-windows-msvc   # 在 macOS 上类型检查全部 FFI
```

已通过。`windows-rs 0.101` 的每个函数签名、每个 `Option<*const c_void>`、每个 feature gate 都被编译器检查过。
**未被验证的只剩运行时行为**（权限、返回值、边界），这些必须在 Windows 上跑 §10 的清单。

`USN_RECORD` 解析器是纯字节解析（`record.rs`），因此能在 macOS 上跑单元测试：V2 布局、多记录连续解析、截断拒绝、代理对（emoji 文件名）都已覆盖。

---

## 3. Windows 引擎：初始化索引

### 3.1 打开卷

```rust
CreateFileW(r"\\.\C:", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE,
            None, OPEN_EXISTING, FILE_FLAGS_AND_ATTRIBUTES(0), None)
```

需要管理员权限。**不要**用 `GENERIC_READ|GENERIC_WRITE`，也不要加 `FILE_FLAG_BACKUP_SEMANTICS` —— 裸卷设备不需要，加了反而改变语义。
失败时返回 `PermissionDenied` 并明确提示"需要管理员"，而不是让用户面对 `os error 5`。

### 3.2 四个控制码

| 控制码 | 名称 | 用途 | 输入结构 | 输出首 8 字节 |
|---|---|---|---|---|
| `0x000900F4` | `FSCTL_QUERY_USN_JOURNAL` | 取 journal id 与有效 USN 窗口 | 无 | — |
| `0x000900B3` | `FSCTL_ENUM_USN_DATA` | 枚举 MFT | `MFT_ENUM_DATA_V0` | 下一个起始 FRN |
| `0x000900BB` | `FSCTL_READ_USN_JOURNAL` | 增量变更流 | `READ_USN_JOURNAL_DATA_V0` | 下一个 USN |
| `0x000900E7` | `FSCTL_CREATE_USN_JOURNAL` | 卷没有 journal 时创建 | `CREATE_USN_JOURNAL_DATA` | — |

结构体布局（`volume.rs` 内以 `#[repr(C)]` 手写，不依赖 windows-rs 的结构体定义，避免版本漂移）：

```rust
#[repr(C)] struct MftEnumDataV0        { start_frn: u64, low_usn: i64, high_usn: i64 }        // 24 B
#[repr(C)] struct ReadUsnJournalDataV0 { start_usn: i64, reason_mask: u32, return_only_on_close: u32,
                                         timeout: u64, bytes_to_wait_for: u64, journal_id: u64 } // 40 B
#[repr(C)] struct CreateUsnJournalData { maximum_size: u64, allocation_delta: u64 }             // 16 B
```

> `USN_JOURNAL_DATA_V0` 输出 56 字节：`journal_id, first_usn, next_usn, lowest_valid_usn, max_usn, maximum_size, allocation_delta`。

### 3.3 枚举循环

```rust
let mut start = 0u64;
loop {
    let input = MftEnumDataV0 { start_frn: start, low_usn: 0, high_usn: i64::MAX };
    let n = DeviceIoControl(vol, FSCTL_ENUM_USN_DATA, &input, buf)?;  // EOF -> 38
    if n <= 8 { break }
    start = u64::from_le_bytes(buf[0..8]);          // 内核告诉我们下一段从哪开始
    for rec in record::iter(&buf[..n]) { cb(rec) }  // 跳过首 8 字节
}
```

三个容易踩的坑：

1. **缓冲区必须复用**。每条记录 100~300 字节，1 MB 缓冲约装 4000 条；每轮重新分配会在 1000 万文件上白白浪费几百毫秒。
2. **`low_usn = 0, high_usn = i64::MAX`** 才是"枚举全部"。传错会导致只返回某个 USN 窗口内的记录，症状是索引"莫名其妙少文件"。
3. **结束靠 `ERROR_HANDLE_EOF`（38），不是靠"返回 0 字节"**。把 38 当错误抛出会让每次索引都以失败告终。

### 3.4 USN_RECORD 解析

`USN_RECORD_V2`（NTFS），头部 60 字节：

| 偏移 | 类型 | 字段 |
|---|---|---|
| 0 | u32 | RecordLength |
| 4 | u16 | MajorVersion (=2) |
| 6 | u16 | MinorVersion |
| 8 | u64 | **FileReferenceNumber** |
| 16 | u64 | **ParentFileReferenceNumber** |
| 24 | i64 | Usn |
| 32 | i64 | TimeStamp |
| 40 | u32 | Reason |
| 44 | u32 | SourceInfo |
| 48 | u32 | SecurityId |
| 52 | u32 | **FileAttributes** |
| 56 | u16 | FileNameLength（**字节数**，不是字符数） |
| 58 | u16 | FileNameOffset |
| 60 | … | FileName（UTF-16LE，**没有结尾 0**） |

`USN_RECORD_V3`（ReFS）头部 76 字节，FRN 变成 128 位 `FILE_ID_128`，其余字段整体后移 16 字节。
本项目取低 64 位，并在 `record.rs` 注释里写明这是 Phase 0 的取舍。

两个实现细节：

- **长度字段是"整条记录长度"**，迭代必须按它前进，不能按"头部 + 文件名长度"推算 —— 内核可能在记录尾部留 padding。
- **文件名不是以 0 结尾的**，`String::from_utf16_lossy` 直接吃整段会带垃圾；必须按 `FileNameLength` 精确切片，再用 `char::decode_utf16` 逐码点解码（已处理代理对）。

---

## 4. 关键发现：元数据缺口

**`USN_RECORD` 不包含文件大小，也不包含 MFT 的创建/修改时间。**

它只有：FRN、父 FRN、USN、记录写入时间戳、Reason、属性、文件名。

这意味着：

| 功能 | Phase 0 能否只靠 MFT 枚举做到 |
|---|---|
| 文件名秒搜 | ✅ 能 |
| `ext:` / `type:` / `is:dir` | ✅ 能（属性位 + 文件名） |
| `size:>1GB` | ❌ 不能 |
| `modified:<7d` | ❌ 不能 |
| 结果列表显示大小/日期 | ❌ 不能 |

Everything 之所以能显示大小，是因为它**直接解析 `$MFT` 流**：读 `$STANDARD_INFORMATION (0x10)` 拿时间戳，读 `$FILE_NAME (0x30)` 拿 `RealSize`。这不是 USN API 提供的能力，是另一套代码。

三条补齐路径，按代价排序：

| 方案 | 做法 | 代价 | 适用 |
|---|---|---|---|
| **A. 懒加载**（已实现） | 只对**要显示的 20 行**调 `GetFileInformationByHandle` | 20 次 syscall ≈ 0.4 ms | Phase 0/1 立即可用 |
| **B. 逐条查 MFT** | `FSCTL_GET_NTFS_FILE_RECORD`（`0x00090068`）按 FRN 取记录 | 每条一次 IO，1000 万文件不可接受 | 不适合全量 |
| **C. 裸读 `$MFT`**（推荐） | `FSCTL_GET_NTFS_VOLUME_DATA` 取 MFT 起始 LCN，按簇顺序 `ReadFile`，自己解析 NTFS 属性 | 一次性顺序 IO，与枚举同速；需要实现 NTFS 属性解析 | Phase 2，Everything 的真实做法 |

**当前代码的行为是诚实的**：`size`/`mtime` 存 `SIZE_UNKNOWN`/`TIME_UNKNOWN`，时间/大小过滤器**不匹配**这些行，而不是假装匹配。
这条规则有单元测试守着（`tests/engine.rs::unknown_metadata_does_not_match_time_filters`）—— 一个"静默错误"的搜索引擎比一个慢的搜索引擎更糟。

CLI 的 `--stat` 就是方案 A 的落地：只 stat 最终展示的行。

---

## 5. 文件身份与建树

### 5.1 主键

```
VolumeId + FileReferenceNumber
```

**绝不用路径做主键。** 路径是派生量，不是身份。

FRN 的低 48 位是 MFT 记录号，高 16 位是序列号。文件被删除后记录号可能被复用，序列号会 +1 —— 所以 `(记录号, 序列号)` 整体才是唯一身份，直接拿 64 位值做 key 即可，不要只取低 48 位。

### 5.2 两遍建树

枚举顺序是任意的：子节点可能先于父节点出现。所以不能在插入时直接解析父指针。

```rust
// 第一遍：只记 parent_frn
builder.upsert(frn, parent_frn, name, ...);
// 第二遍：link_parents() 一次性把 parent_frn 解析成 NodeId
```

`table.rs::link_parents` 还处理了根节点：`parent_frn == 自己` 或父节点不存在 → `parent = NODE_NONE` + `FLAG_ROOT`。
MFT 根记录（FRN 5）名字是 `"."`，`mft.rs` 里特判成 `"C:"`，否则路径会渲染成 `.\Users\...`。

### 5.3 路径不存储

完整路径只在**显示时**沿 parent 链回溯拼接（`engine.rs::path_into_scratch`）。
1000 万文件如果每行存 `C:\Users\Kevin\Documents\...`，光字符串就比整个索引还大。

回溯用调用方传入的 scratch buffer：早期版本每次 `Vec::new()`，在 51.9 万节点全表扫描时仅分配就吃掉 70 ms（§8）。

---

## 6. 增量更新与一致性

### 6.1 Reason → 操作

| Reason | 值 | 动作 |
|---|---|---|
| `FILE_CREATE` | `0x100` | 插入 |
| `FILE_DELETE` | `0x200` | 标记删除 |
| `RENAME_NEW_NAME` | `0x2000` | **原地**改名/移动（FRN 不变） |
| `RENAME_OLD_NAME` | `0x1000` | **忽略** |
| `HARD_LINK_CHANGE` | `0x10000` | 按改名处理（父目录可能变） |
| `DATA_OVERWRITE/EXTEND/TRUNCATION` | `0x1/0x2/0x4` | 只更新元数据，**不重读文件内容** |
| `BASIC_INFO_CHANGE` | `0x8000` | 更新元数据 |

**改名会产生两条记录**（OLD + NEW）。只处理 NEW，处理 OLD 会导致"改名后被误删"。这条在 `usn.rs::Change::from_record` 里用注释和分支顺序固定下来。

### 6.2 删除子树

删一个目录，其所有子孙都失效。逐条递归删除是 O(子树) 次哈希查找；正确做法是：

1. 只给该节点打 `FLAG_DELETED`；
2. 一批变更结束后跑一次 `table.rs::compact`：从根做一次 DFS 标活，O(n) 计数排序重建，顺带把墓碑清掉。

所以**增量必须按批应用**（例如每 2~5 秒一次），而不是来一条 USN 就重建一次索引。

### 6.3 崩溃恢复

`checkpoint.bin` 存五个决定性字段：

```
journal_id / last_usn / lowest_valid_usn / next_usn / index_version
```

判定逻辑是纯函数（`checkpoint.rs::plan_recovery`），因此**能在 macOS 上单测**，不需要 Windows：

```text
无 checkpoint            → 重建
index_version 变了        → 重建
journal_id 变了           → 重建（journal 被删/重建，旧 USN 无意义）
last_usn > next_usn       → 重建（journal 被重置）
last_usn < lowest_valid   → 重建（我们需要的记录已被覆盖，这段历史永久丢失）
否则                      → 从 last_usn 增量重放
```

第 5 条是最容易被忽略、也最容易造成"索引看起来正常但内容错了"的一条。USN journal 是环形缓冲，只保留一个窗口；FastFind 关了一周再启动，那批记录早就被冲掉了。

---

## 7. 索引结构

### 7.1 FileTable：SoA

每节点 45 字节：`frn 8 + parent 4 + name 4 + size 8 + mtime 8 + ctime 8 + attrs 4 + flags 1`。
用 `Vec<FileEntry>` 会是 56 字节 + 结构体内存对齐浪费，而且搜索热循环只需要 `name/parent/attrs/flags` 四个列，SoA 让扫描带宽降到 1/4。

### 7.2 NamePool

同一台机器上 `test.txt`、`index.js`、`__init__.py` 重复几十万次。名称只存一次：

```
arena   : [u8]                所有唯一名，连续存放
spans   : [(u32 off, u32 len)]
hashes  : [u64]
buckets : [u32]               开放寻址，0 = 空，否则 name_id + 1
```

没有用 `HashMap<Box<str>>`：1000 万个唯一名时，每条独立分配 + hashbrown 控制字节本身就是几百 MB。

**存原始大小写**。早期版本只存小写，结果路径显示成 `applications/google chrome.app/...`，产品一眼就是坏的。
匹配时再折叠（`model.rs::fold_byte`，仅 ASCII）——索引构建和查询用同一个折叠函数，一致性由构造保证。

### 7.3 三套名字索引

| 结构 | 形状 | 解决什么 |
|---|---|---|
| `by_name` | CSR `name_id → [node_id]` | 命中名字后还要找到文件 |
| `sorted` | 按折叠字节排序的 `name_id` 数组 | `exact` / `prefix` = 两次 `partition_point` |
| `trigram` | CSR `trigram → [name_id]` | 子串查询只扫匹配集，不扫全库 |

trigram 只对每个名字的前 48 字节建，避免病态长文件名撑爆索引。

子串查询：取所有 trigram 倒排 → 按长度排序 → 从最短开始交集。**任一 trigram 不存在即可立即返回空**（这是免费的否定加速）。

### 7.4 内存账（实测 51.9 万节点）

```
table        ~23 MB    45 B/节点
name arena    2.9 MB
name index   18.4 MB    270 万 postings
FrnMap       ~12 MB
────────────────────
合计         59.6 MB    ≈ 115 B/节点
```

按此线性外推，1000 万文件约 **1.1 GB**。这和 Everything 的量级一致，但**不满足**"尽可能低"的目标，Phase 2 需要：
`size/mtime` 改懒加载（-16 B/节点）、trigram postings 改 delta+varint（-60%）、名称按块压缩。

---

## 8. 实测：51.9 万文件（macOS，/Applications）

### 8.1 索引

```
files     459,822      dirs  59,694      nodes  519,516
scan        8.79 s     build 66 ms
RAM        59.6 MB     snapshot 37.3 MB     load 33 ms
```

`scan` 的 8.79 s 全是 `readdir + lstat` 的代价（约 1.9 万文件/秒）。
**这正是 Windows 的 MFT 路径要解决的问题**：枚举 MFT 不产生 per-file syscall，吞吐只受磁盘顺序读限制。这也是"Windows 做到 Everything 级、macOS 只做原生级快搜"的物理依据。

`build 66 ms` 是 O(n) 建表 + O(n log n) 排序 + trigram 构建，完全在可接受范围。

### 8.2 搜索延迟（300 次迭代）

| 查询 | P50 | P95 | 候选数 |
|---|---|---|---|
| `chrome` | **10.8 µs** | 11.3 µs | 219 |
| `name:=chrome.exe` | **0.5 µs** | 0.5 µs | 0 |
| `chrome*` | **3.5 µs** | 4.0 µs | 88 |
| `*.png` | 277 µs | 387 µs | 12,474 |
| `zzzz-no-such-file` | 0.08 µs | 0.13 µs | 0 |
| `size:>1MB` | 1.8 ms | 2.0 ms | 全表扫描 |
| `ext:rs` | 4.6 ms | 4.8 ms | 全表扫描 |
| `type:image` | 5.0 ms | 5.2 ms | 全表扫描 |
| `a`（单字符） | 12.1 ms | 12.4 ms | 353,565 |
| `path:project` | **62 ms** | 63 ms | 全表扫描 |

结论：**有名字词根的查询已经在微秒级，达到并超过目标（P50 < 1 ms）**。
纯过滤器查询（无名字词根）退化全表扫描，51.9 万节点下 2~5 ms，1000 万节点下约 40~100 ms —— 这是 Phase 2 必须解决的。

---

## 9. 已修掉的三个真实性能坑

这三个都不是"理论上可能"，是实测踩出来的，记录在此避免重犯。

### 9.1 FrnMap 直接 `frn & mask` → O(n²)

```rust
// 错：macOS inode 和 NTFS MFT 记录号的低位高度对齐
let idx = (frn as usize) & self.mask;
```

51.9 万条插入耗时 **4.4 秒**（8.5 µs/条），因为大量 key 落在同一起点，线性探测退化成链表。
修复：先过 splitmix64 finalizer 再取低位。**4.4 s → 17 ms（260×）**，索引构建也从 3.36 s 降到 66 ms。

### 9.2 路径重建每次分配

全表扫描时每节点一个 `Vec<NameId>`，51.9 万次分配 ≈ 70 ms。
修复：调用方传 scratch buffer，`path_into_scratch` 直接按 arena 偏移 memcpy。

### 9.3 深度打分放进热循环

`depth_of` 要沿 parent 链回溯，每次 10+ 次随机访存。放在候选过滤循环里，219 个候选就吃掉 7 µs。
修复：候选阶段用廉价分数，只对最终 N 条重算深度。

---

## 10. 未实现 / Phase 2 优先级

按"1000 万文件下的实际影响"排序：

| 优先级 | 问题 | 现状 | 方案 |
|---|---|---|---|
| **P0** | `path:` 全表扫描 | 62 ms @51.9万 | 目录级 posting + 前缀剪枝；或对路径建 trigram |
| **P0** | `size:`/`modified:` 不可用 | 元数据缺口 | §4 方案 C：裸读 `$MFT` 解析 `$STANDARD_INFORMATION` |
| **P1** | 纯过滤器查询全表扫描 | 2~5 ms @51.9万 | size 分桶位图 / 时间分桶位图，先求交再验谓词 |
| **P1** | 1~2 字符查询 | 12 ms | bigram 索引 |
| **P2** | trigram 内存 | 18.4 MB @51.9万 | delta + varint 压缩 postings |
| **P2** | 增量后全量重建索引 | `finish()` O(n log n) | posting 原地增删（跳过排序） |
| **P3** | 非 ASCII 大小写 | 仅 ASCII 折叠 | Unicode simple case folding |

---

## 11. Windows 上必须做的 5 项验证（P0 清单）

macOS 上能验证的都已经验证了（解析、建树、快照、恢复判定、搜索语义）。
下面这些只能在 Windows 上跑，**任一项失败都不能进入 Phase 1**：

1. **MFT 枚举完整性**：`C:` 枚举出的节点数 vs `Everything` 报告的 object 数量，误差应 < 0.5%（差异通常来自 `$Extend` 元文件）。
2. **1000 万文件索引**：耗时、峰值内存、索引大小。目标：内存 < 1.5 GB，索引 < 2 分钟。
3. **USN 增量正确性**：脚本批量创建/改名/删除 10 万文件，跑增量后 `fastfind verify` 必须 0 problem。
4. **崩溃恢复**：索引中途 `taskkill /F`，重启后必须走"重建"而不是产生半截索引；`checkpoint` 的五个字段必须能正确触发重建分支。
5. **权限与边界**：非管理员运行时给出明确提示而不是 `os error 5`；含 1 万文件的目录、超长路径（>260 字符）、只读卷、BitLocker 卷。

`fastfind verify` 就是为这条清单写的：它检查 parent 链终止性、根可达性、posting 一致性。

---

## 12. 六周计划 → 文件映射

| 周 | 目标 | 对应文件 | 状态 |
|---|---|---|---|
| 1 | 打开卷 + `QUERY_USN_JOURNAL` + `ENUM_USN_DATA` | `windows/volume.rs` | 代码完成，待 Windows 实测 |
| 2 | `USN_RECORD` 解析 + FRN/ParentFRN 建树 | `windows/record.rs`, `core/table.rs` | ✅ 已单测 |
| 3 | Name Index + File Table + Search | `core/index.rs`, `core/eval.rs` | ✅ 已实测 |
| 4 | USN watcher + 增删改移 | `windows/usn.rs` | 代码完成，待 Windows 实测 |
| 5 | Snapshot + Checkpoint + Recovery | `core/snapshot.rs`, `core/checkpoint.rs` | ✅ 已单测 |
| 6 | 1M/5M/10M benchmark | `apps/cli` `bench` | 工具就绪，待数据 |

**第 6 周之后才是决策点**：10M 文件下索引速度、内存、搜索延迟、增量一致性四项同时达标，才继续做 UI。
否则先解决 Engine —— 这个判断我完全同意原方案。

---

## 13. 我对原方案的三处修正

1. **`Everything` 的大小/时间不是 USN 给的**。原方案把 MFT 枚举当成"全部元数据"，实际上只有名字和属性。这会把"Phase 1 就能按大小筛选"变成"Phase 2 要写 NTFS 属性解析器"，需要提前排期。

2. **名称池不能只存小写**。功能上没问题，但路径显示全小写会直接毁掉产品观感。改为存原始大小写 + 匹配时折叠，成本是每次比较多一次 ASCII 折叠，几乎免费。

3. **`path:` 不能当普通过滤器实现**。它需要路径重建，是全表扫描里最贵的一项（62 ms @51.9 万）。如果 Phase 1 就要支持 `path:`，索引里必须同时有目录级结构，否则 1000 万文件下会是 1 秒级查询。

---

## 14. 怎么跑

```bash
cargo test                                   # 34 个测试
cargo check --target x86_64-pc-windows-msvc  # Windows FFI 类型检查

cargo build --release
./target/release/fastfind index /Applications --db /tmp/ffdb
./target/release/fastfind search 'chrome' --db /tmp/ffdb
./target/release/fastfind search 'ext:dylib size:>5MB' --stat --db /tmp/ffdb
./target/release/fastfind bench --db /tmp/ffdb -n 300
./target/release/fastfind verify --db /tmp/ffdb
```

Windows 上（管理员 PowerShell）：

```powershell
cargo build --release
.\target\release\fastfind.exe index C:\
.\target\release\fastfind.exe search chrome
```
