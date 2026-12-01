# npipe 代理工具测试套件

用于对 npipe 内网穿透工具进行端到端功能验证，支持四种隧道类型：

| 类型     | 说明                                     |
|--------|----------------------------------------|
| TCP    | 端口转发，原始 TCP 数据透传                       |
| UDP    | UDP 数据包转发                              |
| SOCKS5 | SOCKS5 代理协议（支持无认证 / 用户名密码认证，TCP+UDP） |
| HTTP   | HTTP 代理（CONNECT 隧道）                    |

---

## 环境要求

- Python 3.10+
- pip 安装依赖：

```bash
pip install -r requirements.txt
```

---

## 快速开始

### 0. 传输与转发冒烟测试

这个测试会自动启动一个临时 `np_server`，使用临时 SQLite 数据库，通过 Admin API 创建两个用户和两条 TCP 隧道，再启动两个独立的 `np_client`。除登录和传输协商外，还会校验多隧道并发回显及空闲等待后的再次传输，每次用例共校验 5 MiB 负载。它不会使用或修改项目根目录的 `data.db`。

```bash
# 在 npipe 项目根目录
cargo build -p np_server -p np_client
python tests/transport_smoke.py
```

如果还没有 debug 二进制，可以让脚本自动构建：

```bash
python tests/transport_smoke.py --build
```

可选择传输协议、证书验证及连接池模式：

```bash
python tests/transport_smoke.py --transport kcp
python tests/transport_smoke.py --transport ws --tls
python tests/transport_smoke.py --transport quic
python tests/transport_smoke.py --max-connections 0 --min-connections 0
```

`--tls` 会创建临时根 CA 和独立签发的服务器证书，并开启客户端对服务端证书的验证；QUIC 自动启用 TLS，需要系统中有 `openssl`。`--min-connections` 默认为 `2`；再次传输前默认空闲等待 `13` 秒，覆盖客户端和服务端的回收周期。使用 `--keep-temp` 可以保留数据库、配置及日志。连接失败、慢写、半帧写入取消、会话隔离、路径关闭同步和协议兼容回归由 `cargo test --workspace --locked` 覆盖。

服务端安全与并发回归：先执行 `cargo build -p np_server --locked`，再运行 `python3 tests/server_hardening_test.py`。脚本只使用临时 SQLite 数据库和本机端口，覆盖并发隧道增删改、监听冲突及停用、禁用隧道双向拦截、更换接收端后的出口回包归属、认证与半包超时、异常协议序号后的在线状态清理，以及伪造代理头无法绕过登录限速。数据库不可用时的清理、限速过期回收和容量上限另由 Rust 单元测试覆盖。

转发路径故障注入回归：每个客户端经由本地 TCP 中继连接服务端，在代理流持续传输时切断承载它的那条转发连接，分别切入口端和出口端客户端。要求用户侧和目标侧连接都在 10 秒内关闭，已收到的数据必须是发送数据的连续前缀（不能跳过字节继续传输），服务端必须自己终止该路径上的会话而不是迁移到其它连接，之后新连接照常可用。只支持经 TCP 承载的协议（`tcp`、`ws`）。`--bulk` 让发送端不限速，切断时入口端流控窗口是满的。

```bash
cargo build -p np_server -p np_client
python3 tests/forward_path_fault_test.py
python3 tests/forward_path_fault_test.py --transport ws --rounds 5
python3 tests/forward_path_fault_test.py --bulk
```

玩家离线回归：在两个客户端之间打开多条空闲的代理连接，通过 Admin API 把其中一端踢下线，要求另一端的会话在 5 秒内全部关闭（踢入口端时检查出口端到目标的连接，踢出口端时检查入口端的用户连接），被踢的客户端重新登录后新连接照常可用。空闲连接没有流量，只能靠服务端通知另一端。踢出口端时还会额外打开一条目标端不读数据的会话，让入口端读取阻塞在流控上，检查断开消息仍能送达。默认依次覆盖 `tcp`、`kcp`、`ws`、`quic`，`--max-connections 0` 测试单连接模式。

```bash
cargo build -p np_server -p np_client
python3 tests/offline_peer_test.py
python3 tests/offline_peer_test.py --transports kcp quic --max-connections 0
```

账号一致性与停服流量回归同样使用临时 SQLite 数据库：

```bash
python3 tests/account_consistency_test.py
python3 tests/traffic_shutdown_test.py
```

前者验证并发创建、改名只有一个成功者及数据库唯一约束；后者验证 SIGTERM 后内存流量准确写入用户累计值和小时统计，并覆盖无流量及无监听配置的退出。代理握手超时、HTTP/SOCKS5 合包数据、固定隧道目标校验、异常 UDP 消息与流控额度回收由 `cargo test --workspace` 覆盖。

隧道限速回归：给出口端用户设置默认限速后不带限速创建一条客户端到客户端的隧道，检查隧道继承了默认值、修改用户默认值不影响已有隧道；再建一条两端都在服务端的隧道。分别在目标端和用户端测上行、下行速度，要求接近限速值；最后在传输中修改隧道限速，要求同一连接不中断并按新速率传输。`--client-bin` 指向不支持限速的旧版客户端时加 `--warmup-mib 5`：旧客户端只靠服务端推迟流控确认来限速，每个会话的第一个 4 MiB 窗口不受限。

```bash
cargo build -p np_server -p np_client
python3 tests/bandwidth_limit_test.py
python3 tests/bandwidth_limit_test.py --transport kcp --limit-kib 1024
```

### 0.2 管理后台列表查询接口测试

在隔离的临时 SQLite 与 loopback 端口上启动 `np_server`，覆盖用户/隧道列表的全量搜索、筛选、分页、权限隔离与 `query_version` 兼容。不会使用或修改项目根目录的 `data.db`。

```bash
cargo build -p np_server
python tests/admin_list_query_test.py

# 若还没有 debug 二进制
python tests/admin_list_query_test.py --build
```

### 0.1 代理多连接压力测试

自动启动临时 `np_server` + `np_client` + TCP Echo Server，创建 TCP 隧道，并发连接进行回显验证和压力统计。

```bash
# 基本用法（自动构建二进制）
python tests/proxy_stress.py --build

# 自定义参数
python tests/proxy_stress.py --build \
  --max-connections 8 \
  --concurrency 50 \
  --rounds 20 \
  --payload-size 16384

# 保留临时文件以便排查
python tests/proxy_stress.py --build --keep-temp
```

参数说明：

| 参数                    | 默认值  | 说明                          |
|-----------------------|------|-----------------------------|
| `--max-connections`   | 4    | transport 连接池大小              |
| `--concurrency`       | 20   | 每轮并发连接数                     |
| `--rounds`            | 10   | 测试轮次                        |
| `--payload-size`      | 4096 | 每次请求发送的数据量（字节）              |
| `--idle-timeout-secs` | 30   | transport 空闲超时               |
| `--keep-temp`         | -    | 保留临时日志和数据库                   |

测试输出包含吞吐量、延迟分位数（p50/p95/p99）和成功率。失败率超过 5% 会判定为测试失败。

### 1. 确保 npipe 服务端已启动

```bash
# 在 npipe 项目根目录
cargo run --bin np_server
```

### 2. 确保至少一个 np_client 已连接

客户端需登录到服务端，兼作 sender（入口）和 receiver（出口）。

单连接模式：

```bash
cargo run --bin np_client -- run \
  --server tcp://127.0.0.1:8118 \
  --username user1 \
  --password pass123 \
  --transport-max-connections 0
```

多连接/多流模式：

```bash
cargo run --bin np_client -- run \
  --server tcp://127.0.0.1:8118 \
  --username user1 \
  --password pass123 \
  --transport-max-connections 4 \
  --transport-idle-timeout-secs 60
```

> 服务端 `transport_max_connections_per_player` 和客户端 `--transport-max-connections` 任意一侧为 `0` 时都会保持单连接模式；两侧都大于 `0` 时最终使用较小值。QUIC 使用同一条 QUIC 连接上的多 stream，TCP/KCP/WebSocket 使用多条转发连接。

### 3. 根据实际情况修改 `test_config.json`

重点字段：

| 字段                         | 说明                                    |
|----------------------------|---------------------------------------|
| `admin.url`                | np_server 的 Web API 地址                |
| `admin.username/password`  | 管理员账号（对应 config.json 中的 web_username/web_password） |
| `players.sender_id`        | 入口端客户端的玩家 ID（在管理界面可查）               |
| `players.receiver_id`      | 出口端客户端的玩家 ID                         |
| `tunnels.*.inlet_port`     | 各类型隧道的本地监听端口                         |
| `test.create_tunnels`      | `true` = 自动通过 API 创建测试隧道               |
| `test.cleanup_after_test`  | `true` = 测试后自动删除创建的隧道                 |

### 4. 运行测试

```bash
# 在 tests/ 目录下
cd tests

# 运行全部测试
python proxy_tester.py

# 只测试 TCP 和 SOCKS5
python proxy_tester.py --type tcp socks5

# 使用已有隧道（不自动创建）
python proxy_tester.py --no-create

# 测试后不清理隧道
python proxy_tester.py --no-cleanup

# 指定配置文件
python proxy_tester.py -c /path/to/config.json

# 详细日志
python proxy_tester.py -v
```

---

## 测试原理

```
测试脚本
  ├── 启动本地 TCP Echo Server（19001 端口）
  ├── 启动本地 UDP Echo Server（19002 端口）
  ├── 通过 Admin API 创建测试隧道
  │
  ├── TCP 测试
  │     客户端 → inlet(19101) → [npipe隧道] → outlet → Echo(19001)
  │     验证：发送随机数据，收到相同数据
  │
  ├── UDP 测试
  │     客户端 → inlet(19102) → [npipe隧道] → outlet → Echo(19002)
  │     验证：发送随机数据包，收到相同数据包
  │
  ├── SOCKS5 测试
  │     客户端 → SOCKS5握手 → inlet(19103) → [npipe隧道] → outlet → Echo(19001)
  │     验证：完整 SOCKS5 协商 + 数据回显
  │
  └── HTTP 代理测试
        客户端 → CONNECT请求 → inlet(19104) → [npipe隧道] → outlet → Echo(19001)
        验证：HTTP/1.1 CONNECT 200 + 数据回显
```

---

## 文件说明

| 文件                | 作用                        |
|-------------------|---------------------------|
| `proxy_tester.py` | 主入口，CLI 参数处理 + 测试编排        |
| `test_config.json`| 测试配置（端口、账号、超时等）           |
| `echo_server.py`  | 本地 TCP/UDP 回显服务器           |
| `admin_api.py`    | npipe Admin REST API 客户端   |
| `transport_smoke.py` | 双客户端、多隧道回显，验证传输协商、TLS 与连接池模式 |
| `proxy_stress.py` | 代理多连接压力测试（自动启动全套环境）    |
| `account_consistency_test.py` | 隔离服务器上的账号并发与用户名唯一约束 |
| `traffic_shutdown_test.py` | 正常停服时流量持久化及退出行为 |
| `bandwidth_limit_test.py` | 隧道限速：默认值继承、上下行速率、运行中修改 |
| `tester_tcp.py`   | TCP 隧道测试逻辑                 |
| `tester_udp.py`   | UDP 隧道测试逻辑                 |
| `tester_socks5.py`| SOCKS5 代理测试逻辑（手动实现协议握手）   |
| `tester_http.py`  | HTTP 代理测试逻辑（CONNECT + 普通代理）|
| `requirements.txt`| Python 依赖                  |

---

## 常见问题

**Q: `Admin API 连接失败`**  
A: 确认 np_server 已启动，`admin.url` 和账号密码与 `config.json` 中一致。

**Q: 隧道创建成功但测试超时**  
A: 入口在 np_client 一侧监听，需确认 `sender_id` 对应的客户端已连接并在线。可在 npipe-admin 管理界面查看玩家在线状态。

**Q: UDP 测试偶尔失败**  
A: UDP 本身不保证可靠，测试会自动重试 5 次。若持续失败，适当增大 `test.timeout`。

**Q: SOCKS5 认证失败**  
A: 检查 `tunnels.socks5.username/password` 是否与隧道配置一致（留空表示不认证）。
