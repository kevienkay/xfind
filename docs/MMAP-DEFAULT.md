# 默认 mmap（2026-12-16）

`fastfind serve` 现在默认使用 mmap 倒排存储，GUI 和常规 CLI 搜索通过该服务使用它。普通构建无需额外 feature 参数。`--heap` 可手动回退；创建 backing、写入或映射失败时，服务保留 heap 数据并打印原因，搜索继续可用。

## 默认实现

默认服务使用安全的 `NameIndex::map_postings_in`，而非实验中的 `unsafe snapshot::load_mapped`：

1. 正常加载、校验快照并重放增量，完成启动追赶。
2. 在该索引的 `native-index` 文件系统上创建匿名私有临时文件，写入两块完整的倒排字节区。
3. 两个只读映射都准备成功后，才替换原有的 heap arena。没有可供调用者写入的路径或文件句柄。
4. 节点列、名字池、排序和查询逻辑继续使用既有实现。重建产生新的倒排表后，writer 会重新准备映射。

实际快照文件不被默认服务映射，所以原子发布、保存或原地改写快照都不会使当前映射失效。新测试在服务启动后直接改写快照，仍能通过 IPC 得到相同结果。这也避免将 Windows 的快照替换依赖于对旧文件映射的处置。

临时文件在 Unix 创建后即无公开目录项，Windows 使用 delete-on-close。最后一个映射/句柄释放后由 OS 清理，进程崩溃也不依赖 Rust 析构。backing 放在索引文件系统上，避免假定系统 `/tmp` 一定是磁盘。

代价是服务存活期间需要额外临时磁盘空间，约等于倒排区大小；本机语料为 **105.27 MiB**。每次启动或完整重建会准备一次 backing，正常查询和普通增量更新不执行此复制。该文件不是持久化索引，丢失后可由快照和增量重新准备。

## 可观测性与回退

```sh
fastfind serve                  # 默认 mmap
fastfind serve --heap           # 手动使用 heap
fastfind stats                  # daemon 行显示正在运行的服务映射字节数
```

IPC `Reply.mapped_bytes` 汇总所有服务卷的实际映射量；旧响应缺少此字段时默认为 0，旧客户端可忽略新字段。启动日志和 `stats` 读取实际存储状态，不只报告配置开关。只读统计、索引构建和一次性离线读取仍可使用 heap API。

## 本机默认路径复测

与前两轮相同的 v8 私有副本：3,381,712 节点、1,708,140 个名字，Apple M4 / 16 GiB / macOS 26.6.2。三轮交替运行，同一个二进制的 `heap` 与 `private` 分支对比；warm 每查询 100 次，refault 每查询 30 次。

本节统计为各轮统计值的中位数；输入副本复制不计入加载时间。**私有 backing 的创建、写入和映射计入 `private` 加载时间**，它就是新的默认存储准备流程。整个 daemon 的文件系统追赶另有耗时，未包含在此加载数字里。

| 项目 | Heap | 默认私有 mmap |
|---|---:|---:|
| 加载和准备 | 369.5 ms | 394.1 ms |
| 热查询后存活堆分配 | 344.55 MiB | 239.28 MiB |
| 热查询后 RSS | 403.16 MiB | 290.16 MiB |
| 热查询后 macOS footprint | 400.2 MiB | 284.9 MiB |
| 访问全部 posting 页后的 RSS | 403.16 MiB | 394.00 MiB |
| 峰值 macOS footprint | 472.3 MiB | 471.9 MiB |

两种加载中位数之差约 **25 ms**，发生在启动/重建准备阶段，不是每次查询。先前约 92 ms 的差值属于[直接映射原快照的版本](MMAP-RELIABILITY.md)，不能替代这次默认实现的测量。

堆节省为 **105.27 MiB**。启动期间仍先加载 heap 数据，因此峰值基本不变；RSS 收益随分配器回收、触页和系统压力变化，不保证任何时刻都少占 105 MiB 物理内存。

热查询 ms，格式为 p50 / p95：

| 查询 | Heap | 默认私有 mmap |
|---|---:|---:|
| `chrome` | 0.065 / 0.081 | 0.064 / 0.082 |
| `a` | 10.531 / 11.633 | 10.417 / 12.497 |
| `ab` | 4.644 / 5.090 | 4.575 / 5.046 |
| `co` | 16.416 / 17.364 | 16.044 / 16.759 |
| `path:project` | 1.534 / 1.609 | 1.511 / 1.565 |

中位数基本持平，单字符的 p95 本轮多约 0.9 ms。378 组摘要全部一致；没有把局部尾延迟变化称作全场景更快。缓存可用时重映射后的查询也保持接近。未验证真实冷磁盘、持续整机压力和 Windows/Linux 实机的延迟。

- [默认路径查询数据](benchmarks/mmap-default-2026-12-16-queries.csv)
- [默认路径内存数据](benchmarks/mmap-default-2026-12-16-memory.csv)

## 验证

- 默认后端 **341 项**、UI **33 项**测试通过；Windows 全目标类型检查及 core 无默认 feature 的测试通过。
- 新增集成验证默认映射、`--heap` 回退、运行中快照改写安全、重建后恢复映射及 `stats` 实时数值。
- 私有 backing 经 32 次重建/重新映射后，释放索引不遗留临时文件；映射失败保持 heap 数据及结果完整。
- 30 轮真实大索引加载/查询/重映射/释放，420 次对比一致。释放后每轮活动分配均为 **361,285,736 字节**，描述符计数回到基线，系统检查确认映射消失。
- 独立探测进程模拟第二个 arena 句柄克隆失败，验证部分 backing 清理和 heap 保留，再继续完成 30 轮加载。该进程持有完整 heap 对照，不用其 RSS 代表生产服务占用。

[私有 backing 生命周期记录](benchmarks/mmap-default-lifecycle-2026-12-16.json)。Unix 本机运行验证不等于 Windows 的实机验证；低层直接文件映射的原有不可变契约仍仅适用于显式调用它的实验/工具。

复现：

```sh
cargo +stable test --workspace --exclude fastfind-ui --all-targets --offline
cargo test -p fastfind-ui --bin fastfind-ui --offline
cargo +stable check --workspace --target x86_64-pc-windows-msvc \
  --exclude fastfind-ui --all-targets --offline
cargo +stable test -p fastfind-core --no-default-features --offline

cargo +stable build --release -p fastfind-app --features mmap-experiment \
  --example mmap_search --example mmap_lifecycle --offline
python3 scripts/bench-mmap.py --snapshot /path/to/private-v8-snapshot.bin \
  --mapped-mode private --rounds 3 --iterations 100 --out /tmp/fastfind-mmap-default
python3 scripts/check-mmap-lifecycle.py --snapshot /path/to/private-v8-snapshot.bin \
  --private-backing --fd-pressure --cycles 30 --out /tmp/fastfind-mmap-private-lifecycle
```

`mmap-experiment` feature 名保留给旧的工具构建命令；普通服务已经默认启用 core 的 `mmap` feature。历史直接映射实验可在基准脚本中显式选择 `--mapped-mode mmap`。
