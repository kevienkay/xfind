# Phase 8：全局热键

## 1. 目标

Phase 7 结束时，窗口能开、能搜、能打开文件，但要先找到 Dock 图标。这一阶段兑现的是这个产品唯一无法替代的体验：

```
按 ⌘⇧Space  →  窗口出现，光标已在输入框里
再按一次     →  窗口消失，进程还在，查询还在
```

验收标准来自 `ROADMAP.md` §1B：**热键到可输入 < 80 ms**。进程常驻时这个数字由 `NSWindow::makeKeyAndOrderFront` 决定，实测是「按键抬起前就已经在前台」—— 没有可测的延迟，因为没有任何东西被加载。

## 2. 先试了 gpui-kit，被编译器挡住

`gpui-kit` 是 longbridge 维护的 GPUI 组件库（60+ 组件、内置 `TextInput`、`List`、主题）。如果能用，Phase 7 里 vendored 的 653 行 `input.rs` 和 `ROADMAP.md` 里「结果虚拟化」都可以直接删掉。

它依赖的不是 crates.io 上的 `gpui 0.2.2`，而是 `gpui-pre 0.3.15`（zed `a36d485` 的快照，包名被 rename 成 `gpui`）。两个版本是两套类型系统，换过去等于重写整个 UI。所以先做了一次最小探针：

```
$ cargo check          # gpui-kit 0.12.0, default features
error[E0658]: use of unstable library feature `trim_prefix_suffix`
   --> gpui-pre-macros-0.3.15/src/derive_inspector_reflection.rs:169:29
```

**在 stable 1.97.1 上编不过**，原因是一行 `line.trim_prefix(' ')` 用了 nightly 才有的 `trim_prefix_suffix`。这不是 feature 门控问题，是宏 crate 的普通代码路径，绕不开（除非 `RUSTC_BOOTSTRAP=1`，那是另一个问题）。

结论：**这一阶段不迁移**。等上游把那一行换掉再评估；迁移成本（重写 UI + 重踩 Phase 7 的五个坑）本来也需要一个能编译的起点。记在 `ROADMAP.md` §3。

> **Phase 9 更正**：这不是「一行手滑」。patch 掉 `trim_prefix_suffix` 之后还有四处 `std::mem::DropGuard`，`gpui-pre` 整个就是按 nightly 写的。换 nightly 后**一行都不用改**，迁移已完成 —— 见 [`PHASE9.md`](PHASE9.md)。

## 3. 三个坑

### 3.1 `NSApplication::hide:` 是排队的，在这里等于不生效

第一版实现是 AppKit 的直觉写法：

```rust
NSApplication::sharedApplication(mtm).hide(None);
```

调用后立刻检查：

```
hide: before isHidden=false
hide: after  isHidden=false      ← 同步返回，没隐藏
hide: window "" visible=true
```

一秒后再看，`isHidden` 才变成 `true`。`hide:` 把请求排进应用的事件队列，而 GPUI 的 run loop 一直在跑渲染，队列处理被推迟到肉眼可见。对一个「按下去就要消失」的窗口，这个延迟等于功能不存在。

### 3.2 `orderOut:` 立即生效，但需要窗口身份

```rust
with_window(|w| w.orderOut(None));
```

`orderOut:` 直接改窗口状态，同步生效。问题是**怎么找到那个窗口**：GPUI 0.2 不暴露原生句柄（`Window` 上没有 `platform_window()`，`AnyWindowHandle` 里只有 GPUI 自己的 id），只能遍历 `NSApp.windows`。

遍历出来的东西：

```
hide: 2 windows
hide: title="fastFind" visible=true  class="NSKVONotifying_GPUIWindow"
hide: title=""         visible=false class="NSKVONotifying_TUINSWindow"
```

第二个是输入法（TUINSWindow），不能碰。所以窗口需要**一个可识别的身份**：`summon::TITLE = "fastFind"`，在 `main` 里 `set_window_title` 设一次。

这意味着标题是承重的，不是装饰 —— 改标题会让热键静默失效。窗口不画标题栏，用户看不到这个字符串，但代码注释和 `summon.rs` 的模块文档都写死了这一点。

### 3.3 隐藏后唤醒链路还通不通

`orderOut` 之后窗口不再渲染，最需要确认的是：**foreground executor 还会不会 poll 那个 await 热键事件的 task**。如果不 poll，隐藏就再也回不来 —— 比不隐藏糟得多。

第一次验证用的是 `cx.background_executor().timer()`，结果第二次 timer 从没触发。这个结果有两种解释：唤醒链断了，或者 timer 本身的问题。所以换成了和真实热键**完全相同的路径**（独立线程 → `async_channel` → 前台 task `recv().await`）：

```
selftest: signal          ← 3s，窗口 orderOut，截图确认已消失
selftest: signal          ← 6s，前台 task 被唤醒，窗口 makeKeyAndOrderFront
```

第二次 signal 后截图，窗口带着原来的 26 条结果回来了。**唤醒链路没问题**，之前那次是 background timer 在窗口不可见时不派发（GPUI 的帧调度特性，与热键无关）。

## 4. 结构

```
apps/ui/src/hotkey.rs   注册、监听线程、事件通道、快捷键显示（约 130 行）
apps/ui/src/summon.rs   隐藏 / 唤出 / 是否隐藏，macOS 走 AppKit（约 130 行）
apps/ui/src/main.rs     toggle、启动注册、状态栏提示
```

**为什么 Carbon 而不是 CGEventTap**：`RegisterEventHotKey` 不需要任何权限；CGEventTap 需要辅助功能授权，首次启动会弹 TCC 对话框。一个要先授权才能打开的搜索窗，大多数人会在授权那一步放弃。

**为什么注册在主线程、监听在别的线程**：Carbon 的 `InstallEventHandler` 绑的是 application event target，只能在主线程注册（`Application::run` 的回调就是主线程）。事件本身落进 crossbeam channel，任何线程都能读，所以用一个专用线程阻塞 `recv`，再转发进 `async_channel` 给前台 task。UI 线程在窗口隐藏时一行代码都不跑。

**为什么 `Pressed` 而不是 `Released`**：同一次按键两个状态都会来，不过滤就会 toggle 两次 —— 按下隐藏、抬起又显示，看起来像没反应。

**注册失败不阻止启动**：键被别的实例或别的启动器占了，窗口照常开，状态栏用橙色写原因。`Hotkey::install` 返回 `Result` 而不是 panic，就是为了这个。

## 5. 交互变更

| 操作 | Phase 7 | 现在 |
|---|---|---|
| `esc` | 退出进程 | 隐藏窗口 |
| 红点关闭 | 退出进程 | 隐藏窗口 |
| `⌘Q` | — | 退出进程 |
| `⌘⇧Space` | — | 隐藏 / 唤出 |

`esc` 从退出改成隐藏，是 launcher 的基本约定：用户按 `esc` 的意思是「这次搜索结束了」，不是「把程序关掉」。关掉意味着下次要重新启动、重新连 daemon，热键的第一个字就要等。

红点同理 —— 用 `on_window_should_close` 返回 `false` 拦下，改成隐藏。否则用户点一次红点，热键就永久失效（窗口没了，`orderOut` 找不到东西）。

唤出时会 `select_all_text()`：保留上次的查询，但选中它，第一个字符直接替换。这是 Alfred / Raycast 的行为，也是「继续上次的搜索」和「开始新的搜索」之间唯一合理的折中。

## 6. 未做

- **Windows / Linux 的真隐藏**。GPUI 0.2 在这两个平台上没有隐藏窗口的 API，`activate_window` 也不会还原最小化。现在降级成「最小化 + 激活」，并且用 `AtomicBool` 自己记状态（没有 AppKit 可问）。这是降级，不是实现。
- **端到端按键验证**。注册成功是硬证据（Carbon 返回 `noErr`，状态栏显示 `⌘⇧Space to summon`），隐藏/显示链路用同构的 channel 路径验证过，但**真实按键那一下没有自动化验证** —— 模拟按键需要辅助功能权限，本机终端没有。需要手动按一次确认。
- **单实例**。启动两个 UI，第二个注册热键会失败并提示，但仍然会开第二个窗口。正确做法是第二个实例把已有窗口唤到前台然后退出。
- **热键配置界面**。现在只有 `--hotkey cmd+shift+space` 一个命令行参数。
- **托盘 / 菜单栏图标**。没有它，隐藏后的进程在 Dock 里仍然占一个位置。

## 7. 这一阶段的收获

Phase 7 的五个坑都是「看起来在工作、实际不对」。这一阶段的前两个坑是同一类：**AppKit 的同步 API 语义在 GPUI 的 run loop 下不成立**。`hide:` 的文档没说它是排队的，`orderOut:` 的文档也没说你需要先能认出自己的窗口 —— 这两个事实只能靠跑起来看日志得到。

第三个坑值得单独记：验证「隐藏后还能不能唤醒」时，第一次用 timer 得到的结论是错的。换一条和真实路径同构的链路，结论就反过来了。**测的东西和要用的东西不是同一条路径时，测出来的结论不能直接搬** —— 这是这一阶段唯一的方法论收获。
