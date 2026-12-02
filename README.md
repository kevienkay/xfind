# FastFind

[![CI](https://github.com/kevienkay/xfind/actions/workflows/ci.yml/badge.svg)](https://github.com/kevienkay/xfind/actions/workflows/ci.yml)

Rust 原生、高性能、本地优先的跨平台文件搜索引擎。

**Phase 1 状态**：引擎、活索引、CLI 可用，UI 未开始。

- [`docs/PHASE0.md`](docs/PHASE0.md) — 索引结构、NTFS 引擎、搜索延迟
- [`docs/PHASE1.md`](docs/PHASE1.md) — 增量更新：单条变更 2 µs 可见，1 万条 1.1 ms

```
Windows  → NTFS MFT + USN Journal（Everything 级）
macOS    → inode 遍历（原生级快搜）
Linux    → inode 遍历（原生级快搜）
```

## 快速开始

```bash
cargo build --release

./target/release/fastfind index ~/Documents --db ~/.fastfind
./target/release/fastfind search chrome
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
ext:png,mp4             扩展名集合
path:project            路径子串
size:>1GB  size:<10mb   大小
modified:<7d  created:>2024-01-01
type:image  is:dir  is:hidden
a b   a | b   !a   (a|b) c
```

## 结构

| crate | 职责 |
|---|---|
| `crates/core` | 平台无关：FileTable / NamePool / trigram 索引 / 查询引擎 / 快照 / 恢复判定 / 增量更新（`live.rs`） |
| `crates/platform` | Windows NTFS（MFT + USN）、POSIX inode 遍历、文件变更监听（FSEvents / inotify / ReadDirectoryChangesW） |
| `apps/cli` | `fastfind index\|search\|stats\|bench\|verify\|watch` |

## 验证

```bash
cargo test                                    # 49 tests
cargo check --target x86_64-pc-windows-msvc   # Windows FFI 类型检查（可在 macOS 上跑）
```

## 已知限制

- `size:` / `modified:` 在 Windows MFT 枚举路径下不可用 —— `USN_RECORD` 不含大小与时间戳，见 `docs/PHASE0.md` §4。
- `path:` 与纯过滤器查询目前是全表扫描（`path:` 在 51.9 万节点上 61 ms）。
- 停机期间的变化不会自动追上：Windows 有 USN Journal 可回放（判定逻辑已实现，尚未接入活索引），macOS/Linux 需要重扫。见 `docs/PHASE1.md` §12。
- 活索引的落盘节奏是 10 秒一次，每次重建索引后写全量快照；1000 万文件规模下需要改成增量日志。
