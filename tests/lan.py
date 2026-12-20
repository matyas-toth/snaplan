#!/usr/bin/env python3
"""Exercise the release binary in three isolated Linux network namespaces."""
import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile
import time

SUBNET = "10.77.0"
UNDERLAY = "192.0.2"
PAYLOAD_MIB = 32
BENCHMARK_MIB = 128

RECEIVER = """
import socket, sys, time
mode, addr, destination, amount = sys.argv[1:]
if mode == "tcp":
    with socket.socket() as server:
        server.settimeout(20)
        server.bind((addr, 9898))
        server.listen(1)
        print("ready", flush=True)
        with server.accept()[0] as peer:
            received = 0
            started = time.monotonic()
            while chunk := peer.recv(256 * 1024):
                assert chunk == bytes([42]) * len(chunk)
                received += len(chunk)
            assert received == int(amount), received
            elapsed = time.monotonic() - started
            print(f"{received * 8 / elapsed / 1e6:.1f} Mbit/s")
else:
    with socket.socket(type=socket.SOCK_DGRAM) as peer:
        peer.settimeout(10)
        peer.bind(("", 9899))
        if mode == "multicast":
            peer.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP,
                            socket.inet_aton(destination) + socket.inet_aton(addr))
        print("ready", flush=True)
        data, (source, _) = peer.recvfrom(1024)
        assert data == b"SnapLAN discovery test", data
        print(source)
"""

SENDER = """
import socket, sys, time
mode, addr, destination, amount = sys.argv[1:]
if mode == "tcp":
    with socket.create_connection((destination, 9898), timeout=12, source_address=(addr, 0)) as peer:
        block = bytes([42]) * (256 * 1024)
        for _ in range(int(amount) // len(block)):
            peer.sendall(block)
        peer.shutdown(socket.SHUT_WR)
else:
    with socket.socket(type=socket.SOCK_DGRAM) as peer:
        peer.bind((addr, 0))
        peer.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
        if mode == "multicast":
            peer.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_IF, socket.inet_aton(addr))
        for _ in range(5):
            peer.sendto(b"SnapLAN discovery test", (destination, 9899))
            time.sleep(0.03)
"""


def command(*args, **kwargs):
    return subprocess.run(args, check=True, text=True, timeout=30, **kwargs)


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def until(check, timeout=12):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = check()
        if result:
            return result
        time.sleep(0.05)
    raise RuntimeError("timed out waiting for test process")


class Namespace:
    def __init__(self, number, stack):
        self.number = number
        self.address = f"{UNDERLAY}.{number}"
        anchor = subprocess.Popen(["unshare", "--net", "sleep", "infinity"])
        stack.callback(stop, anchor)
        self.pid = str(anchor.pid)
        parent_ns = Path("/proc/self/ns/net").readlink()
        child_ns = Path(f"/proc/{self.pid}/ns/net")
        until(lambda: child_ns.readlink() != parent_ns)

        self.switch_port = f"switch{number}"
        command("ip", "link", "add", self.switch_port, "type", "veth", "peer", "name", "wire0", "netns", self.pid)
        command("ip", "link", "set", self.switch_port, "master", "snap-switch")
        command("ip", "link", "set", self.switch_port, "up")
        command(*self.enter("ip", "link", "set", "lo", "up"))
        command(*self.enter("ip", "addr", "add", f"{self.address}/24", "dev", "wire0"))
        command(*self.enter("ip", "link", "set", "wire0", "up"))

    def enter(self, *args):
        return ("nsenter", "--net", "--target", self.pid, "--", *args)

    def cli(self, stack, logdir, binary, *args, stdin=None, label=None):
        log = logdir / f"{label or self.number}.log"
        output = stack.enter_context(log.open("w"))
        process = subprocess.Popen(
            self.enter(binary, *args, "--no-port-map"), stdout=output, stderr=output,
            stdin=subprocess.PIPE if stdin is not None else subprocess.DEVNULL, text=True,
        )
        stack.callback(stop, process)
        if stdin is not None:
            process.stdin.write(stdin + "\n")
            process.stdin.close()
        return process, log

    def bytes_on_switch_port(self):
        output = command("ip", "-j", "-s", "link", "show", "dev", self.switch_port, capture_output=True)
        stats = json.loads(output.stdout)[0]["stats64"]
        return stats["rx"]["bytes"] + stats["tx"]["bytes"]


def wait_output(process, log, pattern):
    def check():
        output = log.read_text()
        match = re.search(pattern, output, re.MULTILINE)
        if not match and process.poll() is not None:
            raise RuntimeError(f"process exited with {process.returncode} before emitting {pattern!r}")
        return match
    return until(check)


def transfer(stack, logdir, sender, receiver, mode, src, dst, group=None, mib=PAYLOAD_MIB):
    amount = str(mib * 1024 * 1024)
    destination = group or dst
    log = logdir / "traffic.log"
    with log.open("w") as output:
        server = subprocess.Popen(
            receiver.enter(sys.executable, "-c", RECEIVER, mode, dst, destination, amount),
            stdout=output, stderr=output, text=True,
        )
        stack.callback(stop, server)
        wait_output(server, log, "^ready$")
        command(*sender.enter(sys.executable, "-c", SENDER, mode, src, destination, amount))
        if server.wait(timeout=20):
            raise RuntimeError(f"{mode} transfer failed")
    detail = log.read_text().splitlines()[-1]
    if mode != "tcp":
        assert detail == src, (detail, src)
    return detail


def run(binary, benchmark):
    with tempfile.TemporaryDirectory(prefix="snaplan-test-") as directory:
        logdir = Path(directory)
        try:
            with ExitStack() as stack:
                command("ip", "link", "add", "snap-switch", "type", "bridge")
                stack.callback(command, "ip", "link", "del", "snap-switch")
                command("ip", "link", "set", "snap-switch", "up")
                host, alice, bob = [Namespace(i, stack) for i in range(1, 4)]
                owner, log = host.cli(stack, logdir, binary, "create", "--port", "45555",
                                      "--advertise", host.address + ":45555")
                invite = wait_output(owner, log, r"^Invite: (snaplan1_\S+)$").group(1)
                wait_output(owner, log, r"^Address: 10\.77\.0\.1 \(")
                client_a, log = alice.cli(stack, logdir, binary, "join", "-", stdin=invite)
                wait_output(client_a, log, r"^Address: 10\.77\.0\.2 \(")
                client_b, log = bob.cli(stack, logdir, binary, "join", "-", stdin=invite)
                wait_output(client_b, log, r"^Address: 10\.77\.0\.3 \(")

                command(*alice.enter("ping", "-c", "1", "-W", "3", SUBNET + ".1"))
                command(*alice.enter("ping", "-c", "3", "-i", ".2", "-w", "6", SUBNET + ".3"))
                before = host.bytes_on_switch_port()
                mib = BENCHMARK_MIB if benchmark else PAYLOAD_MIB
                rate = transfer(stack, logdir, alice, bob, "tcp", SUBNET + ".2", SUBNET + ".3", mib=mib)
                assert host.bytes_on_switch_port() - before < 1024 * 1024, "bulk traffic passed through the owner"
                print(f"Direct overlay TCP, {mib} MiB: {rate}")
                if benchmark:
                    baseline = transfer(stack, logdir, alice, bob, "tcp", alice.address, bob.address, mib=mib)
                    print(f"Underlay TCP, {mib} MiB: {baseline}")
                for mode, group in [("udp", None), ("broadcast", SUBNET + ".255"), ("multicast", "239.77.0.1")]:
                    transfer(stack, logdir, alice, bob, mode, SUBNET + ".2", SUBNET + ".3", group)

                owner.send_signal(signal.SIGTERM)
                assert owner.wait(timeout=5) == 0
                client_a.wait(timeout=5)
                client_b.wait(timeout=5)
                for node in (host, alice, bob):
                    result = command(*node.enter("ip", "-4", "addr"), capture_output=True)
                    assert SUBNET not in result.stdout, "virtual interface survived room shutdown"
        except Exception:
            for log in sorted(logdir.glob("*.log")):
                print(f"{log.name}\n{re.sub(r'snaplan1_\S+', '[invite redacted]', log.read_text())}", file=sys.stderr)
            raise


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--benchmark", action="store_true", help="also measure raw underlay TCP")
    args = parser.parse_args()
    run(args.binary.resolve(strict=True), args.benchmark)
