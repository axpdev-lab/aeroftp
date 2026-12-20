#!/usr/bin/env python3
"""Self-tests for the capture instruments: rsync_proxy.py and decode_rsync_wire.py.

The wire evidence of the multi-entry work (appendix documents 12 and 13) is
only as good as the proxy that recorded it and the decoder that read it, so
both are tested here, each case against the defect it guards:

- the proxy must not deadlock when both peers write before reading (it did,
  twice: first with blocking writes, then with a back-pressure gate that
  stopped reading both directions at once);
- the proxy must deliver output that is still queued when the server exits
  (the idle-exit branch once dropped it);
- the proxy must survive a client that leaves mid-stream (it was killed by
  SIGPIPE, and would then have hung waiting on a server it stopped draining);
- the decoder must refuse, not label, anything it cannot account for,
  including a capture cut cleanly at a frame boundary.

Run: python3 src-tauri/src/aerorsync/capture/test_capture_tools.py -v
PROXY_UNDER_TEST=<path> runs the proxy cases against another proxy file, which
is how each case was seen failing on the version that had the defect;
DECODER_UNDER_TEST=<path> does the same for the decoder cases.
"""
from __future__ import annotations

import gzip
import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
PROXY = Path(os.environ.get("PROXY_UNDER_TEST", HERE / "rsync_proxy.py"))
DECODER = Path(os.environ.get("DECODER_UNDER_TEST", HERE / "decode_rsync_wire.py"))
FROZEN = HERE / "artifacts_real" / "frozen"


def start_proxy(server_cmd: str, capture_dir: str) -> subprocess.Popen:
    env = dict(os.environ, AEROFTP_CAPTURE_DIR=capture_dir,
               AEROFTP_SSH_ORIGINAL_COMMAND=server_cmd)
    return subprocess.Popen([sys.executable, str(PROXY)], stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env)


def collect(p: subprocess.Popen, timeout: float = 30) -> bytes:
    """Read the proxy's stdout with a deadline. A plain read() on a proxy
    that never closes its stdout would hang the CI job until its own
    timeout; here the proxy is killed and the test fails instead."""
    buf = []
    t = threading.Thread(target=lambda: buf.append(p.stdout.read()), daemon=True)
    t.start()
    t.join(timeout)
    if t.is_alive():
        p.kill()
        raise AssertionError(f"proxy did not close its stdout within {timeout} s")
    p.wait(timeout=timeout)
    return buf[0]


class ProxyTests(unittest.TestCase):
    def setUp(self):
        self.cap = tempfile.mkdtemp(prefix="proxy-test-")

    def tearDown(self):
        shutil.rmtree(self.cap, ignore_errors=True)

    def test_full_duplex_backlog_does_not_deadlock(self):
        # Server writes 20 MiB before reading; client writes 20 MiB before
        # reading. Every pipe fills in both directions at once.
        n = 20 * 1024 * 1024
        p = start_proxy(f"head -c {n} /dev/zero; cat > /dev/null", self.cap)
        done = threading.Event()

        def writer():
            try:
                p.stdin.write(b"\0" * n)
                p.stdin.close()
                done.set()
            except BrokenPipeError:
                pass

        threading.Thread(target=writer, daemon=True).start()
        if not done.wait(30):
            p.kill()
            self.fail("proxy deadlocked: the client's write never completed")
        out = collect(p)
        self.assertEqual(len(out), n)
        self.assertEqual(os.path.getsize(Path(self.cap) / "capture_in.bin"), n)
        self.assertEqual(os.path.getsize(Path(self.cap) / "capture_out.bin"), n)

    def test_output_queued_at_server_exit_is_delivered(self):
        # Server writes 200 KiB and exits at once; the client keeps its stdin
        # open and reads only after 2.5 s, longer than the proxy's 1 s idle
        # poll, so the server is gone while bytes are still queued.
        n = 200 * 1024
        p = start_proxy(f"head -c {n} /dev/zero", self.cap)
        time.sleep(2.5)
        p.stdin.close()
        out = collect(p)
        self.assertEqual(len(out), n, "bytes queued for the client were dropped at server exit")
        self.assertEqual(os.path.getsize(Path(self.cap) / "capture_out.bin"), n)


    def test_client_gone_mid_stream_is_handled(self):
        # The client stops reading and closes both pipes while the server
        # still has 8 MiB to write. The proxy must survive the broken pipe,
        # keep draining the server so it can exit, keep the capture complete
        # and write its end marker.
        n = 8 * 1024 * 1024
        p = start_proxy(f"head -c {n} /dev/zero", self.cap)
        p.stdout.close()
        p.stdin.close()
        try:
            rc = p.wait(timeout=30)
        except subprocess.TimeoutExpired:
            p.kill()
            self.fail("proxy hung after the client went away")
        self.assertEqual(rc, 0, "proxy did not exit cleanly (killed by SIGPIPE?)")
        self.assertTrue((Path(self.cap) / "end.txt").exists(), "end marker missing")
        self.assertEqual(os.path.getsize(Path(self.cap) / "capture_out.bin"), n)


class DecoderTests(unittest.TestCase):
    """Built on the frozen p1-up capture; each case damages a copy of it."""

    def setUp(self):
        self.src = FROZEN / "b0c0" / "p1-up"
        self.work = Path(tempfile.mkdtemp(prefix="decoder-test-"))
        shutil.copytree(self.src, self.work / "cap")
        self.cap = self.work / "cap"

    def tearDown(self):
        shutil.rmtree(self.work, ignore_errors=True)

    def decode(self, path: Path, *extra) -> subprocess.CompletedProcess:
        return subprocess.run([sys.executable, str(DECODER), str(path), *extra],
                              capture_output=True, text=True, timeout=120)

    def test_intact_capture_decodes_to_the_last_byte(self):
        r = self.decode(self.cap)
        self.assertEqual(r.returncode, 0, r.stdout[-400:])
        self.assertNotIn("!! STOP", r.stdout)

    def test_truncated_capture_is_refused(self):
        f = self.cap / "capture_out.bin"
        f.write_bytes(f.read_bytes()[:-3])
        r = self.decode(self.cap)
        self.assertEqual(r.returncode, 3)
        self.assertIn("!! STOP", r.stdout)

    def test_unknown_mux_tag_is_refused(self):
        # capture_out: 4-byte version, 2-byte compat varint, 36-byte checksum
        # vstring, 4-byte seed; the first mux header follows. Tag 50 is not
        # a message rsync defines.
        f = self.cap / "capture_out.bin"
        raw = bytearray(f.read_bytes())
        hdr = 4 + 2 + 36 + 4
        self.assertEqual(raw[hdr + 3], 7, "fixture layout changed: expected a MSG_DATA header")
        raw[hdr + 3] = 7 + 50
        f.write_bytes(bytes(raw))
        r = self.decode(self.cap)
        self.assertEqual(r.returncode, 3)
        self.assertIn("unsupported mux tag 50", r.stdout)

    def drop_last_frame(self, name: str):
        """Remove the last complete mux frame: every remaining byte still
        sits on a frame boundary, so only the closing sequence can tell."""
        f = self.cap / name
        raw = f.read_bytes()
        pos, last = self.first_frame(name, raw), None
        while pos + 4 <= len(raw):
            last = pos
            pos += 4 + (int.from_bytes(raw[pos:pos + 4], "little") & 0xFFFFFF)
        self.assertEqual(pos, len(raw))
        f.write_bytes(raw[:last])

    @staticmethod
    def first_frame(name: str, raw: bytes) -> int:
        if name == "capture_out.bin":
            return 4 + 2 + 1 + raw[6] + 4        # version, compat, vstring, seed
        return 4 + 1 + raw[4]                    # version, checksum vstring

    def test_capture_cut_at_a_frame_boundary_is_refused(self):
        for direction in ("up", "dl"):
            for name in ("capture_out.bin", "capture_in.bin"):
                with self.subTest(direction=direction, stream=name):
                    shutil.rmtree(self.cap)
                    shutil.copytree(FROZEN / "b0c0" / f"p1-{direction}", self.cap)
                    self.drop_last_frame(name)
                    r = self.decode(self.cap)
                    self.assertEqual(r.returncode, 3, r.stdout[-300:])
                    self.assertIn("!! STOP", r.stdout)

    def test_compressed_zstd_stream_decodes(self):
        # frozen/upload is a -z session: its DEFLATED_DATA payloads carry a
        # zstd session stream, so the compressed grammar must decode it to
        # the closing sequence instead of refusing.
        r = self.decode(FROZEN / "upload")
        self.assertEqual(r.returncode, 0, r.stdout[-400:])
        self.assertIn("DEFLATED_DATA", r.stdout)
        self.assertIn("zstd, session CCtx", r.stdout)
        self.assertIn("END_FLAG", r.stdout)
        self.assertIn("closing sequence complete", r.stdout)

    def test_compressed_token_grammar_synthetic(self):
        # One synthetic sender token stream: a DEFLATED_DATA chunk, a
        # TOKENRUN_REL match, a TOKENRUN_LONG match and END_FLAG.
        d = load_decoder()
        payload = d.ZSTD_MAGIC + b"\x00" * 9
        stream = bytes([0x40, len(payload)]) + payload
        stream += bytes([0xC5, 0x03, 0x00])                    # TOKENRUN_REL rel=5 run=3
        stream += b"\x21" + (7).to_bytes(4, "little") + b"\x02\x00"  # TOKENRUN_LONG tok=7 run=2
        stream += b"\x00"                                     # END_FLAG
        out, comp = d.Out(), {"is_zstd": None, "dctx": None, "comp_bytes": 0, "lit_bytes": 0}
        reader = d.Reader(stream)
        # The grammar alone: without the optional zstandard module the
        # decoder names no literal count, so the note is the same on every
        # host. test_compressed_literals_are_counted covers the module.
        saved, d._zstd = d._zstd, None
        try:
            d.decode_compressed_file_data(out, reader, out, comp)
        finally:
            d._zstd = saved
        text = "\n".join(out.lines)
        self.assertIn(f"DEFLATED_DATA len={len(payload)} (zstd, session CCtx)", text)
        self.assertIn("match token -1-rx_token=-6", text)
        self.assertIn("match token -1-rx_token=-8", text)
        self.assertIn("END_FLAG", text)
        self.assertEqual(reader.left(), 0)
        self.assertEqual(comp["comp_bytes"], len(payload))

    def test_compressed_literals_are_counted(self):
        # With the zstandard module the decoder inflates each DEFLATED_DATA
        # payload and counts the literal bytes it carries.
        d = load_decoder()
        if d._zstd is None:
            self.skipTest("the zstandard module is not installed")
        literal = b"literal bytes of one file"
        payload = d._zstd.ZstdCompressor().compress(literal)
        stream = bytes([0x40 | (len(payload) >> 8), len(payload) & 0xFF]) + payload + b"\x00"
        out, comp = d.Out(), {"is_zstd": None, "dctx": None, "comp_bytes": 0, "lit_bytes": 0}
        reader = d.Reader(stream)
        d.decode_compressed_file_data(out, reader, out, comp)
        text = "\n".join(out.lines)
        self.assertIn(
            f"DEFLATED_DATA len={len(payload)} (zstd, session CCtx, {len(literal)} literal bytes out)",
            text,
        )
        self.assertEqual(comp["lit_bytes"], len(literal))
        self.assertIn(f"compressed token data: {len(payload)} bytes (zstd payloads), "
                      f"{len(literal)} literal bytes", text)
        self.assertEqual(reader.left(), 0)

    def test_an_inflate_failure_reports_no_literal_count(self):
        # CodeRabbit on #1648 (review 6422015136): the zstd magic and a
        # complete outer framing do not validate the payload. A payload that
        # does not inflate used to be counted as zero literal bytes; the
        # count is now unavailable, for that payload and for the stream.
        d = load_decoder()
        if d._zstd is None:
            self.skipTest("the zstandard module is not installed")
        good = d._zstd.ZstdCompressor().compress(b"literal bytes of one file")
        # A real frame header, then bytes no zstd block can hold: the
        # framing stays valid, the inflate fails.
        payload = good[:6] + b"\xff" * 24
        stream = bytes([0x40, len(payload)]) + payload + b"\x00"
        out, comp = d.Out(), {"is_zstd": None, "dctx": None, "comp_bytes": 0, "lit_bytes": 0,
                              "inflate_failed": False}
        reader = d.Reader(stream)
        d.decode_compressed_file_data(out, reader, out, comp)
        text = "\n".join(out.lines)
        self.assertIn(f"DEFLATED_DATA len={len(payload)} (zstd, session CCtx, inflate failed)",
                      text)
        self.assertIn("literal count unavailable (zstd inflate failed)", text)
        self.assertNotIn("literal bytes out", text)
        self.assertNotRegex(text, r"(?m)\d+ literal bytes$")
        self.assertTrue(comp["inflate_failed"])
        self.assertIn("END_FLAG", text)
        self.assertEqual(reader.left(), 0)

    def test_a_decoder_bug_is_not_reported_as_an_inflate_failure(self):
        # CodeRabbit on #1648 (review 6422015136, ruff BLE001): only what
        # zstd raises for a payload means the payload does not inflate; any
        # other exception is a bug of this decoder and must surface.
        d = load_decoder()
        if d._zstd is None:
            self.skipTest("the zstandard module is not installed")

        class Broken:
            def decompress(self, data):
                raise TypeError("a decoder bug")

        payload = d._zstd.ZstdCompressor().compress(b"literal bytes of one file")
        stream = bytes([0x40, len(payload)]) + payload + b"\x00"
        out = d.Out()
        comp = {"is_zstd": True, "dctx": Broken(), "comp_bytes": 0, "lit_bytes": 0,
                "inflate_failed": False}
        with self.assertRaises(TypeError):
            d.decode_compressed_file_data(out, d.Reader(stream), out, comp)
        self.assertFalse(comp["inflate_failed"])

    def test_the_in_process_cases_load_the_decoder_under_test(self):
        # CodeRabbit on #1648 (review 6422950006): the in-process cases
        # imported the checkout's decoder whatever DECODER_UNDER_TEST named,
        # so they could pass without checking the selected one. A copy under
        # another name stands for the decoder under test here.
        with tempfile.TemporaryDirectory(prefix="decoder-under-test-") as tmp:
            chosen = Path(tmp) / "other_decoder.py"
            shutil.copyfile(HERE / "decode_rsync_wire.py", chosen)
            probe = ("import sys; sys.path.insert(0, sys.argv[1]); "
                     "import test_capture_tools as t; print(t.load_decoder().__file__)")
            env = dict(os.environ, DECODER_UNDER_TEST=str(chosen))
            r = subprocess.run([sys.executable, "-I", "-c", probe, str(HERE)],
                               capture_output=True, text=True, timeout=120, env=env)
            self.assertEqual(r.returncode, 0, r.stderr[-400:])
            self.assertEqual(Path(r.stdout.strip()).resolve(), chosen.resolve())
        # And no case goes around the helper with a plain import.
        direct = re.compile(r"^\s*(import|from)\s+" + "decode_rsync_wire" + r"\b", re.M)
        self.assertEqual(direct.findall(Path(__file__).read_text()), [])

    def test_every_frozen_campaign_capture_decodes(self):
        runs = sorted(p for p in (FROZEN / "b0c0").iterdir() if p.is_dir())
        self.assertEqual(len(runs), 38)
        for run in runs:
            extra = ["--files-from"] if run.name == "c11-dl" else []
            if run.name.startswith(("p8", "p9big")):
                extra = ["--max-entries", "2", "--max-items", "2"]
            with self.subTest(run=run.name):
                r = self.decode(run, *extra)
                self.assertEqual(r.returncode, 0, r.stdout[-300:])

    def test_p9z_compressed_download_decodes_to_the_end(self):
        # p9z-dl-inc is p9-dl-inc with -az: the sender stream carries a
        # session-wide zstd CCtx, and the decode must reach the stats tail.
        r = self.decode(FROZEN / "b0c0" / "p9z-dl-inc")
        self.assertEqual(r.returncode, 0, r.stdout[-400:])
        self.assertIn("zstd, session CCtx", r.stdout)
        self.assertIn("closing sequence complete", r.stdout)

    def test_every_frozen_b1_capture_decodes(self):
        # The B1 addendum (b1_wire_campaign.py): devices, specials, a symlink
        # without -l, LONG_NAME, non-UTF-8 names, io_error, and the classic
        # flags and unnegotiated preamble of a 3.1.3 server.
        runs = sorted(p for p in (FROZEN / "b1").iterdir() if p.is_dir())
        self.assertEqual(len(runs), 18)
        for run in runs:
            with self.subTest(run=run.name):
                r = self.decode(run)
                self.assertEqual(r.returncode, 0, r.stdout[-300:])

    def test_symlink_length_counts_in_the_stats_total(self):
        # flist.c adds F_LENGTH to total_size for S_ISREG || S_ISLNK. The
        # decoder once summed regular files only, so the stats tail of any
        # session with a symlink was refused and the NDX_DONE count ran on.
        # b1-dev-dl-full: target.txt (7 bytes) + ln -> "target.txt" (10).
        r = self.decode(FROZEN / "b1" / "b1-dev-dl-full")
        self.assertEqual(r.returncode, 0, r.stdout[-300:])
        self.assertIn("total_size=17", r.stdout)



def load_decoder():
    """The decoder as a module, for the cases no frozen capture reaches."""
    spec = importlib.util.spec_from_file_location("decode_rsync_wire_under_test", DECODER)
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


def varint(n: int) -> bytes:
    """write_varint for the small values these cases need (below 0x4000)."""
    if n < 0x80:
        return bytes([n])
    assert n < 0x4000
    return bytes([0x80 | (n >> 8), n & 0xFF])


def vstring(s: str) -> bytes:
    return bytes([len(s)]) + s.encode()


class SyntheticWireTests(unittest.TestCase):
    """Cases built byte by byte. No frozen capture holds a hard-linked device,
    so that sequence exists only here. The classic terminator and the
    unnegotiated preamble also run on the 3.1.3 captures (b1-313-ioerr-dl,
    every b1-313-*); here they are pinned with their exact values and next
    to their varint controls."""

    @classmethod
    def setUpClass(cls):
        cls.d = load_decoder()

    def opts(self, short: str, compat: int):
        o = self.d.Opts(sender_is_server=True, short=short, long_opts=[], caps="iLsfxCIvu")
        o.compat, o.protocol = compat, 31
        return o

    def decode_entries(self, o, data: bytes):
        out, r, st = self.d.Out(), self.d.Reader(data), self.d.FlistState()
        results = [self.d.decode_entry(out, r, o, st, ndx) for ndx in range(4)]
        return out.lines, r, st, results

    def test_device_hard_link_restores_the_leader_major(self):
        # -D -H: a=1/3, b=2/3, c=hardlink(a) in the same segment, d=1/5.
        # The sender computes SAME_RDEV_MAJOR against c's major (1), so d
        # inherits 1; recv_file_entry reloads it from a when it meets c.
        chr_mode = (0o20644).to_bytes(4, "little")
        zero_size, zero_time = bytes(3), bytes(4)
        a = varint(0x1200) + b"\x01a" + zero_size + zero_time + chr_mode + varint(1) + varint(3)
        b = varint(0x82) + b"\x01b" + zero_size + varint(2) + varint(3)
        c = varint(0x200) + b"\x01c" + varint(0)
        d = varint(0x182) + b"\x01d" + zero_size + varint(5)
        lines, r, st, results = self.decode_entries(self.opts("DH", 128), a + b + c + d)
        self.assertEqual(results, [True] * 4)
        self.assertEqual(r.left(), 0)
        self.assertTrue(any("rdev major 1 (SAME_RDEV_MAJOR), minor 5" in x for x in lines), "\n".join(lines))
        self.assertEqual(st.rdev_major, 1)

    def end_of_list(self, compat: int, data: bytes):
        out, r = self.d.Out(), self.d.Reader(data)
        more = self.d.decode_entry(out, r, self.opts("", compat), self.d.FlistState(), 0)
        return more, r.pos, out.lines

    def test_classic_io_error_terminator_carries_the_error(self):
        # flist.c::write_end_of_flist without varint flags: the byte pair
        # 04 10 (EXTENDED_FLAGS|IO_ERROR_ENDLIST), then the error as a varint.
        more, pos, lines = self.end_of_list(0, b"\x04\x10" + varint(23))
        self.assertFalse(more)
        self.assertEqual(pos, 3)
        self.assertTrue(any("io_error = 23" in x for x in lines), "\n".join(lines))

    def test_clean_terminators_are_the_controls(self):
        more, pos, lines = self.end_of_list(0, b"\x00")
        self.assertEqual((more, pos), (False, 1))
        self.assertFalse(any("io_error" in x for x in lines))
        more, pos, lines = self.end_of_list(128, b"\x00\x00")
        self.assertEqual((more, pos), (False, 2))
        self.assertTrue(any("io_error = 0" in x for x in lines))

    def session(self, compat: int, server_strings: bytes, client_strings: bytes) -> str:
        work = Path(tempfile.mkdtemp(prefix="decoder-synthetic-"))
        self.addCleanup(shutil.rmtree, work, ignore_errors=True)
        (work / "remote_command.txt").write_text("rsync --server --sender -logDtpre.iLsfxCIvu . /src\n")
        version = (31).to_bytes(4, "little")
        seed = (0x12345678).to_bytes(4, "little")
        (work / "capture_out.bin").write_bytes(version + varint(compat) + server_strings + seed)
        (work / "capture_in.bin").write_bytes(version + client_strings)
        r = subprocess.run([sys.executable, str(DECODER), str(work)],
                           capture_output=True, text=True, timeout=120)
        return r.stdout

    def test_client_v_without_varint_flags_skips_the_negotiated_strings(self):
        # A server older than 3.2 ignores the client's 'v' and leaves
        # CF_VARINT_FLIST_FLAGS (128) clear: no strings travel, the seed
        # follows the compat flags and the checksum is md5.
        text = self.session(0, b"", b"")
        self.assertNotIn("== negotiated strings", text)
        self.assertIn(f"checksum seed {0x12345678}", text)
        self.assertIn("checksum winner 'md5'", text)

    def test_varint_flags_negotiate_the_strings_as_the_control(self):
        text = self.session(128, vstring("md5 xxh128"), vstring("xxh128 md5"))
        self.assertIn("== negotiated strings", text)
        self.assertIn(f"checksum seed {0x12345678}", text)
        self.assertIn("checksum winner 'xxh128'", text)


class CampaignTests(unittest.TestCase):
    def test_argv_is_sanitized_on_decoded_strings(self):
        sys.path.insert(0, str(HERE))
        import b0c0_wire_campaign as c
        argv = ["rsync", "-e", f"ssh -i {c.CAPTURE}/keys/id_ed25519", "--filter=- tmp/",
                f'{c.CAPTURE}/src/"quoted"\\path']
        out = json.loads(c.sanitize_argv_json(json.dumps(argv).encode()))
        self.assertEqual(out[3], "--filter=- tmp/")
        self.assertFalse(any(str(c.CAPTURE) in a for a in out), out)
        self.assertEqual(out[4], '<capture>/src/"quoted"\\path')

    # CodeRabbit on #1648 (review 6422015136): the protocol check read the
    # client's advertisement alone, only two scenario families were pinned,
    # B1's expected-exit path kept a refused capture, and freeze never
    # checked the protocol. One policy now: the NEGOTIATED version, the
    # lower of the two advertisements, must be the corpus protocol.

    @staticmethod
    def _session(dest, client, server):
        dest.mkdir(parents=True, exist_ok=True)
        (dest / "capture_in.bin").write_bytes(client.to_bytes(4, "little") + b"\x00" * 8)
        (dest / "capture_out.bin").write_bytes(server.to_bytes(4, "little") + b"\x00" * 8)

    def test_the_policy_reads_the_negotiated_protocol(self):
        sys.path.insert(0, str(HERE))
        import b0c0_wire_campaign as c
        with tempfile.TemporaryDirectory() as t:
            for client, server, ok in [(31, 32, True), (32, 31, True), (31, 31, True),
                                       (32, 32, False)]:
                dest = Path(t) / f"{client}-{server}"
                self._session(dest, client, server)
                with self.subTest(client=client, server=server):
                    if ok:
                        c.check_protocol(dest, "p1-dl")
                    else:
                        with self.assertRaises(SystemExit) as e:
                            c.check_protocol(dest, "p1-dl")
                        self.assertIn("negotiated protocol 32", str(e.exception))

    def test_the_frozen_corpus_satisfies_the_policy(self):
        sys.path.insert(0, str(HERE))
        import b0c0_wire_campaign as c
        runs = [p for campaign in ("b0c0", "b1") for p in (FROZEN / campaign).iterdir()
                if p.is_dir()]
        self.assertEqual(len(runs), 56)
        for run in runs:
            with self.subTest(run=run.name):
                c.check_protocol(run, run.name)

    def test_every_scenario_is_pinned_to_the_corpus_protocol(self):
        sys.path.insert(0, str(HERE))
        import b0c0_wire_campaign as c
        import b1_wire_campaign as b1
        runs = list(c.RUNS) + [b1.base_run(r) for r in b1.RUNS]
        for run in runs:
            with self.subTest(run=run[0]):
                argv = c.build_argv(run, Path("/k"), Path("/d"))
                self.assertIn(f"--protocol={c.CORPUS_PROTOCOL}", argv)

    def _fake_session(self, c, real_capture, honours_pin):
        # A stand-in for the rsync client and the proxy: a client whose build
        # speaks 32, against a server that advertises 32 like the pinned one.
        def run(argv, **kw):
            pinned = honours_pin and f"--protocol={c.CORPUS_PROTOCOL}" in argv
            sess = real_capture / "sess"
            self._session(sess, 31 if pinned else 32, 32)
            (sess / "end.txt").write_text("end\n")
            return subprocess.CompletedProcess(argv, 0, b"", b"")
        return run

    def test_p1_dl_on_a_protocol_32_client_writes_its_point(self):
        sys.path.insert(0, str(HERE))
        import b0c0_wire_campaign as c
        run = next(r for r in c.RUNS if r[0] == "p1-dl")
        with tempfile.TemporaryDirectory() as t:
            root = Path(t)
            (root / "rc").mkdir()
            with mock.patch.multiple(c, OUT=root / "out", B0=root / "b0", REAL_CAPTURE=root / "rc"), \
                    mock.patch.object(c.subprocess, "run", self._fake_session(c, root / "rc", True)):
                dest = c.run_one(run, Path("/k"))
            self.assertEqual((dest / "point.txt").read_text(), f"{run[1]}\n")

    def test_a_session_negotiated_at_32_is_refused_before_its_point(self):
        sys.path.insert(0, str(HERE))
        import b0c0_wire_campaign as c
        run = next(r for r in c.RUNS if r[0] == "p1-dl")
        with tempfile.TemporaryDirectory() as t:
            root = Path(t)
            (root / "rc").mkdir()
            with mock.patch.multiple(c, OUT=root / "out", B0=root / "b0", REAL_CAPTURE=root / "rc"), \
                    mock.patch.object(c.subprocess, "run", self._fake_session(c, root / "rc", False)):
                with self.assertRaises(SystemExit) as e:
                    c.run_one(run, Path("/k"))
            self.assertIn("negotiated protocol 32", str(e.exception))
            self.assertFalse((root / "out" / "p1-dl" / "point.txt").exists())

    def test_b1_keeps_an_expected_exit_only_within_the_policy(self):
        sys.path.insert(0, str(HERE))
        import b0c0_wire_campaign as c
        import b1_wire_campaign as b1
        run = next(r for r in b1.RUNS if "ioerr" in r[0])
        with tempfile.TemporaryDirectory() as t:
            out = Path(t) / "out"
            with mock.patch.object(c, "OUT", out):
                dest = out / run[0]
                for server, kept in [(32, False), (31, True)]:
                    self._session(dest, 32, server)
                    (dest / "client.rc.txt").write_text("23\n")
                    (dest / "point.txt").unlink(missing_ok=True)
                    stop = SystemExit("rsync exited 23")
                    with self.subTest(server=server):
                        if kept:
                            self.assertEqual(b1.keep_expected_exit(run, 23, stop), dest)
                            self.assertTrue((dest / "point.txt").exists())
                        else:
                            with self.assertRaises(SystemExit) as e:
                                b1.keep_expected_exit(run, 23, stop)
                            self.assertIn("negotiated protocol 32", str(e.exception))
                            self.assertFalse((dest / "point.txt").exists())

    def test_freeze_refuses_a_capture_outside_the_corpus_protocol(self):
        sys.path.insert(0, str(HERE))
        import b0c0_wire_campaign as c
        run = next(r for r in c.RUNS if r[0] == "p1-dl")
        with tempfile.TemporaryDirectory() as t:
            root = Path(t)
            self._session(root / "out" / "p1-dl", 32, 32)

            def no_decode(*a, **kw):
                raise AssertionError("the protocol policy must refuse before decoding")
            with mock.patch.multiple(c, OUT=root / "out", FROZEN=root / "frozen", RUNS=[run]), \
                    mock.patch.object(c.subprocess, "run", no_decode):
                with self.assertRaises(SystemExit) as e:
                    c.freeze([])
            self.assertIn("negotiated protocol 32", str(e.exception))
            self.assertFalse((root / "frozen" / "p1-dl").exists())

    def test_no_frozen_file_carries_a_station_path(self):
        # The repository is public: a published capture must not name the
        # station it was recorded on (home, checkout, worktree root).
        needles = [b"/home/", b"aeroftp-worktrees", b"/var/www/", str(HERE).encode()]
        files = [f for f in (FROZEN / "b0c0").rglob("*") if f.is_file()]
        self.assertGreater(len(files), 200)
        files += [f for f in (FROZEN / "b1").rglob("*") if f.is_file()]
        for f in files:
            data = f.read_bytes()
            if f.suffix == ".gz":
                data = gzip.decompress(data)
            with self.subTest(file=str(f.relative_to(FROZEN))):
                self.assertFalse([n for n in needles if n in data])
        for campaign in ("b0c0", "b1"):
            for f in (FROZEN / campaign).glob("*/client.argv.json"):
                self.assertIn("<capture>", f.read_text())


if __name__ == "__main__":
    unittest.main()
