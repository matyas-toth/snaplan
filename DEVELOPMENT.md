# Development

Use Rust 1.95 or newer and the platform's native C toolchain for Iroh's TLS provider. Linux needs a TUN-enabled kernel and `/dev/net/tun`. macOS uses the system utun driver. Windows builds require the MSVC Rust target and Visual Studio C++ Build Tools, and embed Wintun.

```sh
cargo build --locked --release
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Set `RUST_LOG=snaplan=debug` to inspect direct-link establishment and UDP addresses. Invites contain a room credential. Redact the full code from test logs, shell history, and issue reports.

## Linux integration test

The harness launches a host and two guests with real TUN devices on an isolated virtual Ethernet network. It verifies owner-to-guest reachability, direct guest-to-guest TCP and UDP, subnet broadcast, multicast, and interface cleanup when the owner exits. It also checks the host interface counters during the peer transfer.

Run the suite inside a new network namespace so test routes and devices stay isolated.

```sh
unshare -Urn python3 tests/lan.py target/release/snaplan
```

If your distribution disables unprivileged user namespaces, run `sudo unshare --net python3 tests/lan.py target/release/snaplan`. The integration test needs Python 3, `ip` from iproute2, and `ping`.

Add `--benchmark` to report TCP rates over the SnapLAN mesh and the raw veth underlay. The default test sends 32 MiB and the benchmark sends 128 MiB over each path. Compare repeated release builds on the same hardware for regression checks. For a sustained WAN benchmark, run `iperf3 -s -B <host-overlay-ip>` on one physical machine and `iperf3 -c <host-overlay-ip> -t 30` from another. Compare against the same physical link without the overlay and record RTT, CPU use, and throughput. Test the actual access networks you plan to use.

## Protocol

- Each process generates an ephemeral Iroh endpoint identity. A versioned, base64url invite contains the owner identity, its UDP candidates, the selected /24, and a 32-byte random capability.
- The guest authenticates the host through Iroh and presents its capability over a QUIC stream. The owner assigns an address for the duration of the room and sends membership snapshots over the encrypted control connection.
- Guests authenticate each other against that roster and dial each other directly, attempting both directions when needed. The owner observes and shares each guest's public-facing address as seen on its own direct connection. A guest leaves the mesh when its control connection ends.
- The interface transmits IPv4 datagrams. Each receiver validates the source against the address assigned to the authenticated peer and only injects traffic destined for itself or a discovery group. Owner and guests forward their locally generated broadcast copies directly to members.

## npm packages

The root package is a small launcher. Six optional packages contain the release executables. npm automatically selects the package for its OS and architecture. The published Linux packages target glibc as provided by Ubuntu 22.04 and newer.

To pack locally, choose the Rust target triple for your machine and replace it in the commands below.

```sh
cargo build --locked --release --target x86_64-unknown-linux-gnu
node scripts/package-native.mjs x86_64-unknown-linux-gnu
npm pack ./dist/snaplan-linux-x64 --pack-destination dist
npm pack --pack-destination dist
npm install --global --include=optional ./dist/snaplan-linux-x64-0.1.0.tgz ./dist/snaplan-0.1.0.tgz
snaplan --version
```

## Releases

Update the version in `Cargo.toml`, `Cargo.lock`, and `package.json`, including all six optional dependency versions. The [release workflow](.github/workflows/release.yml) builds and smoke-tests each native npm package on a hosted runner. It publishes the platform packages first, followed by the launcher.

Configure npm trusted publishing for each package with the repository, workflow filename `release.yml`, and GitHub environment `npm`. A manual run of the workflow builds the initial platform tarballs. If the packages need to be created through an authenticated maintainer session first, publish those tarballs and the launcher from that session, then configure trusted publishing for subsequent versions. Push a tag matching the package version when the registry is ready. [npm trusted publishing](https://docs.npmjs.com/trusted-publishers/)
