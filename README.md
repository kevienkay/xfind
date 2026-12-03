# FastFind

[![CI](https://github.com/kevienkay/xfind/actions/workflows/ci.yml/badge.svg)](https://github.com/kevienkay/xfind/actions/workflows/ci.yml)

Rust 原生、高性能、本地优先的跨平台文件搜索引擎。

**Phase 4 状态**：引擎、活索引、停机追赶、CLI 可用，UI 未开始。

- [`docs/PHASE0.md`](docs/PHASE0.md) — 索引结构、NTFS 引擎、搜索延迟
- [`docs/PHASE1.md`](docs/PHASE1.md) — 增量更新：单条变更 2 µs 可见，1 万条 1.1 ms
- [`docs/PHASE2.md`](docs/PHASE2.md) — 停机追赶（51.9 万节点 129 ms 确认）、`path:` 从 61 ms 到 102 µs
- [`docs/PHASE3.md`](docs/PHASE3.md) — 纯过滤器：`size:>1MB` 1.86 ms → 409 µs，`ext:rs` 4.55 ms → 459 ns（并且推翻了"需要元数据倒排"这个判断）
- [`docs/PHASE4.md`](docs/PHASE4.md) — 宽查询：`a` 11.8 ms → 3.8 ms，`path:node_modules` 1.71 ms → 405 µs（并且推翻了"需要上界剪枝"这个判断）

```
Windows  → NTFS MFT + USN Journal（Everything 级）
macOS    → inode 遍历（原生级快搜）
Linux    → inode 遍历（原生级快搜）
```

## 快速开始

```bash
cargo build --release

./target/release/fastfind index   ~/Documents --db ~/.fastfind
./target/release/fastfind catchup ~/Documents --db ~/.fastfind   # 停机期间的变化
./target/release/fastfind search  chrome
./target/release/fastfind bench
./target/release/fastfind verify

# 活索引：边监听边查询，文件一变就能搜到
./target/release/fastfind watch ~/Documents
> chrome
> :quit
```

Windows（管理员 PowerShell）：

```powershell
.\target\release\fastfind.exe index C:\
.\target\release\fastfind.exe search chrome
```

## 查询语法

```
chrome                  文件名子串
name:=chrome.exe        精确名字
chrome*  *.png  rep?rt  通配符
ext:png,mp4             扩展名集合（精确；ext:p* 可用通配符）
path:project            路径子串
size:>1GB  size:<10mb   大小
modified:<7d  created:>2024-01-01
type:image  is:dir  is:hidden
a b   a | b   !a   (a|b) c
```

## 结构

| crate | 职责 |
|---|---|
| `crates/core` | 平台无关：FileTable / NamePool / trigram 索引 / 查询引擎 / 快照 / 恢复判定 / 增量更新（`live.rs`）/ 停机差异（`catchup.rs`） |
| `crates/platform` | Windows NTFS（MFT + USN）、POSIX inode 遍历与 mtime 探测、文件变更监听（FSEvents / inotify / ReadDirectoryChangesW） |
| `apps/cli` | `fastfind index\|search\|catchup\|stats\|bench\|verify\|watch` |

## 验证

```bash
cargo test                                    # 75 tests
cargo check --target x86_64-pc-windows-msvc   # Windows FFI 类型检查（可在 macOS 上跑）
```

## 已知限制

- `size:` / `modified:` 在 Windows MFT 枚举路径下不可用 —— `USN_RECORD` 不含大小与时间戳，见 `docs/PHASE0.md` §4。
- **单字符查询仍是最坏情况**：`a` 3.8 ms @51.9 万节点（35.4 万候选，74% 的名字都命中）。时间一半在种子（扫 13.3 万个名字、物化 35.4 万个 id），一半在打分。见 `docs/PHASE4.md` §8。
- 排序用到的深度是**存下来的**（1 字节/节点，519 KB @51.9 万），不是走父链算的 —— 因为 `--limit` 必须不影响答案，而父链行走是每候选约 10 次依赖加载。
- 停机追赶只保证**名字**准确：探测命中的目录里，文件的 `size`/`mtime` 可能是旧值（改内容不动父目录 mtime）。`fastfind index` 刷新全部元数据。
- macOS/Linux 的追赶是 O(目录数)（60k 次 `lstat`，77 ms 探测 / 129 ms 端到端 @51.9 万节点），不是 O(变更数)。真正的 O(变更数) 需要 FSEvents 的持久化事件 id。
- 目录移动会触发一次全量重建（111.8 ms @51.9 万节点）。
- 活索引的落盘节奏是 10 秒一次，每次写全量快照；1000 万文件规模下需要改成增量日志。
