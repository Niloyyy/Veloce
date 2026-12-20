<p align="center">
  <img src="assets/brand/veloce-logo.svg" alt="Veloce" width="96" height="96" />
</p>

<h1 align="center">Veloce</h1>

<p align="center">
  <strong>High-performance cross-platform local &amp; global P2P file, text, and app transfer built in Rust.</strong>
</p>

<p align="center">
  <img alt="Version" src="https://img.shields.io/badge/version-0.1.5-0ea5e9?style=flat-square" />
  <img alt="Rust Core" src="https://img.shields.io/badge/core-Rust%20%2B%20QUIC%20BBR-f97316?style=flat-square" />
  <img alt="LAN Throughput" src="https://img.shields.io/badge/LAN-810%20MB%2Fs%20mTLS%201.3-10b981?style=flat-square" />
  <img alt="WAN Speedup" src="https://img.shields.io/badge/WAN%20(1%25%20loss)-71x%20TCP-6366f1?style=flat-square" />
  <img alt="License" src="https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-64748b?style=flat-square" />
</p>

<p align="center">
  <a href="https://github.com/Niloyyy/Veloce/releases">Releases</a> &middot;
  <a href="#architecture">Architecture</a> &middot;
  <a href="#security-model">Security</a> &middot;
  <a href="#quick-start">Quick Start</a> &middot;
  <a href="#benchmarks">Benchmarks</a> &middot;
  <a href="CHANGELOG.md">Changelog</a>
</p>

Veloce combines sub-second, zero-configuration LAN transfers (**mDNS + UDP presence beacons**, **kernel-offloaded mTLS 1.3 TCP**, and **zero-copy Android streaming**) with resilient global transfers powered by **QUIC (BBR)**, **BLAKE3 Merkle chunking**, **dual-stack STUN / UPnP / NAT-PMP hole-punching**, **blind end-to-end encrypted relay fallback**, and an ephemeral **Browser Web Drop** server for devices without the app installed. One pure-Rust workspace powers the Electron desktop app, Flutter Android/iOS mobile app, standalone CLI (`veloce`), and stateless UDP relay (`veloce-relay`).

---

## Highlights

- **Multi-Gigabit LAN & Resilient WAN:** Reaches **810 MB/s** steady-state over direct LAN via `LanTcpLane` (Ed25519 mTLS 1.3 + kernel TCP TSO/GRO) and **71x** single-stream TCP throughput on lossy `100 ms` RTT / `1%` loss WANs via 8-stream QUIC (BBR).
- **Browser Web Drop (No App Needed):** Start a temporary local Wi-Fi link & QR code to send files (HTTP `Range`/`206` + streaming ZIP64 `download-all.zip`) or receive uploads and text from any browser—with optional PIN protection.
- **Zero-Copy Android Streaming (`veloce-stream/2`) & App Sharing:** Streams picked Android files directly from detached SAF/Share-Sheet file descriptors with BLAKE3 hash-chained resume checkpoints, and shares/installs `.apk` and split `.apks` bundles directly via `PackageInstaller`.
- **Pause, Auto-Resume & Cross-Session Deduplication:** Verifies every chunk with BLAKE3 before persisting atomic `.veloce-resume-*.state` bitfields; automatically resumes on Wi-Fi reconnect or peer rediscovery—even across brand-new sessions for the same files.
- **Quick Text & Trusted Devices:** Beam links or notes up to 256 KB (`Veloce-Clip/1`) with one-tap Copy/Open, and pin persistent Ed25519 `NodeId`s for silent auto-accept (including Desktop system tray background mode).

### Platform & Feature Matrix

| Capability | Desktop (Electron) | Mobile (Android) | Mobile (iOS) | CLI (`veloce`) | Browser Web Drop |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **Zero-Config LAN Discovery** (mDNS + UDP beacon) | Yes | Yes | Yes | Yes (`peers`) | Same Wi-Fi URL / QR |
| **LAN mTLS 1.3 TCP Acceleration (`veloce-lan/1`)** | Yes | Yes | Yes | Yes | — |
| **Zero-Copy Streaming (`veloce-stream/2`)** | Receiver | Sender & Receiver (JNI FDs) | Receiver | — | — |
| **Global Tickets & QR (`veloce1…` / QUIC BBR)** | Yes | Yes (Camera QR) | Yes (Camera QR) | Yes (Unicode QR) | — |
| **Browser Web Drop (No App Needed)** | Send & Receive | Send & Receive (zero-copy FDs) | Send & Receive | `web send` / `receive` | Client UI (HTTP/1.1) |
| **Quick Text & Link Beam (`Veloce-Clip/1`)** | Yes (256 KB) | Yes (256 KB) | Yes (256 KB) | `web send --text` | Send & Receive text |
| **Trusted Devices (Ed25519 Auto-Accept)** | Yes (incl. Tray) | Yes | Yes | — | Optional PIN gate |
| **Pause, Resume & Auto-Reconnect** | Yes | Yes (Foreground Service) | Yes (Auto-Pause) | Yes (Resume) | HTTP `Range` / `206` |
| **Android App Sharing (`.apk` / `.apks`)** | Receive file | Pick, Bundle & Install | Receive file | Receive file | Download / Upload |
| **OS Share Sheet / Open With / `veloce://`** | Yes | Yes (`ACTION_SEND*`) | Files App Export | CLI args | Any browser |

---

## Architecture

### System Topology

```mermaid
flowchart TB
    subgraph Clients["Client Applications"]
        UI["Desktop UI (/ui)<br/>Electron · React · Tray"]
        MOB["Mobile App (/mobile)<br/>Flutter · Android / iOS"]
        CLI["CLI (/cli)<br/>veloce · Unicode QR"]
        WEB["Any Web Browser<br/>Zero-Install Wi-Fi Drop"]
    end

    ENG["VeloceEngine (core-ffi / core-mobile-ffi)<br/>Sessions · Incoming Offers · Auto-Resume · Events"]

    subgraph Core["Pure-Rust Core Workspace"]
        PROTO["core-protocol<br/>Postcard · 0x81 zero-copy · FSM · veloce1 tickets"]
        STORE["core-storage<br/>BLAKE3 Merkle · mmap/FD I/O · Resume states"]
        TRANS["core-transport<br/>Quinn QUIC (BBR) · Ed25519 mTLS 1.3 · NAT"]
    end

    subgraph Mux["Transport Multiplexers & Local Server"]
        TCP["LanTcpLane (Same Port)<br/>mTLS 1.3 TCP · TSO/GRO · 256 KiB"]
        MAGIC["MagicUdpSocket ([::]:0)<br/>RFC 9000 Bit-6 Demux · GSO/GRO"]
        WD["WebDropServer<br/>HTTP/1.1 · Token/PIN · Range · ZIP64"]
    end

    subgraph Paths["Network Paths"]
        LAN["LAN Direct (810 MB/s)<br/>mDNS + Beacon · TCP / Stream v2"]
        P2P["Direct P2P UDP (71x TCP)<br/>STUN · UPnP/NAT-PMP · Hole-Punch"]
        RELAY["veloce-relay (Blind E2EE)<br/>Stateless Rate-Limited UDP"]
    end

    UI -->|"napi-rs"| ENG
    MOB -->|"FRB v2 + JNI FDs"| ENG
    CLI -->|"direct Rust"| ENG
    ENG --> PROTO --> STORE --> TRANS
    TRANS --> TCP
    TRANS --> MAGIC
    TRANS --> WD
    WEB <-->|"HTTP/1.1 QR"| WD
    TCP <--> LAN
    MAGIC <--> LAN
    MAGIC <--> P2P
    MAGIC <--> RELAY
```

### Single-Port Demultiplexing & ALPN Negotiation

```mermaid
flowchart LR
    UDP["MagicUdpSocket ([::]:0)<br/>Single Dual-Stack UDP Port"] --> CHECK{"Demultiplex<br/>Byte 0 & Magic"}
    CHECK -->|"0x0101 + magic cookie"| STUN["RFC 5389 STUN"] --> NAT["NatCoordinator<br/>Public IP & UPnP/PMP"]
    CHECK -->|"0x1BVLC (bit 6 = 0)"| SIG["Signaling & Relay"] --> RLY["PeerLookup · Punch · Forward"]
    CHECK -->|"QUIC (bit 6 = 1)"| QUIC["Quinn QUIC (BBR)<br/>Ed25519 mTLS 1.3"]
    SIG -.->|"unwrap → 198.18.x.y:4433"| QUIC
    QUIC --> S2["#1 veloce-stream/2 (JNI FD + BLAKE3 resume)"]
    QUIC --> S1["#2 veloce-stream/1 (Legacy LAN stream)"]
    QUIC --> V1["#3 veloce/1 + veloce-lan/1 (Same-port TCP)"]
```

### Workspace Layout

| Crate / App | Path | Purpose |
| :--- | :--- | :--- |
| `core-protocol` | `core/core-protocol` | Ed25519 `NodeId`, `TransferProfile`, traversal-safe manifests, wire framing, handshake FSM, `veloce1...` tickets |
| `core-storage` | `core/core-storage` | BLAKE3 Merkle trees, parallel 1–4 MiB chunking, `mmap`/FD reads, positional `.part` assembly, atomic resume states |
| `core-transport` | `core/core-transport` | QUIC (BBR), Ed25519 mTLS 1.3, `MagicUdpSocket`, `LanTcpLane`, `veloce-stream/2`, NAT traversal, LAN discovery, `WebDropServer` |
| `core-ffi` | `core/core-ffi` | Shared `VeloceEngine` coordinator + optional `napi-rs` desktop addon (`--features napi-addon`) |
| `core-mobile-ffi` | `core/core-mobile-ffi` | `flutter_rust_bridge` v2 API, iOS static linker anchor, Android JNI detached-FD registry |
| `veloce-relay` | `relay/` | Stateless, zero-storage blind UDP relay + STUN/hole-punch coordinator (`deploy/relay/` for Docker/systemd) |
| `veloce-cli` | `cli/` | Standalone CLI (`send`, `receive`, `peers`, `web send`, `web receive`) with terminal QR codes |
| `veloce-bench` | `bench/` | TCP vs. QUIC (BBR) & LAN throughput harness (userspace impairment proxy + root `tc netem` script) |
| Desktop UI | `ui/` | Electron + React + Vite desktop app (tray mode, 6 themes, OS intake, persistent settings) |
| Mobile App | `mobile/` | Flutter Android & iOS app (foreground service, zero-copy SAF FDs, `.apk`/`.apks` transfer & install, Files export) |

### Wire, Transport & Profile Design

#### Adaptive `TransferProfile` Tuning

| Parameter | Desktop (`TransferProfile::Desktop`) | Mobile (`TransferProfile::Mobile`) |
| :--- | :---: | :---: |
| Parallel QUIC Streams | `8` | `6` |
| Stream Pipeline Depth | `8` chunks | `4` chunks |
| Chunk Size Ceiling | `4 MiB` (`1–4 MiB` dynamic) | `1 MiB` |
| Concurrent Disk Writes | `32` | `16` |
| Read-Only `mmap` | Enabled | Disabled (persistent-FD `pread`, avoids iOS Jetsam OOM) |
| QUIC Conn / Stream Windows | `128 MiB` / `32 MiB` | `32 MiB` / `8 MiB` |
| BBR Initial Window | `2 MiB` | `1 MiB` |
| UDP Socket Buffer Ladder | `16 MiB` → `1 MiB` | `8 MiB` → `256 KiB` |

#### Transport Mechanisms

- **Kernel-Offloaded LAN TCP Lane (`veloce-lan/1`):** For direct LAN indexed transfers (`>= 512 KiB`), Veloce opens up to 4 mutually authenticated Ed25519 TLS 1.3 TCP streams on the exact same port as `MagicUdpSocket`, prioritizing `TLS13_AES_128_GCM_SHA256` with `256 KiB` ciphertext batching for kernel TSO/GRO—falling back seamlessly to QUIC if TCP is blocked.
- **Single-Port Multiplexing (`MagicUdpSocket`):** Binds a dual-stack `[::]:0` (IPv4 fallback) UDP socket with kernel GSO/GRO (plus automatic runtime fallback), demultiplexing RFC 5389 STUN (`0x0101`), `0x1BVLC` signaling/relay packets (bit 6 = `0`), and RFC 9000 QUIC packets (bit 6 = `1`).
- **Zero-Cost Global NAT Traversal & Live Path Upgrade:** Combines dual-stack STUN (`stun.cloudflare.com:3478`, `stun.l.google.com:19302`), pure-Rust UPnP IGD & NAT-PMP port mapping, and Happy-Eyeballs parallel candidate racing. When strict NAT forces a relay fallback, peers communicate via synthetic RFC 2544 addresses (`198.18.x.y:4433`) while background `400 ms` hole-punch probes upgrade `Relayed → Direct-P2P` without dropping active streams.
- **Zero-Copy Android LAN Streaming (`veloce-stream/2`):** Sends the offer before reading file bytes, streams 1 MiB chunks directly from detached Android document file descriptors with an 8-chunk read-ahead/write-behind pipeline, and persists BLAKE3 hash-chained `.veloce-stream-*.state` checkpoints for reconnect resume (backward-compatible with `veloce-stream/1`).
- **Sub-Second Nearby LAN Discovery:** Pairs mDNS (`_veloce._udp.local.`) with `750 ms` UDP multicast/broadcast presence beacons (`:53539`, `239.255.77.88`, `0x1BVLP`) and active unicast `HolePunchProbe` liveness eviction (`~1.5 s`).
- **Browser Web Drop (`web_drop.rs`):** Ephemeral local HTTP/1.1 server gated by a random 128-bit URL token and optional PIN (`350 ms` brute-force throttle), supporting `Range`/`206` downloads, streaming chunked ZIP64 STORE `download-all.zip`, streaming uploads, and Quick Text (`/text`).

---

## Security Model

See [SECURITY.md](SECURITY.md) for the complete threat model and `unsafe` audit.

- **Ed25519 Mutual TLS 1.3:** Every node uses a persistent (mode `0600`) or ephemeral Ed25519 keypair embedded in a self-signed X.509 certificate. Custom `rustls` verifiers cryptographically bind `NodeId == Ed25519 public key` on both ends of every QUIC and `LanTcpLane` connection, defeating MitM attacks even across untrusted relays.
- **BLAKE3 Chunk & Stream Integrity:** Indexed transfers verify BLAKE3 Merkle inclusion proofs before writing chunks to `.veloce.part` or advancing `.veloce-resume-*.state`. LAN streams verify ordered BLAKE3 chunk checksums, offered byte lengths, and authenticated EOF prior to atomic publish.
- **Blind End-to-End Encrypted Relay:** `veloce-relay` forwards opaque QUIC/TLS 1.3 ciphertext only and enforces `2,048 B` datagram caps, `1,600 B` payload caps, per-IP token-bucket packet/bandwidth/control rate limits, and bounded peer tables (`10,000` global / `16` per IP).
- **Path Traversal & SSRF Defense:** Receiver manifest validation rejects absolute paths, `..`/`.` components, `\`, NUL bytes, Windows drive prefixes, and symlinks outside the output directory; UPnP SOAP discovery enforces a LAN-only SSRF guard.

---

## Quick Start

### 1. Desktop GUI (Electron + React + `napi-rs`)

Download a prebuilt Linux (`AppImage` / `.deb`) or Windows (`NSIS` / `Portable`) release from [GitHub Releases](https://github.com/Niloyyy/Veloce/releases), or build from source:

```bash
cd ui
npm ci
npm run build:native
npm run test:native
npm run typecheck
npm run build
npm start
```

Configure device name, save folder, system tray background mode, theme (6 curated themes), trusted devices, relay hosts (`host:port`), and parallel QUIC streams in **Settings** (`veloce-settings.json` in Electron's `userData` directory).

### 2. Mobile App (Flutter — Android & iOS)

Download the signed Android APK from [GitHub Releases](https://github.com/Niloyyy/Veloce/releases) or CI artifacts, or build locally:

```bash
# 1. Regenerate flutter_rust_bridge v2 bindings
cd mobile && flutter pub get && cd ..
flutter_rust_bridge_codegen generate

# 2. Android (arm64-v8a, 16 KB ELF page-aligned for Android 15+, ~12.2 MB release APK)
bash mobile/scripts/build-android-rust.sh release
cd mobile && flutter build apk --release --target-platform android-arm64 \
  --tree-shake-icons --split-debug-info=build/symbols --obfuscate

# 3. iOS (aarch64-apple-ios static XCFramework)
bash mobile/scripts/build-ios-rust.sh
cd mobile && flutter build ios --release --no-codesign
```

- **Android:** Acquires `WifiManager.MulticastLock`, discovers Wi-Fi/Hotspot/VPN IPs via `ConnectivityManager`, runs a `dataSync` foreground service + `WIFI_MODE_FULL_LOW_LATENCY` + WakeLock during active transfers/Web Drop, streams SAF & Share-Sheet files zero-copy via JNI FDs, shares/installs `.apk` & split `.apks` apps via `PackageInstaller`, and exports completed files to `Downloads/Veloce` (zero-copy `renameTo` on Android 11+) or a custom SAF folder.
- **iOS:** Declares `_veloce._udp` Bonjour + Local Network + Camera permissions, force-loads `VeloceCore.xcframework`, exposes received files in the iOS Files app (`Documents/Veloce`), and auto-pauses active transfers on `AppLifecycleState.paused`.

### 3. Command-Line Interface (`veloce`)

```bash
cargo build --release -p veloce-cli

# Send files or folders (prints veloce1... ticket + Unicode QR + advertises on LAN)
./target/release/veloce send ./video.mp4 --relay relay.example.com:7878

# Receive via global ticket or veloce:// URI
./target/release/veloce receive veloce1... -o ./downloads --streams 8

# Discover nearby LAN peers over mDNS + UDP beacon
./target/release/veloce peers --timeout 5

# Browser Web Drop (share or receive via any browser on the same Wi-Fi)
./target/release/veloce web send ./photos ./report.pdf --pin 4829
./target/release/veloce web send --text "https://example.com" --pin 4829
./target/release/veloce web receive -o ./downloads --pin 1357
```

### 4. Self-Hosting `veloce-relay`

`veloce-relay` is a single stateless UDP binary requiring zero database, TLS certificates, or disk storage:

```bash
cargo build --release -p veloce-relay

./target/release/veloce-relay \
  --bind 0.0.0.0:7878 \
  --max-peers 10000 \
  --max-peers-per-ip 16 \
  --max-mbps-per-ip 64
```

Open UDP port `7878` on your firewall and point Desktop Settings, Mobile Settings, or `veloce --relay` to `your-domain.example.com:7878`. See [deploy/relay/ZERO_COST_GLOBAL_GUIDE.md](deploy/relay/ZERO_COST_GLOBAL_GUIDE.md) for Docker, `docker-compose`, systemd, and free-tier VPS setup.

---

## Benchmarks

Non-root empirical impairment benchmark in `bench/`:

```bash
cargo run --release -p veloce-bench -- \
  --lan-size-mb 64 --wan-size-mb 8 --wan-tcp-max-secs 12 \
  --rtt-ms 100 --loss-pct 1.0 --streams 8 --chunk-kb 1024
```

### Verified Results (Userspace Impairment Harness)

| Scenario | Transport | Total Throughput | Steady-State Throughput | Notes |
| :--- | :--- | ---: | ---: | :--- |
| **Clean LAN Loopback** (256 MiB, 0 ms RTT, 0% loss) | **Veloce LAN mTLS 1.3 + BLAKE3** | **524.52 MB/s** (`0.49 s`) | **810.13 MB/s** (~6.5 Gbps) | Full Ed25519 mTLS 1.3 (`LanTcpLane`) + parallel BLAKE3 (`19 ms`) + disk write & `fsync` |
| **Clean LAN Loopback** (256 MiB, 0 ms RTT, 0% loss) | Single-Stream TCP (Kernel) | 1,754.22 MB/s | 1,754.99 MB/s | Unencrypted memory-to-memory kernel loopback baseline |
| **Impaired WAN LFN** (16 MiB, 100 ms RTT, 1% loss) | **Veloce QUIC (BBR, 8 streams)** | **7.70 MB/s** | **14.34 MB/s** | Packet drops recovered seamlessly; full Merkle verified (**`71.13x`** faster than TCP) |
| **Impaired WAN LFN** (100 ms RTT, 1% loss) | Single-Stream TCP (Empirical Proxy) | 0.20 MB/s | 0.20 MB/s | 2.46 MiB in 12.0 s cap, 16 drops (HoL congestion stall) |

### Linux Kernel `tc netem` Benchmark (Root Mode)

Reproduce against real Linux kernel `netem` queueing disciplines (requires `sudo` + `iproute2`):

```bash
sudo ./bench/run_netem_bench.sh 64 50 0.5
```

---

## Development & Verification

```bash
# Rust lints (including optional napi-rs bridge) and full workspace test suite
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p core-ffi --features napi-addon -- -D warnings
cargo test --workspace

# Desktop Electron build, native addon smoke test, and unit tests
npm --prefix ui run build:native
npm --prefix ui run test:native
npm --prefix ui run test:clips
node --test ui/scripts/test-transfer-recovery.mjs
npm --prefix ui run typecheck
npm --prefix ui run build

# Flutter analysis & widget/controller tests
cd mobile && flutter analyze --no-fatal-infos && flutter test
```

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
