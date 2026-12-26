# SyncTClient Next

SyncTClient 的跨平台下一代：一个自己实现 BEP 的 Syncthing 扩展客户端。

> 状态：早期开发。已有协议原语、设备身份、握手与基本的双向同步；对官方 Syncthing v2.2.0
> 实测走通 TLS → Hello → ClusterConfig。

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — 逻辑结构、边界、不变量
- [docs/SCOPE.md](docs/SCOPE.md) — v0.1 范围与里程碑

```
crates/
  stc-protocol/   BEP 的纯逻辑原语：设备 ID、版本向量、块列表、消息与线格式
  stc-identity/   设备证书与 BEP 的 TLS 配置
  stc-transport/  TCP + TLS + Hello + ClusterConfig
```

## 试一下握手

```powershell
cargo run -p stc-transport --bin stc-hello -- 127.0.0.1:22000 --dir <身份目录> [--expect <DeviceId>]
```

## 许可证

Apache-2.0