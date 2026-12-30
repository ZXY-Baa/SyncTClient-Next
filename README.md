# SyncTClient Next

SyncTClient 的跨平台下一代：一个自己实现 BEP 的 Syncthing 扩展客户端。

> 状态：早期开发。已有协议原语、设备身份、握手、双向同步（`stc-sync`），以及 Windows 上的
> Cloud Files 占位符 + 按需取回 + 最小托盘（`stc-mount`）。对官方 Syncthing v2.2.0 实测。

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — 逻辑结构、边界、不变量
- [docs/SCOPE.md](docs/SCOPE.md) — v0.1 范围与里程碑
- [docs/PERF.md](docs/PERF.md) — 性能基线（占位符水合 / eager 下载）

```
crates/
  stc-protocol/   BEP 的纯逻辑原语：设备 ID、版本向量、块列表、消息与线格式
  stc-identity/   设备证书与 BEP 的 TLS 配置
  stc-transport/  TCP + TLS + Hello + ClusterConfig
  stc-folder/     同步引擎：扫描、索引、拉取/校验、占位符水合与缓存
  stc-winfs/      Windows Cloud Files 适配器、托盘、`stc-mount` 入口
```

## 试一下握手

```powershell
cargo run -p stc-transport --bin stc-hello -- 127.0.0.1:22000 --dir <身份目录> [--expect <DeviceId>]
```

## 试一下双向同步（stc-sync）

```powershell
cargo run -p stc-folder --bin stc-sync -- --addr 127.0.0.1:22000 --dir <身份目录> `
  --folder <文件夹ID> --path <本地目录> --seconds 20
```

## 试一下占位符（stc-mount，仅 Windows）

```powershell
cargo run -p stc-winfs --bin stc-mount -- --addr 127.0.0.1:22000 --dir <身份目录> `
  --folder <文件夹ID> --path <本地目录> --seconds 60 [--cache-mb 100] [--tray]
```

挂上之后窗口里的文件是占位符（`Offline` / `RecallOnDataAccess` 属性）；第一次读它才向对端
`Request` 块，校验后 `CfExecute(TRANSFER_DATA)` 交给 Windows。

在挂载目录里**新建/修改**的文件，等对端确认收到这个版本后会纳管为**已水合占位符**：内容继续留在本地、
默认不释放；想省空间时用「释放空间」或设 `--cache-mb`。占位符在 Explorer 里改名/移动也会跟着同步
（FileIdentity 会更新为当前相对路径；未完整水合的占位符不会被扫描读取）。

`--cache-mb N` 设缓存上限：超了就从最久没水合的开始脱水（先过驱逐证明）。`stc-pin <路径> pin|unpin|status`
用来设/查「始终保留」——固定住的文件不会被驱逐。同步根的注册跨重启保留，退出只断开连接。

小范围读取会利用 Windows 给的 `OptionalFileOffset/OptionalLength` 提示，在同一个水合回调里把后续
最多 2 MiB 的整块提前取回来（跳过已水合的块）；范围较大或连续顺序读时不预取，避免和已经排队的
required 回调重叠。预取失败或取消不会影响已经完成的那次读取。

`stc-mount` 是常驻进程：首次连不上或连接断开会保持同步根和托盘，按 1/2/4/8/15 秒退避自动重连
（连接稳定 30 秒后重置退避）；每次重连重新加载索引，并用 ON_DISK 区间恢复水合账本。`--seconds N`
是挂载后整个运行阶段的时限（包含重连等待），不给或给 0 就一直跑；用托盘「退出」或 Ctrl+C 结束。

`stc-mount` 用 WinRT 的 `StorageProviderSyncRootManager.Register` 注册同步根
（ID 形如 `SyncTClientNext!<SID>!<folder>`）。成功后 Explorer 里会有导航栏节点、云状态图标，以及
「始终保留在此设备上」「释放空间」两个标准右键；WinRT 注册失败才退回 `CfRegisterSyncRoot`
（只有占位符/水合，没有 Explorer 集成）。「释放空间」只是把文件标成 `UNPINNED`——真正脱水由引擎
看到「已水合 + UNPINNED」之后做（先过驱逐证明；watcher 发现属性变化，5 秒兜底扫盘）。反过来，点了「始终保留」的占位符会主动 `CfHydratePlaceholder` 拉内容。

### 托盘与暂停（`--tray`）

加 `--tray` 会显示一个系统托盘图标（不加则保持纯控制台）：

- 双击图标打开同步文件夹；右键菜单有当前状态、**暂停/恢复同步**、打开同步文件夹、退出。
- tooltip 显示空闲 / 水合进度（`水合 <文件名> <百分比>`，按文件已水合字节计算）/ `已暂停同步` / `重连中`
  （优先级：已暂停 > 重连中 > 水合 > 空闲）。
- **暂停的语义**：停止后台同步——扫描、上传与纳管、对端索引处理（新建/更新占位符）、固定水合、
  驱逐；暂停期间对端新索引先存着，恢复后补处理。**读取占位符不受暂停影响**：已经开始的读和暂停后
  新发起的按需水合都会继续从对端取块，不会把资源管理器挂住。
- 托盘「退出」会通知引擎收尾（中止正在进行的读请求、断开连接、保留同步根注册）并清理图标。
- 对端断开或连不上时进程和托盘保持运行并自动重连；tooltip 显示 `重连中`，恢复后回到空闲/进度。
- Explorer 重启后，托盘收到系统广播的 `TaskbarCreated` 会自动把图标加回来，暂停状态和水合进度保持。
- 当前限制：一个进程只支持单文件夹托盘，没有独立设置界面或开机自启。

## 许可证

Apache-2.0
