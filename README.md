# FastFind

[![CI](https://github.com/kevienkay/xfind/actions/workflows/ci.yml/badge.svg)](https://github.com/kevienkay/xfind/actions/workflows/ci.yml)

Rust 原生、高性能、本地优先的跨平台文件搜索引擎。

**Phase 0 状态**：引擎与 CLI 可用，UI 未开始。设计与实测数据见 [`docs/PHASE0.md`](docs/PHASE0.md)。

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
| `crates/core` | 平台无关：FileTable / NamePool / trigram 索引 / 查询引擎 / 快照 / 恢复判定 |
| `crates/platform` | Windows NTFS（MFT + USN）、POSIX inode 遍历 |
| `apps/cli` | `fastfind index\|search\|stats\|bench\|verify` |

## 验证

```bash
cargo test                                    # 34 tests
cargo check --target x86_64-pc-windows-msvc   # Windows FFI 类型检查（可在 macOS 上跑）
```

## 已知限制

- `size:` / `modified:` 在 Windows MFT 枚举路径下不可用 —— `USN_RECORD` 不含大小与时间戳，见 `docs/PHASE0.md` §4。
- `path:` 与纯过滤器查询目前是全表扫描。
- macOS/Linux 尚无增量监听（FSEvents / inotify 属 Phase 4）。
