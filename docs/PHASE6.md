# Phase 6：常驻索引服务

## 1. 起因：一个 280 倍的差距

```
$ fastfind search chrome --db /tmp/appdb      # 519,518 节点
load = 16.8 ms      search = 0.06 ms
```

加载占 99.6%。方案文档 §12.2 的「搜索 P50 < 1 ms」在引擎层早已达成（60 µs），在产品层差了 17 倍 —— 因为每次调用都要把 40 MB 快照从磁盘读回来，然后丢掉。

这不是算法问题，是进程模型问题。一个活着的进程只付一次加载。

## 2. 协议

一行 JSON，请求一条、响应一条，本地 socket。

```text
> {"query":"report","mode":"combined","limit":20,"offset":0,"filters":["ext:md"],"snippets":false}
< {"ok":true,"error":null,"nodes":519518,"response":{"results":[...],"mode":"combined",...}}
```

三个决定：

**行分隔，不做长度前缀。** 查询是几百字节，长度前缀买不到任何东西，却让 `nc -U /tmp/fastfind-xxxx.sock` 手工测试变得不可能。

**`filters` 是字符串，不是结构体。** `"ext:md"`、`"size:>1mb"` —— 和 CLI 参数一模一样，由同一个 `SearchFilter::parse` 解析。如果协议里另立一套结构化过滤器，两套语法会在第一次改动时就开始漂移，而漂移的表现是「CLI 能搜到、UI 搜不到」。

**keep-alive。** UI 每敲一个字符发一次请求。每次重连会把一次 `connect` 的往返加到一个 60 µs 的搜索上 —— 那是 30% 的开销。

## 3. 位置：为什么不在索引目录

Unix socket 路径上限是 104 字节（`sun_path`）。真实索引在
`~/.fastfind/Users_alice_Library_CloudStorage_OneDrive-Company_Documents/`，直接溢出。

所以端点是 `/tmp/fastfind-<hash>.sock`，hash 是对规范化后的索引路径做 FNV-1a。选 FNV-1a 而不是 `DefaultHasher`：后者被明确允许在 Rust 版本之间变化，端点一旦随工具链漂移，旧 socket 就永远删不掉了。

Windows 用同一个 hash 拼 named pipe 名。

## 4. 生命周期

**先探活，再 unlink。** 顺序反了就是抢走健康 daemon 的 socket，然后它的客户端对着一个尸体说话。`probe()` 成功即认为已有实例，`serve` 返回 `AddrInUse`，CLI 打印「已在运行」并退出 0。

**stale socket 不阻塞重启。** 探活失败 → 说明没人监听 → 删掉残留文件再 bind。这是崩溃恢复的唯一必要动作。

**空闲退出用自连接唤醒 accept。** 到点时置 `stop` 标志，然后 `connect` 自己一次，让阻塞的 `accept` 返回。不用非阻塞轮询：那要么空转，要么给**下一次**查询加最多 50 ms 延迟 —— 正好是这个 daemon 存在的意义所保护的那个数字。

**落盘只在有变更时发生。** 第一版每 10 秒无条件重写 40 MB，等于一个空转的 daemon 持续写盘 4 MB/s。加 `dirty` 标志后：空闲 5 秒快照 mtime 不变，`touch` 一个文件后 mtime 变。这个改动对 SSD 寿命比任何微优化都重要。

**不捕获 SIGTERM。** 进程被杀时不写快照，这是安全的：快照是文件系统的缓存，下次启动的 catch-up 会把差异补回来。丢的是重新扫描的时间，不是数据。

## 5. 分层：ipc 为什么不依赖 platform

`crates/app/src/ipc.rs` 只接受一个已经建好的 `LiveIndex`，不加载索引、不监听文件系统。两者都需要 `fastfind-platform`，而 app 不依赖它。

于是 `serve` 命令（在 CLI 里）负责：

```
resume_index()  →  LiveIndex
spawn(watcher → reconcile → apply → save)   // 复用 watch 的 reconcile_batch
ipc::serve(live, content, &dir, opts)       // 阻塞，直到退出
```

好处是 `ipc` 可以用一个 5 节点的 fixture 测完，不需要真实磁盘；坏处是 `watch` 和 `serve` 各有一份 writer 循环（约 30 行重复）。这是有意的重复：`watch` 要打印事件日志、要支持 `--once`，`serve` 要静默、要长期运行，硬合并会引入一堆 bool 参数，读起来更糟。

## 6. 查询在锁内完成

```rust
self.live.read(|s| self.engine.search_with(s, Some(&guard), &sreq))
```

不能先 `search()` 再 `read(|s| s.path_of(node))`：一次 rebuild 会重排 node id，两次取锁之间落一批变更，同一个 id 就指向另一个文件了。这个坑在 `LiveIndex::search_rows` 的注释里已经记过一次，daemon 沿用同一规则。

`ContentEngine` 用 `Mutex` 包着 —— 它持有 Tantivy 的 `IndexWriter`，`Send` 但不 `Sync`。持锁约 300 µs，单用户桌面不构成瓶颈。

## 7. 测量

IPC 往返（519,518 节点，同机，200 次取分位）：

| 查询 | 经 daemon p50 | p95 | 之前（含加载） |
|---|---|---|---|
| `chrome` | **22 µs** | 29 µs | 17 ms |
| `ext:rs` | **8 µs** | 10 µs | 17 ms |
| `size:>1MB` | **133 µs** | 165 µs | 17 ms |
| `path:node_modules` | **441 µs** | 495 µs | 17.6 ms |
| `a`（最坏情况） | 3.87 ms | 4.79 ms | 20.8 ms |

`a` 仍然 3.87 ms —— 那是引擎本身的宽查询成本（Phase 4 的结论），daemon 不改它，也不该改。

CLI 端到端（含进程启动）3.14 ms。这 3 ms 是动态链接和参数解析，UI 不会付：它开着连接。

单实例、stale socket、空闲退出、增量可见（1 秒内）、daemon 消失后回落 —— 五项都在 CI 里跑，**三个平台都跑**（Windows 那次的传输是命名管道，见 §8）。

## 8. 未做

- ~~**Windows named pipe**~~。已做（`crates/app/src/ipc.rs` 的 `transport`）。管道名没有 `AddrInUse`，用命名互斥量补；`ConnectNamedPipe` 把「已连上」报成 `ERROR_PIPE_CONNECTED`；每次 `accept` 建新实例。CI 的 daemon 步骤现在在 `windows-latest` 上也跑。
- **多卷共用一个 daemon**。现在一个 volume 目录一个 socket。跨卷搜索（`/` 和 `/Volumes/Data`）需要 daemon 聚合多个 `LiveIndex`，属于 UI 阶段的事。
- **请求取消**。UI 快速输入时，前一个查询不会被取消，只是结果被丢弃。3.8 ms 的最坏情况不值得为它加复杂度。
- **权限**。socket 是 0600，同机其他用户连不上。但没有 token 校验 —— 如果将来允许网络 socket，这一点必须重做。
