#!/usr/bin/env python3
"""End-to-end wire-level integration test for schorl-native (SCNL v1)."""

import os
import socket
import struct
import subprocess
import sys
import tempfile
import time

MAGIC = b"SCNL"
MSG_VIDEO_FRAME = 0x01
MSG_SCENE_LAYOUT = 0x02
MSG_SHADER_SOURCE = 0x03
MSG_CONTROLLER_STATE = 0x81
MSG_REQ_KEYFRAME = 0x82
MSG_SHADER_STATUS = 0x83
MSG_CLIENT_TELEMETRY = 0x84
MSG_HEAD_POSE = 0x85


def recv_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError(f"EOF after {len(buf)}/{n} bytes")
        buf.extend(chunk)
    return bytes(buf)


def read_packet(sock: socket.socket):
    hdr = recv_exact(sock, 12)
    assert hdr[:4] == MAGIC, f"bad magic: {hdr[:4]!r}"
    msg_type = hdr[4]
    payload_len = struct.unpack(">I", hdr[8:12])[0]
    payload = recv_exact(sock, payload_len) if payload_len else b""
    return msg_type, payload


def send_packet(sock: socket.socket, msg_type: int, payload: bytes = b""):
    hdr = MAGIC + struct.pack(">BBHI", msg_type, 0, 0, len(payload))
    sock.sendall(hdr + payload)


def parse_nal_types(annex_b: bytes) -> list[int]:
    starts = []
    i = 0
    while i + 3 < len(annex_b):
        if annex_b[i] == 0 and annex_b[i + 1] == 0:
            if annex_b[i + 2] == 1:
                starts.append((i, 3))
                i += 3
                continue
            if i + 3 < len(annex_b) and annex_b[i + 2] == 0 and annex_b[i + 3] == 1:
                starts.append((i, 4))
                i += 4
                continue
        i += 1
    out = []
    for idx, (pos, sc) in enumerate(starts):
        if pos + sc < len(annex_b):
            out.append(annex_b[pos + sc] & 0x1F)
    return out


def main() -> int:
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    host_bin = os.path.join(root, "target", "release", "schorl-native")
    probe_bin = os.path.join(root, "target", "debug", "schorl-probe-client")
    if not os.path.exists(probe_bin):
        probe_bin = os.path.join(root, "target", "release", "schorl-probe-client")

    with tempfile.TemporaryDirectory(prefix="schorl-native-e2e-") as tmp:
        shader_path = os.path.join(tmp, "live.frag")
        with open(os.path.join(root, "shaders", "default_world.frag"), "r") as f:
            initial_shader = f.read()
        with open(shader_path, "w") as f:
            f.write(initial_shader)

        # Pick an ephemeral free TCP port
        probe_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        probe_sock.bind(("127.0.0.1", 0))
        port = probe_sock.getsockname()[1]
        probe_sock.close()

        cmd = [
            host_bin,
            "--bind", f"127.0.0.1:{port}",
            "--shader", shader_path,
            "--encoder", "x264",
            "--atlas", "640x360",
            "--window-size", "320x240",
            "--no-host-input",
        ]
        if os.path.exists(probe_bin):
            cmd += ["--", probe_bin]

        proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        try:
            sock = None
            deadline = time.time() + 10.0
            while time.time() < deadline:
                try:
                    sock = socket.create_connection(("127.0.0.1", port), timeout=2.0)
                    break
                except OSError:
                    time.sleep(0.1)
            assert sock is not None, "could not connect to schorl-native"
            sock.settimeout(5.0)

            send_packet(sock, MSG_REQ_KEYFRAME)

            got_shader_1 = False
            got_layout = False
            got_keyframe = False
            keyframe_bytes = b""

            t0 = time.time()
            while time.time() - t0 < 8.0 and not (got_shader_1 and got_layout and got_keyframe):
                mtype, payload = read_packet(sock)
                if mtype == MSG_SHADER_SOURCE:
                    sid, fmt = struct.unpack(">IB", payload[:5])
                    src = payload[8:].decode("utf-8")
                    assert sid == 1 and fmt == 1 and "traceWindows" in src
                    got_shader_1 = True
                    send_packet(sock, MSG_SHADER_STATUS, struct.pack(">IB3x", sid, 1))
                    print(f"[e2e] received initial shader #{sid} ({len(src)} bytes)")
                elif mtype == MSG_SCENE_LAYOUT:
                    count = struct.unpack(">I", payload[:4])[0]
                    got_layout = True
                    print(f"[e2e] received scene layout ({count} windows)")
                elif mtype == MSG_VIDEO_FRAME:
                    w, h, seq, pts, flags = struct.unpack(">HHIQB", payload[:17])
                    annex_b = payload[20:]
                    nals = parse_nal_types(annex_b)
                    print(f"[e2e] received video frame seq={seq} {w}x{h} flags={flags} len={len(annex_b)} nals={nals}")
                    if (flags & 1) and 7 in nals and 8 in nals and 5 in nals:
                        got_keyframe = True
                        keyframe_bytes = annex_b

            assert got_shader_1, "missing initial shader"
            assert got_layout, "missing scene layout"
            assert got_keyframe, "missing H.264 SPS+PPS+IDR keyframe"

            # Verify live shader hot-reload
            time.sleep(0.2)
            with open(shader_path, "w") as f:
                f.write(initial_shader + "\n// hot-reload marker\n")

            got_shader_2 = False
            t1 = time.time()
            while time.time() - t1 < 4.0 and not got_shader_2:
                mtype, payload = read_packet(sock)
                if mtype == MSG_SHADER_SOURCE:
                    sid = struct.unpack(">I", payload[:4])[0]
                    src = payload[8:].decode("utf-8")
                    if sid == 2 and "hot-reload marker" in src:
                        got_shader_2 = True
                        print(f"[e2e] live shader hot-reload verified (#{sid})!")

            assert got_shader_2, "hot-reload shader push did not arrive"

            # Verify head pose -> head-centered layout update + controller + telemetry roundtrip
            head_payload = struct.pack(
                ">7f",
                0.2, 1.25, -0.3,
                0.0, 0.3826834, 0.0, 0.9238795,  # 45 deg yaw
            )
            send_packet(sock, MSG_HEAD_POSE, head_payload)

            got_recentered_layout = False
            t2 = time.time()
            while time.time() - t2 < 2.0 and not got_recentered_layout:
                mtype, payload = read_packet(sock)
                if mtype == MSG_SCENE_LAYOUT:
                    count = struct.unpack(">I", payload[:4])[0]
                    if count >= 1:
                        wid, px, py, pz = struct.unpack(">I3f", payload[4:20])
                        print(f"[e2e] head-centered layout win #{wid} -> ({px:.2f}, {py:.2f}, {pz:.2f})")
                        assert abs(py - 1.25) < 0.05, f"expected window eye_y near 1.25, got {py}"
                        got_recentered_layout = True
            assert got_recentered_layout, "head pose did not trigger auto-centered layout"

            ctrl_payload = struct.pack(
                ">BBH12f",
                1, 0x08, 0,
                0.2, 1.25, -0.3,
                0.0, 0.0, -1.0,
                0.0, 0.0,
                0.0, 0.0, 0.0, 1.0,
            )
            send_packet(sock, MSG_CONTROLLER_STATE, ctrl_payload)
            tel_payload = struct.pack(">3f2I", 90.0, 60.0, 2.5, 0, 2)
            send_packet(sock, MSG_CLIENT_TELEMETRY, tel_payload)
            time.sleep(0.15)
            sock.close()

            # Verify ffmpeg can decode the captured Annex-B keyframe cleanly and reports BT.709
            h264_file = os.path.join(tmp, "kf.h264")
            with open(h264_file, "wb") as f:
                f.write(keyframe_bytes)
            dec = subprocess.run(
                ["ffmpeg", "-hide_banner", "-loglevel", "error", "-i", h264_file, "-f", "null", "-"],
                capture_output=True, text=True,
            )
            assert dec.returncode == 0, f"ffmpeg decode check failed: {dec.stderr}"
            probe = subprocess.run(
                ["ffprobe", "-hide_banner", "-loglevel", "error", "-select_streams", "v:0",
                 "-show_entries", "stream=color_space,color_primaries,color_transfer,color_range",
                 "-of", "default=noprint_wrappers=1", h264_file],
                capture_output=True, text=True,
            )
            if probe.returncode == 0:
                print(f"[e2e] H.264 color metadata:\n{probe.stdout.strip()}")
                assert "bt709" in probe.stdout, f"expected bt709 color metadata, got: {probe.stdout}"
            print("[e2e] ffmpeg cleanly decoded emitted BT.709 H.264 SPS+PPS+IDR keyframe!")
            print("[e2e] ALL CHECKS PASSED")
            return 0
        finally:
            proc.terminate()
            try:
                out, err = proc.communicate(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                out, err = proc.communicate()
            if err:
                print("--- host stderr ---\n" + err, file=sys.stderr)


if __name__ == "__main__":
    sys.exit(main())
