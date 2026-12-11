"""Verify live Parlor P2pKit LAN TCP Noise-XX v2 handshakes and encrypted records."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import select
import socket
import subprocess
import sys

WG_INTERFACE = "ui-wg"
MC_INTERFACE = "en9"
MC_ADDRESSES = {"host": "10.204.1.1", "peer": "10.204.1.2"}

PROTOCOL_ID = "p2pkit-noise-xx-v2"
INITIATOR_PREFACE = b"P2KS\x01\x02\x00\x01\x01\x00\x00\x00\x00\x00\x00\x00"
RESPONDER_PREFACE = b"P2KS\x01\x02\x00\x01\x02\x00\x00\x00\x00\x00\x00\x00"
PLAINTEXT_MAGIC = b"PP2K"
PLAINTEXT_FRAME_PREFIX = b"PP2K\x01"
NOISE_FLIGHT1_LEN = 32
NOISE_FLIGHT2_LEN = 96
NOISE_FLIGHT3_LEN = 64
RECORD_MIN_LEN = 16
RECORD_MAX_LEN = 16400
MAX_PENDING_BYTES = 2 * 1024 * 1024
MAX_FLOW_BUFFER_BYTES = 2 * 1024 * 1024


def host_pid(phone, bundle, guest_pid):
    state = json.loads(subprocess.check_output(
        ["x86sim", "--phone", phone, "app-state", bundle, "--json"], timeout=20))
    app, = state["apps"]
    process, = app["processes"]
    pid = process["host_pid"]
    if (state["schema"] != 1 or state["phone"] != phone or app["bundle_id"] != bundle
            or app["running"] is not True or type(guest_pid) is not int or guest_pid <= 0
            or process["pid"] != guest_pid or type(pid) is not int or pid <= 0):
        raise RuntimeError("App state did not identify the Parlor process on this runner")
    return pid


def parse_ss_tcp_ports(output, pid, *, states=("LISTEN", "ESTAB")):
    target = re.compile(rf"\bpid={int(pid)},")
    allowed = set(states)
    result = set()
    for line in output.splitlines():
        fields = line.split()
        if len(fields) < 6 or fields[0] not in allowed:
            continue
        if not target.search(line):
            continue
        local_addr = fields[3]
        if ":" not in local_addr:
            continue
        port_text = local_addr.rsplit(":", 1)[1]
        if port_text.isdigit():
            port = int(port_text)
            if 1 <= port <= 65535:
                result.add(port)
    return sorted(result)


def listen_ports(pid):
    output = subprocess.check_output(["sudo", "-n", "ss", "-Htanp"], text=True, timeout=20)
    result = parse_ss_tcp_ports(output, pid, states=("LISTEN",))
    if not result:
        raise RuntimeError("Parlor process has no identifiable TCP listening socket")
    return result


def ports(pid):
    output = subprocess.check_output(["sudo", "-n", "ss", "-Htanp"], text=True, timeout=20)
    result = parse_ss_tcp_ports(output, pid, states=("LISTEN", "ESTAB"))
    if not result:
        raise RuntimeError("Parlor process has no identifiable TCP socket")
    return result


def remote_ports(pid):
    # The parent and child take turns using the authenticated runner rendezvous.
    with socket.socket(fileno=os.dup(int(os.environ["PARLOR_COORDINATOR_FD"]))) as conn:
        conn.settimeout(60)
        with conn.makefile("rb", buffering=0) as stream:
            for request in ({"stage": "command", "p2_pid": pid}, {"stage": "ports"}):
                conn.sendall(json.dumps(request).encode() + b"\n")
                reply = json.loads(stream.readline(65536))
                if reply["stage"] != request["stage"]:
                    raise RuntimeError("Unexpected socket ownership response")
            peer_ports = reply["ports"]
            if (not isinstance(peer_ports, list) or not peer_ports
                    or any(type(port) is not int or not 1 <= port <= 65535 for port in peer_ports)):
                raise RuntimeError("Invalid peer TCP port list")
            return peer_ports


def wireguard_snapshot():
    command = ["sudo", "-n", "wg", "show", WG_INTERFACE]
    handshake_key, handshake = subprocess.check_output(
        [*command, "latest-handshakes"], text=True, timeout=20).split()
    key, rx, tx = subprocess.check_output(
        [*command, "transfer"], text=True, timeout=20).split()
    handshake, rx, tx = int(handshake), int(rx), int(tx)
    if key != handshake_key or min(handshake, rx, tx) <= 0:
        raise RuntimeError("WireGuard lacks a handshake and bidirectional witness")
    return key, handshake, rx, tx


def parse_ipv4_tcp(ip):
    """Parse an unfragmented IPv4 TCP packet into endpoints, seq, flags, and payload."""
    if len(ip) < 40 or (ip[0] >> 4) != 4 or ip[9] != 6 or (int.from_bytes(ip[6:8], "big") & 0x3fff):
        return None
    ihl = (ip[0] & 0x0f) * 4
    total = int.from_bytes(ip[2:4], "big")
    if not 20 <= ihl <= total - 20 or total > len(ip):
        return None
    tcp = ip[ihl:total]
    data_offset = (tcp[12] >> 4) * 4
    if not 20 <= data_offset <= len(tcp):
        return None
    src = (socket.inet_ntoa(ip[12:16]), int.from_bytes(tcp[0:2], "big"))
    dst = (socket.inet_ntoa(ip[16:20]), int.from_bytes(tcp[2:4], "big"))
    seq = int.from_bytes(tcp[4:8], "big")
    flags = tcp[13]
    payload = tcp[data_offset:]
    return src, dst, seq, flags, payload


class _TcpHalfStream:
    """In-order TCP byte-stream reassembler anchored at the SYN sequence number."""

    def __init__(self, isn):
        self.isn = isn & 0xffffffff
        self.base_seq = (isn + 1) & 0xffffffff
        self.next_rel = 0
        self.pending = {}
        self.pending_bytes = 0
        self.buf = bytearray()

    def push(self, seq, payload):
        if not payload:
            return
        expected_seq = (self.base_seq + self.next_rel) & 0xffffffff
        diff = ((seq - expected_seq + 0x80000000) & 0xffffffff) - 0x80000000
        start = self.next_rel + diff
        end = start + len(payload)
        if end <= self.next_rel:
            return
        if start < self.next_rel:
            payload = payload[self.next_rel - start:]
            start = self.next_rel
        existing = self.pending.get(start)
        if existing is None or len(payload) > len(existing):
            if existing is not None:
                self.pending_bytes -= len(existing)
            if self.pending_bytes + len(payload) > MAX_PENDING_BYTES:
                raise RuntimeError("TCP reassembly buffer exceeded limit")
            self.pending[start] = bytes(payload)
            self.pending_bytes += len(payload)
        while self.pending:
            ready = [offset for offset in self.pending if offset <= self.next_rel]
            if not ready:
                break
            offset = min(ready)
            chunk = self.pending.pop(offset)
            self.pending_bytes -= len(chunk)
            if offset + len(chunk) <= self.next_rel:
                continue
            if offset < self.next_rel:
                chunk = chunk[self.next_rel - offset:]
            if len(self.buf) + len(chunk) > MAX_FLOW_BUFFER_BYTES:
                raise RuntimeError("TCP stream buffer exceeded limit")
            self.buf.extend(chunk)
            self.next_rel += len(chunk)


class _NoiseV2Flow:
    """Cryptographic framing verifier for a single P2pKit LAN TCP Noise-XX v2 flow."""

    def __init__(self, client_ep, server_ep, client_isn):
        self.client_ep = client_ep
        self.server_ep = server_ep
        self.c2s = _TcpHalfStream(client_isn)
        self.s2c = None
        self.c2s_state = "preface"
        self.s2c_state = "preface"
        self.c2s_handshake_done = False
        self.s2c_handshake_done = False
        self.error = None
        self.preplay_rx = 0
        self.preplay_tx = 0
        self.play_rx = 0
        self.play_tx = 0

    @property
    def handshake_v2_verified(self):
        return self.c2s_handshake_done and self.s2c_handshake_done and self.error is None

    def set_server_isn(self, server_isn):
        if self.s2c is None:
            self.s2c = _TcpHalfStream(server_isn)

    def feed_c2s(self, seq, payload, in_play):
        if self.error is not None:
            return
        try:
            self.c2s.push(seq, payload)
        except RuntimeError as exc:
            self.error = str(exc)
            return
        self._advance_c2s(in_play)

    def feed_s2c(self, seq, payload, in_play):
        if self.error is not None or self.s2c is None:
            return
        try:
            self.s2c.push(seq, payload)
        except RuntimeError as exc:
            self.error = str(exc)
            return
        self._advance_s2c(in_play)

    def _fail(self, reason):
        if self.error is None:
            self.error = reason

    def _consume_records(self, buf, direction, in_play):
        while len(buf) >= 2:
            rec_len = int.from_bytes(buf[:2], "big")
            if not RECORD_MIN_LEN <= rec_len <= RECORD_MAX_LEN:
                self._fail(f"Out-of-range Noise-XX v2 record length ({rec_len})")
                return
            if len(buf) < 2 + rec_len:
                return
            if bytes(buf[2:7]) == PLAINTEXT_FRAME_PREFIX:
                self._fail("Plaintext P2pKit frame detected in encrypted stream")
                return
            del buf[:2 + rec_len]
            if in_play and self.handshake_v2_verified:
                if direction == "rx":
                    self.play_rx += 1
                else:
                    self.play_tx += 1
            else:
                if direction == "rx":
                    self.preplay_rx += 1
                else:
                    self.preplay_tx += 1

    def _advance_c2s(self, in_play):
        buf = self.c2s.buf
        while self.error is None:
            if self.c2s_state == "preface":
                if len(buf) >= 4 and bytes(buf[:4]) == PLAINTEXT_MAGIC:
                    self._fail("Plaintext P2pKit stream detected (security downgrade)")
                    return
                if len(buf) < len(INITIATOR_PREFACE):
                    return
                if bytes(buf[:len(INITIATOR_PREFACE)]) != INITIATOR_PREFACE:
                    self._fail("Invalid P2KS initiator preface")
                    return
                del buf[:len(INITIATOR_PREFACE)]
                self.c2s_state = "flight1"
            elif self.c2s_state == "flight1":
                if len(buf) < 2:
                    return
                length = int.from_bytes(buf[:2], "big")
                if length != NOISE_FLIGHT1_LEN:
                    self._fail(f"Invalid Noise XX flight 1 length ({length})")
                    return
                if len(buf) < 2 + length:
                    return
                del buf[:2 + length]
                self.c2s_state = "flight3"
            elif self.c2s_state == "flight3":
                if len(buf) < 2:
                    return
                length = int.from_bytes(buf[:2], "big")
                if length != NOISE_FLIGHT3_LEN:
                    self._fail(f"Invalid Noise XX flight 3 length ({length})")
                    return
                if len(buf) < 2 + length:
                    return
                del buf[:2 + length]
                self.c2s_handshake_done = True
                self.c2s_state = "records"
            else:
                self._consume_records(buf, "rx", in_play)
                return

    def _advance_s2c(self, in_play):
        buf = self.s2c.buf
        while self.error is None:
            if self.s2c_state == "preface":
                if len(buf) >= 4 and bytes(buf[:4]) == PLAINTEXT_MAGIC:
                    self._fail("Plaintext P2pKit stream detected (security downgrade)")
                    return
                if len(buf) < len(RESPONDER_PREFACE):
                    return
                if bytes(buf[:len(RESPONDER_PREFACE)]) != RESPONDER_PREFACE:
                    self._fail("Invalid P2KS responder preface")
                    return
                del buf[:len(RESPONDER_PREFACE)]
                self.s2c_state = "flight2"
            elif self.s2c_state == "flight2":
                if len(buf) < 2:
                    return
                length = int.from_bytes(buf[:2], "big")
                if length != NOISE_FLIGHT2_LEN:
                    self._fail(f"Invalid Noise XX flight 2 length ({length})")
                    return
                if len(buf) < 2 + length:
                    return
                del buf[:2 + length]
                self.s2c_handshake_done = True
                self.s2c_state = "records"
            else:
                self._consume_records(buf, "tx", in_play)
                return


class NoiseV2Observer:
    """Track TCP flows on Parlor's listening port(s) and verify Noise-XX v2 framing."""

    def __init__(self, host_listen_ports, addresses=()):
        self.host_listen_ports = set(host_listen_ports)
        self.endpoints = tuple(addresses)
        self.flows = {}
        self.in_play = False
        self.play_host_ports = set()
        self.play_peer_ports = set()

    def begin_play(self, host_ports, peer_ports):
        self.play_host_ports = set(host_ports)
        self.play_peer_ports = set(peer_ports)
        self.in_play = True

    def process_packet(self, frame, eth_proto, pkt_type):
        if eth_proto != 0x0800:
            return
        parsed = parse_ipv4_tcp(frame)
        if not parsed:
            return
        src, dst, seq, flags, payload = parsed
        outgoing = pkt_type == socket.PACKET_OUTGOING
        if self.endpoints:
            if (src[0], dst[0]) != (self.endpoints if outgoing else self.endpoints[::-1]):
                return
        elif outgoing:
            return  # Loopback exposes each logical packet twice.

        syn = bool(flags & 0x02)
        ack = bool(flags & 0x10)
        if syn and not ack:
            if dst[1] not in self.host_listen_ports:
                return
            if self.endpoints and (dst[0], src[0]) != self.endpoints:
                return
            key = (src, dst)
            existing = self.flows.get(key)
            if existing is None:
                flow = _NoiseV2Flow(src, dst, seq)
                self.flows[key] = flow
            elif existing.c2s.isn != (seq & 0xffffffff) and not existing.handshake_v2_verified:
                flow = _NoiseV2Flow(src, dst, seq)
                self.flows[key] = flow
            else:
                flow = existing
            if payload:
                flow.feed_c2s((seq + 1) & 0xffffffff, payload, self.in_play)
            return

        if syn and ack:
            key = (dst, src)
            flow = self.flows.get(key)
            if flow is None:
                return
            flow.set_server_isn(seq)
            if payload:
                flow.feed_s2c((seq + 1) & 0xffffffff, payload, self.in_play)
            return

        flow = self.flows.get((src, dst))
        if flow is not None:
            if payload:
                flow.feed_c2s(seq, payload, self.in_play)
            return

        flow = self.flows.get((dst, src))
        if flow is not None:
            if payload:
                flow.feed_s2c(seq, payload, self.in_play)

    def summarize(self):
        if not self.in_play:
            raise RuntimeError("Gameplay phase marker was never received")
        matching = []
        for (client_ep, server_ep), flow in self.flows.items():
            if client_ep == server_ep:
                continue
            if server_ep[1] not in self.play_host_ports or client_ep[1] not in self.play_peer_ports:
                continue
            if self.endpoints and (server_ep[0], client_ep[0]) != self.endpoints:
                continue
            matching.append(flow)
        for flow in matching:
            if flow.error is not None:
                raise RuntimeError(flow.error)
        verified = [
            flow for flow in matching
            if flow.handshake_v2_verified and flow.play_tx > 0 and flow.play_rx > 0
        ]
        if not verified:
            if any(flow.handshake_v2_verified for flow in matching):
                raise RuntimeError("Missing bidirectional Noise-XX v2 records during gameplay")
            raise RuntimeError("Missing verified Parlor Noise-XX v2 TCP handshake and gameplay traffic")
        best = max(verified, key=lambda flow: flow.play_tx + flow.play_rx)
        return {
            "protocol": PROTOCOL_ID,
            "handshake_v2_verified": True,
            "noise_v2_tx": best.play_tx,
            "noise_v2_rx": best.play_rx,
        }


def _drain_capture(capture, observer):
    while select.select([capture], [], [], 0)[0]:
        frame, address = capture.recvfrom(65535)
        observer.process_packet(frame, address[1], address[2])


def observe(interface, host_listen_ports, addresses):
    observer = NoiseV2Observer(host_listen_ports, addresses)
    stdin_fd = sys.stdin.fileno()
    stdin_buf = bytearray()
    with socket.socket(socket.AF_PACKET, socket.SOCK_DGRAM, socket.htons(0x0003)) as capture:
        capture.bind((interface, 0x0003))
        print("ready", flush=True)
        running = True
        while running:
            ready, _, _ = select.select([capture, stdin_fd], [], [])
            if capture in ready:
                frame, address = capture.recvfrom(65535)
                observer.process_packet(frame, address[1], address[2])
            if stdin_fd in ready:
                chunk = os.read(stdin_fd, 4096)
                if not chunk:
                    _drain_capture(capture, observer)
                    break
                stdin_buf.extend(chunk)
                while b"\n" in stdin_buf:
                    raw_line, _, rest = stdin_buf.partition(b"\n")
                    stdin_buf = bytearray(rest)
                    line = raw_line.decode("utf-8").strip()
                    if not line:
                        continue
                    command = json.loads(line)
                    if command.get("stage") == "play":
                        _drain_capture(capture, observer)
                        observer.begin_play(command["host_ports"], command["peer_ports"])
                        print("playing", flush=True)
                    elif command.get("stage") == "stop":
                        _drain_capture(capture, observer)
                        running = False
                        break
    return observer.summarize()


class CaptureSession:
    """Handle for transitioning a live Noise-XX v2 capture from reconnect into gameplay."""

    def __init__(self, host, peer, cross, host_guest_pid, interface, process):
        self._host = host
        self._peer = peer
        self._cross = cross
        self._host_guest_pid = host_guest_pid
        self._process = process
        self._play_started = False
        self._peer_guest_pid = None
        self._wg_before = None
        self.result = {"interface": interface}

    def begin_play(self):
        if self._play_started:
            raise RuntimeError("Gameplay capture already started")
        if self._host.tag() != self._host_guest_pid:
            raise RuntimeError("Parlor host process changed during peer reconnect")
        peer_guest_pid = self._peer.tag()
        if not peer_guest_pid:
            raise RuntimeError("Parlor peer process unavailable after reconnect")
        host_ports = ports(self._host.linux_pid(self._host_guest_pid))
        peer_ports = (
            remote_ports(peer_guest_pid)
            if self._cross
            else ports(self._peer.linux_pid(peer_guest_pid))
        )
        if not self._cross:
            shared = set(host_ports) & set(peer_ports)
            host_ports = sorted(set(host_ports) - shared)
            peer_ports = sorted(set(peer_ports) - shared)
        if not host_ports or not peer_ports:
            raise RuntimeError("Parlor host and peer share no distinct TCP ports")
        self._wg_before = wireguard_snapshot() if self._cross else None
        self._peer_guest_pid = peer_guest_pid
        self._process.stdin.write(json.dumps({
            "stage": "play",
            "host_ports": host_ports,
            "peer_ports": peer_ports,
        }) + "\n")
        self._process.stdin.flush()
        if self._process.stdout.readline().strip() != "playing":
            raise RuntimeError("Noise-XX v2 capture failed to enter gameplay phase")
        self._play_started = True


@contextmanager
def during_play(host, peer, topology):
    cross = topology == "cross-runner-wireguard"
    interface = MC_INTERFACE if cross else "lo"
    host_guest_pid = host.tag()
    if not host_guest_pid:
        raise RuntimeError("Parlor host process unavailable before peer reconnect")
    host_listen_ports = listen_ports(host.linux_pid(host_guest_pid))
    addresses = [MC_ADDRESSES["host"], MC_ADDRESSES["peer"]] if cross else []
    args = [interface, host_listen_ports, addresses]
    with subprocess.Popen(
        ["sudo", "-n", sys.executable, "-B", str(Path(__file__).resolve()), json.dumps(args)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    ) as process:
        failed = False
        session = None
        try:
            if process.stdout.readline().strip() != "ready":
                raise RuntimeError("Noise-XX v2 capture failed to start")
            session = CaptureSession(host, peer, cross, host_guest_pid, interface, process)
            yield session
        except BaseException:
            failed = True
            raise
        finally:
            if process.stdin and not process.stdin.closed:
                try:
                    process.stdin.close()
                except OSError:
                    pass
            if failed:
                try:
                    process.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)
        process.wait(timeout=15)
        if not session._play_started:
            raise RuntimeError("Gameplay capture phase was never started")
        if process.returncode:
            detail = (process.stderr.read() or "").strip().splitlines()
            reason = detail[-1][:160] if detail else "Noise-XX v2 capture failed"
            raise RuntimeError(f"Noise-XX v2 capture failed: {reason}")
        session.result.update(json.load(process.stdout))
    if cross:
        before_key, before_handshake, before_rx, before_tx = session._wg_before
        key, handshake, rx, tx = wireguard_snapshot()
        if key != before_key or handshake < before_handshake:
            raise RuntimeError("WireGuard peer or handshake changed unexpectedly")
        if rx <= before_rx or tx <= before_tx:
            raise RuntimeError("WireGuard peer did not transfer in both directions")
        session.result.update(
            wg_interface=WG_INTERFACE,
            wg_handshake=handshake,
            wg_rx_bytes=rx - before_rx,
            wg_tx_bytes=tx - before_tx,
        )
    if host.tag() != host_guest_pid or peer.tag() != session._peer_guest_pid:
        raise RuntimeError("Parlor process changed during captured gameplay")


if __name__ == "__main__":
    print(json.dumps(observe(*json.loads(sys.argv[1]))))
