# v0.1 范围

目标：**Windows 上，与官方 Syncthing 对端跑通普通双向同步 + 占位符按需取回 +
安全释放**。CLI + 配置文件驱动，带一个可选的最小托盘图标（`--tray`），没有完整图形界面。

## 做

| 块 | 内容 |
|---|---|
| 身份 | ECDSA P-384 自签证书、DeviceId；首次运行生成并保存 |
| 传输 | TCP 22000（监听 + 发起）；TLS 双向验证书；Hello、ClusterConfig；对端地址手写 |
| 协议 | 帧（含 LZ4）、Index / IndexUpdate / Request / Response / Ping / Close；块大小与块哈希；版本向量 |
| 同步 | 本地扫描 → 算块 → 版本 +1 → 通告；对端索引 → 落盘；删除同步；真冲突保留双方 |
| 占位符 | 对端新文件 → 占位符；读取 → FETCH_DATA → 拉块 → 校验 → 交付 |
| 释放 / 固定 | 释放空间 → 脱水；始终保留 → 拉取；缓存上限 + 驱逐证明 |
| 崩溃恢复 | SQLite WAL + 原子写 + 启动对账 |
| 托盘 | 可选 `--tray` / 配置模式默认：一个托盘暂停/恢复所有文件夹的后台同步、聚合水合与重连状态、打开各同步文件夹、退出；读占位符不受暂停影响 |
| 常驻 | 首次连不上/断线不退出，每文件夹独立退避重连；重连后按索引与 ON_DISK 恢复状态 |
| 配置 / 部署 | `--config` 配置文件描述多个文件夹；一个进程、一个托盘、每文件夹独立身份/状态目录/同步根；命名互斥单实例；当前用户开机自启（HKCU Run）、`--background` 隐藏控制台与后台日志 |

## 不做（v0.1）

完整图形界面 / 设置页；QUIC；Relay；本地 / 全局发现；多设备并发；`.stversions`
版本保留；忽略规则；缩略图；资源管理器扩展；更新检查；Linux / macOS / 鸿蒙；
旧数据导入。

## 里程碑

- [x] 1. `stc-protocol`：DeviceId、版本向量、块列表、消息与线格式（纯逻辑 + 测试）
- [x] 2. `stc-identity` + `stc-transport`：TLS 1.3（ALPN `bep/1.0`）、Hello、
  ClusterConfig —— 对官方 Syncthing v2.2.0 实测通过
- [x] 3. `index` + `folder`：双向普通同步 —— SQLite 索引（WAL）、扫描、通告、拉取、原子写、删除、目录条目；
  并发版本按 Syncthing 规则（修改时间新者胜；赢家保留本地版本，输家把本地版本留成冲突副本并采用赢家版本，
  不合并版本向量）；修改胜过删除；
  loopback 集成测试 + 对官方 Syncthing v2.2.0 实测通过
- [x] 4. `stc-winfs`：Windows Cloud Files 适配器 —— 注册/连接同步根、`CfCreatePlaceholders`（MARK_IN_SYNC）、
  `FETCH_DATA` → 按块 `Request` → 校验 → `CfExecute(TRANSFER_DATA)`；loopback 占位符测试 + 对官方
  Syncthing v2.2.0 实测（占位符 → 读 → 水合，300 KB / 3 块）

- [x] 5. 固定 / 释放 / 驱逐证明 / 缓存上限 / 崩溃恢复
  - 驱逐证明：版本向量相等、大小 / `blocks_hash` / 块列表一致，且磁盘上的大小、mtime 没变过
  - 缓存上限 `--cache-mb`：超了从最久没水合的开始 `CfDehydratePlaceholder` 脱水；文件在用就过 2 秒再试
  - 固定：`FILE_ATTRIBUTE_PINNED` 的文件不驱逐（`stc-pin` 可设/查 pin 状态）
  - 启动对账：按实际属性重建缓存账本、清 `.stc-tmp` 残留；同步根注册跨重启保留
    （`CfUnregisterSyncRoot` 会连占位符一起删掉 —— 退出时绝不能调）
  - Shell 集成：WinRT `StorageProviderSyncRootManager.Register` → 导航栏节点、云状态图标、
    标准右键「始终保留在此设备上」「释放空间」。实测这台 Win11 26300 未打包直接 Register 成功
    （不必 sparse MSIX）；失败时退回 `CfRegisterSyncRoot`（只有占位符/水合）
  - 「释放空间」动词只把文件设成 `FILE_ATTRIBUTE_UNPINNED`，不会自己脱水 → 引擎看到「已水合 + UNPINNED」
    就做驱逐证明并 `CfDehydratePlaceholder`；水合完成后把 UNPINNED 清回 unspecified（有 PINNED 时不能清：
    `CfSetPinState(Unspecified)` 会把刚点上的 PINNED 一并清掉）；
    `NOTIFY_DEHYDRATE` → `ACK_DEHYDRATE` 回调表已注册（provider 自己发起的脱水实测不会再回来）
  - 文件系统 watcher（`FindFirstChangeNotificationW`）：属性 / 名字 / 大小 / mtime 变了才扫盘，5 秒兜底；
    「释放空间」的 UNPINNED 就是 watcher 报上来的（之前是 200ms 全量轮询）。没成功脱水的 UNPINNED
    记在 `user_release_pending` 里重试（「文件在用」失败后不能丢）
  - 「始终保留」的占位符：看到 PINNED + 还没内容 → 主动 `CfHydratePlaceholder` 拉内容。
    坑：在引擎线程里同步调会把自己锁死（它等 FETCH_DATA，而回调要引擎线程处理）→ 丢给单独线程调
  - 对端更新已有占位符 / 已水合文件：删旧文件 → 按新版本重建占位符；之前是 PINNED 的，建完恢复 pin
    → `hydrate_pinned` 自动拉新内容。删旧→建新那段窗口用 `replace_in_flight` 让扫描别当成本地删除；
    旧文件删不掉（在用）就 2 秒后重试。实测：占位符 11→62 字节换成新占位符；pinned 水合文件 21→38 字节
    换完 pin 还在、自动水合新内容；发出 0 次 IndexUpdate（没有误通告）
  - 占位符模式下的冲突：
    - 本地有内容（已水合）且赢 → 保留本地文件与本地版本（扫描时已通告，不再合并版本向量、不再重发）；
      对端看到并发版本后会把它那份留成冲突副本并同步回来（我们收到后建占位符）
    - 本地有内容但输 → 先把本地内容复制成冲突副本，再采用对端版本（换占位符；pinned 照常恢复）
    - 本地只是占位符（没水合、没内容）→ 没有内容可留，不造冲突副本，直接用对端版本
    - 为什么赢家不能合并版本向量：合并后对输家是「严格更新」，Syncthing 会直接覆盖、不留冲突副本
      （Syncthing 的冲突测试要求双方同时编辑后每边各有一个同名冲突副本）；赢家保留自己的版本即可
    - 实测：本地胜出 → Syncthing 生成 `confA.sync-conflict-*` 并通告（45 B），我们建占位符；
      远端胜出 → 我方冲突副本 `confB.sync-conflict-*`（40 B）同步到 Syncthing；再同步一轮 0 变化、无循环
  - 水合进度心跳：等慢块时读超时循环（200ms）每 10 秒补报一次 `CfReportProviderProgress`（当前 done），
    重置 Windows `FETCH_DATA` 回调的 60 秒超时（官方文档：该调用会重置超时）；每块完成后的上报照旧。
    loopback 用 100ms 心跳 + 慢速假对端（700ms 才回块）验证等块期间至少补报过一次 `done=0`；
    真实 CFAPI：挂起对端 72 秒再读占位符，读取阻塞 75.36 秒、期间 7 次心跳，恢复对端后水合成功（34/34 B）
  - 部分水合记账：`hydrated` 从「name → (时间, 整文件字节)」改成区间账本（`HydratedFile`：已水合区间并集 + 最近水合时间）：
    - 只按实际交付给 Windows 的**块**区间记账：请求 4KB 会交付整个 128 KiB 块，就记 128 KiB，不再按整文件大小记；
    - 只有区间覆盖 `[0, size)` 才算完整水合；部分水合不算「本地有内容」（冲突时不复制半截文件）；
      `pin_hydrate_requested` / `user_release_pending` / 清 UNPINNED 也只在完整水合后做；
    - 缓存上限 / 驱逐按区间并集字节算，部分水合的文件也能被驱逐；删除、换成目录时清掉账本（之前会留到重启才消失）
    - 验证：loopback 请求 4KB → 账本 131072 B（不是 300000）、上限 200000 不误驱逐、两段区间覆盖后变完整、
      上限 100000 时部分水合可被驱逐、远端删除后账本归零；`HydratedFile` 单测覆盖区间合并 / 裁剪 / 空文件
    - 现状（2026-12-28）：WinRT 注册是 `HydrationPolicy::Full`，实测读 4KB 和 `CfHydratePlaceholder(0, 4096)` 都要求整文件
      `[0..300000)`；区间账本是为 Partial 策略 / 重叠请求准备的。部分水合区间当时只在本次进程内
      （2026-12-29 已切到 Progressive 并支持跨重启恢复，见下）

  - 排队水合心跳：`FETCH_DATA` 回调一进来就在 `CallbackState.pending` 登记（按 transfer_key + 请求区间）；引擎还没取走时
    由后台线程每 10 秒补报一次 `CfReportProviderProgress(done=0)`，`next_fetch` 取走或回调取消时停止
    （之后交给 `serve_fetch` 的等块心跳）。实测：挂起对端，同时读 q1（150000 B）/q2（180000 B）；q1 占住引擎，
    q2 排队期间 7 次「排队水合心跳」，恢复后两个读取都在 ~74.4 秒后成功（都超过 60 秒），文件完整水合；
    单测覆盖 pending 在取走 / 取消时清除、0 / 负 total 不登记
  - 性能基线（2026-12-28，release / Syncthing v2.2.0 loopback）：见 `docs/PERF.md`。单文件占位符水合
    256 MiB 32–36 MiB/s、1 GiB 69–113 MiB/s；4×256 MiB 并发总吞吐 36–47 MiB/s（与单文件基本持平），
    末个读取等待 17–21 s；eager `stc-sync` 256 MiB 51–69 MiB/s（峰值内存 ~265 MB）。瓶颈是
    `serve_fetch` 逐块串行（等对端与 CFAPI 传输不重叠）；优化候选：请求流水线、合并 `CfExecute` 传输
  - 水合流水线 + 合并传输（2026-12-28）：`serve_fetch` 改成事件循环，最多 8 块 / 16 MiB 在途；响应按 id 回块、
    乱序按文件顺序重组；连续块每 4 MiB 合并一次 `CfExecute`，进度按批次上报；保留取消 / 失败 / 心跳 / 部分水合账本。
    loopback 新增「4 个请求收齐后逆序回复、合并一次交付」与「4.5 MB 跨 4 MiB 阈值分批」测试；真实 A/B（同机同时段，
    release）：1 GiB 13.38 / 13.57 s → 9.28 / 8.82 s（1.44–1.54×），4×256 MiB 并发 22.41 / 18.96 s → 7.59 / 8.42 s
    （2.25–2.95×）；总 CPU 基本不变，内容 SHA-256 全部一致；详见 `docs/PERF.md`
  - eager 下载流水线 + 流式写盘（2026-12-29）：`download()` 不再整文件进内存，改成与占位符共用的 8 块 / 16 MiB 窗口、
    按文件顺序把连续块写进 `.stc-tmp`、完成后设置 mtime 并原子 rename；窗口同时限制在途与已收到未写盘的块，失败清理临时文件。
    loopback 新增「等满 8 个请求、首块提前落盘、逆序回复」与「哈希失败清理临时文件」测试；真实 A/B（同机同时段，release）：
    256 MiB 5.77 / 4.06 s → 3.31 / 1.87 s（峰值内存 265 → 9.7 MB），1 GiB 12.82 / 14.46 s → 8.54 / 8.72 s
    （峰值内存 1035 → 17.2 MB）；内容 SHA-256 全部一致，总 CPU 基本不变；文件之间仍一次一个；详见 `docs/PERF.md`
  - 按需水合 Progressive + 启动区间恢复（2026-12-29）：
    - 注册策略改为 `Progressive`（`CF_HYDRATION_POLICY_PARTIAL` 微软文档标注目前不支持，所以用受支持的 `Progressive`）；
      旧 `Full` 的 WinRT 注册启动时会检查，先尝试同 ID 重新 `Register` 就地刷新（实测成功、占位符保留），失败才走 WinRT `Unregister` + `Register`。
    - `PlaceholderHost::on_disk_ranges` + `cfapi::placeholder_on_disk_ranges`：只读属性打开占位符，用
      `CfGetPlaceholderRangeInfo(CF_PLACEHOLDER_RANGE_INFO_ONDISK)` 分块/续查（处理 `ERROR_MORE_DATA` / `ERROR_HANDLE_EOF` / 非云文件）；
      `reconcile_startup` 把盘上区间合并进 `HydratedFile` 账本，缓存字节与驱逐都按恢复后的实际区间算。
    - 修复 `transfer_key` 复用 bug：Windows 会复用同一个 `transfer_key`，以前只按 key 记 `cancelled` 会让旧的
      `CANCEL_FETCH_DATA` 永久毒化后续同 key 的新请求（实测大范围读取 60 秒超时）；现在取消按 `(transfer_key, 区间)` 记录，
      只有取消区间完整覆盖请求区间才中止，新 `FETCH_DATA` 到达时清掉重叠旧取消，pending 心跳也按 key + 区间记账。
    - 真实机验证（Win11 26300、release、Syncthing v2.2.0 loopback、隔离 `stc-prog`）：旧 Full 注册就地升级且占位符不变；
      读 4 KiB 只发 `[0..4096)` 的 `FETCH_DATA`，交付 128 KiB 块后为部分水合（131072/33554432 B），属性保持 Offline/Recall；
      重启恢复 131072 B，再读中段只取对应块；32 MiB 冷读 401 ms（约 80 MiB/s，`read.ps1` 的 open/read/close 计时）后属性清除、SHA-256 一致；
      0.2 MB 上限下部分水合的 `part.bin` 与完整 `big.bin` 均成功驱逐，再读可重新水合并校验一致；PINNED 的 8 MiB 文件主动整文件水合、跳过驱逐、哈希一致。
  - 占位符改名/移动 + 上传完成纳管（2026-12-30）：
    - 修掉“扫描读占位符 → 自锁”：`scan_with_skip_and_probe` 对未完整水合的占位符不读内容；扫描前
      `reconcile_placeholder_renames` 用 `FileIdentity` 找旧名，迁移本地索引 / 水合账本 / 辅助状态并生成
      「旧名删除 + 新名新增」（复用旧块列表，不读占位符内容）；回调优先用 `NormalizedPath` 解析当前路径，
      并把 FileIdentity 更新为新路径；占位符模式下收到对端块请求前先检查，未完整水合返回 `NoSuchFile`，避免引擎线程自锁。
    - `CfGetPlaceholderRangeInfo` 查询继续到没有新区间 / EOF，支持多段不连续区间；启动恢复按实际盘上区间。
    - 上传完成后纳管：等对端确认版本（复用 `eviction_proof`）后，本地新文件用
      `CfConvertToPlaceholder(MARK_IN_SYNC)` 转成**已水合占位符**（不脱水、内容保留），本地修改过的占位符用
      `CfSetInSyncState(IN_SYNC)` 标回；同时记入水合账本。**默认不自动释放**，只有用户「释放空间」(UNPINNED)
      或显式设置缓存上限时才脱水。
    - 真机验证（Win11 / Syncthing v2.2.0 / 隔离 `stc-ren2`）：部分水合占位符改名
      `[改名] big.bin → big-renamed.bin` 不再自锁、远端识别改名、改名后读 1 MiB 区间成功；
      二次改名 `big-renamed → big-final` 成功（FileIdentity 已更新）；重启恢复账本；完整水合占位符改名成功。
      本地新建 2 MiB 文件上传后 `[纳管] … 转为已水合占位符`，属性保持 `Archive, ReparsePoint`、8 秒无自动驱逐；
      模拟 UNPINNED 后 `[缓存] 驱逐 local-upload.bin`，再读 4 KiB 按需水合、哈希一致；本地修改已纳管占位符上传后
      日志 `占位符已标回 in-sync`，与远端哈希一致。
    - 账本按 ON_DISK 刷新（2026-12-30）：每次水合结束（成功 / 取消 / 失败）后，`finish_hydration` 优先用
      `CfGetPlaceholderRangeInfo(ONDISK)` 的实际区间重建该文件的 `HydratedFile`——Progressive 后台预取多交付的块
      不一定被平台持久化，按交付块累加会虚高；查询不可用/失败时退回按交付区间累加。loopback 新增「交付 300000 B
      但 ON_DISK 只有 131072 B，账本必须按 131072 算」用例；真机保持句柄读取 4 KiB 让后台预取把 32 MiB 补齐后，
      进程内账本与重启按 ON_DISK 恢复均为 33554432 B、哈希一致。
  - 整目录改名也实测通过（2026-12-30）：`dir/`（含部分水合 `a.bin`、完整水合 `b.bin`、未水合 `sub/c.bin`）→
      `dir-renamed/`，三个文件都生成 `[改名]`、Syncthing 远端逐个识别 rename、目录结构正确；改名后读 `a.bin` /
      `sub/c.bin` 成功，重启恢复账本后继续按需读取，`b.bin` / `keep.bin` 全文件哈希一致。
  - Optional 预取提示（2026-12-30）：
    - `FetchJob` 增加 `optional_offset/optional_length`，由 CFAPI `FETCH_DATA` 回调填入
      `OptionalFileOffset/OptionalLength`（负数 `CF_EOF` 表示到文件末尾）。实测 Windows 在 Progressive 下给的
      Optional 是从 required 末尾到 EOF 的连续缺口；小文件或已全覆盖时 `OptionalLength=0`。
    - 每个 `FETCH_DATA` 先把 required 区间按原流水线取完并交付（平台待处理 IO 此时即可完成）；只有 required
      成功之后，才在同一回调里对 Optional 提示范围做预取（仍用同一 `transfer_key/connection_key`）。预取块：
      required 最后一块之后、完整落在提示范围内、账本里未完整水合；按整块选，上限 **2 MiB**。预取失败/取消只
      放弃预取，不调用 `host.fail`，不影响 required 读取；最终账本仍按 ON_DISK 刷新。
    - 触发条件：required ≤ 512 KiB，且同一文件上一个 `FETCH_DATA` 不是大范围（>512 KiB）。实测 32 MiB 顺序读的
      required 约为 4 MiB 一段，中间会夹一个 4 KiB 小回调；用这个粗粒度状态抑制该小回调的预取，否则会和下一条
      已排队的大 required 重叠、重复下载。大范围顺序读不预取时回调数仍为 9 次。
    - 测试：新增 Optional 规划单测 5 个（整块上限、提示末尾截断、跳过已水合块、空/已覆盖/预算不足、required
      阈值门控），以及 3 个 loopback 用例（小读触发预取、顺序大读抑制小回调预取、预取块全部报错时 required 仍
    成功且 `host.failed=0`）。总计 **92 个测试**（protocol 21、transport 2、identity 3、folder 单元 13、
    loopback 26、winfs 27；其中 winfs 含配置解析 7、路径规范化 3、单实例 2、日志 4、托盘 6、CFAPI 4、
    stc-mount 1）。
    - 真机验证（Win11 26300、release、Syncthing v2.2.0 loopback、隔离 `stc-opt`）：
      - 32 MiB 全量顺序读（`read.ps1`：open/read/close）：9 次 `FETCH_DATA`、0 次预取；551–566 ms
        （未启用预取的单次基线 612 ms，差异在单次观测噪声范围），SHA-256 一致。
      - 读 4 KiB 后保持句柄触发后台补齐：此前同规模日志有 256 次水合；现在 2 MiB 上限下 17 次回调、约 664 ms
        补齐完整 32 MiB（4 MiB 上限为 9 次、672 ms；两版都哈希一致）。上限定为 2 MiB，减少立即关闭句柄时
        浪费的预取量。
      - 读 4 KiB 后立即关闭：2 MiB 上限下计划预取 16 块/2,097,152 B；平台丢弃了未持久化的预取数据，ON_DISK
        账本只记 131072 B，后续回调取消。账本没有虚高。
    - 限制：还没有本地块复用；小范围预取后，之前已经排队的后续小回调如果仍到来，其 required 块会被重新下载
      （每个回调约一个 128 KiB 块）；立即关闭句柄时 Optional 交付的字节可能被平台丢弃（因此日志里的“预取 N B”
      是交付量，实际保留以 ON_DISK 账本和“文件仍部分水合”为准）；上限 2 MiB 与 required 512 KiB 阈值目前是
      常量，没有配置项；提示末尾放不下的块不拆块预取。详见 `docs/PERF.md`。
- [x] 6. 托盘（`--tray`）+ 暂停/恢复 + 进度（2026-12-30）
  - `stc-winfs::tray`：直接用 Win32 FFI（不引新 crate）——隐藏窗口 + `Shell_NotifyIconW`；右键菜单
    （状态、暂停/恢复、打开同步文件夹、退出）、双击打开目录、500ms 定时刷新 tooltip；`--tray` 可选，
    默认仍为纯控制台。`TrayHandle` 暴露暂停/退出标志与水合进度槽给引擎。
  - 暂停语义：`set_control_flags` / `set_progress_slot` 接上后，`run_mount` 在暂停时继续服务按需水合
    （进行中的 `serve_fetch` 和暂停后新发起的读都继续，不会挂住资源管理器）、处理 Ping/Close、应用
    `apply_dehydrated`；跳过对端 Request/Index/IndexUpdate 处理、占位符队列、扫描/tick、固定水合、
    上传纳管与驱逐。暂停期间收到的 Request / Index / IndexUpdate 存进 `paused_frames`，恢复后按到达
    顺序处理；`dirty` 等文件系统变化保留到恢复后扫描。也就是说：**后台同步/上传停，读占位符不受影响**。
  - 进度：引擎在共享槽里写 `HydrationProgress { name, done, total }`。为了让 Progressive 以 4 KiB
    小请求后台预取时百分比也能上涨，`done/total` 采用**文件级**进度（账本里已有字节 + 本次已交付，
    结束/取消/失败时清空，结束时由 ON_DISK 校准）；每次 `FETCH_DATA` 开始和交付都更新。tooltip 显示
    `水合 <文件名> N%`、暂停时显示 `已暂停同步`、空闲显示 `空闲`。隐藏窗口标题同步同一段文字，便于
    自动化读取状态（真正给用户看的是 tooltip）。
  - 退出：托盘「退出」置 quit 标志、移除图标并关窗；`serve_fetch` 循环检查 quit，会中止进行中的水合、
    清空进度并走正常的失败/账本收尾；`run_mount` 约 200ms 内退出，`stc-mount` 等托盘线程结束、断开
    同步根（注册保留）。
  - Explorer 重启图标恢复：用 `RegisterWindowMessageW("TaskbarCreated")` 注册系统广播；WndProc 默认分支
    匹配到该消息后先 `NIM_DELETE` 再 `NIM_ADD` 幂等重建图标，tooltip / 窗口标题按当前暂停状态和水合进度
    重算；正在退出时忽略广播。真机用同一消息号
    （`RegisterWindowMessageW("TaskbarCreated")` + `PostMessageW` 到托盘隐藏窗口）模拟广播：空闲和暂停
    各广播一次，均日志 `[托盘] Explorer 已重启，图标已重新添加`，暂停中标题保持 `已暂停同步`，之后恢复
    与退出命令仍正常，退出 284 ms。为避免打断会话没有真正重启 Explorer。
  - 测试：loopback 新增暂停用例——暂停期间进行中的读和暂停后新发起的读都完成，暂停时对端 IndexUpdate
    不建占位符，恢复后补建；另加退出用例（慢块等待中置 quit，2 秒内中止、报告宿主失败并清空进度槽）；
    慢块心跳用例同时检查共享进度槽在等待时可见、结束后为 `None`。托盘单测覆盖空闲/暂停/进度文字、
    进度边界与截断、UTF-16 tooltip 缓冲区不切断代理对且始终 NUL 结尾、`TaskbarCreated` 消息注册稳定性。
    加上 Optional 预取的 5 个规划单测和 3 个 loopback 用例，以及托盘重连状态单测，总计 **92 个测试**
    （protocol 21、transport 2、identity 3、folder 单元 13、loopback 26、winfs 27；其中 winfs 含配置解析 7、
    路径规范化 3、单实例 2、日志 4、托盘 6、CFAPI 4、stc-mount 1）。
  - 真机验证（Win11 26300 / release / Syncthing v2.2.0 loopback / 隔离 `stc-tray`）：`--tray` 启动，
    标题初始 `空闲`；托盘暂停后读部分水合的 `paused-read.bin` 4 KiB 成功、哈希一致；暂停时新建 1 MiB
    `paused-local.bin` 8 秒未上传，对端新建并扫描 `remote-paused.txt` 8 秒未在挂载根建占位符；恢复后
    延迟的 IndexUpdate 补建占位符、本地文件上传并 `[纳管]` 为已水合占位符，两者与对端哈希一致。读
    32 MiB 的 `progress.bin` 4 KiB 并保持句柄触发后台预取时，标题依次出现
    `水合 progress.bin 16% / 37% / 59% / 81%`，关闭句柄后回 `空闲`、全文件 SHA-256 一致。托盘「退出」
    日志 `[托盘] 退出同步`，约 0.3 秒退出、托盘窗口消失、同步根断开。
  - 当时的限制（多文件夹与开机自启已在里程碑 8 补上）：只有单托盘/单文件夹，无完整设置页；真机用托盘
    窗口消息验证暂停/恢复/退出与状态文字，
    未自动化真实鼠标点击右键菜单或双击打开目录（菜单命令与 `WM_COMMAND` 共用同一处理函数；双击/菜单项是
    常规 Win32 调用）；Explorer 重启用 `TaskbarCreated` 广播模拟，未真正重启 Explorer 做端到端验证。
- [x] 7. 常驻生命周期：断线/连接失败自动重连（2026-12-30）
  - `stc-mount` 改为常驻循环：挂载同步根并启动托盘后，再连接对端；索引库校验、TCP/TLS/Hello 握手失败
    或会话中断都不退出，保持同步根、托盘和回调宿主，按 **1 → 2 → 4 → 8 → 15 秒** 退避重试（连接稳定
    30 秒后重置退避）。每次重连新建 `FolderSync`，通过启动对账/ON_DISK 账本、扫描和 `seed_manage_pending`
    恢复状态；`SyncReport` 跨会话累加，重连前清空进度槽。
  - 新增 `stc_transport::connect_with_timeout`：按解析出的地址做 `TcpStream::connect_timeout`，并给 TLS/Hello
    握手使用剩余预算作为读写超时；`stc-mount` 用 5 秒上限（同时不超过 `--seconds` 剩余时间）。原来的
    `connect` 行为不变。
  - 托盘新增重连标志：断线/等待重试时 tooltip 显示 `重连中`，连接成功后清掉；暂停状态仍优先显示
    `已暂停同步`。连不上时托盘仍可打开目录、暂停/恢复和退出。
  - `--seconds` 改为从挂载完成起算的整个运行阶段时限（含连接尝试和退避等待）；退避等待每 100ms 检查
    退出/时限，托盘退出和到期都能及时结束。结束摘要改称「本次运行结束」，统计本次进程所有会话。
  - 真机验证（Win11 26300、release、Syncthing v2.2.0 loopback、隔离 `stc-recon`）：
    - Syncthing 未启动时启动 `--tray --seconds 180`：同步根照常挂上、托盘出现、标题 `重连中`；日志依次
      `[连接] 连接 127.0.0.1:22001 失败…1 秒后重试（第 1 次）`、`…2 秒…`、`…4 秒…`。启动 Syncthing 后自动
      连上，创建占位符、读 `during-recon.txt` 36 B 哈希一致，标题回 `空闲`。
    - 连接中停掉 Syncthing：进程和托盘保持，日志 `[结束] 对端断开了连接`、`[重连] 连接已断开；8 秒后重连
      （第 4 次）`（之前初始重试把退避升到了 8 秒，连接只维持了不到 30 秒），标题 `重连中`。
    - 重启 Syncthing：自动 `[重连] 已重新连接对端`，启动对账恢复 40 B 水合账本；对端新文件
      `after-reconnect.txt` 建占位符、读取哈希一致；本地新建 `local-after.txt` 上传并 `[纳管]` 为已水合占位符，
      与对端哈希一致。托盘退出 169 ms，跨会话统计 `占位符 3 个，水合 2 次，应答 1 次，发出 1 次 IndexUpdate`。
    - 对端仍不可达时用 `--tray --seconds 3` 启动：约 3817 ms（挂载 + 3 秒时限）后自动退出并清理托盘/断开
      同步根，不再继续重试。
  - 测试：transport 的握手用例改用 `connect_with_timeout`；托盘新增 `重连中` 状态与暂停优先级单测。
    总计 **92 个测试**（protocol 21、transport 2、identity 3、folder 单元 13、loopback 26、winfs 27；
    其中 winfs 含配置解析 7、路径规范化 3、单实例 2、日志 4、托盘 6、CFAPI 4、stc-mount 1）。
  - 限制：重连循环在 `stc-mount` 二进制内，尚无独立自动化测试（目前靠真机手工验证）；DNS 解析没有单独
    超时；重连会重建 `FolderSync`，内存态靠 ON_DISK/扫描恢复；`stc-sync` 仍是断线即退出；
    配置化/多文件夹/自启动/单实例已由里程碑 8 完成。
- [x] 8. 配置化 + 多文件夹 + 开机自启 + 单实例（2026-12-31）
  - 配置解析（`stc-winfs::config`，不引新依赖）：自定义 `key = value` + `[folder "显示名"]` 段格式。
    顶层 `tray`（默认 true）、`state_dir`（默认 `<配置文件目录>/state`）、`cache_mb`（默认 0=不限）；
    每段必填 `id`、`addr`、`path`，可选 `peer`、`dir`、`cache_mb`。`id` 限 `[A-Za-z0-9._-]+`，
    不能是 `.`/`..`、不能以点结尾或使用 Windows 保留设备名（`CON`/`NUL`/`COM1` 等），id 不区分大小写唯一，
    显示名不能重复；相对路径以配置文件所在目录为基准；每文件夹默认状态目录 `<state_dir>/<id>`；
    只支持整行注释（`#`/`;`），值里的 `#` 不当作注释；容 UTF-8 BOM。
    路径按 `stc-winfs::paths` 规范化（转绝对路径、消解 `.`/`..`、忽略大小写）后校验：同步根与状态目录
    不能重复、嵌套或互相包含，同一文件夹的根与状态目录也不能重叠；只做词法归一化，不解析符号链接/junction。
    `--config` 与单文件夹参数（`--addr/--dir/--folder/--path/--label/--expect/--cache-mb`）互斥；
    非法配置在获取单实例锁/挂载前拒绝（旧单文件夹 CLI 也会拒绝根与状态目录重叠）。
  - 多文件夹调度（`stc-mount`）：一个进程、一个托盘、每文件夹一个 worker 线程；每个 worker 独立身份/状态目录、
    独立 SQLite 索引库、独立同步根与 CFAPI 宿主、独立连接和重连循环；同步根注册/连接用共享 `setup_lock`
    串行，暂停/退出标志全局共享。启动时先预加载每个身份、校验索引库并打印各文件夹 DeviceId；
    任一 worker 初始化失败或线程 panic 会置全局 quit 让其它 worker 收尾，最终汇总并以退出码 1 结束。
  - 关键实验与身份策略：同一 DeviceId 同时起两个 `stc-mount` 连同一个 Syncthing，第一条正常、第二条握手
    `failed to fill whole buffer`（官方 Syncthing 拒绝同身份第二连接）。因此多文件夹采用**每文件夹独立
    身份/状态目录**：对端要把每个文件夹的 DeviceId 分别添加为设备，并只共享给对应文件夹；没有改成
    单连接多路复用。同一配置文件内共用状态目录或同步根会在启动前被拒绝。
  - 托盘多文件夹（`stc-winfs::tray`）：新增 `start_multi` / `TrayFolderSpec` 与每文件夹 progress/reconnect
    槽；单文件夹文案和命令 ID 保持兼容（1001 打开、1002 暂停、1003 退出）。多文件夹聚合状态优先级：
    暂停 > 重连中 k/N > 水合 `<显示名>/<文件名> N%` > 空闲，前缀 `[N 个文件夹]`；右键菜单逐文件夹
    「打开 <显示名>」（命令 ID 2000+index），双击打开第一个；Explorer 重启重建图标时保留各文件夹状态。
  - 单实例（`stc-winfs::instance`，Windows 命名互斥量 `CreateMutexW`）：为配置文件、每个 folder ID、
    每个同步根目录和每个状态目录分别取守卫，名称形如 `Local\SyncTClientNext!config!<sha256 前 8 字节>`
    （另有 `folder!` / `root!` / `state!`）。folder 键按小写哈希，config/root/state 键用规范化路径哈希；
    在创建身份/托盘/worker 前获取，进程退出（含崩溃时句柄关闭）自动释放。旧单文件夹 CLI 取
    folder + root + state 守卫；`--config` 取 config + 全部 folder/root/state 守卫。不同配置但 folder ID、
    同步根或状态目录有重叠的实例也会被拒绝，只有都不重叠才能并行；第二实例报
    「已经有一个 SyncTClient Next 实例在运行」并退出。仍只在当前会话命名空间，不跨 Windows 会话。
  - 开机自启/后台（`stc-winfs::autostart`）：`--install-autostart` 写当前用户
    `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 的值 `SyncTClientNext`（REG_SZ）：
    `"<exe>" --config "<绝对配置路径>" --tray --background [--log-file "<绝对日志路径>"]`；要求 `--config` 且有效托盘开启
    （`config.tray || --tray`）。`--uninstall-autostart` 只删该值（不存在也成功），不需要配置或单实例锁；
    只写当前用户 Run，不需要管理员权限，不动其它启动项。`--background` 用 `GetConsoleWindow` +
    `ShowWindow(SW_HIDE)` 隐藏控制台，并把 `IsWindowVisible` 自检结果写进日志；安装成功打印后台日志路径
    （指定 `--log-file` 时先检查可写并写入自启命令）。
  - 后台日志（`stc-winfs::logging`，Windows-only）：`--background` 在解析配置前用 `CreateFileW` 打开追加日志、
    `SetStdHandle` 重定向 stdout/stderr，因此配置错误、守卫冲突、同步根/连接失败和 worker panic 都落盘。
    配置模式默认 `<配置文件绝对路径>.log`，旧 CLI 默认 `<状态目录>\stc-mount.log`，`--log-file` 覆盖；
    默认路径打不开时退回 `%TEMP%\SyncTClientNext.log`。每次启动写带版本/pid/路径的标记；如果已有日志
    ≥5 MiB，先改名为 `<日志>.old`（只保留一份旧日志）再新建；安装自启指定 `--log-file` 时先 `check_writable`。
    控制台自检结果写为 `[后台] 控制台窗口已隐藏`（或没有控制台窗口）。`--log-file` 必须和 `--background`
    （或 `--install-autostart`）一起用；前台运行仍只输出到控制台。
  - 失败收尾：worker 线程闭包用 `catch_unwind` 捕获 panic 并置全局 quit；初始化失败/panic 时其它 worker
    在 100ms 检查点内退出、断开同步根，主线程 join 后关闭托盘并以退出码 1 结束。连接同步根失败路径
    不再调用会删除占位符的 `CfUnregisterSyncRoot`；**失败收尾不自动注销已注册的同步根**（保留给下次启动刷新，
    必要时手工清理）。debug 构建提供 `STC_TEST_FAIL_WORKER` / `STC_TEST_PANIC_WORKER` /
    `STC_TEST_FAIL_CONNECT_WORKER`（注册成功后强制连接失败）故障注入钩子，release 构建不包含。
  - 测试：winfs 从 9 增至 27（库 26：配置解析 7、路径规范化 3、单实例 2、日志 4、托盘 6、CFAPI 4；
    另有 stc-mount 二进制 panic 单测 1）；总计 **92 个测试**（protocol 21、transport 2、identity 3、
    folder 单元 13、loopback 26、winfs 27）。
  - CI：GitHub Actions 从仅 `ubuntu-latest` 改为 `ubuntu-latest` + `windows-latest` 矩阵
    （`fail-fast: false`），两个平台都跑 `cargo clippy --workspace --all-targets -- -D warnings` 和
    `cargo test --workspace`；Windows 专属的 winfs/CFAPI/托盘/互斥/日志/panic 单测进入自动门禁。
    CI runner 只跑单测/静态检查，真实 CFAPI 挂载、托盘交互和登录自启仍需真机验证。
  - 真机验证（Win11 26300、release、官方 Syncthing v2.2.0 loopback、隔离的多文件夹目录，已清理）：
    - 配置生成（对端未起、`--seconds 2`）：两个独立 DeviceId，分别注册并挂上两个同步根，托盘以
      2 个文件夹启动，约 2.5 秒后按 `--seconds` 正常收尾。
    - 两文件夹同步：两个 worker 各自连上（独立身份）；对端 `multi-a.txt` / `multi-b.txt` 建占位符，
      读取后 SHA-256 与对端数据一致；托盘标题 `SyncTClient Next [2 个文件夹] - 空闲`。
    - 全局暂停/恢复（托盘窗口消息 1002）：标题 `[2 个文件夹] - 已暂停同步`；暂停期间在 B 新建
      `blocked-b.txt`，7 秒未上传；恢复后上传并 `[纳管]` 为已水合占位符（属性 `Archive, ReparsePoint`，
      哈希一致）；A 新建 `local-a.txt` 同样上传/纳管/哈希一致。
    - 同配置第二实例：282 ms 内退出，stderr `已经有一个 SyncTClient Next 实例在运行
      （Local\SyncTClientNext!config!f267ffab9c5bc7af）`；第一个实例继续运行、标题不变。
    - 双 worker 重连：停掉 Syncthing 后标题 `[2 个文件夹] - 重连中 2/2`；重启后两个 worker 均
      `[重连] 已重新连接对端`，启动对账分别恢复 44 B / 39 B 水合账本，新远端文件
      `after-multi-recon.txt` 占位符与哈希一致。
    - 托盘退出 168 ms；输出每文件夹摘要与聚合「本次运行结束：2 个文件夹，占位符 3 个，水合 3 次，…
      应答 2 次块请求，发出 2 次 IndexUpdate」。
    - 旧单文件夹 CLI 回归（同一状态目录/同步根、`--seconds 8`）：连接、恢复 39 B 水合账本、读取哈希一致、
      旧格式摘要正常退出。
    - 自启：安装后 `reg query` 看到 `SyncTClientNext` 值及上述命令；卸载退出 0，值被删除；测试前该值不存在。
    - 后台日志：release `--background`（tray=true、peer 未起、`--seconds 3`）把启动标记、DeviceId、托盘、
      同步根、连接失败和结束摘要全部写入默认 `<配置>.log`，父进程重定向的 stdout/stderr 为空；缺失配置
      在后台退出码 1 且日志含读配置失败、控制台无输出；`--log-file` 覆盖生效（默认日志未创建）；旧 CLI
      后台日志写 `<状态目录>\stc-mount.log`；默认日志路径不可写时退回 `%TEMP%\SyncTClientNext.log`；
      `--log-file` 不带 `--background` 被退出码 2 拒绝；自启安装带/不带 `--log-file` 分别写入对应命令并
      打印日志路径，卸载后值移除。
    - 故障注入收尾（debug 构建；注入前延迟 800ms 让 A 先挂载、`--seconds 30`）：B worker panic 时约 3.4s
      退出码 1，日志含 panic、`文件夹 [FailPanicB] 失败：工作线程 panic`、A 的同步根断开与摘要；B 初始化
      失败时约 3.2s 退出码 1，日志含注入错误、A 的断开与摘要。两次都只有 A 的同步根保留（未自动注销），
      随后手工注销并清理目录。
    - 日志轮转与安装校验：预置 5 MiB+100 B 的旧日志和旧 `.old`，后台启动后旧日志改名为 `.old`
      （5,242,980 B），新日志首行 `[日志] 旧日志已轮转到 ...old` 并正常记录启动/挂载/退出；自启安装
      指定 `--log-file` 但父路径不可创建时退出 1、报创建日志目录失败，且注册表未写入（前后均 absent）。
    - 模拟自启命令与隐藏控制台：读取 Run 注册表里安装的完整命令（release、tray=true、peer 未起），用
      `CreateProcessW` + `CREATE_NEW_CONSOLE` 启动；日志写入 `[后台] 控制台窗口已隐藏`（进程内
      `GetConsoleWindow` + `ShowWindow` + `IsWindowVisible` 自检），托盘窗口出现，发送 `WM_COMMAND 1003`
      后正常退出并记录挂载/断开/摘要；随后卸载自启、注销根并清理目录（真实注销/登录未测试）。
    - 连接失败注入（debug，`STC_TEST_FAIL_CONNECT_WORKER=...B`，`--seconds 30`）：A 先挂载；B 完成 WinRT
      注册后注入连接失败，约 3.8s 退出码 1，日志含 `连接同步根失败：测试注入`、A 断开与摘要；A/B 两个
      同步根都保持注册（确认不再调用会删占位符的注销），随后手工注销并清理。
    - 校验加固：`id = ..`、`id = CON`、大小写重复 id、嵌套同步根、大小写 + `..` 重复同步根、
      根/状态目录重叠配置都在挂载前被拒绝（退出码 1，无同步根/目录残留）；旧单文件夹 CLI 的根 == 状态目录
      同样被拒绝，peer 未起时 `--seconds 2` 的旧 CLI 注册/挂载/退出正常。
    - 跨配置守卫：实例 A 运行时，B（不同配置/folder ID、同同步根）被 `root!` 守卫拒绝，C（同状态目录）被
      `state!` 守卫拒绝，D（folder ID 仅大小写不同）被 `folder!` 守卫拒绝；A 保持运行、注册表中只剩 A 的
      同步根，B/C/D 未创建目录；停止 A 后已注销 A 的根并清理目录。
  - 限制：见下「里程碑 8 还没补的」。
- [ ] 9. 之后：发现 / 中继 / QUIC、其他平台、完整图形界面

## 里程碑 5 还没补的

- 多条 `FETCH_DATA` 仍按文件串行：2026-12-29 已评估跨文件并发，**未采用**——4×256 MiB 总吞吐没有提升
  （8.69 s/117.8 → 8.42 s/121.6，噪声量级），首/平均延迟反而变差（2.54/4.89/6.92/8.69 s → 全部 ~8.3–8.4 s）；
  单连接吞吐已是瓶颈。若要做公平性/混合大小场景的调度需另设计优先级并验证；详见 `docs/PERF.md`

## 里程碑 6 还没补的

- 托盘：单托盘/单文件夹聚合；开机自启与独立设置界面；真实鼠标右键/双击交互的自动化测试；
  真正重启 Explorer 的端到端验证（当前用 `TaskbarCreated` 广播模拟）。
- 暂停期间对端发来的块请求（我们要给对方供块）也会延后，恢复后按队列处理；长时间暂停时对端可能重试，
  尚未专门验证。

## 里程碑 7 还没补的

- 断线重连目前只在 `stc-mount` 里；重连循环缺自动化测试（真机手工验证）。`stc-sync`（控制台同步命令）
  断线仍退出。
- DNS 解析与地址解析没有单独超时；TCP 连接使用 5 秒总预算（或 `--seconds` 剩余时间），TLS/Hello 握手用
  剩余预算作为单次读写超时（不是严格总墙钟上限，多轮握手可能略超）。
- 重连期间如果用户读占位符，请求会排队等连接恢复；超过平台超时会被取消（未专门验证长时间断开场景）。
- 配置化、多文件夹、开机自启、单实例保护已在里程碑 8 完成（见下）。

## 里程碑 8 还没补的

- 多文件夹采用**每文件夹独立 DeviceId**：对端要为每个文件夹分别添加设备并共享，客户端也会出现多个设备；
  还没有单连接多路复用或单身份多文件夹。
- 配置没有热重载，修改后需重启进程；格式只支持顶层 `tray/state_dir/cache_mb` 与每文件夹
  `id/addr/path/peer/dir/cache_mb`，不支持行内注释或每文件夹单独的暂停/认证设置。
- 暂停/恢复是全局的，不能只暂停某一个文件夹；多文件夹只验证了 2 个文件夹、小文件、本机回环
  （Syncthing loopback），未做并发性能基准（不能据此推断吞吐/公平性）。
- 单实例锁只在当前会话的 `Local\` 命名空间，按规范化后的配置路径、folder ID（不分大小写）、同步根目录和
  状态目录哈希区分；不阻止同一配置在另一 Windows 会话中运行，也不做跨用户全局锁。
- 路径比较和守卫键只做词法归一化，不解析符号链接、junction 或 8.3 短路径；通过链接/别名让不同路径指向
  同一物理目录仍可能绕过重复校验与单实例保护。
- 开机自启只支持当前用户 `HKCU\...\Run`，没有系统服务、管理员级/所有用户自启；移动 exe 或配置文件后
  需要重新安装；安装时只解析配置、检查托盘选项和显式 `--log-file` 可写性，不检查目录是否存在/身份，
  也不启动进程，卸载不停止正在运行的实例。
- 后台日志在启动时按 5 MiB 轮转到 `.old`（只保留一份旧日志，运行中不轮转）；真正的 Windows 注销/登录
  触发未测试，当前用 Run 注册表中的完整命令模拟启动并做进程内窗口隐藏自检，未做真实桌面目视验证。
  `--log-file` 只用于后台模式或写入自启命令，前台仍只写控制台。
- 托盘的多文件夹「打开 <显示名>」菜单项没有做真实鼠标点击/打开目录自动化验证；暂停/恢复/退出/重连和
  聚合状态用托盘隐藏窗口消息与标题验证（与菜单共用 `WM_COMMAND` 处理函数）。真实鼠标右键/双击与
  真正重启 Explorer 的端到端验证仍缺。
- 部分失败时**不自动注销已注册的同步根**（注销会删除占位符），保留给下次启动刷新，必要时需手工注销；
  debug 构建的故障注入覆盖挂载前初始化失败/panic 与注册后连接同步根失败，release 不含钩子；未覆盖真实
  CFAPI 返回错误或挂载后运行中 panic。
- 重连循环与多文件夹调度仍主要在 `stc-mount` 二进制内，缺自动化 E2E；Windows CI 只跑 clippy 和单测，
  真实 CFAPI 挂载、托盘交互、登录自启仍需真机验证；`stc-sync` 断线仍退出。
- 旧客户端数据、旧同步根与既有 `stc-cloud` 文件夹未迁移/未改动；多文件夹配置需要用户自行配对设备。
