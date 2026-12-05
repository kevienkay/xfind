# Phase 9：把 gpui-kit 用起来

Phase 8 记录过：`gpui-kit` 在 stable 上编不过，所以当时没迁移。这一阶段把那件事做完了 —— 换掉 vendored 的 653 行输入框，把结果列表换成虚拟列表。

## 1. 阻断的真正原因不是 bug，是工具链

Phase 8 看到的第一条错误是 `gpui-pre-macros` 里一行 `line.trim_prefix(' ')`（`trim_prefix_suffix` 是 nightly API）。当时的判断是「等上游修」。这一阶段先把那一行 patch 掉继续往下走，结果又冒出四个同样的错误：

```
error[E0658]: use of unstable library feature `DropGuard`
```

`DropGuard` 在 `gpui-pre` 自己的运行时里，不是宏。也就是说这不是「一行手滑」，而是**这个 crate 就是按 nightly 写的**。于是换成 nightly 试：

```
$ cargo +nightly check        # 未打任何补丁
Finished `dev` profile in 1m 12s
```

**一行都不用改。** 之前的 patch 是白做的 —— 病根是工具链，不是代码。

所以仓库根目录加了 `rust-toolchain.toml`，钉到 `nightly-2026-12-04`（就是验证通过的那一个）。不写 `nightly` 而写日期，是因为浮动 nightly 会让一个绿着的构建在某天早上自己变红。

代价与边界：

- **引擎仍然是 stable 的**。CI 里用 `RUSTUP_TOOLCHAIN: stable` 显式覆盖工具链文件 —— 这不是为了省事，而是为了让 CI 继续证明「引擎在 stable 上能编」。哪天这条覆盖必须删掉，就说明引擎悄悄变成 nightly-only 了。
- 只有 `apps/ui` 需要 nightly，而它本来就不在 CI 的构建范围内（Phase 7 起就是）。

## 2. 换来了什么

| | 之前 | 现在 |
|---|---|---|
| 文本输入 | `input.rs`，653 行从 GPUI 示例 vendored 进来 | `Input` / `InputState`，IME、撤销、选区、剪贴板都是库的 |
| 结果列表 | 全量渲染，`limit: 200` 是因为再高就掉帧 | `uniform_list`，只渲染视口内的行，`limit: 1000` |
| 主题 | 手写 `rgb(0x...)` | `Theme::change(ThemeMode::Dark)`，组件跟主题走 |
| 搜索图标 | 用 `⌕` 字符，字体缺字时变成方框 | `Icon::new(IconName::Search)` |

`input.rs` 已删除。`unicode-segmentation` 依赖随之移除。

## 3. 五个坑，四个是「看起来在工作」

### 3.1 不注册 assets、不切主题，组件什么都不画

第一版窗口全黑，`Label` 也不显示。原因有两层，缺一不可：

```rust
gpui_kit::platform::application().with_assets(Assets).run(|cx| {
    gpui_kit::init(cx);
    Theme::change(ThemeMode::Dark, None, cx);
```

- 不注册 `Assets`：图标和 SVG 没有来源。
- 不切主题：默认主题是 **Light**，组件的文字是深色 —— 画在我们深色窗口上就是「白底白字」的同类问题，看起来像没渲染。

### 3.2 `uniform_list` 套一层 `flex_1` 容器，高度测成 0

现象：列表区域一片空白，但状态栏还在（说明布局给了空间）。

原因：`UniformList` 用 `measure_item` 量第一行的高度，再乘以行数算出内容高度；而它的可用高度来自父容器。父容器是 `div().flex_1()` 时，`flex-basis: 0` 参与内层测量，量到的可用高度是 0，于是视口高度 0、可见区间为空、一行都不画。

修法：**列表必须是窗口 flex 列的直接子元素**，不能再包一层。空列表的提示文字因此改成「替代列表」而不是「列表上方的一行」：

```rust
let body = if count == 0 { hint.into_any_element() } else { list.into_any_element() };
```

### 3.3 行没有宽度，`flex_1` 退化成内容宽度

现象：路径列把右侧的大小列顶出窗口，大小列根本看不见。

原因：`uniform_list` 以**内容尺寸**布局每一行。行本身没有宽度约束，`flex_1` 就没有「剩余空间」可分，路径列按自己内容的自然宽度撑开，整行溢出。

修法：行加 `.w_full()`。

### 3.4 flex 子项的 `min-width: auto` 撑破固定列宽

现象：文件名列写了 `w(px(200))`，但长文件名会把列撑宽，把路径列往右推。

原因和 Phase 7 的 `min-height: auto` 是同一个东西：flex 子项默认最小宽度是**内容的 min-content 宽度**，`width` 只是建议值。

修法：`.min_w_0()` + `.text_ellipsis()`。两个都要 —— `min_w_0` 让列宽守住 200，`text_ellipsis` 让被截断的文字以 `…` 结尾而不是硬切。

### 3.5 按键绑定比事件监听更早生效

这是最不直观的一条。GPUI 的 `dispatch_key_event` 顺序是：

1. 先解析 key bindings，命中的 action **直接派发**；
2. action 处理完若 `propagate_event` 已置 false，**键事件根本不会继续往下走**。

而 `gpui-component` 的输入框在自己的 `Input` 上下文里绑了 `up`/`down`/`escape`/`tab`。所以写在根节点上的 `capture_key_down` 永远收不到这几个键 —— 捕获阶段也收不到，因为它比绑定解析还晚。

修法：在 `init` **之后**把同样的键重新绑到自己的 action 上。`keymap` 的匹配顺序是「上下文更深者优先，同深度时后注册者优先」，所以后绑的一定赢：

```rust
gpui_kit::init(cx);          // 组件先注册
cx.bind_keys([...]);         // 我们再覆盖 —— 顺序是语义的一部分
```

代价是耦合了组件的上下文名（`"Input"`）。这一点写在注释里，因为它是隐式的：改个字符串，方向键就会静默失效。

## 4. 验证到哪一步

自动化能测的都测了：

| 项 | 方法 | 结果 |
|---|---|---|
| 启动即搜索 | `--query src` | 11 行，状态栏 `11 of 40,039 · 0.2 ms` |
| action → 处理器 | `window.dispatch_action(Box::new(MoveDown))` ×3 | `selected=3 of 11`，截图确认第 4 行高亮 |
| 虚拟列表深滚动 | 1000 行结果，跳到第 997 行 | 截图为列表末尾，末行高亮，状态栏 `1,000 of 40,057` |
| 列对齐 | 截图 | 文件名 200 pt 固定 + `…`，路径 `…` 截断，大小右对齐 |
| 引擎测试 | `cargo test --workspace --exclude fastfind-ui` | 124 项全过（nightly 上跑） |

**没验证的：真按键。** 模拟按键需要辅助功能授权，本机终端没有（`osascript` 报 -10004），和 Phase 8 是同一个限制。方向键这条链路用「派发 action」验证到了处理器，但「按下去是否命中我绑的 action」只能靠读代码（§3.5 的排序规则）推断 —— 请手动按一次方向键确认。

## 5. 一个反直觉的测量：limit 不影响耗时

担心 1000 行会让每次按键变慢，量了一下：

```
limit=200   took_ms=16.77   results=200
limit=500   took_ms=15.73   results=500
limit=1000  took_ms=16.76   results=1000
```

**limit 在噪声里**。耗时全部来自「扫完所有匹配项并排序」，取前 N 个几乎不要钱。16.8 ms 是单字符 `s` 在 4 万节点上的代价，与分页大小无关。

所以 1000 这个数不需要为性能妥协。真正的优化方向是 `ROADMAP.md` 里那条「查询超过一帧预算时要能取消」，不是调小 limit。

## 6. 遗留

- **滚动到底没有继续取**。1000 行之后的匹配看不到，需要按 `offset` 增量请求。这是下一步，不是这一版。
- **CI 不构建 UI**，所以 `gpui-pre` 的 nightly 只在本地被验证。要么加一个「只 build UI」的 job（要装 Metal 工具链，macOS runner 才有），要么接受这个空白。
- **Windows/Linux 仍然是降级实现**（最小化 + 自己的 `AtomicBool`），Phase 8 的结论没变。

  而且这一版**没法再交叉编译验证它**了。Phase 8 用 `cargo check --target x86_64-pc-windows-msvc -p fastfind-ui` 抓到过一个「Windows 分支漏 import」的编译错误；现在同一条命令会在 `gpui-pre` 的 `build.rs` 里挂掉：

  ```
  panicked at gpui-pre-0.3.15/build.rs:46: called `Result::unwrap()` on an `Err` value: NotAttempted("llvm-rc")
  ```

  `gpui-pre` 默认开着 `windows-manifest`，往 exe 里嵌资源需要 `llvm-rc`，而 macOS 上没有（`brew install llvm` 可以补上，约 1.5 GB）。所以 Windows 分支目前只有「读代码确认 `minimize_window`/`activate_window` 存在」这一层保证，没有编译验证。这是相对 Phase 8 的一处退步，记在这里而不是装作没发生。
- 组件库是第三方对 zed 快照的封装（`gpui-pre` 由 gpui-kit 作者发布，不是官方 GPUI）。供应链上这是一层额外信任，`rust-toolchain.toml` 的日期固定也是为此 —— 升级需要人来做，不会自己发生。
