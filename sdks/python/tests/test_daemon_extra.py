"""Daemon client edges: request bodies, query options, session specs, exec status."""

import io
import os
import tarfile

import pytest

from lambox import ApiError, Daemon, types
from lambox.daemon import _decode, _length, exit_status, Offsets
from lambox.errors import LamboxError


def result(kind, **kw):
    return types.ExecResult(kind=kind, stdout_bytes=0, stderr_bytes=0, **kw)


def test_exit_status_follows_the_shell_convention():
    K = types.ExecResultKind
    assert exit_status(result(K.TIMEOUT)) == 124
    assert exit_status(result(K.KILLED)) == 137
    assert exit_status(result(K.SIGNALED, signal="TERM")) == 143
    assert exit_status(result(K.SIGNALED, signal="12")) == 140
    assert exit_status(result(K.SIGNALED, signal="WEIRD")) == 129
    assert exit_status(result(K.SIGNALED)) == 129
    assert exit_status(result(K.EXITED, code=5)) == 5
    assert exit_status(result(K.EXITED)) == 1


def test_body_lengths():
    assert _length(None) == 0 and _length(b"abc") == 3 and _length(bytearray(b"ab")) == 2
    f = io.BytesIO(b"abcdef")
    assert _length(f) is None, "a BytesIO has no file descriptor"
    assert _length(object()) is None


def test_frames_decode_into_events():
    o = Offsets()
    assert _decode("text", o) is None and _decode(b"", o) is None
    assert _decode(b"\x01abc", o).data == b"abc" and o.stdout == 3
    assert _decode(b"\x02xy", o).data == b"xy" and o.stderr == 2
    gap = _decode(b'\x03{"event":"gap","channel":1,"from":3,"to":10}', o)
    assert (gap.channel, gap.start, gap.end) == (1, 3, 10) and o.stdout == 10
    _decode(b'\x03{"event":"gap","channel":2,"from":2,"to":7}', o)
    assert o.stderr == 7
    assert _decode(b'\x03{"event":"other"}', o) is None
    assert _decode(b"\x09zz", o) is None
    with pytest.raises(ApiError) as e:
        _decode(b'\x03{"event":"error","status":429,"error":{"code":"E_EXEC_LIMIT","message":"m","retryable":true}}', o)
    assert e.value.retryable and e.value.status == 429


def test_file_options_reach_the_daemon(daemon, scratch):
    path = str(scratch / "d" / "f.txt")
    daemon.upload(path, b"data", mode=0o640, mkdirs=True, user=None)
    assert (scratch / "d" / "f.txt").read_bytes() == b"data"
    assert oct((scratch / "d" / "f.txt").stat().st_mode & 0o777) == "0o640"
    # A streamed body (not bytes) is sent once, with its length.
    with open(scratch / "d" / "f.txt", "rb") as f:
        daemon.upload(str(scratch / "g.txt"), f)
    assert (scratch / "g.txt").read_bytes() == b"data"
    with pytest.raises(LamboxError):
        daemon.upload(path, b"x", user="no-such-user-xyz")


def test_tar_upload_options(daemon, scratch):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tar:
        info = tarfile.TarInfo("a.txt")
        info.size = 2
        tar.addfile(info, io.BytesIO(b"hi"))
    target = scratch / "x" / "y"
    daemon.tar_upload(str(target), buf.getvalue(), mkdirs=True)
    assert (target / "a.txt").read_bytes() == b"hi"
    with pytest.raises(LamboxError):
        daemon.tar_upload(str(target), buf.getvalue(), user="no-such-user-xyz")
    with open(scratch / "t.tar", "wb") as f:
        f.write(buf.getvalue())
    with open(scratch / "t.tar", "rb") as f:
        daemon.tar_upload(str(scratch / "z"), f, mkdirs=True)
    assert (scratch / "z" / "a.txt").read_bytes() == b"hi"


def test_session_specs_are_built_from_dicts_and_objects(daemon):
    if os.geteuid() == 0:
        pytest.skip("as root the daemon may be able to fence")
    git = [{"host": "github.com", "repositories": ["a/b"], "vendor": "arn:aws:lambda:us-west-2:1:function:f"}]
    with pytest.raises(ApiError):
        daemon.session_put(
            "s1", "nobody", allow=["example.com"], aws_role_arn="arn:aws:iam::1:role/r",
            aws_policy={"Version": "2012-10-17"}, aws_duration_seconds=900, git=git,
        )
    with pytest.raises(ApiError):
        daemon.session_put("s2", "nobody", aws_role_arn="arn:aws:iam::1:role/r", aws_policy="{}", git=[types.SessionGit.from_dict(git[0])])


def test_a_dropped_stdin_stream_on_a_failed_start_raises_the_start_error(daemon_both):
    with pytest.raises(ApiError):
        daemon_both.run(["/no/such/binary"], stdin=b"x" * 200_000)
