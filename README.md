# SyncTClient Next

SyncTClient 的跨平台下一代：一个自己实现 BEP 的 Syncthing 扩展客户端。

> 状态：设计阶段，还没有可运行的代码。

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — 逻辑结构、边界、不变量
- [docs/SCOPE.md](docs/SCOPE.md) — v0.1 范围与里程碑

```
crates/
  stc-protocol/   BEP 的纯逻辑原语：设备 ID、版本向量、块列表、消息与线格式
  stc-identity/   设备证书与 BEP 的 TLS 配置
  stc-transport/  TCP + TLS + Hello + ClusterConfig
```

## 许可证

Apache-2.0