# FastFind

[![CI](https://github.com/kevienkay/xfind/actions/workflows/ci.yml/badge.svg)](https://github.com/kevienkay/xfind/actions/workflows/ci.yml)

Rust 原生、高性能、本地优先的跨平台文件搜索引擎。

**Phase 10 状态**：文件名引擎、活索引、停机追赶、全文引擎、统一搜索 API、常驻索引服务、GPUI 桌面窗口、全局热键唤出、组件库与虚拟列表、单实例与请求交接，全链路可用。

- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — 架构与方案文档的逐条对照：哪些照做、哪些换了做法、为什么
- [`docs/PHASE0.md`](docs/PHASE0.md) — 索引结构、NTFS 引擎、搜索延迟
- [`docs/PHASE1.md`](docs/PHASE1.md) — 增量更新：单条变更 2 µs 可见，1 万条 1.1 ms
- [`docs/PHASE2.md`](docs/PHASE2.md) — 停机追赶（51.9 万节点 129 ms 确认）、`path:` 从 61 ms 到 102 µs
- [`docs/PHASE3.md`](docs/PHASE3.md) — 纯过滤器：`size:>1MB` 1.86 ms → 409 µs，`ext:rs` 4.55 ms → 459 ns（并且推翻了"需要元数据倒排"这个判断）
- [`docs/PHASE4.md`](docs/PHASE4.md) — 宽查询：`a` 11.8 ms → 3.8 ms，`path:node_modules` 1.71 ms → 405 µs（并且推翻了"需要上界剪枝"这个判断）
- [`docs/PHASE5.md`](docs/PHASE5.md) — 全文：Tantivy + CJK bigram，3,000 文件 445 ms / 9.1 MB，查询 ~300 µs；三个静默 bug
- [`docs/PHASE6.md`](docs/PHASE6.md) — 常驻服务：`chrome` 17 ms → **22 µs**（加载 16.8 ms vs 搜索 0.06 ms），`a` 3.87 ms
- [`docs/PHASE7.md`](docs/PHASE7.md) — GPUI 窗口：五个坑（Metal 工具链、socket 端点算错、白底白字、flex 溢出、DPI 语义）
- [`docs/PHASE8.md`](docs/PHASE8.md) — 全局热键：`NSApp.hide:` 为什么不可用、gpui-kit 的编译阻断、隐藏后唤醒链路的验证
- [`docs/PHASE9.md`](docs/PHASE9.md) — 迁移到 gpui-kit：nightly 工具链、虚拟列表的四个布局坑、按键绑定先于事件监听
- [`docs/PHASE10.md`](docs/PHASE10.md) — 单实例：`flock` 为什么比「socket 文件在不在」可靠、交接协议、错误被成功路径擦掉
- [`docs/ROADMAP.md`](docs/ROADMAP.md) — 方向与取舍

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

# 常驻：加载一次，之后每次查询 ~22 µs（search 自动走 daemon，连不上就回落）
./target/release/fastfind serve   ~/Documents --db ~/.fastfind
./target/release/fastfind search  chrome --db ~/.fastfind
./target/release/fastfind bench
./target/release/fastfind verify

# 全文：先把文本抽出来建索引，再跨两个引擎搜
./target/release/fastfind content ~/Documents --db ~/.fastfind
./target/release/fastfind search  长江 --db ~/.fastfind --mode fulltext
./target/release/fastfind search  bridge --db ~/.fastfind --mode combined --filter ext:md

# 活索引：边监听边查询，文件一变就能搜到
./target/release/fastfind watch ~/Documents

# 窗口（GPUI）：自动连上 daemon，连不上就自己起一个
# Tab 在 filename ↔ content 之间切换（content 只搜正文，需要先 `fastfind content`）
# 注意：UI 需要 nightly（rust-toolchain.toml 已钉好），引擎本身仍是 stable
cargo build -p fastfind-ui --release
./target/release/fastfind-ui --db ~/.fastfind --query 报告

# 全局热键：⌘⇧Space 唤出/隐藏（macOS；Windows/Linux 用 Ctrl+Shift+Space）
./target/release/fastfind-ui --db ~/.fastfind --hotkey cmd+shift+space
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

`search` 还可以用结构化参数，和查询语法等价、可叠加：

```
--mode filename|fulltext|combined    默认 filename
--filter ext:rs,py  --filter size:>1mb  --filter type:image
--filter path:src   --filter modified:<7d  --filter is:dir
--offset 20 --limit 20
--json                               给 UI 用的稳定契约
```

## 结构

| crate | 职责 |
|---|---|
| `crates/core` | 平台无关：FileTable / NamePool / trigram 索引 / 查询引擎 / 快照 / 恢复判定 / 增量更新（`live.rs`）/ 停机差异（`catchup.rs`）/ 文件身份（`identity.rs`） |
| `crates/platform` | Windows NTFS（MFT + USN）、POSIX inode 遍历与 mtime 探测、文件变更监听（FSEvents / inotify / ReadDirectoryChangesW）、统一的 `FilesystemIndexer` 接口 |
| `crates/content` | Tantivy 全文索引、CJK bigram 分词、文本提取与过滤、内容状态表 |
| `crates/app` | 统一搜索 API：模式（filename/fulltext/combined）、结构化过滤器、RRF 融合、身份→路径解析；单实例锁与请求交接（`single`） |
| `apps/cli` | `fastfind index\|content\|search\|serve\|catchup\|stats\|bench\|verify\|watch` |
| `apps/ui` | GPUI 窗口：搜索框、虚拟列表、键盘导航、启动错误常驻条（`gpui-kit` 组件，见 PHASE9/10） |

## 验证

```bash
cargo test --workspace                        # 132 tests
cargo check --workspace --target x86_64-pc-windows-msvc --exclude fastfind-ui
                                              # Windows FFI 类型检查（可在 macOS 上跑）
```

UI 本身要 Metal 工具链 + nightly（见 PHASE9），且不含测试 —— 单实例与交接逻辑在 `crates/app`，CI 会跑。Windows 目标的 UI 检查需要 `llvm-rc`（见 PHASE9 §6）。

## 已知限制

- `size:` / `modified:` 在 Windows MFT 枚举路径下不可用 —— `USN_RECORD` 不含大小与时间戳，见 `docs/PHASE0.md` §4。
- **单字符查询仍是最坏情况**：`a` 3.8 ms @51.9 万节点（35.4 万候选，74% 的名字都命中）。时间一半在种子（扫 13.3 万个名字、物化 35.4 万个 id），一半在打分。见 `docs/PHASE4.md` §8。
- 排序用到的深度是**存下来的**（1 字节/节点，519 KB @51.9 万），不是走父链算的 —— 因为 `--limit` 必须不影响答案，而父链行走是每候选约 10 次依赖加载。
- 停机追赶只保证**名字**准确：探测命中的目录里，文件的 `size`/`mtime` 可能是旧值（改内容不动父目录 mtime）。`fastfind index` 刷新全部元数据。
- macOS/Linux 的追赶是 O(目录数)（60k 次 `lstat`，77 ms 探测 / 129 ms 端到端 @51.9 万节点），不是 O(变更数)。真正的 O(变更数) 需要 FSEvents 的持久化事件 id。
- 目录移动会触发一次全量重建（111.8 ms @51.9 万节点）。
- 活索引的落盘节奏是 10 秒一次，每次写全量快照；1000 万文件规模下需要改成增量日志。
- 全文只覆盖 P0 文本格式（代码、Markdown、JSON/YAML、CSV/LOG、HTML/CSS）；PDF/Office 需要 P1 解析器。
- 原生删除不会立刻删内容文档：查询时被身份解析挡掉（不显示），磁盘上的文档要等下一次重建。
- 内容检索先取页再按过滤器复核，过滤很严时某一页可能偏短；精确做法是把条件下推到 Tantivy fast field。
