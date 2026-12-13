<div align="center">

# dashplay-rust

**极致轻量的纯 Rust 无线 Apple CarPlay 浏览器接收端，专为「中兴 F50（OpenWrt 25.12）+ 特斯拉车机浏览器」深度打造。**

<p>
  <a href="README.md">English</a> · <strong>简体中文</strong>
</p>

[![CI](https://github.com/hlwhl/dashplay-rust/actions/workflows/ci.yml/badge.svg)](https://github.com/hlwhl/dashplay-rust/actions/workflows/ci.yml)
[![License: GPL-3.0](https://img.shields.io/badge/License-GPL--3.0-blue.svg)](LICENSE)
[![Language: Rust](https://img.shields.io/badge/Rust-2021-orange.svg)](https://www.rust-lang.org/)
[![Binary: ~4.5 MB](https://img.shields.io/badge/ARM64%20musl-~4.5%20MB-brightgreen.svg)](#中兴-f50-真机实测对比)
[![RAM: ~4 MB](https://img.shields.io/badge/VmRSS-~4%20MB-brightgreen.svg)](#中兴-f50-真机实测对比)
[![Video: 60fps WebCodecs](https://img.shields.io/badge/WebCodecs-60fps%20H.264-purple.svg)](#核心特性)

</div>

---

**dashplay-rust** 可将一台低成本 5G 随身 Wi-Fi（如 **中兴 F50 / MU300 OpenWrt 25.12**）变成零 JVM、零 Python 依赖的高性能**无线 CarPlay 浏览器投屏盒子**，直连**特斯拉车机浏览器**（Model 3 / Y / S / X），通过 HTTPS/WSS + **WebCodecs 硬件解码**输出最高 **60fps H.264 画面**，支持**双指捏合缩放地图**、**零轮询事件驱动上车无感连接**、**进隧道自动日夜切换**、**图标密度 DPI 调节**与**特斯拉全屏**。

同时通过 **5 大 Rust Trait 抽象**（`VehicleProfile`、`BoardHal`、`MfiProvider`、`AudioSink`、`Transport`），首期深耕特斯拉与中兴 F50，并留足扩展其他车型与硬件平台的空间。

---

## 中兴 F50 真机实测对比

在 **中兴 F50（紫光展锐 T760 / OpenWrt 25.12 / 厂商 5.4 内核）** + 真机 iPhone 5GHz 无线 CarPlay 下实测：

| 指标 | Java 21 JRE + Python 方案 | **dashplay-rust（静态 ARM64 musl）** |
| :--- | :--- | :--- |
| **二进制 / 运行时体积** | ~225 MB（Temurin JRE + Python） | **~4.5 MB**（单文件静态二进制，零外部运行库） |
| **F50 常驻内存（`VmRSS`）** | ~200–380 MB（含 JVM 堆与 GC） | **~4 MB** |
| **冷启动到全部就绪** | ~15–40 秒 | **~2–4 秒**（含 Marlin3 硬件蓝牙初始化与 `hci0` 上电） |
| **无线 CarPlay 协议栈** | Kotlin/JVM + Python `bt-bridge` | **100% 纯 Rust**（SRP-6a / HAP / MFiSAP / ChaCha20 / iAP2 / BlueZ D-Bus / mDNS / ACME TLS） |
| **待机与发热控制** | JVM GC + 周期轮询 | 零轮询事件驱动 + T760 `apcpu*` 热区监控（75°C / 82°C） |

---

## 核心特性

### 100% 纯 Rust 无线 CarPlay 协议栈
- **完整 AirPlay CarPlay 接收端（`:7000`）**：纯 Rust mDNS `_airplay._tcp`、SRP-6a (`Pair-Setup`)、X25519 + Ed25519 (`Pair-Verify`)、MFiSAP (`/auth-setup`)、ChaCha20-Poly1305 加密控制与反向事件通道、NTP 时钟同步、128 字节 `ScreenStream` ChaCha20 解密、原生 AVCC 直出 WebCodecs、`LagGate` 关键帧恢复。
- **纯 Rust 蓝牙 iAP2（`zbus` + BlueZ）**：iAP2 链路层 (`0xFF5A`) + CSM (`0x4040`)、无线 CarPlay Wi-Fi 凭证下发 (`0x5703` / `0x4301`)、自动确认配对的 `DisplayYesNo` `Agent1`；完成握手后主动释放蓝牙链路，绝不跟特斯拉原车蓝牙抢音频。
- **离线 MFi 签名**：自动识别 **P-256 ECDSA（MFi v3，64 字节预哈希裸签名）** 与 **RSA（MFi v2）**。*（本仓库不包含任何 Apple MFi 密钥或证书。）*

### 专为特斯拉实车打磨的交互体验
- **60fps 低延迟 WebCodecs + 防拉伸触控**：严格保持画面原始比例（`object-fit: contain`），根据浏览器视口动态协商最佳分辨率，触控坐标按实际渲染区域精确映射。
- **地图双指捏合缩放（真 2 指多点触控 HID）**：维护稳定双指槽位（slot 0 / 1）输出标准 12 字节 HID 多点触控报告，高德 / 百度 / 苹果地图可直接双指缩放。
- **零轮询事件驱动自动邀请（上车无感连接）**：彻底告别死循环蓝牙轮询，采用三路事件触发 + 25 秒防抖：
  1. 已配对 iPhone 连上 F50 蓝牙（BlueZ D-Bus `PropertiesChanged` 信号）；
  2. 手机连入 F50 Wi-Fi（按 `/tmp/dhcp.leases` mtime 零开销监测）；
  3. 打开特斯拉浏览器页面且当前无画面时自动静默邀请一次。
- **进隧道自动日 / 夜模式联动**：默认监听浏览器 `prefers-color-scheme: dark`，跟随特斯拉车机进隧道/夜间自动切换黑夜地图（也可在设置里手动切换 `自动 / 夜间 / 日间`）。
- **图标大小（DPI）三档调节**：设置页内置 `大图标 (175mm)` / `标准 (240mm)` / `细腻大视野 (320mm)`，持久化保存。
- **极简无遮挡界面**：收到 CarPlay 画面后顶栏 HUD 仅显示 **2 秒**即平滑淡出让出全部触控区；需要设置时刷新页面即可唤出 2 秒。
- **特斯拉全屏 + 10 秒 `SessionHold`**：内置国内（`腾讯视频 → 1905`）、海外（`YouTube`）及自定义跳转模板（电脑浏览器自动走原生网页全屏），跳转重载期间保持 AirPlay 会话不断连并缓存 IDR 关键帧实现秒恢复。
- **音画分离走原车蓝牙**：默认不声明 AirPlay 音频输出，音乐、通话、方向盘滚轮切歌和导航播报全部走特斯拉原车蓝牙，切倒车影像或后台永不断音。

### 免端口正式 HTTPS 与无侵入 F50 网络方案
- **内置纯 Rust Let's Encrypt + DuckDNS 自动证书**：在设置页填一次 DuckDNS 子域名和 Token，25 秒内自动通过 RFC 8555 DNS-01 签发正式绿锁证书、热加载 `tokio-rustls` 并自动写入 OpenWrt `dnsmasq` 解析，上车直接访问 `https://<你的域名>.duckdns.org`（无端口号、无证书警告）。
- **无侵入 CGNAT 副 IP（`100.96.0.2`）**：特斯拉浏览器禁止访问 `192.168.x.x` 私网地址；`dashplay-tesla-net` 在 `br-lan` 上挂载副 IP `100.96.0.2/32` 并用独立 `nftables` 表把 `:443 → :18443`、`:80 → :18080`，完全不改动你原有的 `192.168.x.x` 局域网和 LuCI。
- **原生接管中兴 F50 5.4 老内核蓝牙**：内置 `sprdbt_tty`、`mu300-bt-init` 与隔离运行环境 `/opt/dashplay-rust-bluez`，绝不拉入不兼容的 6.12 内核模块。
- **实验性 iOS 26.4+ / iOS 27 CarPlay 视频播放支持**：已实现 `videoPlayback` 协商、`videoPlaybackInfo.featuresEx`、Stream 130 (`PlaybackV2`) 播控、零缓冲 HTTP/HLS 代理 (`/api/video/proxy`) 与浏览器播放层。

---

## 架构概览

```mermaid
flowchart LR
  iPhone["iPhone（无线 CarPlay）"] <-->|"1. 经典蓝牙 iAP2（zbus/BlueZ）"| F50["中兴 F50 · dashplay-rust (~4MB 内存)"]
  iPhone <-->|"2. 5GHz Wi-Fi AirPlay RTSP :7000 + ChaCha20 H.264"| F50
  F50 <-->|"3. HTTPS/WSS（100.96.0.2:443 · Let's Encrypt）"| Tesla["特斯拉浏览器（60fps WebCodecs + 双指触控）"]
  iPhone <-->|"4. 特斯拉原车蓝牙（音乐 / 通话 / 导航播报）"| TeslaAudio["特斯拉原车音响"]
```

### Workspace 目录结构

```text
dashplay-rust/
├── crates/
│   ├── core-traits/       # 5 大核心 Trait 抽象（VehicleProfile / BoardHal / MfiProvider / AudioSink / Transport）
│   ├── vehicle-profiles/  # TeslaProfile（全屏跳转策略、SessionHold）与 GenericBrowserProfile
│   ├── board-hal/         # ZteF50Board（原生 Marlin3 蓝牙拉起 + T760 apcpu 温控）与 DevHostBoard
│   ├── mfi-auth/          # 离线 P-256 ECDSA (MFi v3) / RSA (MFi v2) 预哈希签名（不含任何密钥）
│   ├── airplay-cp/        # SRP-6a / PairSetup / PairVerify / MFiSAP / RTSP / ScreenStream / 2指HID / NTP / mDNS / Video PlaybackV2
│   ├── iap2-bt/           # iAP2 链路层 / CSM / 无线 Wi-Fi 下发 / BlueZ D-Bus Agent1 与连接信号监听
│   ├── acme-dns/          # 纯 Rust RFC 8555 Let's Encrypt DuckDNS DNS-01 客户端 + OpenWrt dnsmasq 映射
│   └── web-stream/        # Axum HTTP/HTTPS/WSS 网关、HotReloadTls、HLS/MP4 代理、内嵌 WebCodecs 前端
├── bin/dashplay-rust/     # 主程序、TOML 配置、事件驱动自动邀请与温控 Supervisor
├── packaging/openwrt/     # OpenWrt procd 启动脚本与无侵入特斯拉 VIP / Wi-Fi 信道助手
└── scripts/               # Zig ARM64 musl 交叉编译脚本
```

---

## 中兴 F50（OpenWrt 25.12）快速部署

### 1. 交叉编译静态 ARM64 musl 二进制（macOS / Linux）

需安装 Rust 与 [Zig](https://ziglang.org/)：

```bash
rustup target add aarch64-unknown-linux-musl
RUSTFLAGS="-C link-self-contained=no" \
  CC_aarch64_unknown_linux_musl="$PWD/scripts/zig-cc-aarch64-musl.sh" \
  AR_aarch64_unknown_linux_musl="$PWD/scripts/zig-ar.sh" \
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="$PWD/scripts/zig-cc-aarch64-musl.sh" \
  cargo build --release --target aarch64-unknown-linux-musl -p dashplay-rust
```

### 2. 通过 ADB 安装到 F50

```bash
adb push target/aarch64-unknown-linux-musl/release/dashplay-rust /usr/bin/dashplay-rust
adb push packaging/openwrt/dashplay-rust.init /etc/init.d/dashplay-rust
adb push packaging/openwrt/dashplay-tesla-net.sh /usr/bin/dashplay-tesla-net
adb shell 'chmod +x /usr/bin/dashplay-rust /etc/init.d/dashplay-rust /usr/bin/dashplay-tesla-net'

# 初始化隔离 BlueZ 运行环境（国内建议指定中科大源加速）
adb shell 'DASHPLAY_OPENWRT_MIRROR=https://mirrors.ustc.edu.cn/openwrt /usr/bin/dashplay-rust --setup-f50-bluez'
```

### 3. 放入自备 MFi 认证文件并启动

将自备的 `identity.pk8` 与 `certificate.p7b` 放入 F50 的 `/opt/dashplay-rust/identity/offline-mfi/` 目录，然后启动：

```bash
adb shell '/etc/init.d/dashplay-rust enable && /etc/init.d/dashplay-rust restart'
```

### 4. 一键签发正式 HTTPS 证书（推荐）

1. 在电脑或手机浏览器打开 `http://<F50地址>:18080/`；
2. 在「DuckDNS 正式 HTTPS 证书」中填入你的 [DuckDNS](https://www.duckdns.org/) 子域名和 Token 并点击申请；
3. 约 25 秒后自动签发 **Let's Encrypt** 正式证书、热加载 TLS，并将 `<子域名>.duckdns.org` 映射至 `100.96.0.2:443`。

### 5. 特斯拉上车使用指南

- **（国行特斯拉）5GHz 信道切换**：若车机搜不到 36 信道热点，可执行切换到国行 149 信道：
  ```bash
  adb shell '/usr/bin/dashplay-tesla-net wifi-cn'
  # 恢复原 Wi-Fi 设置：
  # adb shell '/usr/bin/dashplay-tesla-net wifi-revert'
  ```
- 特斯拉连上 F50 Wi-Fi 后，务必勾选 **「在行驶时保持连接」**；
- 车机音源切到 **特斯拉原车蓝牙**（手机音乐 + 高德/百度地图选「蓝牙媒体声道」体验最佳）；
- 浏览器打开 `https://<你的子域名>.duckdns.org`（建议收藏书签），页面一连上盒子会自动发一次蓝牙邀请，约 2 秒出画面，顶栏 2 秒后自动隐藏。

---

## 单元测试

```bash
cargo test --workspace
```

---

## 开源协议与免责声明

- 本项目基于 **GNU GPL-3.0** 协议开源，详见 [LICENSE](LICENSE) 与 [NOTICE.md](NOTICE.md)。
- 本仓库**不包含任何 Apple MFi 私钥/证书或厂商原厂固件**。
- Apple、CarPlay、AirPlay、Tesla、ZTE 均为其各自所有者的商标，本项目为独立开源项目，与上述任何公司无关。
