# <img src="assets/branding/wingfind.png" width="48" alt=""> 飞寻 WingFind

[![CI](https://github.com/kevienkay/xfind/actions/workflows/ci.yml/badge.svg)](https://github.com/kevienkay/xfind/actions/workflows/ci.yml)
[![Desktop UI](https://github.com/kevienkay/xfind/actions/workflows/ui.yml/badge.svg)](https://github.com/kevienkay/xfind/actions/workflows/ui.yml)

Rust 原生、高性能、本地优先的跨平台文件搜索引擎。

WingFind 提供 CLI 和 GPUI 桌面窗口，支持文件名搜索、实时索引、停机追赶、文本与代码全文检索、[PDF 和 Word 正文](#pdf-和-word-正文)、保存查询、全局热键与登录启动。各平台的验证结果、已知问题与下一步计划见[项目路线图](docs/ROADMAP.md)。

本机（2026-12-13）跑的是整卷：**3,113,090 节点 / 287.6 MB 快照 / 410 MB 常驻**，冷启动 **0.19 s**（含重放 5 万条变更日志），`chrome` **0.3–6.7 ms**，`a` **32–37 ms**（2,034,041 个匹配，只给计数 + 索引序前 20）。

- [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) — 架构与方案文档的逐条对照：哪些照做、哪些换了做法、为什么
- [`docs/PHASE0.md`](docs/PHASE0.md) — 索引结构、NTFS 引擎、搜索延迟
- [`docs/PHASE1.md`](docs/PHASE1.md) — 增量更新：单条变更 2 µs 可见，1 万条 1.1 ms
- [`docs/PHASE2.md`](docs/PHASE2.md) — 停机追赶（51.9 万节点 129 ms 确认）、`path:` 从 61 ms 到 102 µs
- [`docs/PHASE3.md`](docs/PHASE3.md) — 纯过滤器：`size:>1MB` 1.86 ms → 409 µs，`ext:rs` 4.55 ms → 459 ns（并且推翻了"需要元数据倒排"这个判断）
- [`docs/PHASE4.md`](docs/PHASE4.md) — 宽查询：`a` 11.8 ms → 3.8 ms，`path:node_modules` 1.71 ms → 405 µs（并且推翻了"需要上界剪枝"这个判断）
- [`docs/PHASE5.md`](docs/PHASE5.md) — 全文：Tantivy + CJK bigram，3,000 文件 445 ms / 9.1 MB，查询 ~300 µs；三个静默 bug
- [`docs/PHASE6.md`](docs/PHASE6.md) — 常驻服务：`chrome` 17 ms → **22 µs**（加载 16.8 ms vs 搜索 0.06 ms），`a` 3.87 ms
- [`docs/MEMORY.md`](docs/MEMORY.md) — 内存优化：338 万节点上减少约 51 MB 分配；搜索延迟、快照兼容与复现方法
- [`docs/MMAP-DEFAULT.md`](docs/MMAP-DEFAULT.md) — 守护进程默认 mmap：私有 backing、安全回退和最新实测
- [`docs/UI-EXPERIENCE.md`](docs/UI-EXPERIENCE.md) — 新界面、交互改进及三平台适配的进度与验收
- [`docs/UI-PRODUCT-VALIDATION.md`](docs/UI-PRODUCT-VALIDATION.md) — 可视筛选、键盘流程、任务恢复、UI 性能/内存验收与 2026-12-18 macOS 真实交互/输入法记录
- [`docs/RELEASE-PACKAGING.md`](docs/RELEASE-PACKAGING.md) — 预发布包：macOS 安装、首次索引、升级保留配置与索引、卸载的验证脚本与记录；Windows/Linux 待办清单
- [`docs/DESKTOP-CI.md`](docs/DESKTOP-CI.md) — GitHub Actions 的三平台安装包、便携包、daemon 生命周期与 Linux X11 原生绘制检查
- [`docs/COMMERCIALIZATION.md`](docs/COMMERCIALIZATION.md) — 个人订阅规划，含免费与付费功能划分、文档检索方案、离线授权和试销验收标准（尚未上线）
- [`docs/MMAP.md`](docs/MMAP.md) — 可选 mmap 原型：堆、RSS、物理占用和缺页延迟的验证结果
- [`docs/PHASE7.md`](docs/PHASE7.md) — GPUI 窗口：五个坑（Metal 工具链、socket 端点算错、白底白字、flex 溢出、DPI 语义）
- [`docs/PHASE8.md`](docs/PHASE8.md) — 全局热键：`NSApp.hide:` 为什么不可用、gpui-kit 的编译阻断、隐藏后唤醒链路的验证
- [`docs/PHASE9.md`](docs/PHASE9.md) — 迁移到 gpui-kit：nightly 工具链、虚拟列表的四个布局坑、按键绑定先于事件监听
- [`docs/PHASE10.md`](docs/PHASE10.md) — 单实例：`flock` 为什么比「socket 文件在不在」可靠、交接协议、错误被成功路径擦掉

```
Windows  → NTFS 整卷 MFT + USN Journal，普通权限或指定子目录时使用目录遍历
macOS    → inode 遍历（原生级快搜）
Linux    → inode 遍历（原生级快搜）
```

## 下载安装包

在 [GitHub Actions → Desktop UI](https://github.com/kevienkay/xfind/actions/workflows/ui.yml) 打开对应提交的运行记录，下载 **Artifacts** 中的安装包并解压。每份安装包都附有 `SHA256SUMS`。请优先选择测试全部通过的运行。

| 平台 | Artifact | 安装与启动 |
|---|---|---|
| macOS Apple Silicon | `installer-macos-arm64` | 打开 `WingFind-<版本>-macos-arm64.dmg`，将 WingFind 拖入「应用程序」后打开 |
| Windows x64 | `installer-windows-x64` | 运行 `WingFind-<版本>-windows-x64-setup.exe`，从开始菜单打开 WingFind |
| Ubuntu 24.04 amd64 | `installer-linux-amd64` | 在解压目录运行 `sudo apt install ./wingfind_<版本>_amd64.deb`，从应用菜单或用 `fastfind-ui` 启动 |

macOS 应用采用 ad-hoc 签名，尚未公证。Windows 和 Linux 包为未签名测试版。安装、校验、卸载和便携版说明见[桌面 CI 文档](docs/DESKTOP-CI.md)。

## 在 macOS 上从源码安装

从 `FastFind.app` 升级时，请先退出旧版。飞寻沿用 `fastfind`、`fastfind-ui` 命令和 `~/.fastfind` 目录，已有索引和设置可以继续使用。如果原来开启了登录启动，安装后请用下面的 `login on` 命令更新应用路径。

```bash
./scripts/bundle.sh                 # → target/WingFind.app 和 target/WingFind-0.1.0.zip
cp -R target/WingFind.app /Applications/
open /Applications/WingFind.app     # 菜单栏出现黄色飞鸟图标，默认 cmd+shift+space 唤出

# 开机自启。一定要用 /Applications 里那一份，登录项记的就是这条路径
/Applications/WingFind.app/Contents/MacOS/fastfind login on
```

bundle 里有两个二进制：`fastfind-ui`（窗口、热键、菜单栏，`Info.plist` 里 `LSUIElement` 让它在 Dock 里不出现）和 `fastfind`（CLI）。**CLI 放在里面不是顺手**：`login on` 找的是**和它同级**的 `fastfind-ui`，所以登录项自然指向 bundle 内的路径——一个 app、一个位置，没有需要手工同步的第二处。想在外面直接用命令行：

```bash
ln -s /Applications/WingFind.app/Contents/MacOS/fastfind /usr/local/bin/fastfind
```

签名是 ad-hoc（`codesign --sign -`），够本机运行，Gatekeeper 会如实说"未识别开发者"。

预发布包的四步验证（新安装、首次索引、升级保留配置与索引、卸载）在临时 HOME/Applications 里自动跑，不碰真实安装：

```bash
./scripts/verify-macos-bundle.sh
```

卸载时先删登录项再删 app 和数据：

```bash
/Applications/WingFind.app/Contents/MacOS/fastfind login off
rm -rf /Applications/WingFind.app ~/.fastfind
```

详见 [docs/RELEASE-PACKAGING.md](docs/RELEASE-PACKAGING.md)。

第一次打开且尚无索引时，选择范围后点击「建立索引」。Windows 默认选择「所有已挂载卷」，会扫描 WingFind 可读取且支持的卷，包括符合条件的移动盘和挂载到文件夹的卷。也可选择「我的文件」只扫描主目录。macOS 和 Linux 默认选择「我的文件」，也可扫描整块磁盘。macOS 上可从面板打开系统设置，为受保护目录授予完全磁盘访问权限。

Windows 可通过 `fastfind index --all` 建立同样范围的索引。已建立的索引会在升级后继续使用。首次建库后接入的新卷，可以在设置中添加或用命令行建库。

面板上还有一个默认关闭的勾选：**同时搜索文件内容**。勾上之后，名字索引建完会接着跑第二遍，把文本文件的正文读进内容索引，进度显示的是"已读 / 总数"这个真分数 —— 分母由 `content --progress` 先数一遍得到，不是猜的。不勾的话，内容索引由守护进程在后台按变更慢慢跟上，只有改过的文件能被全文搜到。两遍都可以随时关窗口中断：名字索引已经落盘，`content` 边跑边提交，剩下的交给守护进程。

要索引其他目录，在 **Settings → Add folder…** 选择目录，也可以使用 `fastfind index <path>`。

## 设置

守护进程默认使用私有 mmap 倒排存储，索引重建后会自动恢复映射。`fastfind stats` 的 `daemon` 行显示运行中服务实际映射的字节数；`fastfind serve --heap` 可手动回退。映射准备失败时继续用 heap 搜索，并记录原因。

窗口右上角的 **Settings** 可以添加索引目录、重建索引、建立正文索引、查看正文状态、排除目录和修改全局热键。修改排除目录后会自动重建索引，保存热键后立即生效。重建期间窗口显示当前任务，结束后自动恢复搜索。

**Settings → Appearance** 可选择跟随系统、浅色或深色，立即生效并自动保存。结果列表单击选中，双击或 Enter 打开；连续输入时暂留的旧结果会淡化且不可打开。也可使用 `fastfind config theme system`（或 `light` / `dark`），下次打开窗口时生效。

**Settings → Language** 是一个下拉菜单，可在 10 种界面语言间切换：简体中文、繁體中文、English、日本語、한국어、Deutsch、Français、Español、Português、العربية。首次启动（或选择「跟随系统」）时按系统语言自动选择，没有对应语言时回落到英文。切换立即生效并写入 `~/.fastfind/config`，也可用 `fastfind config language zh`（`system` 表示跟随系统）。界面文案覆盖搜索页、首次启动面板、设置页、筛选栏、托盘菜单和快捷键错误；CLI 输出与守护进程返回的原始警告仍为英文。阿拉伯语已翻译，但 GPUI 目前没有文本方向属性，其布局仍按从左到右排布。

搜索栏下方可组合类型、大小、修改时间与目录筛选。Tab / Shift+Tab 遍历控件，Ctrl+Tab 切换搜索模式；选中结果后可定位所在目录或复制路径。索引任务显示真实进度，支持停止和失败重试。

设置仍放在索引旁的 `~/.fastfind/config`，命令行也可以修改，注释和手写的行会保留：

```bash
fastfind config                                  # 现在到底生效的是什么
fastfind config hotkey cmd+alt+k                 # 唤出键
fastfind config content-interval 60              # 自动内容跟随的间隔（秒，0 = 关）
fastfind config save-interval 600                # 快照重写的间隔（秒）
fastfind config exclude ~/work/build             # 不索引的子树；可以写多次
fastfind config exclude --clear                  # 清空整张列表
fastfind config language zh                      # 界面语言；system = 跟随系统
```

`exclude` 是**前缀**，不是通配符：`~/work/build` 排除那个目录和它下面的一切，别的都不动（`/a/b` 不会匹配 `/a/bc`，比较是按路径分量做的）。它是唯一**可以重复**的键——一个路径里可以有逗号，所以逗号分隔的列表迟早会在错的地方断开——因此 `set` 是追加而不是替换，清空得单独说。

三个地方都要认这张表，否则「排除了」只维持到下一次写文件：**扫描**（`index`）决定索引里有什么，**停机追赶**（`catch_up`）决定重启后还剩什么，**活索引 reconciler** 决定一秒后还有什么。第四处不用改：内容索引只跟快照里有的文件走，快照里没有的会被 `retain` 收走。

配置里的路径按 `$HOME` 展开，并且**规范化**（`fs::canonicalize`）——因为 `index` 会规范化自己的根，在 macOS 上 `/var/...` 的索引里存的是 `/private/var/...`，不规范化的话手写短路径永远匹配不上任何一条，而且看不出来：匹配不到任何东西的前缀和正常工作的前缀长得一模一样。

命令行参数仍然优先于文件：`serve --content-interval 5` 覆盖 `content-interval`，因为测试要的是那个开关，而文件是给人的。

## 快速开始

```bash
cargo build --release

./target/release/fastfind index   ~/Documents --db ~/.fastfind
./target/release/fastfind catchup ~/Documents --db ~/.fastfind   # 停机期间的变化
./target/release/fastfind search  chrome

# 常驻：加载一次，之后每次查询 ~22 µs（search 自动走 daemon，连不上就回落）
./target/release/fastfind serve   ~/Documents --db ~/.fastfind
./target/release/fastfind search  chrome --db ~/.fastfind
./target/release/fastfind bench          # 全套延迟；最后一段是 catch-up 走盘，整盘上要几分钟
./target/release/fastfind bench --skip-catchup        # 只测查询，做 A/B 用这个
./target/release/fastfind bench --only a -n 400       # 单条查询，给 profiler 用
./target/release/fastfind verify
./target/release/fastfind stats        # 规模、内存构成、roots

# 自检：六行都是实测（真加载一次快照、真连一次 daemon、真抢一次锁、真问一次 launchd）
./target/release/fastfind doctor
./target/release/fastfind login on     # 登录启动；launchd 拒绝时会自己把窗口拉起来

# 全文：先把文本抽出来建索引，再跨两个引擎搜
./target/release/fastfind content ~/Documents --db ~/.fastfind
./target/release/fastfind search  长江 --db ~/.fastfind --mode fulltext
./target/release/fastfind search  bridge --db ~/.fastfind --mode combined --filter ext:md

# 活索引：边监听边查询，文件一变就能搜到
./target/release/fastfind watch ~/Documents

# 窗口（GPUI）：自动连上 daemon，连不上就自己起一个
# 窗口的 Names / Contents 按钮切换文件名和正文搜索，Ctrl+Tab 也能切换
# 正文索引可在 Settings 中建立，结果显示命中片段
# 注意：UI 需要 nightly（rust-toolchain.toml 已钉好），引擎本身仍是 stable
cargo build -p fastfind-ui --release
./target/release/fastfind-ui --db ~/.fastfind --query 报告

# 全局热键：⌘⇧Space 唤出/隐藏（macOS；Windows/Linux 用 Ctrl+Shift+Space，
# Wayland 经桌面门户 GlobalShortcuts 注册，首次启动会弹确认框）
./target/release/fastfind-ui --db ~/.fastfind --hotkey cmd+shift+space
> chrome
> :quit
```

Windows（管理员 PowerShell）：

```powershell
.\target\release\fastfind.exe index C:\
.\target\release\fastfind.exe search chrome
```

## PDF 和 Word 正文

「搜索内容」会同时检索普通文本、代码及已索引的 PDF、Word 正文，使用同一套目录、类型、大小和时间筛选。选中结果后，底部显示内容片段与 PDF 页码或 Word 段落。结果保持单行，双击打开原件。

在 Settings 的「PDF 和 Word 正文」中选择文档目录。三平台均支持带文本层的 PDF 和 DOCX。macOS 默认使用 PDFKit，Windows 和 Linux 使用 Rust PDF 解析器。升级后首次刷新会重试曾因平台不支持而跳过的 PDF。应用运行时每 30 秒检查所选目录，仅重新提取有变化的文件，也可手动刷新。文档正文仍存储在独立的本地索引中。「清除索引并暂停」会移除正文缓存，保留所选目录和已保存查询。「刷新」重新启用。

在「搜索内容」中点「保存搜索」可保留关键词与筛选。在设置中点查询名可以重新搜索。点旁边的「查看变化」，可查看保存后新增或更新的匹配文档。变化跟踪仅覆盖已选目录中的 PDF 和 DOCX，格式支持范围同上。

每页最多 20 个文件。选中文件可预览命中位置，点「打开」可查看原件。「确认当前页并继续」会将**整页**标为已查看并加载下一页。最后一页点「确认当前页」。收起、切换查询和关闭设置都保留未确认的变化。要检查磁盘更新，先点「刷新」更新索引，再点「重新加载」读取最新变化。若其他窗口或 CLI 更换了确认凭据，重新加载后再确认。

[桌面回归、千份及万份文档性能和检索质量评测](docs/DOCUMENT-SEARCH-VALIDATION.md)

**逐页确认变化。** `documents changes ID` 默认返回 20 条，`--limit` 上限为 1,000。看完后把这页的 `review_token` 传给 `documents review ID TOKEN`。如果 `more=true`，确认后再运行 `changes` 取下一页。新文件和同名文件的新版本仍会出现在待查看列表中。

每条规则只保留最近一页的确认凭据。换页、清除缓存或删除规则后，旧凭据会失效。空结果无需确认。单页且无歧义的结果仍接受旧的数字 `generation`，分页时请使用 `review_token`。

```sh
fastfind documents add ~/Documents/contracts
fastfind documents refresh
fastfind search '验收' --mode fulltext --filter ext:docx --snippets --json
fastfind documents save '验收' --format docx
fastfind documents rules
fastfind documents changes 1     # 用 rules 返回的实际 ID
fastfind documents review 1 p3   # 用刚看完的那页返回的 review_token 替换 p3
```

验证普通文本、PDF、DOCX 的混合结果、分页、筛选和预览。

```sh
cargo build --locked --release -p fastfind
python3 scripts/verify-documents.py --quality
```

## 文件名搜索与文件操作

- 「常用搜索」可浏览文件、收藏或恢复查询。收藏会在本地保存关键词、筛选、目录和排序。打开结果后，最近使用的 12 个文件名查询留在本次会话，可随时清空。
- 点击表头按名称、路径、扩展名、大小或修改时间排序。第二次点击反向，第三次恢复相关性。较窄窗口会隐藏扩展名和时间列。常驻服务合并各卷的匹配结果后再分页。
- 按住 Ctrl（macOS 使用 ⌘）点击可多选，按住 Shift 点击可连续选择。表头复选框只选中已加载的行。Ctrl+Shift+C（macOS 使用 ⌘⇧C）复制选中路径，每行一条。
- 选择普通文件后用「复制到…」或「移动到…」。按 F2 或右键选择「重命名或移动…」可为单个文件指定新路径。移动仅限同一文件系统。遇到同名目标或操作失败时停止并报告已完成数量，已完成的操作保留。复制只复制文件内容。
- 点击「预览」或按 Alt+P 可查看 UTF-8 文本开头、已索引 PDF 的首个文本页或 DOCX 的首个文本段落。默认关闭。文本预览最多读取 8 KiB，显示前 1,200 个字符。
- 在设置中可一次选择多个不重叠的索引目录。第一次使用新版 Windows 整卷索引时，建议重建一次索引以补入已有硬链接。

常驻服务启动时，如果已索引目录暂时不可用，仍可从缓存按文件名搜索，结果标记为离线。服务检测到目录在原路径恢复后会重新扫描并恢复监听。此功能按路径识别目录，盘符被其他设备复用、挂载点在卸载后仍然存在时，无法可靠识别介质变化。

## 查询语法

```
chrome                  文件名子串
name:=chrome.exe        精确名字
chrome*  *.png  rep?rt  通配符
ext:png,mp4             扩展名集合（精确；ext:p* 可用通配符）
ext:pdf;docx            多扩展名，也支持分号分隔
file:  folder:报告      文件，或名称含「报告」的目录
case:Plan  ww:plan      区分大小写的子串、完整单词
regex:^plan-\d{4}\.pdf$ 文件名正则，默认忽略大小写
path:project            路径子串
C:\work  C:/work  /src  直接输入路径，含空格时加双引号
size:1kb..2mb           大小范围，包含两端
dm:today  dc:yesterday  本地日期，分别按修改和创建时间
dm:2026-01-01..2026-01-31   整月的修改记录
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
--sort size:desc                    文件名模式可用 name、path、ext、size、modified，默认升序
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
| `apps/cli` | `fastfind index\|content\|search\|serve\|catchup\|stats\|bench\|verify\|watch\|volumes\|login\|doctor\|config` |
| `apps/ui` | GPUI 窗口：搜索框、虚拟列表、键盘导航、Ctrl+Tab 切换名字/内容、右键菜单、菜单栏、全局热键、登录启动、启动错误常驻条（`gpui-kit` 组件，见 PHASE9/10） |

## 验证

```bash
cargo +stable test --workspace --exclude fastfind-ui --all-targets --locked
cargo test -p fastfind-ui --bin fastfind-ui --locked
# macOS 上仅检查 Windows 目标的 Rust 类型，跳过内置 SQLite 的 C 编译
LIBSQLITE3_SYS_USE_PKG_CONFIG=1 cargo +stable check --workspace --target x86_64-pc-windows-msvc --exclude fastfind-ui --locked
```

macOS 构建 UI 需要 Metal 工具链和仓库指定的 nightly，Windows 目标的 UI 交叉检查需要 `llvm-rc`，见 [PHASE9](docs/PHASE9.md)。测试数量和三平台 CI 结果见[项目路线图](docs/ROADMAP.md)，实机适配记录见 [UI-EXPERIENCE](docs/UI-EXPERIENCE.md)。

## 已知限制

- Windows 的 `size:` / `modified:` 现在是可用的：`USN_RECORD` 确实不含这两样，但索引是从 `$MFT` 的 FILE 记录里读的，不是从 USN 读的。见 `docs/CROSS-PLATFORM.md` §4.1。
- **单字符查询仍是最坏情况**：`a` 3.8 ms @51.9 万节点（35.4 万候选，74% 的名字都命中）。时间一半在种子（扫 13.3 万个名字、物化 35.4 万个 id），一半在打分。见 `docs/PHASE4.md` §8。
- 排序用到的深度是**存下来的**（1 字节/节点，519 KB @51.9 万），不是走父链算的 —— 因为 `--limit` 必须不影响答案，而父链行走是每候选约 10 次依赖加载。
- 使用目录时间戳剪枝追赶时只保证**名字**准确，探测命中的目录里，文件的 `size`/`mtime` 可能是旧值（改内容不动父目录 mtime）。`fastfind index` 刷新全部元数据。
- macOS 优先使用 FSEvents 日志，日志不可用时回退到目录遍历。Linux 在重启时探测目录。
- 目录移动会触发一次全量重建（**2.09 s @3.07M 节点**）。这一次是语义上必须付的：一个目录换了父节点，它下面所有子树的连续区间都失效，没法局部修。变的是**谁来付** —— 写者付一次，然后立刻把基线发布出去并清空日志，所以不再每个启动的进程各付一遍。
- 落盘不是「每 10 秒写全量」：普通变更加进 `delta.bin`（一条几百字节），只有攒到 **60,000 条或 4 MB**、或者发生了一次重建，才写一次 `snapshot.bin`。所以 1,000 个新文件只写 64 KB，快照的 mtime 一动没动。撞上上限的那一次不等 `--save-interval`：上限之后最多一分钟就写（`CAP_SAVE_GAP`），否则一次 `cargo build` 就能把 6 万条的上限顶到 8 万条。
- PDF 和 DOCX 需要单独选择文档目录。三平台均可提取 PDF 文本层和 DOCX 正文。暂不支持扫描件 OCR、旧版 DOC、XLSX 和 PPTX 正文检索。
- **硬链接**。macOS 和 Linux 按目录条目索引。Windows 的整卷索引保留 NTFS 基础记录中的多个非 DOS 文件名，尚未追踪 `$ATTRIBUTE_LIST` 指向的扩展记录。见 [硬链接设计](docs/HARDLINKS.md)。
- **Windows 索引范围**。只有明确选中的 NTFS 盘根且能打开原始卷和 USN 日志时才使用 MFT。选择子目录、设置同盘排除项或权限不足时改为遍历，速度受目录数量和访问权限影响。日志发生断档时重新建库。当前没有代普通用户读取原始卷的提权服务。
- **分页**。单个卷的搜索窗口仍限制在前 10,000 项，命中较多时建议缩小查询范围。
- 原生删除不会立刻删内容文档：查询时被身份解析挡掉（不显示），磁盘上的文档要等下一次重建。
- 内容检索是**先过滤再截断**：早先「先取页再复核」在删掉一半文件后，默认查询只能看到应得的 45%。
