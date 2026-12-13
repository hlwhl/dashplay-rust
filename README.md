<div align="center">

# dashplay-rust

**Ultra-fast, pure-Rust wireless Apple CarPlay receiver for the Tesla in-car browser & OpenWrt (ZTE F50 / ARM64).**

<p>
  <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a>
</p>

[![CI](https://github.com/hlwhl/dashplay-rust/actions/workflows/ci.yml/badge.svg)](https://github.com/hlwhl/dashplay-rust/actions/workflows/ci.yml)
[![License: GPL-3.0](https://img.shields.io/badge/License-GPL--3.0-blue.svg)](LICENSE)
[![Language: Rust](https://img.shields.io/badge/Rust-2021-orange.svg)](https://www.rust-lang.org/)
[![Binary: ~4.5 MB](https://img.shields.io/badge/ARM64%20musl-~4.5%20MB-brightgreen.svg)](#real-hardware-benchmarks-zte-f50)
[![RAM: ~4 MB](https://img.shields.io/badge/VmRSS-~4%20MB-brightgreen.svg)](#real-hardware-benchmarks-zte-f50)
[![Video: 60fps WebCodecs](https://img.shields.io/badge/WebCodecs-60fps%20H.264-purple.svg)](#key-features)

</div>

---

**dashplay-rust** turns an inexpensive 5G OpenWrt pocket router (such as the **ZTE F50 / MU300**) into a rock-solid, zero-JVM, zero-Python **wireless Apple CarPlay bridge** for the **Tesla browser** (Model 3 / Y / S / X) — streaming up to **60fps hardware-decoded H.264 video via WebCodecs** over HTTPS/WSS with **2-finger pinch-to-zoom**, **hands-free event-driven auto-connect**, **automatic tunnel dark mode**, and **Tesla fullscreen support**.

Built around **5 clean Rust traits** (`VehicleProfile`, `BoardHal`, `MfiProvider`, `AudioSink`, `Transport`), it is Tesla-first today while staying cleanly extensible for other vehicles, boards, and transports.

---

## Real-Hardware Benchmarks (ZTE F50)

Measured live on a **ZTE F50 (Unisoc T760 / OpenWrt 25.12 / vendor Linux 5.4 kernel)** with an iPhone connected over 5 GHz wireless CarPlay:

| Metric | Java 21 JRE + Python Stack | **dashplay-rust (static ARM64 musl)** |
| :--- | :--- | :--- |
| **Binary / Runtime Footprint** | ~225 MB (Temurin JRE + Python) | **~4.5 MB** (single static binary, zero external runtime) |
| **Resident Memory (`VmRSS`)** | ~200–380 MB (JVM heap + GC) | **~4 MB** |
| **Cold Boot to Ready** | ~15–40 s | **~2–4 s** (incl. Marlin3 Bluetooth bringup & `hci0` power-on) |
| **Wireless CarPlay Stack** | Kotlin/JVM + Python `bt-bridge` | **100% Pure Rust** (SRP-6a, HAP, MFiSAP, ChaCha20, iAP2, BlueZ D-Bus, mDNS, ACME TLS) |
| **Idle CPU & Thermals** | Continuous GC & polling | Zero-polling event-driven design + Unisoc T760 `apcpu*` thermal guard (75°C / 82°C) |

---

## Key Features

### Pure-Rust Wireless CarPlay Protocol Stack
- **Complete AirPlay CarPlay Receiver (`:7000`)**: mDNS `_airplay._tcp`, SRP-6a (`Pair-Setup`), X25519 + Ed25519 (`Pair-Verify`), MFiSAP (`/auth-setup`), ChaCha20-Poly1305 encrypted control & reverse event channels, NTP clock sync, 128-byte `ScreenStream` ChaCha20 decryption, native AVCC passthrough to WebCodecs, and `LagGate` IDR keyframe recovery.
- **Pure-Rust iAP2 over Classic Bluetooth (`zbus` + BlueZ)**: iAP2 Link Layer (`0xFF5A`), CSM (`0x4040`), wireless Wi-Fi handoff (`0x5703` / `0x4301`), auto-confirming `DisplayYesNo` BlueZ `Agent1`, and immediate RFCOMM handoff release so iPhone audio stays on Tesla's native Bluetooth.
- **Offline MFi Signer**: Auto-detects **P-256 ECDSA (MFi v3, raw 64-byte prehash signature)** and **RSA (MFi v2)**. *(No Apple MFi keys or certificates are bundled in this repository.)*

### Built for Real-World Tesla Driving
- **60fps Low-Latency WebCodecs & Aspect-Ratio Aware Touch**: Preserves native video aspect ratio (`object-fit: contain`), adapts CarPlay stream resolution dynamically to the browser viewport, and maps touch coordinates accurately inside the rendered video rectangle.
- **2-Finger Multi-Touch Pinch-to-Zoom**: Full 12-byte HID multitouch report with stable finger slots (`0` & `1`) for smooth pinch-to-zoom in Apple Maps, Amap (高德), and Baidu Maps.
- **Event-Driven Hands-Free Auto-Invite (Zero Polling)**: Automatically sends a single polite iAP2 wireless CarPlay invitation (with 25s anti-spam debounce) when:
  1. Your paired iPhone connects to F50 Bluetooth (BlueZ D-Bus `PropertiesChanged` signal),
  2. A phone joins F50 Wi-Fi (mtime-gated `/tmp/dhcp.leases` watch), or
  3. You open the CarPlay page in the Tesla browser while idle.
- **Automatic Day / Night Mode Sync**: Follows `prefers-color-scheme: dark` automatically so CarPlay maps switch to dark mode in tunnels and at night (with manual override: `Auto / Dark / Light`).
- **Display Density (DPI) Presets**: Switch CarPlay icon & font scale (`Large 175mm` / `Standard 240mm` / `Compact Wide 320mm`) from the web settings UI.
- **Clean Unobstructed Canvas**: Top HUD automatically fades out 2 seconds after video starts (refreshing brings HUD back for 2 seconds whenever you want settings or fullscreen).
- **Tesla Fullscreen + 10s `SessionHold`**: Configurable redirect presets (CN `v.qq.com → 1905`, Global `youtube.com/redirect`, custom template, or native HTML5 fullscreen on desktop browsers) with a 10-second `SessionHold` + cached IDR keyframe for instant resume without re-pairing.
- **Native Car Bluetooth Audio**: Advertises no AirPlay audio output by default so music, calls, steering-wheel controls, and navigation prompts stay 100% on Tesla's native Bluetooth with zero browser-background dropouts.

### Zero-Friction HTTPS & Non-Invasive ZTE F50 Networking
- **Built-in RFC 8555 ACME v2 Let's Encrypt + DuckDNS Client**: Enter your DuckDNS subdomain & token once in the Web UI to automatically issue a trusted Let's Encrypt certificate, hot-reload `tokio-rustls`, and configure local `dnsmasq` DNS — **no port numbers and no certificate warnings** (`https://<your-domain>.duckdns.org/`).
- **Non-Invasive CGNAT VIP (`100.96.0.2`)**: Tesla's browser blocks `192.168.x.x` private IPs. `dashplay-tesla-net` attaches a secondary CGNAT VIP `100.96.0.2/32` on `br-lan` with an isolated `nftables` redirect (`:443 → :18443`, `:80 → :18080`), leaving your primary LAN (`192.168.x.x`) and LuCI completely untouched.
- **Native Marlin3 Bluetooth on Vendor 5.4 Kernel**: Loads `sprdbt_tty`, runs `mu300-bt-init`, and launches an isolated `/opt/dashplay-rust-bluez` runtime without pulling incompatible OpenWrt 6.12 kernel modules.
- **Experimental iOS 26.4+ / iOS 27 CarPlay Video Playback**: Includes `videoPlayback` negotiation, `videoPlaybackInfo.featuresEx`, Stream 130 (`PlaybackV2`) command handling, zero-buffer HTTP/HLS stream proxy (`/api/video/proxy`), and a browser `<video>` player layer.

---

## Architecture

```mermaid
flowchart LR
  iPhone["iPhone (iOS CarPlay)"] <-->|"1. Classic BT iAP2 (zbus/BlueZ)"| F50["ZTE F50 · dashplay-rust (~4MB RAM)"]
  iPhone <-->|"2. 5GHz Wi-Fi AirPlay RTSP :7000 + ChaCha20 H.264"| F50
  F50 <-->|"3. HTTPS/WSS (100.96.0.2:443 · Let's Encrypt)"| Tesla["Tesla Browser (60fps WebCodecs + 2-Finger Touch)"]
  iPhone <-->|"4. Native Car Bluetooth (Music / Calls / Nav Audio)"| TeslaAudio["Tesla Audio System"]
```

### Workspace Layout

```text
dashplay-rust/
├── crates/
│   ├── core-traits/       # 5 extensibility traits (VehicleProfile, BoardHal, MfiProvider, AudioSink, Transport)
│   ├── vehicle-profiles/  # TeslaProfile (fullscreen redirect chains, SessionHold) & GenericBrowserProfile
│   ├── board-hal/         # ZteF50Board (native Marlin3 BT bringup + T760 apcpu thermal monitor) & DevHostBoard
│   ├── mfi-auth/          # Offline P-256 ECDSA (MFi v3) & RSA (MFi v2) signer (no keys bundled)
│   ├── airplay-cp/        # SRP-6a, PairSetup/Verify, MFiSAP, RTSP, ScreenStream, 2-finger HID, NTP, mDNS, Video PlaybackV2
│   ├── iap2-bt/           # iAP2 Link/CSM, wireless Wi-Fi handoff, BlueZ D-Bus Agent1 & connect signal watcher
│   ├── acme-dns/          # Pure-Rust RFC 8555 Let's Encrypt DNS-01 client for DuckDNS + OpenWrt dnsmasq mapping
│   └── web-stream/        # Axum HTTP/HTTPS/WSS gateway, HotReloadTls, HLS/MP4 proxy, embedded WebCodecs UI
├── bin/dashplay-rust/     # CLI, TOML config loader, event-driven auto-invite & thermal supervisor
├── packaging/openwrt/     # OpenWrt procd init script & non-invasive Tesla VIP/Wi-Fi helper
└── scripts/               # Zig ARM64 musl cross-compilation wrappers
```

---

## Quick Start (ZTE F50 · OpenWrt 25.12)

### 1. Cross-Compile Static ARM64 musl Binary (macOS / Linux)

Requires Rust + [Zig](https://ziglang.org/) (used as the cross C compiler/linker):

```bash
rustup target add aarch64-unknown-linux-musl
RUSTFLAGS="-C link-self-contained=no" \
  CC_aarch64_unknown_linux_musl="$PWD/scripts/zig-cc-aarch64-musl.sh" \
  AR_aarch64_unknown_linux_musl="$PWD/scripts/zig-ar.sh" \
  CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="$PWD/scripts/zig-cc-aarch64-musl.sh" \
  cargo build --release --target aarch64-unknown-linux-musl -p dashplay-rust
```

### 2. Install on ZTE F50 via ADB

```bash
adb push target/aarch64-unknown-linux-musl/release/dashplay-rust /usr/bin/dashplay-rust
adb push packaging/openwrt/dashplay-rust.init /etc/init.d/dashplay-rust
adb push packaging/openwrt/dashplay-tesla-net.sh /usr/bin/dashplay-tesla-net
adb shell 'chmod +x /usr/bin/dashplay-rust /etc/init.d/dashplay-rust /usr/bin/dashplay-tesla-net'

# Populate isolated BlueZ runtime in /opt/dashplay-rust-bluez (safe on vendor 5.4 kernel)
# Mainland China mirror example: DASHPLAY_OPENWRT_MIRROR=https://mirrors.ustc.edu.cn/openwrt
adb shell '/usr/bin/dashplay-rust --setup-f50-bluez'
```

### 3. Provide Your Own MFi Identity & Start Service

Place your legally obtained `identity.pk8` and `certificate.p7b` in `/opt/dashplay-rust/identity/offline-mfi/` on the F50, then enable the service:

```bash
adb shell '/etc/init.d/dashplay-rust enable && /etc/init.d/dashplay-rust restart'
```

### 4. Issue Trusted HTTPS Certificate (Recommended for Tesla)

1. Open `http://<f50-ip>:18080/` from your PC/phone browser.
2. Under **DuckDNS HTTPS Certificate**, enter your free [DuckDNS](https://www.duckdns.org/) subdomain and token, then click **Save & Issue**.
3. Within ~25 seconds, `dashplay-rust` obtains a real **Let's Encrypt** certificate, hot-reloads TLS, and maps `<subdomain>.duckdns.org` locally to the Tesla-compatible VIP `100.96.0.2:443`.

### 5. In-Car Tesla Setup & Best Practices

- *(Mainland China Teslas only)* If the car doesn't see the F50's 5 GHz SSID on channel 36, switch to China channel 149:
  ```bash
  adb shell '/usr/bin/dashplay-tesla-net wifi-cn'
  # Restore original Wi-Fi settings anytime:
  # adb shell '/usr/bin/dashplay-tesla-net wifi-revert'
  ```
- Connect Tesla Wi-Fi to your F50 and check **"Remain connected in Drive"**.
- Keep your iPhone connected to **Tesla's native Bluetooth** for all audio (music, phone calls, steering wheel controls, and navigation prompts).
- Open `https://<your-subdomain>.duckdns.org/` in the Tesla browser (bookmark it!). Opening the page automatically invites your paired iPhone over Bluetooth — CarPlay appears in ~2 seconds with the HUD auto-hiding cleanly after 2 seconds.

---

## Running Unit Tests

```bash
cargo test --workspace
```

---

## License & Disclaimer

- Licensed under the **GNU General Public License v3.0 (GPL-3.0)** — see [LICENSE](LICENSE) and [NOTICE.md](NOTICE.md).
- This repository contains **zero proprietary Apple MFi keys, certificates, or vendor firmware binaries**.
- Apple, CarPlay, AirPlay, Tesla, and ZTE are trademarks of their respective owners. This is an independent open-source project not affiliated with or endorsed by any of them.
