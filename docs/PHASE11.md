# Phase 11: 所有的盘，和一张右键菜单

写于「索引电脑所有的盘 + 列表项右键菜单」之后。这一轮第一次把索引范围从 `~/Documents` 推到**整块磁盘**，节点数涨了 20 倍，于是很多以前「反正够快」的假设第一次被真正压到。

## 0. 结论先放前面

| | 之前 | 现在 |
|---|---|---|
| 索引范围 | 一个目录（`~/Documents`，147,407 节点） | **每块可索引的盘一份索引**；根卷 3,067,337 节点 |
| 全盘索引耗时 | 5.5 s | **88.7 s 扫描 + 1.3 s 建索引** |
| 常驻内存 / 快照 | 72.5 MB / 52.8 MB | **517.5 MB / 341.5 MB**（峰值 RSS 1.06 GB） |
| 查询 `report` | 0.14 ms | **2.7 ms**（3,069,927 节点） |
| 跨卷查询 `MuMuLauncher` | —— | **42 µs**（4 卷 / 3,223,833 节点，一次查询） |
| 守护进程恢复 | ~0.2 s | **~20 s**（3.1M 节点的目录 mtime 探测） |
| 列表项右键 | 没有 | Open / Reveal in Finder / Open in Terminal / Copy Path / Copy Name |
| 测试 | 134 | **139** |

最后一行里最贵的不是功能，是**恢复 20 秒** —— 它把 UI 原来「等 5 秒连不上就报错」的假设直接打穿了，见 §4。

## 1. 为什么是「每卷一份索引」，不是「一份大索引」

想当然的做法是把所有盘塞进一个 `Snapshot`，`roots: Vec<NodeId>` 本来就是森林，装得下。装不下的地方在键：

**`frn_map` 用裸 FRN 去重。** inode / MFT 记录号只在**卷内**唯一 —— `/` 的根 inode 是 2，任何一块 DMG 的根 inode 也是 2。两份盘合进一张表，`/Users/alice/report.pdf` 和 `/Volumes/X/report.pdf` 会争同一个槽位，后写的那条赢，而且是**静默**的：查询返回一条结果，路径属于另一块盘。

要让一份大索引正确，得把键换成 `(dev, ino)` 复合键，穿过引擎最热的那条路径（每次 upsert、每次 catch-up、每次重排）。代价是全线变慢，收益是「少一个 Vec」。

**另一条路也走不通：查询时按 `score` 合并 N 份快照。** `SearchResult::score` 是 RRF 分（`1/(RRF_K + rank)`），源码注释写着「Comparable only within this response」。两个卷的第 1 名都是 `1/(60+1)`，合并后的顺序是假的。

**所以按卷分开，只在合并时用「原生分」排序。** 原生分是 `kind + 名字长度 + 深度 + 隐藏惩罚 + mtime 新近度`，每一项都是**文件自己的属性**，不含任何语料统计 —— 同一个文件名放在哪块盘上分数都一样。这正是「按它排序」等于「一份大索引会给出的顺序」的原因，也是 `SearchResult` 上要新增 `native_score` 字段的原因（内容命中没有这个分，排在所有名字命中之后，是刻意的降级）。

## 2. 走盘必须停在三处，漏一处就是静默串号

`walk::scan` 原来的假设是「一个 root 就是一块盘」。这个假设在 `find /` 下立刻碎掉：

| 停在哪 | 不停会怎样 |
|---|---|
| `st_dev` 变了 | `/Volumes/MuMu模拟器` 是另一块盘，inode 从 2 重新数 —— 直接和 `/` 自己的文件撞键 |
| macOS firmlink 目标 | `/System/Volumes/Data` 和 `/` **同一个 `st_dev`**（APFS 卷组只呈现一个设备），而它是同一批用户的**另一个视图**：`/Users/alice/x` 会以 `/System/Volumes/Data/Users/alice/x` 再进一次，同一个 inode，FRN 表把它们合成一条 |
| 符号链接 | 会绕圈 |

第二条是这一轮最容易漏的：设备号检查**拦不住它**。实测这台机器上 `/`、`/Users`、`/System/Volumes/Data` 全是 `dev=16777231`，而 `/Volumes/MuMu模拟器` 是 `16777239` —— 也就是说 `st_dev` 规则是对的，但只对了后半段。

于是规则拆成两条，各自有名字：

```rust
if device_of(&md) != root_dev || is_alternate_view(&path) { skip_descend }
```

`is_alternate_view` 在 macOS 上是 `/System/Volumes`，其余平台恒 `false`。**目录项本身仍然进索引** —— `/Volumes/MuMu模拟器` 和 `/System/Volumes` 都是这块盘命名空间里真实存在的目录，只是不往里走。`ScanReport` 因此多了一个 `mounts` 计数，让「跳过了几处」是可见的，而不是一个沉默的决定。

验证不是靠推理：`another_view_of_the_volume_is_not_walked` 扫 `/System/Volumes`，断言 `mounts > 0` 且目录数 < 50。**走进 `Data` 会是几百万**，所以「数字很小」就是「没走进去」的证据。

## 3. 守护进程：一个 socket，回答所有盘

`serve` 不带路径时服务数据库里**每一个**已索引的卷，socket 挂在**数据库**上（`/tmp/fastfind-<hash(db)>.sock`），不是某个卷目录。理由是一句话：**客户端如果需要知道答案在哪块盘上，它就已经把答案找到了。**

配套的两个改动：

- **卷目录要记住自己是哪个 root 的。** 目录名是 slug，slug 有损（`/Users/alice` 和 `/Users_alice` 都变成 `Users_alice`），靠它反推 root，然后用错的 root 去 reconcile，会把「不在这个树里的文件」全删掉。所以 `build_index` 写一个 `root.txt`，`indexed_volumes()` 只认有 `root.txt` 的目录。
- **合并要按 `offset + limit` 取。** 每卷只取 `limit` 行，某卷的第 10 名可能高于另一卷的第 1 名，直接截断会丢掉本该上屏的行。

## 4. 20 秒的恢复，打穿了 UI 的 5 秒

`connect_or_spawn` 原来在窗口构造函数里同步跑：连不上就 `spawn` 一个 daemon，然后 `for _ in 0..100 { sleep(50ms); try connect }`。500k 节点时够用。

3.1M 节点时，daemon 的第一件事是**逐目录 stat 一遍找变化**，实测 ~20 s。于是：

- 窗口在构造函数里卡住，热键按下去 20 秒**什么都没发生**，然后窗口才出现；
- 就算不卡，5 s 也必然超时，窗口打开时带着一条「the daemon did not start in time」。

改法是把慢的那条路挪出构造：

```
new()   → Conn::open(db) 成功？用现成的
        → 否则起一个线程去 spawn + 轮询，把 Conn 送进 async_channel
render  → pending.is_some() ⇒ "Starting the index — this takes a few seconds on a full disk."
run()   → 一个 foreground task 等 channel，拿到就 attach()，并用输入框里已有的查询搜一次
```

三个细节值得记：

- **`attach` 必须补搜一次。** `-q report` 在连接存在之前就 `set_value` 了，而 `set_value` 会抑制 change 事件 —— 不补这一下，带查询启动会得到一个填好了字、但没有结果的窗口。
- **`pending` 用 `clone()` 不用 `take()`。** 第一版在 task 开头就 `take()` 走了，于是 render 永远看到 `None`，索引还在加载时窗口写着 **"No matches."** —— 对一个还没跑过的查询下结论。`pending` 必须一直留到 `attach` 才清。
- **超时从 5 s 提到 90 s。** 现在它约束的是那个线程等多久，不再是窗口等多久，所以可以给得宽。

实测：窗口在 **3 秒内**出现（截图确认显示「Starting the index…」），~30 秒后自动填满结果，状态栏 `1,000 of 3,069,927 · 2.7 ms · filename`。

## 5. 右键菜单

`gpui-component` 的 `ContextMenuExt::context_menu` 把元素包成 `relative` 再挂一个 `absolute` 子元素，**不参与布局** —— Phase 9 的失败模式正是「包一层导致列塌陷」，所以这一条专门截图核对过：37 of 165,054，三列仍然对齐。

菜单项要携带「是哪一行」，所以 5 个 action 都是**带数据**的：

```rust
#[derive(Clone, PartialEq, Debug, serde::Deserialize, schemars::JsonSchema, gpui_kit::Action)]
#[action(namespace = fastfind)]
struct RevealInFinder { path: SharedString }
```

`gpui_kit::actions!` 只能生成 unit action，`actions_with_data!` 不存在；`#[derive(Action)]` 要求 `Deserialize + JsonSchema`（GPUI 为 inspector 记录 action），所以 `apps/ui` 多了 `serde` 和 `schemars` 两个依赖。

三个平台命令各自一行，都在 `reveal_path` / `open_in_terminal` 里：

| | 跳转 | 终端 |
|---|---|---|
| macOS | `open -R <path>` | `open -a Terminal <dir>` |
| Windows | `explorer /select,<path>` | `cmd /c start cmd /k cd /d <dir>` |
| Linux | `xdg-open <dir>` | `x-terminal-emulator` |

**验证走 headless，不走截图。** 本机没有辅助功能权限（`osascript` 报 `-10004`），程序化右键点不了；`right_click(id)` 又要求元素可观测（`.test_support()`），为了测试去改生产代码不值得。最后用坐标模拟真实指针路径：`simulate_mouse_move/down/up` 在行上按右键，断言菜单出现、且点「Reveal in Finder」时拿到的是**那一行**的路径 —— 这是菜单唯一会静默坏掉的地方（开的是别人的文件，看起来一切正常）。

## 6. 这一轮踩到的其它坑

- **`/tmp` 会被系统清掉。** 350 MB 的索引放在 `/tmp/ff-all`，两小时后整个目录连同时间戳一起消失（重建时看到目录时间是「现在」）。索引是缓存，丢了能重建，但**测出来的数字作废**。默认库 `~/.fastfind` 才是对的落点。
- **`--volume` 的语义变了。** 守护进程按数据库寻址之后，`search --volume X` 对 daemon 那条路没有意义了 —— 它现在只决定「没有 daemon 时，一次性加载哪一份」。帮助文本里写清楚了。
- **卷会消失。** 那三块 DMG 卷在两个小时后自动卸载了，`fastfind index --all` 于是只找到 1 个卷。这是机器状态，不是 bug；但意味着**索引里的盘可能比现在挂着的多**，守护进程照样能答（它答的是快照）。
- **`Cargo.lock` 会因为 `libc` 进 `fastfind-platform` 而变化。** 只有一处 `+ libc`，不是版本漂移。

## 7. 还没做的

- **滚动到底继续取。** 状态栏写着 `1,000 of 3,069,927`，后面 3,068,927 行滚不到 —— 这就是 `ROADMAP.md` 里的 A3，现在从「5/9 的查询被截断」变成了「每一次常见查询都被截断」，优先级上升。
- **FRN 按卷分表。** 这一轮靠「每卷一份索引」绕开了它。如果以后要把多卷合进一份快照（比如为了少一次 merge），`frn_map` 必须改成 `(volume_id, frn)`。
- **托盘 / 登录启动。** 不变，仍是 `ROADMAP.md` 的 A4。
