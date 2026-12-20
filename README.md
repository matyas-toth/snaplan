<img src="assets/icon.svg" width="64" height="64" alt="">

# SnapLAN

**Create a private LAN between strangers anywhere in the world with one command.**

SnapLAN gives each participant an IPv4 address on a temporary, encrypted virtual LAN. Use it for direct-IP multiplayer, file sharing, development servers, remote devices, or LAN discovery when the app can use the virtual interface. The packet path runs entirely in Rust.

## Install

Build and run from source while the npm release is pending.

```sh
cargo build --locked --release
```

Once published, install the CLI with `npm install -g snaplan`. The npm launcher starts a native executable built for Linux glibc, macOS, or Windows on x64 or ARM64. Node.js 20+ is required for the npm launcher. The standalone Rust executable runs independently of Node.

Creating a virtual interface requires root or `CAP_NET_ADMIN` on Linux, root on macOS, and an Administrator terminal on Windows. The Windows build embeds Wintun. Use `sudo ./target/release/snaplan …` with a local build on Linux or macOS. If you installed through a user-managed Node environment, run the launcher with `sudo "$(command -v node)" "$(command -v snaplan)" …` so sudo can find your installation.

## Create and join

In one terminal, create a room.

```text
$ snaplan create
Network created
Invite: snaplan1_…
Address: 10.77.0.1 (tun0)
```

Send the full invite privately to your friend. Keep the host command running.

```text
$ snaplan join snaplan1_…
Connected
Address: 10.77.0.2 (tun0)
```

Use `snaplan join -` to read the code from standard input and keep it out of the command line. The code includes the host's public key, direct UDP addresses, and a random 256-bit invitation secret. Anyone with the code can join while the room is open. Members learn each other's direct addresses. Services that listen on the virtual interface are reachable by room members, subject to the local firewall.

As a quick test, serve a directory on the host with `python3 -m http.server 8000 --bind 10.77.0.1`, then open `http://10.77.0.1:8000` from the guest. For LAN games, try discovery first, then use the host's SnapLAN IP if the game selects a different interface.

The room ends when the owner exits or its eight-hour lifetime expires. Set a shorter lifetime with `snaplan create --ttl-minutes 30`. Addresses are assigned in order and reserved until the room ends, with up to 253 guest admissions per room. Choose a different RFC 1918 /24 with `--subnet` if `10.77.0.0/24` conflicts with an existing route. Guests use the subnet embedded in the invite.

## Direct connectivity

An invite needs at least one reachable host address. SnapLAN supports peers on the same physical LAN, public IPv4 or IPv6 UDP, and automatic gateway mapping via UPnP, PCP, or NAT-PMP where available. With a known public endpoint, use `snaplan create --port 45555 --advertise PUBLIC_IP:45555`. The local UDP firewall must allow the traffic. Use `--no-port-map` to disable gateway mapping.

SnapLAN disables Iroh relays and public address discovery. The room owner supplies membership and exchanges direct address candidates. Every pair of peers establishes its own encrypted UDP connection. Devices behind restrictive NAT, carrier-grade NAT, or networks that block UDP may be unable to connect. A guest may reach the owner while its direct link to another guest remains unavailable. If the owner's addresses change, create a fresh invite. [Iroh connectivity FAQ](https://docs.iroh.computer/about/faq)

The virtual interface carries IPv4 unicast plus broadcast and multicast packets that the operating system sends to that interface. Layer-2 protocols, IPv6 overlay addresses, and applications that bind exclusively to another interface are outside the current scope. Discovery support varies by app and operating system.

## Packet path

SnapLAN uses Iroh's authenticated QUIC datagrams with one IP packet per datagram and a 1,150-byte interface MTU. Separate QUIC streams handle admission and membership. The forwarding path uses an indexed route table, shared packet buffers, and bounded queues. It batches packets that are already available to reduce QUIC locking and wakeups. QUIC congestion control and UDP offloads depend on Iroh and the platform. There is no central data path.

See [development and benchmarks](DEVELOPMENT.md) or [contribution guidelines](CONTRIBUTIONS.md). SnapLAN is released under the [MIT license](LICENSE).
