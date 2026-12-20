# Security Policy & Cryptographic Architecture

## Cryptographic Guarantees

1. **Identity & Mutual Authentication (Ed25519 + mTLS 1.3)**
   - Desktop and Mobile instances generate a persistent Ed25519 keypair (`PeerIdentity::load_or_generate`, written with mode `0600` on Unix) embedded into a self-signed X.509 certificate (`rcgen`), allowing users to pin **Trusted Devices** for zero-prompt auto-accept across restarts. Ephemeral CLI sessions generate a fresh Ed25519 keypair per invocation.
   - A peer's `NodeId` is its 32-byte Ed25519 public key (encoded as Base32 in `veloce1...` tickets, mDNS TXT records, and LAN presence beacons).
   - Custom `rustls` `ServerCertVerifier` and `ClientCertVerifier` implementations (`Ed25519PeerVerifier`) extract the Ed25519 SubjectPublicKeyInfo from the peer certificate and require an exact match against the expected `NodeId` on both QUIC (`veloce/1`, `veloce-stream/1`, `veloce-stream/2`) and same-port LAN TCP (`veloce-lan/1`) connections. Connections are terminated during the TLS 1.3 handshake if identities do not match.

2. **Chunk Integrity & Resume Safety (BLAKE3 Merkle Tree & Hash Chains)**
   - Indexed transfers verify each chunk's domain-separated BLAKE3 Merkle inclusion proof (`0x00` leaf / `0x01` internal) against the offered root before writing to a `.veloce.part` file or advancing the atomic `.veloce-resume-*.state` bitfield.
   - `veloce-stream/2` LAN streams verify ordered BLAKE3 chunk checksums over mutually authenticated QUIC, persist BLAKE3 hash-chained partial checkpoints (`.veloce-stream-*.state`) verified before resuming on reconnect, validate offered lengths and authenticated EOF, and publish via cross-filesystem `O_CREAT | O_EXCL` + atomic rename.

3. **Path Traversal, SSRF & Filesystem Isolation**
   - `core-protocol` validates every manifest `relative_path`, rejecting empty segments, `.` / `..` traversal components, leading slashes, Windows drive prefixes, backslashes, NUL bytes, and control characters.
   - `core-storage` verifies all resolved destination paths stay strictly inside the user-selected output directory and skips symlinks when indexing send sources.
   - Pure-Rust UPnP IGD discovery (`port_map.rs`) enforces a LAN-only SSRF guard so SOAP control requests cannot be redirected to external hosts.
   - Android `.apks` bundle installation (`AppPackages.kt`) validates archive entries and enforces strict uncompressed size bounds before staging into `PackageInstaller` sessions.

4. **Blind End-to-End Encrypted Relay (`veloce-relay`)**
   - All transfer traffic routed through `veloce-relay` remains encrypted inside peer-to-peer QUIC / TLS 1.3 packets. The relay cannot inspect, modify, or forge payloads, filenames, or session contents.
   - To prevent UDP amplification and memory exhaustion, `veloce-relay` enforces:
     - Strict `2,048 B` maximum UDP datagram length prior to deserialization and `1,600 B` maximum `RelayForward` payload.
     - Per-source-IP token-bucket packet (`4,000 pkt/s`, burst `8,000`) and bandwidth (`8 MiB/s`, burst `16 MiB` default, configurable via `--max-mbps-per-ip`) rate limiters.
     - Tighter per-IP control-plane bucket (`30 req/s`, burst `60`) for `StunRequest`, `RelayRegister`, `PeerLookup`, and `PunchNotify`.
     - Bounded peer table (`10,000` global peers, `16` peers per IP, `8` local addresses per peer, `65,536` tracked rate-limit IPs).

5. **Browser Web Drop Security Model (`web_drop.rs`)**
   - Every Browser Web Drop session binds an ephemeral local HTTP/1.1 server gated by a cryptographically random 128-bit URL path token (`/<32-hex>`), strict `Content-Security-Policy` headers, a `16` concurrent connection cap, `16 KiB` header cap (`10 s` timeout), and sanitized filenames published via noclobber atomic rename.
   - Optional PIN protection authenticates via `HttpOnly; SameSite=Strict` cookies or headers with a `350 ms` failed-attempt brute-force delay.
   - Quick Text uploads (`/text`) enforce valid UTF-8 and a `256 KB` payload ceiling, tagged with the versioned `Veloce-Clip/1 <id>` envelope so ordinary `.txt` files are never misclassified as clips.
   - **Transport Scope Caveat:** Browser Web Drop serves plain HTTP/1.1 over the local Wi-Fi or Hotspot subnet so unmodified mobile/desktop browsers can connect without self-signed certificate warnings. Use Browser Web Drop only on trusted local networks; for untrusted or public networks, use Veloce's native Ed25519 mTLS 1.3 QUIC transport.

6. **Memory Safety (`unsafe` Audit)**
   - The read-only memory mapping in `core/core-storage/src/chunker.rs` is bypassed under `TransferProfile::Mobile`.
   - The Android document bridge (`core/core-mobile-ffi/src/android_documents.rs`) takes ownership of a file descriptor detached by the platform picker via JNI (`FromRawFd`) after validating descriptor bounds; Rust closes the descriptor automatically when the transfer or registration drops.
   - All network deserialization (`postcard` wire frames, `veloce1...` tickets, `0x1BVLC` UDP signaling headers, HTTP/1.1 headers) enforces explicit upper bounds before allocation and is covered by adversarial boundary unit tests.

## Reporting a Vulnerability

If you discover a security vulnerability in Veloce (cryptographic, transport, parser DoS, path traversal, Web Drop auth/header handling, or FFI memory safety), please open a private security advisory on GitHub (`https://github.com/Niloyyy/Veloce/security/advisories/new`) with reproduction steps and affected versions rather than filing a public issue.
