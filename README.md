# dashplay-rust

**纯 Rust 编写的无线 CarPlay 浏览器投屏接收端，首期专为「中兴 F50（MU300 / OpenWrt 25.12）+ 特斯拉车机浏览器」深度优化，同时通过 5 大 Trait 抽象留足多车型与多硬件扩展空间。**

## 中兴 F50 真机实测效率对比

| 指标 | Java 21 JRE + Python 方案 | **dashplay-rust（v0.2.0 实测）** |
| :--- | :--- | :--- |
| **二进制 / 运行时体积** | ~225 MB（Temurin JRE + Python） | **3.4 MB**（单文件静态 musl 二进制，零外部依赖） |
| **F50 常驻内存（VmRSS）** | ~200–380 MB（含 JVM GC 开销） | **2.9 MB（2,976 kB）** |
| **冷启动到全部服务就绪** | ~15–40 秒 | **~2 秒**（含 Marlin3 硬件蓝牙初始化与 `hci0` 上电） |
| **无线 CarPlay 协议栈** | Kotlin/JVM + Python `bt-bridge` | **100% 纯 Rust**（SRP-6a / HAP / MFiSAP / ChaCha20 / iAP2 / BlueZ D-Bus / mDNS / TLS） |

## 核心特性

- **完整纯 Rust CarPlay 协议栈**：
  - mDNS `_airplay._tcp` 广播、AirPlay RTSP `:7000`、SRP-6a (`Pair-Setup`)、X25519+Ed25519 (`Pair-Verify`)、MFiSAP (`/auth-setup`)、ChaCha20-Poly1305 加密控制与事件通道、NTP 时钟同步、128 字节 `ScreenStream` ChaCha20 解密与 Annex-B 原地转换、HID 2 指多点触控、`LagGate` IDR 关键帧恢复。
  - 纯 Rust 蓝牙 iAP2 链路层 (`0xFF5A`) + CSM (`0x4040`) + `zbus` 原生对接 F50 私有 BlueZ 5.83 D-Bus。
  - 离线 MFi 认证支持自动识别 **P-256 ECDSA（MFi v3，64 字节裸签名）** 与 **RSA（MFi v2）**。
- **原生接管中兴 F50 5.4 老内核蓝牙（零 Python）**：内置 `modprobe sprdbt_tty` + `mu300-bt-init` + 独立 `/opt/dashplay-rust-bluez`（避免拉入 6.12 内核模块），并精准扫描 Unisoc T760 `apcpu*` 热区实现 75°C / 82°C 过热保护。
- **特斯拉全屏专项支持**：
  - 内置可配置的全屏跳转链（国内默认 `腾讯视频 → 1905`、海外 `YouTube` 及自定义模板）；
  - **10 秒 WSS 会话保持（`SessionHold`）**：点击全屏跳转重载页面期间，F50 与 iPhone 的 AirPlay 连接不断开，跳回全屏页后立即下发 `forceKeyFrame` 秒恢复画面；
  - 音频全部走特斯拉原车蓝牙（不宣告网页音频流，避免行车有声横幅触发反复重协商）；画布不可聚焦防止误弹特斯拉屏幕键盘。
- **双端口 HTTP/HTTPS 网关**：`:18080` 提供蓝牙扫描/配对/连接管理页与 `/status.json`，`:18443` 自带 `rustls` + `rcgen` TLS（满足 WebCodecs 安全上下文要求）。
- **五大 Trait 扩展架构**：`VehicleProfile`、`BoardHal`、`Transport`、`AudioSink`、`MfiProvider`，后续可扩展通用车机网页出声、N1/玩客云、有线 CarPlay 与硬件 MFi 芯片。

## Workspace 结构

```text
dashplay-rust/
├── crates/
│   ├── core-traits/       # 5 大核心 Trait 与统一状态模型
│   ├── vehicle-profiles/  # TeslaProfile（含全屏跳转策略）与 GenericBrowserProfile
│   ├── board-hal/         # ZteF50Board（原生 Marlin3 蓝牙拉起 + apcpu 温控）与 DevHostBoard
│   ├── mfi-auth/          # 离线 P-256 / RSA 预哈希签名实现（不含任何密钥）
│   ├── airplay-cp/        # SRP-6a / PairSetup / PairVerify / MFiSAP / RTSP / ScreenStream / HID / NTP / mDNS
│   ├── iap2-bt/           # iAP2 链路层 / CSM / 无线 Wi-Fi 下发 / zbus BlueZ D-Bus
│   └── web-stream/        # axum HTTP+HTTPS/WSS 零拷贝转发、SessionHold、内嵌 WebCodecs 前端
├── bin/dashplay-rust/     # 主程序入口、配置加载与 Supervisor
├── packaging/openwrt/     # OpenWrt procd 启动脚本与特斯拉网段一键切换脚本
└── scripts/               # Zig ARM64 musl 交叉编译脚本
```

## 中兴 F50（MU300 OpenWrt 25.12）快速部署

### 1. 交叉编译静态二进制（macOS / Linux）

```bash
rustup target add aarch64-unknown-linux-musl
RUSTFLAGS="-C link-self-contained=no" \
  CC_aarch64_unknown_linux_musl=$PWD/scripts/zig-cc-aarch64-musl.sh \
  AR_aarch64_unknown_linux_musl=$PWD/scripts/zig-ar.sh \
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=$PWD/scripts/zig-cc-aarch64-musl.sh \
  cargo build --release --target aarch64-unknown-linux-musl --bin dashplay-rust
```

### 2. 通过 ADB 推送并安装到 F50

```bash
adb push target/aarch64-unknown-linux-musl/release/dashplay-rust /usr/bin/dashplay-rust
adb push packaging/openwrt/dashplay-rust.init /etc/init.d/dashplay-rust
adb push packaging/openwrt/dashplay-tesla-net.sh /usr/bin/dashplay-tesla-net
adb shell 'chmod +x /usr/bin/dashplay-rust /etc/init.d/dashplay-rust /usr/bin/dashplay-tesla-net'

# 初始化独立 BlueZ 运行时（国内可指定中科大镜像加速）
adb shell 'DASHPLAY_OPENWRT_MIRROR=https://mirrors.ustc.edu.cn/openwrt /usr/bin/dashplay-rust --setup-f50-bluez'
```

### 3. 放入自备的 CarPlay 认证文件并启动

将你自备的 `identity.pk8` 与 `certificate.p7b` 放入 F50 的 `/opt/dashplay-rust/identity/offline-mfi/` 目录，然后启动服务：

```bash
adb shell '/etc/init.d/dashplay-rust enable && /etc/init.d/dashplay-rust restart'
```

### 4. 上车切换特斯拉兼容网段（100.96.0.1/24 + CN 5GHz 信道 149）

特斯拉浏览器拒绝 `192.168.x.x` 私网地址，且国行车机常只识别 5 GHz 149–165 信道。准备上车使用时可执行（会自动备份原配置，随时可 `revert` 还原）：

```bash
adb shell '/usr/bin/dashplay-tesla-net apply'
# 恢复原家庭/调试网络配置：
# adb shell '/usr/bin/dashplay-tesla-net revert'
```

上车后：
1. 特斯拉连接 F50 Wi-Fi 并勾选 **「行驶中保持连接」**；iPhone 连接特斯拉原车蓝牙并选为媒体源。
2. 打开 `http://100.96.0.1:18080/`（或 `https://dashplay.lan:18443/`）在「蓝牙 / 设置」里配对并连接 iPhone。
3. 画面显示后可点击右上角 **「特斯拉全屏」** 体验无地址栏全屏（跳转期间自动保持会话）。

## 开源协议与免责声明

本项目基于 **GNU GPL-3.0** 协议开源，详见 [LICENSE](LICENSE) 与 [NOTICE.md](NOTICE.md)。本仓库**不包含任何 Apple MFi 私钥/证书或厂商原厂固件**，亦与 Apple、Tesla、ZTE 无关。
