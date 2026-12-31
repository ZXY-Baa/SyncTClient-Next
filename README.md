# SyncTClient Next

SyncTClient 的跨平台下一代：一个自己实现 BEP 的 Syncthing 扩展客户端。

> 状态：早期开发。已有协议原语、设备身份、握手、双向同步（`stc-sync`），以及 Windows 上的
> Cloud Files 占位符 + 按需取回 + 最小托盘 + 配置化多文件夹 + 开机自启（`stc-mount`）。
> 对官方 Syncthing v2.2.0 实测。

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

### 多文件夹与配置文件（`--config`）

多文件夹用一个配置文件描述，启动后由**一个进程**管理所有文件夹和**一个托盘**：

```text
# 顶层配置必须写在第一个 [folder] 之前；注释只能整行写（# 或 ;）
tray = true
state_dir = D:\SyncTClientNext\state
cache_mb = 100

[folder "文档"]
# Syncthing 文件夹 ID；只能英文字母、数字、点、下划线和连字符
id = docs
addr = 127.0.0.1:22000
path = D:\Sync\文档
# 可选：固定对端 DeviceId
# peer = <DeviceId>
# 可选：覆盖顶层 state_dir，给这个文件夹独立身份/状态目录
# dir = D:\SyncTClientNext\docs-state
# 可选：覆盖顶层缓存上限（MiB）
# cache_mb = 200

[folder "照片"]
id = photos
addr = 127.0.0.1:22000
path = D:\Sync\照片
```

```powershell
cargo run -p stc-winfs --bin stc-mount -- --config D:\SyncTClientNext\config.conf `
  [--seconds 60] [--tray] [--background]
```

- 每个文件夹默认用独立身份/状态目录 `<state_dir>\<id>`（也可用 `dir` 单独指定）。不同文件夹会作为
  **不同的本机 DeviceId** 出现；启动时会打印每个文件夹的 DeviceId，需要在 Syncthing 对端把对应
  DeviceId 添加为设备，并只共享给该文件夹。实测官方 Syncthing 会拒绝同一 DeviceId 的第二条连接，
  所以不能把同一个身份目录分给多个文件夹（`stc-mount` 也会拒绝重复状态目录）。
- 相对路径以配置文件所在目录为基准；每个 `[folder "显示名"]` 必须有唯一的 `id` 和显示名。
- 文件夹 `id` 不区分大小写唯一；只能包含字母、数字、点、下划线和连字符，不能是 `.`/`..`、不能以点结尾，
  也不能是 Windows 保留设备名（如 `CON`、`NUL`、`COM1`）。
- 同步根目录与状态目录必须彼此分离：各文件夹的根目录不能重复或互相嵌套；状态目录不能重复或嵌套，也不能
  位于任何同步根内（反之亦然）。路径比较会忽略大小写并消解 `.`/`..`；不解析符号链接/junction，注意不要
  用链接把不同路径指向同一目录。
- 配置文件模式默认显示托盘；`tray = false` 可关闭，`--tray` 强制开启。顶层 `cache_mb` 是所有文件夹的
  默认缓存上限。`--config` 不能和 `--addr/--dir/--folder/--path/--label/--expect/--cache-mb` 混用。
- 单实例：同一配置文件、同一文件夹 ID（不区分大小写）、同一同步根目录或同一状态目录都只能被一个进程使用。
  第二个实例会在创建托盘/连接前报「已经有一个 SyncTClient Next 实例在运行」并退出；不同配置且文件夹 ID、
  同步根目录、状态目录都不重叠的进程可以并存。

### 开机自启与后台运行

```powershell
# 安装（需要 --config；配置文件里的 tray 要为 true，或同时给 --tray）
stc-mount --config D:\SyncTClientNext\config.conf --install-autostart
# 可选：指定固定日志文件（同时写进自启命令）
stc-mount --config D:\SyncTClientNext\config.conf --install-autostart `
  --log-file D:\SyncTClientNext\logs\sync.log
# 卸载（不需要配置文件）
stc-mount --uninstall-autostart
```

- 写入当前用户 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下的 `SyncTClientNext`，命令形如
  `"<stc-mount.exe>" --config "<配置文件>" --tray --background [--log-file "<日志>"]`；不需要管理员权限，
  卸载只删除这一项。安装成功后会打印后台日志路径；显式指定 `--log-file` 时安装前会先检查路径可写，
  不可写则拒绝安装且不改注册表。
- `--background` 启动时隐藏控制台，并把 stdout/stderr 追加到日志文件：配置模式默认
  `<配置文件绝对路径>.log`（如 `config.conf.log`），旧单文件夹 CLI 默认 `<状态目录>\stc-mount.log`；
  `--log-file <文件>` 可覆盖（需要和 `--background` 一起用；`--install-autostart --log-file ...` 会把它
  写进自启命令）。默认日志路径打不开时会回退到 `%TEMP%\SyncTClientNext.log`；每次启动先写一行带版本、
  pid 和日志路径的启动标记，并记录控制台自检结果（`[后台] 控制台窗口已隐藏` / `当前进程没有控制台窗口`）。
  单次运行内日志追加写入；启动时如果已有日志达到 **5 MiB**，会先轮转为 `<日志>.old`（只保留一份旧日志）。
  前台运行（不加 `--background`）仍只输出到控制台。
- 多文件夹里某个 worker 初始化失败、连接同步根失败或线程 panic 时，会置全局退出标志：其它 worker 断开
  同步根、托盘关闭、进程以退出码 1 结束，失败原因写入日志。**不会自动注销同步根**——`CfUnregisterSyncRoot`
  会删除占位符；已注册的根保留到下次启动刷新。移动了 exe 或配置文件后需要重新 `--install-autostart`。

`stc-mount` 用 WinRT 的 `StorageProviderSyncRootManager.Register` 注册同步根
（ID 形如 `SyncTClientNext!<SID>!<folder>`）。成功后 Explorer 里会有导航栏节点、云状态图标，以及
「始终保留在此设备上」「释放空间」两个标准右键；WinRT 注册失败才退回 `CfRegisterSyncRoot`
（只有占位符/水合，没有 Explorer 集成）。「释放空间」只是把文件标成 `UNPINNED`——真正脱水由引擎
看到「已水合 + UNPINNED」之后做（先过驱逐证明；watcher 发现属性变化，5 秒兜底扫盘）。反过来，点了「始终保留」的占位符会主动 `CfHydratePlaceholder` 拉内容。

### 托盘与暂停（`--tray`）

单文件夹 CLI 加 `--tray` 会显示系统托盘图标（不加则保持纯控制台）；配置文件模式默认显示（见上）：

- 双击图标打开第一个文件夹；右键菜单有当前状态、**暂停/恢复同步**、打开文件夹（多文件夹时每项为「打开 <显示名>」）、退出。
- tooltip 单文件夹显示空闲 / 水合进度（`水合 <文件名> <百分比>`，按文件已水合字节计算）/ `已暂停同步` / `重连中`
  （优先级：已暂停 > 重连中 > 水合 > 空闲）。多文件夹聚合显示 `[N 个文件夹] - 空闲`、`已暂停同步`、
  `重连中 k/N` 或 `水合 <显示名>/<文件名> <百分比>`。
- **暂停的语义**：停止后台同步——扫描、上传与纳管、对端索引处理（新建/更新占位符）、固定水合、
  驱逐；暂停期间对端新索引先存着，恢复后补处理。**读取占位符不受暂停影响**：已经开始的读和暂停后
  新发起的按需水合都会继续从对端取块，不会把资源管理器挂住。
- 托盘「退出」会通知引擎收尾（中止正在进行的读请求、断开连接、保留同步根注册）并清理图标。
- 对端断开或连不上时进程和托盘保持运行并自动重连；tooltip 单文件夹显示 `重连中`、多文件夹显示
  `重连中 k/N`，全部恢复后回到空闲/进度。多文件夹里每个文件夹独立重连，互不阻塞。
- Explorer 重启后，托盘收到系统广播的 `TaskbarCreated` 会自动把图标加回来，暂停状态和水合进度保持。
- 当前限制：多文件夹仍是每个文件夹独立 DeviceId（对端要分别配对）；没有完整设置界面、配置热重载或
  暂停单个文件夹；开机自启只支持当前用户 `HKCU` Run（已用 Run 注册表中的完整命令模拟启动，验证了后台
  日志、托盘、退出和进程内窗口隐藏自检；尚未做真实注销/登录），后台日志启动时按 5 MiB 轮转到 `.old`；
  一个进程一个托盘、单实例按配置文件、文件夹 ID、同步根和状态目录的规范化哈希隔离；路径比较不解析
  符号链接/junction。

## 许可证

Apache-2.0
