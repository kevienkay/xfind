# Phase 7：桌面窗口（GPUI）

## 1. 为什么是 GPUI

方案文档写的是 Tauri 2 + Svelte，`docs/ROADMAP.md` 里我倾向 egui。最后选了 GPUI，理由是它的取舍点不同：

| | GPUI | egui | Tauri |
|---|---|---|---|
| 渲染 | Metal / Vulkan，GPU | GPU（wgpu/glow） | 系统 webview |
| 冷启动到可输入 | 常驻后 < 100 ms | 30–60 ms | 250–400 ms |
| 文本输入 | **没有，要自己写** | 内置 | HTML |
| 依赖 | 数百 crate + Metal 工具链 | 纯 Rust | Node + Rust |
| 界面质感 | 高（Zed 同款） | 中 | 高 |

代价是明确的：GPUI 不带文本输入组件，macOS 上还要额外装 Metal 工具链。这两条在下面都记了账。

## 2. 落地过程里的五个坑

按踩到的顺序，每一个都让窗口「看起来在工作」而实际不对。

### 2.1 Metal Toolchain 是可选组件

```
error: cannot execute tool 'metal' due to missing Metal Toolchain
```

GPUI 的 macOS 后端在 `build.rs` 里编译 `shaders.metal`。Xcode 16 起 Metal 工具链被拆成可选组件，`xcrun -f metal` 仍然能找到 shim，但 shim 后面没有实现。

修：`xcodebuild -downloadComponent MetalToolchain`（838.9 MB）。装完后 `xcrun -sdk macosx metal -c t.metal` 能产出 `.air`。

顺带一提，安装时会尝试写 `~/Library/Developer/Xcode/*.plist`，在沙箱里被拒；那只是 Xcode 的索引元数据，不影响编译。

### 2.2 端点算错了：db 根 vs 卷目录

UI 用 `ipc::endpoint(db)`，CLI 用 `ipc::endpoint(volume_dir)`。同一个索引，两个 hash，两个 socket —— UI 永远连不上 CLI 已经起好的 daemon，于是每次都自己 spawn 一个，再等 5 秒超时。

症状极具误导性：窗口能开、状态栏有节点数（来自另一条路径），但列表永远是空的。

修：UI 先 `find_index_dir(db)` 拿到卷目录，再用它做端点。这也是把 `paths` 从 CLI 抽到 `crates/app` 的直接原因 —— 同一套路径规则只能有一份实现。

### 2.3 输入框是白底黑字的示例样式

vendored 的 `TextInput` 里写着 `.bg(rgb(0xeeeeee))` 和内层 `.bg(white())`，文字颜色继承宿主（暗色主题下是浅色）。结果：**白底浅字，搜索框看起来是空的**，而搜索其实已经执行了。

这个 bug 最危险的地方是它看起来像「输入没生效」，会让人去查事件绑定。

修：去掉两层背景，字号从 24 降到 16，placeholder 从黑色 20% 改成白色 28%。

### 2.4 flex 子项把状态栏顶出窗口

`flex_1` 的子项默认 `min-height: auto`，列表有 200 行时它撑开父容器，状态栏被推到窗口外面 —— 而且在窗口外依然渲染，看起来像「底部有两行重叠的文字」。

修：结果区加 `.min_h_0()`，根容器加 `.overflow_hidden()`。这是 flexbox 的经典坑，和框架无关。

### 2.5 `window_bounds` 是物理像素

```rust
Bounds::centered(None, size(px(760.), px(520.)), cx)   // 得到 380 点的窗口
```

gpui 0.2.2 在 macOS 上把 `window_bounds` 当设备像素，2x 屏上除以 2。`window.resize(px(760. * scale))` 也没有按预期工作（试了，窗口反而变小）。最终直接写物理尺寸 `px(1520.) × px(1040.)`，注释说明这是 760×520 点的物理值。

这是个 API 语义问题，不是我的用法问题 —— 但它意味着这段代码在 1x 屏上会得到 1520 点的窗口。写在这里，等 gpui 修。

## 3. 结构

```
apps/ui/src/input.rs   从 gpui examples/input.rs vendored 的文本输入（653 行）
apps/ui/src/main.rs    窗口、列表、键盘、daemon 连接（约 480 行）
```

**为什么 vendored 输入框**：GPUI 没有内置的。官方示例是一个完整的实现 —— IME marked text、UTF-16 偏移（平台约定）、鼠标选区、剪贴板、grapheme 边界。重写意味着把这些细节全部重新发现一遍，而且中文输入法一定会在某个边界上坏掉。所以原样引入，只做三处改动：`pub`、加构造器、去掉 demo。

**为什么轮询输入而不是监听事件**：`TextInput` 没有 change 回调。每帧比较一次字符串是几十字节的 memcmp，而漏掉一次回调的代价是「打了字但没搜」。

**为什么搜索在 UI 线程**：IPC 往返 22 µs，最坏查询（`a`，52 万节点）3.9 ms。3.9 ms 掉一帧；走后台执行器则要引入状态机、代际计数器（丢弃过期回复）和「旧回复覆盖新结果」这个 bug。当查询能超过一帧预算时这个取舍会翻转 —— 见 `ROADMAP.md` 的取消一节。

## 4. 交互

```
⌕ 搜索框                 输入即搜
↑ ↓                      选择
⏎                        用系统默认程序打开
tab                      切换 filename / combined
esc                      退出
```

没有全局热键、没有托盘、没有多窗口。这三样都需要平台特定的 API（`RegisterEventHotKey`、`NSStatusItem`），属于下一步。（热键已在 Phase 8 补上，见 [`PHASE8.md`](PHASE8.md)。）

## 5. 未做

- **全局热键**。需要 `RegisterEventHotKey`（macOS）/ `RegisterHotKey`（Windows）。「按热键立刻出现」是这个产品的核心体验，也是 GPUI 相对 Tauri 的唯一硬优势 —— 没做，优势就还没兑现。（Phase 8 已完成。）
- **结果虚拟化**。`limit 200` 一次全渲染。200 行没问题，`limit 10000` 会卡。GPUI 有 `uniform_list`，需要时再换。
- **多卷**。一个 daemon 一个卷，UI 只连最新的那个。
- **CI**。GPUI 在 ubuntu runner 上需要 Vulkan/X11 开发包，在 macOS runner 上需要 Metal 工具链，两者都没有。CI 里 `--exclude fastfind-ui`，UI 只在本地验证。这是已知的空白，不是「通过」。
- **启动时间**。没有系统测量。daemon 已在跑时窗口约 1 秒内出现，其中大部分是 GPU 初始化和字体扫描。

## 6. 这一阶段真正的收获

前六个阶段都是在证明「引擎够快」。这一阶段证明的是另一件事：**引擎快不等于产品快**。窗口开出来、搜索框能打字、结果能点开，中间隔着一个 838 MB 的工具链、一个算错的 socket 路径、一个白底白字的输入框、一次 flex 溢出和一次 DPI 语义错误 —— 没有一个是性能问题，每一个都会让产品不可用。
