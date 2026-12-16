# mmap 探索与验证（2026-12-16）

> 当前默认服务已使用独立 backing 的 mmap，见 [默认实现与复测](MMAP-DEFAULT.md)。下文为历史原型结果。

> 本文保留首轮原型数据。后续可靠性测试发现并修复了解码校验和单字符增量计数问题，当前实现的检查结果、启动成本和内存复测见 [mmap 可靠性复核](MMAP-RELIABILITY.md)。

**结论：只映射倒排区可以明显减少私有堆分配，热查询总体接近原版；当前证据不能保证所有场景等速。** 首次缺页有可测的成本，部分查询的 p95 也有回退，因此实现保留为显式实验功能，普通应用继续使用 heap loader。

## 原型范围

只映射 v8 快照中的 trigram/bigram 字节区，共 **105.27 MiB**。名字池、节点列、名字到节点的 CSR 和增量数据继续使用原来的内存结构，文件格式仍为 v8。

- `fastfind-core/mmap-experiment` 提供 `unsafe snapshot::load_mapped`，默认不启用。
- 只读映射使用原来的候选生成和排序逻辑，保存时直接读取映射切片。
- 常规增量更新可以继续使用旧倒排区加 delta；完整 `rebuild_index` 重新产生 owned arena，结束映射状态。
- 实验 loader 只接受 v8；旧格式通过普通 loader 读取并保存副本后再实验。
- 调用者必须保证映射的 inode 在整个快照生命周期内不被改写或截断。原子替换路径可保留旧映射。测试覆盖了原子替换、重映射、保存、增量插入和完整重建。生产接入需要把不可变代际、写锁和映射生命周期一起处理。

为了验证 loader，普通读取路径也改用统一的 `PostingBytes` 存储抽象，并移除了读取 posting arena 后的一次临时 `to_vec` 拷贝。对比使用**同一个实验二进制**的 heap 与 mmap 分支，避免把这项共同改动算成 mmap 的收益。

## 方法和边界

Apple M4，10 核，16 GiB 内存，macOS 26.6.2，16 KiB 页。基线是上一轮使用的同一份索引副本：3,381,712 节点、1,708,140 个名字、v8 文件 279.59 MiB。

3 轮交替顺序为 heap→mmap、mmap→heap、heap→mmap。21 个查询，包括单字符、两字符、常见后缀、路径、元数据和中文。每次返回 200 条。

每个进程拥有一份私有文件副本，保证实验映射的安全前提；退出时清理。复制时间不计入 loader 计时，因此加载数字不能直接当成生产端到端启动收益。没有替换用户索引或切换服务。

三个查询阶段：

1. `first`：加载后每个查询一次，记录首次访问和 page-in；不是每次都清空整机缓存。
2. `warm`：每个查询连续 100 次，记录 p50/p95/max。
3. `refault`：每个查询 30 次，每次计时前重新建立 posting 映射。它释放旧的进程映射，但**不清除 OS 文件缓存**，因此只测试文件缓存仍可用时的首次触页成本。重映射本身不计入查询计时，也不代表生产行为。

阶段之间暂停被测进程，用 `ps` 读取 RSS，用 macOS `vmmap -summary` 读取 physical footprint。另计数仍存活的堆分配；三种口径分别报告。没有主动制造整机内存压力，也没有清空全局文件缓存。磁盘真正冷缓存、持续内存压力、外置盘和其他平台的性能没有得到保证。

## 内存结果

以下为三轮的中位数，单位 MiB。RSS 是 `ps` 报告值；footprint 是 macOS 报告值，二者不可直接相加。

| 阶段 / 指标 | Heap | mmap | 差值（Heap − mmap） |
|---|---:|---:|---:|
| 存活堆分配（热查询后） | 344.55 | 239.28 | **105.27** |
| 热查询后 RSS | 402.34 | 297.39 | **104.95** |
| 热查询后 physical footprint | 399.8 | 286.3 | **113.5** |
| 触碰全部 posting 页后的 RSS | 402.34 | 394.62 | **7.72** |
| 触碰全部 posting 页后的 footprint | 399.8 | 286.3 | 113.5 |
| 释放映射并重新映射后的 RSS | 402.34 | 289.34 | 113.00 |
| 加载完成时 footprint | 465.3 | 405.8 | 59.5 |
| 峰值 footprint | 472.1 | 413.3 | 58.8 |

105 MiB 的堆节省稳定存在；物理占用收益随触页、分配器保留空间和系统回收改变。访问全部 posting 页后，mmap 的 RSS 接近 heap，虽然 footprint 仍更小。这证明不能把“少分配 105 MiB”写成“始终少占 105 MiB 物理内存”。本实验也没有单独归因系统文件缓存，因此不声称得到了全系统 RAM 的净减少量。

## 查询结果

下表格式为 **p50 / p95，单位 ms**。每轮独立计算后，取三轮统计值的中位数，不是把所有样本混合求分位数。

| 热查询 | Heap | mmap |
|---|---:|---:|
| `chrome` | 0.067 / 0.083 | 0.065 / 0.076 |
| `a` | 11.325 / 13.674 | 10.832 / 12.660 |
| `ab` | 5.210 / 5.658 | 4.942 / 5.580 |
| `co` | 16.614 / 17.492 | 16.752 / 18.489 |
| `in` | 15.465 / 15.841 | 15.532 / 16.006 |
| `path:project` | 2.033 / 2.118 | 2.024 / 2.635 |
| `size:>1MB` | 0.563 / 0.838 | 0.546 / 0.732 |
| `report` | 0.127 / 0.150 | 0.125 / 0.149 |

热查询中位数总体接近，部分查询更快；`co` 的 p95 约多 1 ms，`path:project` 的 p95 约多 0.5 ms，尚不能证明尾延迟没有回退。单次最大值也存在系统调度噪声，完整数据保留，没有用最小值掩盖抖动。

首次查询每轮只有一次，以下是三次观测的中位数，不称为 p95：

| 首次查询 | Heap（ms） | mmap（ms） |
|---|---:|---:|
| `chrome` | 0.302 | 1.447 |
| `report` | 0.323 | 1.514 |
| `path:project` | 2.484 | 4.064 |
| `in` | 15.902 | 17.042 |

mmap 的这些首次查询出现了 major fault/page-in，延迟增加约 1–2 ms。文件缓存可用时，反复重映射后的 `chrome` p95 是 0.120 ms（heap 0.081 ms），`path:project` 为 2.146 ms（heap 2.149 ms）；该阶段 mmap 查询未出现 major fault，不能据此推断磁盘缺页也同样便宜。

加载耗时中位数为 heap **282.3 ms**、mmap **263.6 ms**，不含私有副本复制。正文引擎没有变化，本轮没有把正文耗时当作新的验证结果。

六个进程、三个阶段的 **378 组结果摘要全部一致**。摘要覆盖候选数、节点顺序和分数。

原始数据：

- [378 组查询数据](benchmarks/mmap-2026-12-16-queries.csv)
- [30 个内存观测点](benchmarks/mmap-2026-12-16-memory.csv)

## 复现和检查

```sh
cargo +stable build --release -p fastfind-app --example mmap_search --features mmap-experiment --offline
python3 scripts/bench-mmap.py \
  --snapshot /path/to/private-v8-snapshot.bin \
  --rounds 3 --iterations 100 --mapped-mode mmap --out /tmp/fastfind-mmap-results

cargo +stable test --workspace --exclude fastfind-ui --all-targets --offline
cargo +stable test --workspace --exclude fastfind-ui --all-targets \
  --features fastfind-app/mmap-experiment --offline
cargo +stable check --workspace --target x86_64-pc-windows-msvc \
  --exclude fastfind-ui --features fastfind-app/mmap-experiment --offline
```

默认配置 324 项测试；实验配置另有 2 项映射测试。Windows 在本机只做类型检查，未做运行性能测量。macOS 的原始 `vmmap` 摘要由复现脚本保存到输出目录。

## 是否接入默认搜索

当前结果支持把它作为可选低内存模式继续推进，**不支持承诺所有场景等速并立即默认开启**。默认接入前还需要：

- 将映射绑定到不可变快照代际，验证所有写入和清理路径；完整重建后能重新发布映射，否则本轮内存收益会消失。
- 评估常用 posting 的选择性预取，改善首次缺页，同时测其内存成本。
- 在真实磁盘冷页、持续内存压力及 Windows/Linux 上测尾延迟，再决定是否满足搜索体验要求。
