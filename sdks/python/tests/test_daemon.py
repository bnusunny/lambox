"""The SDK's daemon client against a real lambox-init (see conftest.py)."""

import io
import os
import socket
import tarfile
import threading
import time

import pytest

from conftest import start_vm
from lambox import ApiError, Daemon, Exit, Offsets, Stdout, TransportError, types
from lambox.daemon import _reset


def req(exec_id, argv, **kw):
    return types.ExecStartRequest(id=exec_id, argv=argv, **kw)


def test_wait_ready_waits_for_the_run_hook(daemon_process):
    d = Daemon.direct(daemon_process)
    assert d.health().state == types.DaemonState.WAITING
    d.retry_for = 0
    started = time.monotonic()
    with pytest.raises(ApiError) as e:
        d.exec_list()
    assert e.value.code == types.ErrorCode.E_NOT_READY and e.value.retryable
    assert time.monotonic() - started < 2, "retry_for=0 fails at once"
    d.retry_for = 60
    threading.Timer(0.6, start_vm, args=(daemon_process,)).start()
    started = time.monotonic()
    health = d.wait_ready(timeout=10)
    assert time.monotonic() - started >= 0.5
    assert health.features == ["exec", "fs", "tcp", "exec-start-stream", "fs-manifest", "home"]


def test_run_returns_status_and_output(daemon_both):
    daemon = daemon_both
    r = daemon.run(["/bin/sh", "-c", "printf out; printf err >&2; exit 3"])
    assert (r.exit_code, r.stdout, r.stderr) == (3, b"out", b"err")
    assert r.result.kind == types.ExecResultKind.EXITED
    assert daemon.exec_list() == [], "run acknowledges its exec"


def test_run_feeds_stdin_and_sets_the_environment(daemon_both):
    daemon = daemon_both
    assert daemon.run(["cat"], stdin=b"x" * 200_000).stdout == b"x" * 200_000
    r = daemon.run(["env"], env={"ONLY": "this"})
    assert sorted(r.stdout.decode().split()) == ["ONLY=this", "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"]


def test_timeout_kill_and_signal_statuses(daemon_both):
    daemon = daemon_both
    assert daemon.run(["sleep", "30"], timeout=1).exit_code == 124
    daemon.exec_start(req("k", ["sleep", "30"]))
    daemon.exec_kill("k")
    assert [e for e in daemon.exec_follow("k") if isinstance(e, Exit)][0].result.kind == types.ExecResultKind.KILLED
    assert daemon.run(["/bin/sh", "-c", "kill -TERM $$"]).exit_code == 143


def test_a_stream_resumes_from_offsets_and_a_retried_start_is_the_same_exec(daemon):
    request = req("o", ["/bin/sh", "-c", "printf abcdef; printf XYZ >&2"])
    daemon.exec_start(request)
    assert daemon.exec_start(request).id == "o"
    list(daemon.exec_follow("o"))
    stream = daemon.exec_stream("o", Offsets(stdout=3, stderr=1))
    got = {1: b"", 2: b""}
    while True:
        event = stream.next(timeout=10)
        if isinstance(event, Exit) or event is None:
            break
        got[1 if isinstance(event, Stdout) else 2] += event.data
    assert got == {1: b"def", 2: b"YZ"}
    with pytest.raises(ApiError) as e:
        daemon.exec_start(req("o", ["true"]))
    assert e.value.code == types.ErrorCode.E_EXEC_CONFLICT


def test_start_failures_are_typed(daemon):
    with pytest.raises(ApiError) as e:
        daemon.exec_start(req("x", ["/no/such/program"]))
    assert (e.value.status, e.value.code) == (400, types.ErrorCode.E_EXEC_START)
    with pytest.raises(ApiError) as e:
        daemon.exec_get("nope")
    assert e.value.code == types.ErrorCode.E_EXEC_NOT_FOUND


def test_files_round_trip_with_mode(daemon, scratch):
    data = os.urandom(700_000)
    target = str(scratch / "sub" / "file.bin")
    assert daemon.upload(target, data, mode=0o640, mkdirs=True).size == len(data)
    assert daemon.stat(target).mode == "0640"
    length, chunks = daemon.download(target)
    assert length == len(data) and b"".join(chunks) == data
    # A file object streams, with its length known.
    with open(scratch / "src.bin", "wb") as f:
        f.write(data[:1000])
    with open(scratch / "src.bin", "rb") as f:
        daemon.upload(str(scratch / "copy.bin"), f)
    assert (scratch / "copy.bin").read_bytes() == data[:1000]
    assert daemon.stat(str(scratch / "missing")).exists is False
    with pytest.raises(ApiError) as e:
        daemon.read_file(str(scratch / "missing"))
    assert e.value.code == types.ErrorCode.E_FS_NOT_FOUND


def test_tar_up_and_down(daemon, scratch):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tf:
        info = tarfile.TarInfo("proj/a.txt")
        info.size = 5
        tf.addfile(info, io.BytesIO(b"alpha"))
        link = tarfile.TarInfo("proj/link")
        link.type, link.linkname = tarfile.SYMTYPE, "a.txt"
        tf.addfile(link)
    result = daemon.tar_upload(str(scratch / "dest"), buf.getvalue(), mkdirs=True)
    assert (result.members, result.bytes) == (2, 5)
    back = b"".join(daemon.tar_download(str(scratch / "dest")))
    with tarfile.open(fileobj=io.BytesIO(back)) as tf:
        assert sorted(m.name for m in tf.getmembers()) == ["proj", "proj/a.txt", "proj/link"]
    evil = io.BytesIO()
    with tarfile.open(fileobj=evil, mode="w") as tf:
        bad = tarfile.TarInfo("../escaped")
        bad.size = 1
        tf.addfile(bad, io.BytesIO(b"x"))
    with pytest.raises(ApiError) as e:
        daemon.tar_upload(str(scratch / "dest"), evil.getvalue())
    assert e.value.code == types.ErrorCode.E_FS_INVALID
    assert not (scratch / "escaped").exists()


def test_manifest_and_remove(daemon, scratch):
    (scratch / "tree" / "a").mkdir(parents=True)
    (scratch / "tree" / "a" / "f").write_bytes(b"abc")
    (scratch / "tree" / "g").write_bytes(b"x")
    plain = daemon.fs_manifest(str(scratch / "tree"))
    assert plain.exists and [e.path for e in plain.entries] == ["a", "a/f", "g"]
    assert all(e.sha256 is None for e in plain.entries)
    hashed = daemon.fs_manifest(str(scratch / "tree"), hashes=True)
    assert hashed.entries[1].sha256 == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    assert not daemon.fs_manifest(str(scratch / "none")).exists
    assert daemon.fs_remove(str(scratch / "tree"), ["a", "none"]).removed == 1
    assert not (scratch / "tree" / "a").exists() and (scratch / "tree" / "g").exists()
    with pytest.raises(ApiError) as e:
        daemon.fs_remove(str(scratch / "tree"), ["../x"])
    assert e.value.code == types.ErrorCode.E_FS_INVALID


def _upper_server():
    srv = socket.create_server(("127.0.0.1", 0))

    def serve():
        conn, _ = srv.accept()
        srv.close()
        data = b""
        while chunk := conn.recv(65536):
            data += chunk
        conn.sendall(data.upper())
        conn.close()

    threading.Thread(target=serve, daemon=True).start()
    return srv.getsockname()[1]


def test_a_port_forward_carries_a_connection_both_ways(daemon):
    port = _upper_server()
    with daemon.forward(port) as fwd:
        assert fwd._listener.getsockname()[0] == "127.0.0.1", "loopback only"
        with socket.create_connection(("127.0.0.1", fwd.port)) as c:
            c.sendall(b"through the tunnel" * 1000)
            c.shutdown(socket.SHUT_WR)
            got = b""
            while chunk := c.recv(65536):
                got += chunk
    assert got == b"THROUGH THE TUNNEL" * 1000
    with pytest.raises(ApiError) as e:
        daemon.tcp_open(1)
    assert e.value.code == types.ErrorCode.E_TCP_CONNECT and e.value.retryable


def test_a_port_forward_resets_the_local_connection_when_the_guest_side_fails(daemon):
    srv = socket.create_server(("127.0.0.1", 0))

    def serve():
        conn, _ = srv.accept()
        srv.close()
        conn.sendall(b"HTTP/1.0 200 OK\r\n")  # a reply cut short
        time.sleep(0.2)
        _reset(conn)
        conn.close()

    threading.Thread(target=serve, daemon=True).start()
    with daemon.forward(srv.getsockname()[1]) as fwd:
        with socket.create_connection(("127.0.0.1", fwd.port)) as c:
            c.sendall(b"GET / HTTP/1.0\r\n\r\n")
            # A clean end here would pass the cut reply off as the whole of it.
            with pytest.raises(ConnectionResetError):
                while c.recv(65536):
                    pass
        deadline = time.monotonic() + 5
        while not fwd.errors and time.monotonic() < deadline:
            time.sleep(0.05)
        assert [e for e in fwd.errors if "guest connection failed" in e], fwd.errors


def test_sessions_fail_closed_on_a_daemon_that_cannot_fence(daemon):
    if os.geteuid() == 0:
        pytest.skip("as root the daemon may be able to fence")
    with pytest.raises(ApiError) as e:
        daemon.session_put("s-1", "nobody")
    assert (e.value.status, e.value.code, e.value.retryable) == (501, types.ErrorCode.E_SESSION_UNFENCED, False)
    assert daemon.session_list() == []
    with pytest.raises(ApiError) as e:
        daemon.run(["true"], session="s-1")
    assert e.value.code == types.ErrorCode.E_SESSION_NOT_FOUND
    with pytest.raises(ApiError) as e:
        daemon.session_delete("s-1")
    assert e.value.code == types.ErrorCode.E_SESSION_NOT_FOUND
    assert "sessions" not in daemon.health().features


def test_session_allow_lists_reach_the_daemon(daemon):
    if os.geteuid() == 0:
        pytest.skip("as root the daemon may be able to fence")
    with pytest.raises(ApiError) as e:
        daemon.session_put("s-1", "nobody", egress="allow", allow=["169.254.169.254"])
    assert (e.value.status, e.value.code) == (400, types.ErrorCode.E_BAD_REQUEST)
    assert "metadata service" in str(e.value)
    with pytest.raises(ApiError) as e:
        daemon.session_put("s-1", "nobody", allow=["github.com"])
    assert "egress: allow" in str(e.value)
    with pytest.raises(ApiError) as e:
        daemon.session_put("s-1", "nobody", egress="allow", allow=["github.com", "*.amazonaws.com:443"])
    assert e.value.code == types.ErrorCode.E_SESSION_UNFENCED


def test_session_git_settings_reach_the_daemon(daemon):
    if os.geteuid() == 0:
        pytest.skip("as root the daemon may be able to fence")
    with pytest.raises(ApiError) as e:
        daemon.session_put("s-1", "nobody", git=[{"host": "github.com", "repositories": ["app"], "vendor": "v"}])
    assert (e.value.status, e.value.code) == (400, types.ErrorCode.E_BAD_REQUEST)
    assert "owner/name" in str(e.value)
    good = types.SessionGit(host="github.com", repositories=["org/app"], vendor="v")
    with pytest.raises(ApiError) as e:
        daemon.session_put("s-1", "nobody", git=[good])
    assert e.value.code == types.ErrorCode.E_SESSION_UNFENCED


def test_a_dead_daemon_is_a_retryable_transport_error():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    d = Daemon(f"http://127.0.0.1:{port}", timeout=2)
    with pytest.raises(TransportError) as e:
        d._send("GET", "/v1/health")
    assert e.value.retryable


def test_the_follower_reconnects_when_its_stream_drops(daemon):
    daemon.exec_start(req("r", ["/bin/sh", "-c", "for i in 1 2 3 4 5; do echo $i; sleep 0.2; done"]))
    follower = daemon.exec_follow("r")
    out = b""
    first = True
    for event in follower:
        if isinstance(event, Stdout):
            out += event.data
            if first:
                # Drop the connection under the follower, as a suspend and resume does.
                follower._stream._ws.close()
                first = False
    assert out == b"1\n2\n3\n4\n5\n"
    assert follower.reconnects >= 1


def test_exec_run_raises_the_same_start_errors_on_both_paths(daemon_both):
    d = daemon_both
    with pytest.raises(ApiError) as e:
        d.run(["/no/such/program"])
    assert (e.value.status, e.value.code) == (400, types.ErrorCode.E_EXEC_START)
    with pytest.raises(ApiError) as e:
        d.run(["/no/such/program"], stdin=b"input")
    assert e.value.code == types.ErrorCode.E_EXEC_START
    d.exec_start(req("busy", ["sleep", "5"]))
    with pytest.raises(ApiError) as e:
        list(d.exec_run(req("busy", ["sleep", "6"])))
    assert (e.value.status, e.value.code) == (409, types.ErrorCode.E_EXEC_CONFLICT)
    d.exec_kill("busy")


def test_exec_run_acks_over_the_start_socket(daemon_both):
    d = daemon_both
    follower = d.exec_run(req("acked", ["/bin/sh", "-c", "echo hi"]))
    events = list(follower)
    assert isinstance(events[-1], Exit) and events[-1].result.code == 0
    assert d.exec_get("acked").state == types.ExecState.EXITED, "kept until the ack"
    follower.ack()
    with pytest.raises(ApiError) as e:
        d.exec_get("acked")
    assert e.value.code == types.ErrorCode.E_EXEC_NOT_FOUND


def test_a_start_socket_dropped_before_any_frame_starts_the_exec_once(daemon):
    assert daemon.serves_exec_start_stream()
    follower = daemon.exec_run(req("once", ["/bin/sh", "-c", "sleep 0.3; echo out"]))
    follower._stream._ws.close()
    out = b"".join(e.data for e in follower if isinstance(e, Stdout))
    assert out == b"out\n"
    assert follower.reconnects == 1
    follower.ack()
    assert daemon.exec_list() == []


def test_a_new_handle_learns_the_feature_from_health(daemon_process):
    start_vm(daemon_process)
    d = Daemon.direct(daemon_process)
    assert d.start_stream_feature is None
    assert d.run(["true"]).exit_code == 0
    assert d.start_stream_feature is True


def test_a_vm_has_no_home_until_one_is_set_up(daemon):
    with pytest.raises(ApiError) as e:
        daemon.home_get()
    assert (e.value.status, e.value.code) == (404, types.ErrorCode.E_FS_NOT_FOUND)
    with pytest.raises(ApiError) as e:
        daemon.home_flush()
    assert e.value.code == types.ErrorCode.E_FS_NOT_FOUND
    with pytest.raises(ApiError) as e:
        daemon.home_put("not-a-file-system", "crew", "/srv/home", mode="overlay", exclude=["target"])
    assert (e.value.status, e.value.code) == (400, types.ErrorCode.E_BAD_REQUEST)
    assert "home" in daemon.health().features
