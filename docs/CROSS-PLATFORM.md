# 三个平台的内存与性能：底在哪

写于「Windows / Linux 补测试并接进 CI」这一轮。macOS 有实测，Windows 和 Linux 没有机器可跑 —— 所以这份文档把**实测**、**模型**和**假设**分开写，不把推算说成测量。

## 0. 结论

| | macOS | Linux | Windows |
|---|---|---|---|
| 能否编译（`cargo check --all-targets`） | ✅ 本机 | ✅ `x86_64-unknown-linux-gnu` | ✅ `x86_64-pc-windows-msvc` |
| 首次枚举机制 | `readdir` + `stat` 走树 | 同 macOS | **`FSCTL_ENUM_USN_DATA` 读 MFT**，不碰目录树 |
| 枚举实测 | **34.7k–64k 节点/秒** | 未测（同一套走树代码） | 未测（不同机制） |
| 查询延迟 | **实测，见 §3** | 与 macOS 相同（见 §3 的证据） | 与 macOS 相同 |
| 每节点内存 | **71–91 B** | 同 | 同 |
| size / mtime 两列 | 有 | 有 | **没有**，见 §4.1 |
| 变更流 | FSEvents | inotify | USN journal |
| 守护进程 | ✅ unix socket | ✅ unix socket | ❌ 无 named pipe，退化成一次性加载 |

一句话：**内存和查询延迟是平台无关的，枚举速度和元数据完整度是平台相关的。** 前者的数字可以放心用，后者只有 macOS 是实测的。

## 1. 内存：模型与两个实测点

`fastfind-core` **零依赖**，内存全部来自它自己的几个 `Vec`，所以结构可以逐项写出来。两棵树实测（`fastfind stats`）：

| 语料 | 节点 | 目录 | 唯一名字 | arena | postings | 索引 | 快照 |
|---|---|---|---|---|---|---|---|
| 根卷（本机） | 3,076,879 | 440,749 | 1,325,265 | 40.3 MiB | 38,811,149 | **266.5 MiB** | 242.0 MiB |
| `/System/Library` | 434,563 | 162,162 | 86,154 | 1.9 MiB | 1,797,701 | **29.5 MiB** | 25.6 MiB |

两项「每节点」指标在两棵树上完全一致：`columns` 46.7 / 46.8 B，`per node` 52.1 / 52.2 B。这就是模型可信的依据。

```
bytes ≈ nodes × 55.3          (46 列 + 5.3 frn map + 4 by_name_ids)
      + dirs   × 8            (subtree 范围)
      + names  × 8            (sorted + by_name offsets)
      + arena  × 1            (名字本体)
      + arena  × 1.17         (postings：1.28 B/posting，条数 ≈ 0.96 × arena 字节)
      + trigrams × 12
```

对两个实测点的误差：**0.9%** 和 **0.7%**。

`arena × 1.17` 不是巧合，是两棵树各自吻合的结果：根卷 42.3 MB 名字 → 49.8 MB 倒排；`/System/Library` 2.0 MB → 2.3 MB。名字的每个字节大约要付 1.17 字节的倒排表。

**总账：每节点 71–91 B**，区间两端分别对应「名字高度重复的系统目录」和「名字高度分散的用户目录」。想估一台机器，节点数 × 90 B 就够了。

### 1.1 加载峰值是索引的 2.2 倍

`snapshot::load` 先把整个文件读进一个 `Vec<u8>`，再解析成结构，所以峰值 = 文件 + 结构。

| 索引 | 加载峰值 RSS |
|---|---|
| 29.5 MiB | 68.6 MB |
| 266.5 MiB | **599 MB** |

两次都是 2.2 倍。这不是「常驻」—— 缓冲在解析完就释放了 —— 但 macOS 不会立刻还给系统，所以 `max RSS` 会停在那里。**这是可以修的一处**：mmap 或者流式解析，峰值能压到 1.1 倍左右。

顺带解释了一个历史数字：最早用户看到的「常驻 517.5 MB」，按索引算是 517.5，但进程峰值其实是 1.06 GB（建索引时同时持有原始记录和结构）。

## 2. 枚举：唯一真正平台相关的部分

### macOS（实测）

| 语料 | 节点 | 扫描 | 建索引 | 吞吐 |
|---|---|---|---|---|
| `/System/Library` | 434,563 | 6.78 s | 60 ms | **64.1k 节点/s** |
| 根卷 | 3,076,879 | 88.7 s | 1.3 s | **34.7k 节点/s** |

同一个代码，两棵树差 1.8 倍 —— 差在文件数占比和目录深度，不在磁盘。**瓶颈是每条的 `symlink_metadata`（一次 `getattrlist`）**，不是读目录。建索引（含 3880 万条 posting 的排序）在两种规模下都只占扫描时间的 1.5% 以下。

### Linux（未测，同机制）

`walk.rs` 在 unix 上是同一份代码，只是系统调用换成 `getdents64` + `statx`。**我没有 Linux 机器，所以不给数字。** 机制上唯一可说的是：`statx` 比 macOS 的 `getattrlist` 便宜，且 `getdents64` 能一次取一批目录项，所以大概率更快 —— 但「大概率」不是测量，写在这里只是为了避免有人把它当结论。

### Windows（未测，不同机制）

`mft.rs` 走 `FSCTL_ENUM_USN_DATA`：内核顺序读 MFT 并流式返回 `USN_RECORD`，**没有 per-file 系统调用，不碰目录树**。所以它的成本结构不是「每节点两次系统调用」，而是「一次顺序读 + 每记录一次定长解码」。

这也是 `platform::ntfs` 那个模块存在的理由：既然枚举本身没法在 macOS/Linux 上测，至少把**定长解码**那段纯字节逻辑（`USN_RECORD` 的偏移、长度、UTF-16）拿出来，让它在三个平台上都跑测试。Windows 后端里最容易写错、最难发现的就是它。

## 3. 查询延迟：平台无关，有证据

`fastfind-core` 的 `Cargo.toml` **没有任何依赖**，`eval.rs` / `index.rs` / `query.rs` 里没有一处 `std::fs`、`std::process` 或平台分支。查询只读内存里的快照。所以**在 macOS 上测出来的延迟就是三个平台的延迟**，这不是推断，是可以检查的事实。

实测（3,076,879 节点，`fastfind bench -n 200`，三次取中位）：

| 查询 | p50 | 候选 |
|---|---|---|
| `name:=chrome.exe` | 417 ns | 0 |
| `chrome*` | 4.3 µs | 414 |
| `chrome` | 31.1 µs | 1,031 |
| `ext:png` | 214 µs | 27,866 |
| `*.png` | 273 µs | 27,911 |
| `ext:rs` | 259 µs | 38,668 |
| `size:>1MB` | 784 µs | 18,772 |
| `type:image` | 994 µs | 64,250 |
| `path:project` | 1.15 ms | 286,457 |
| `path:node_modules` | 2.29 ms | 578,155 |
| `modified:<7d` | 2.51 ms | 282,981 |
| `a`（单字符） | **93 ms** | 2,028,632 |

真正的问题在最后一行，不在前几行。单字符查询没有 trigram 可用，退化成全表打分，93 ms 是三个平台共有的。

## 4. 三个平台各自的坑

### 4.1 Windows 的索引没有大小和时间

`USN_RECORD` 里没有 size，也没有时间戳 —— 这是格式决定的，不是实现偷懒。所以 Windows 上这两列全是 `SIZE_UNKNOWN` / `TIME_UNKNOWN`。

而 `eval.rs` 把未知值排除在**所有**比较之外（`s != SIZE_UNKNOWN && s > want`），因此：

| 查询 | macOS / Linux | Windows |
|---|---|---|
| `size:>1MB` | 正常 | **恒为空** |
| `modified:<7d` | 正常 | **恒为空** |
| `ext:` / `type:` / `path:` / `name:` | 正常 | 正常（都基于名字） |

这不是「慢」，是「没有」。补法只有两条：解析原始 `$MFT` 里的 `$STANDARD_INFORMATION`，或者对要显示的那几行惰性 `stat`。前者是正确解，后者只能救 UI 列表。

### 4.2 macOS 的 Unicode 归一化

`fold_byte` 只做 ASCII 大小写折叠，**不做 Unicode 归一化**。APFS 对归一化不敏感但保留原样：macOS 应用创建的文件名通常是 NFD（`é` = `e` + U+0301），从 Windows/Linux 拷来的通常是 NFC（`é` = U+00E9）。两种写法字节不同，而索引是按字节比的。

于是 macOS 上有一个另外两个平台没有的失效模式：**带重音的文件名可能搜不到，取决于它是谁创建的。** Windows 的 NTFS 保留 UTF-16 原样，用户输入和存储走同一条路径，通常一致；Linux 是原始字节，本来就不归一化。三个平台里只有 macOS 会「看起来应该有、却搜不到」。

### 4.3 Linux 的非 UTF-8 文件名

Linux 文件名是 `&[u8]`，不是 UTF-8。`walk.rs` 用 `to_string_lossy()`，非法字节变成 U+FFFD：文件不会被丢弃，但按那个字节搜不到，而且两个不同的非法名字可能折叠成同一个。

这条现在有测试钉住了（`a_non_utf8_name_is_indexed_lossily_instead_of_dropped`，只在 Linux 跑）——因为「静默丢弃」和「文件不存在」在结果里长得一模一样。

### 4.4 Windows 没有守护进程

named pipes 没实现，`serve` 返回 `Unsupported`，CLI 退化成一次性加载（每次查询重新读 242 MB 快照，~200 ms）。这是**已知缺口**，不是 bug。

但这里原本有个真 bug：`ClientError` 只把 `NotFound/ConnectionRefused/...` 当作「没有守护进程」，`Unsupported` 落到了 `Io` 分支，于是 Windows 上**每一次搜索都会先打一行 `note: daemon unusable`**，然后正确地给出结果。现在 `Unsupported` 归入「没有守护进程」，静默回退，和 unix 一致；`serve` 自己仍然大声报错。

## 5. 还没做的

- **加载峰值 2.2×。** mmap 或流式解析，峰值降到 ~1.1×。这是内存上最后一块大的，且平台无关。
- **Windows 的 size/mtime。** 解析 `$STANDARD_INFORMATION`，否则那两个查询面在 Windows 上是空的。
- **macOS 的 NFC/NFD。** 建索引时归一化到 NFC（或查询时试两种形态），代价是名字 arena 会变。
- **Linux 和 Windows 的实测。** 需要机器。CI 能证明它们**编译并通过测试**，证明不了吞吐。
