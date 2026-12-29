# Mio

🏠 A Shadowsocks server for OpenWrt: reach your home network from anywhere.

- 🔐 Shadowsocks 2022 over TCP and UDP, with simple-obfs `http`
- 🦀 Built on shadowsocks-rust: one static binary of about 3 MB, x86_64 only
- 📦 `mio` is the prebuilt server; `luci-app-mio` adds the LuCI page and procd service

## 📱 Client

Shadowsocks 2022 with `obfs=http` (any host). Key: `openssl rand -base64 16` for `2022-blake3-aes-128-gcm`, `openssl rand -base64 32` for the others.

💡 Sysctl (`/etc/sysctl.d/`): `net.ipv4.tcp_fastopen=3`; for 10GbE gateways raise `net.core.rmem_max` and `net.core.wmem_max` to `16777216`, and `net.ipv4.tcp_rmem` / `net.ipv4.tcp_wmem` max to `33554432`.

## 🚀 Release

Bump `PKG_VERSION` in `mio/Makefile` → push tag `v<PKG_VERSION>`. CI tests, builds, and releases the binary, keeping the latest 3 releases and the latest workflow run.

## 🙏 Thanks

[shadowsocks-rust](https://github.com/shadowsocks/shadowsocks-rust) · [simple-obfs](https://github.com/shadowsocks/simple-obfs)
