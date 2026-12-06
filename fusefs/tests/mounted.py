"""Exercise the Linux kernel FUSE ABI through ordinary filesystem syscalls."""

import concurrent.futures
import contextlib
import errno
import fcntl
import json
import os
import select
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path


def invoke(path, value, *flags, expected=0):
    result = subprocess.run(
        [path, *flags, "-"], input=json.dumps(value), text=True, capture_output=True, timeout=20
    )
    assert result.returncode == expected, (result.stderr, result.stdout[:200])
    return json.loads(result.stdout)


def run_search(root, *args):
    return subprocess.check_output([root / "search", *args], text=True, timeout=10).splitlines()


def check_search(root, request_log):
    assert os.access(root / "search", os.X_OK)
    before = request_log.read_bytes()
    assert run_search(root, "BAD/TOOL") == ["tools/bad%2Ftool"]
    assert "tools/lookup" in run_search(root, "--tools", "THE ARGUMENTS")
    assert run_search(root, "--resources", "NESTED GUIDE") == ["resources/foo/a/b/c"]
    assert run_search(root, "--resources", "PAGINATED RESOURCE NOTE") == ["resources/foo/a/b/c"]
    assert "skills/live/SKILL.md" in run_search(root, "--skills", "LiVe")
    assert "skills/org/demo/SKILL.md" in run_search(root, "--skills", "FIXTURE SKILL")
    assert run_search(root, "--tools", "fixture skill") == []
    assert run_search(root, "--tools", "--resources", "lookup") == ["tools/lookup"]
    assert run_search(root, "--tools", "--resources", "nested guide") == ["resources/foo/a/b/c"]
    assert run_search(root, ".*") == []
    assert run_search(root, "--", "--no-such-entry") == []
    assert request_log.read_bytes() == before


def check(root, call_log, request_log):
    assert sorted(p.name for p in root.iterdir()) == ["resources", "search", "skills", "tools"]
    assert root.stat().st_nlink == 5
    assert (root / "tools").stat().st_nlink == 2
    check_search(root, request_log)
    b = root / "resources/foo/a/b"
    assert (b / "c").read_text() == "foo://a/b/c\n"
    assert (b / "~value").read_text() == "foo://a/b\n"
    assert os.getxattr(b / "c", "user.mcp.mime_type") == b"text/plain"
    assert os.getxattr(b / "c", "user.mcp.uri") == b"foo://a/b/c"
    assert (root / "resources/foo/a/%2E%2E/odd~suffix%3Fx%2Fa").is_file()
    assert (root / "resources/param/one").read_text() == "param://one\n"
    blob = root / "resources/foo/a/blob"
    assert blob.read_bytes() == bytes(range(256)) * 40
    assert os.getxattr(blob, "user.mcp.mime_type") == b"application/octet-stream"
    assert "user.mcp.mime_type" in os.listxattr(blob)
    with blob.open("rb") as f:
        f.seek(4090)
        assert f.read(17) == (bytes(range(256)) * 40)[4090:4107]
    assert [p["text"] for p in json.loads((root / "resources/foo/a/multi").read_bytes())] == [
        "one",
        "two",
    ]
    try:
        (root / "resources/foo/a/unreadable").read_bytes()
    except OSError as exc:
        assert exc.errno == errno.EIO
    else:
        raise AssertionError("a failed resources/read succeeded")
    skill = root / "skills/org/demo/SKILL.md"
    assert "# Demo" in skill.read_text()
    assert os.getxattr(skill, "user.mcp.digest").startswith(b"sha256:")
    assert json.loads(os.getxattr(skill, "user.mcp.frontmatter"))["name"] == "demo"
    assert (skill.parent / "ref/a.txt").read_text() == "support\n"
    assert (root / "skills/~scheme/repo/team/manual/SKILL.md").is_file()
    assert (root / "skills/live/refs/today").read_text() == "skill://live/refs/today\n"
    resource = root / "resources/skill/org/demo/SKILL.md"
    assert skill.samefile(resource)
    assert skill.stat().st_nlink == 2
    assert resource.read_bytes() == skill.read_bytes()
    tool = root / "tools/do_stuff"
    script = tool.read_bytes()
    assert script.startswith(b"#!/bin/bash\n")
    assert tool.stat().st_size == len(script)
    assert os.access(tool, os.X_OK) and not os.access(skill, os.X_OK)
    assert json.loads(os.getxattr(tool, "user.mcp.input_schema"))["type"] == "object"
    assert os.getxattr(tool, "user.mcp.output_schema") == os.getxattr(tool, "user.mcp.input_schema")
    check_tool_cli(tool, call_log)
    check_tool_results(tool.with_name("result_format"), call_log)
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
        values = [{"value": str(i) + "x" * 12000} for i in range(6)]
        results = list(pool.map(lambda v: invoke(tool, v), values))
        assert results == values
    try:
        tool.write_bytes(b"new")
    except OSError as exc:
        assert exc.errno in (errno.EROFS, errno.EACCES)
    else:
        raise AssertionError("could write to mounted tool")
    check_cache(root, call_log)


def check_tool_cli(tool, call_log):
    isolated = dict(os.environ, PATH="/no-external-commands")
    isolated.pop("BASH_ENV", None)

    def output(*args, stdin=None):
        return subprocess.check_output(
            [tool, *args], input=stdin, text=True, env=isolated, timeout=10
        )

    assert "Return the arguments" in output("--help")
    reader, writer = os.pipe()
    try:
        for stdin in [subprocess.DEVNULL, reader]:
            invalid = subprocess.run(
                [tool], stdin=stdin, text=True, capture_output=True, timeout=10
            )
            assert invalid.returncode == 2 and "Pass {}" in invalid.stderr
    finally:
        os.close(reader)
        os.close(writer)
    invalid = subprocess.run([tool, "--foo=wrong"], text=True, capture_output=True, timeout=10)
    assert invalid.returncode == 2 and "--foo" in invalid.stderr
    assert not call_log.exists()

    args = {"foo": 1234, "enabled": True, "value": "first\nsecond\r\nliteral\\n", "pretty": False}
    raw = json.dumps(args)
    flags = ["--foo", "1234", "--enabled", "--value=" + args["value"], "--", "--pretty=false"]
    for argv, stdin, pretty in [
        (["--pretty", *flags], None, True),
        (["-"], raw, False),
        (["--pretty", "-"], raw, True),
        ([raw, "--pretty", "false"], None, False),
    ]:
        result = output(*argv, stdin=stdin)
        assert json.loads(result) == args
        assert (result.count("\n") > 1) == pretty
        if not pretty:
            assert result == json.dumps(json.loads(result), separators=(",", ":")) + "\n"
    assert call_log.read_text().splitlines() == ["do_stuff"] * 4

    empty = tool.with_name("bad%2Ftool")
    assert json.loads(subprocess.check_output([empty, "{}"], text=True, timeout=10)) == {}
    result = subprocess.check_output([empty, "-"], input='{"extra":7}', text=True, timeout=10)
    assert json.loads(result) == {"extra": 7}


def check_tool_results(tool, call_log):
    def output(value, *flags):
        return subprocess.check_output([tool, *flags, "--value", value], timeout=10)

    assert output("null") == b"null\n"
    assert output("string") == b'"first\\nsecond"\n'
    for flags in [(), ("--pretty",)]:
        assert output("text", *flags) == b"first\nsecond\r\nlast"
    assert json.loads(output("annotated")) == [
        {"type": "text", "text": "note", "annotations": {"audience": ["user"]}}
    ]
    compact = output("mixed")
    pretty = output("mixed", "--pretty")
    content = json.loads(compact)
    assert content == json.loads(pretty)
    assert content == [
        {"type": "text", "text": "first\nsecond"},
        {"type": "image", "data": "AQI=", "mimeType": "image/png"},
    ]
    assert compact == (json.dumps(content, separators=(",", ":")) + "\n").encode()
    assert pretty.count(b"\n") > 1

    projected = {"selected": True}
    assert json.loads(output("envelope")) == projected
    raw = output("envelope", "--json")
    result = json.loads(raw)
    assert result == {
        "resultType": "complete",
        "content": [
            *content,
            {"type": "audio", "data": "AwQ=", "mimeType": "audio/x-unknown"},
        ],
        "structuredContent": projected,
        "isError": False,
        "_meta": {"fixture.example/result": {"version": 1}},
    }
    assert raw == (json.dumps(result, separators=(",", ":")) + "\n").encode()
    formatted = output("envelope", "--json", "--pretty")
    assert formatted.count(b"\n") > 1 and json.loads(formatted) == result
    assert json.loads(output("null", "--json"))["structuredContent"] is None
    assert json.loads(output("text", "--json"))["content"][0]["text"] == "first\nsecond\r\nlast"

    with tempfile.TemporaryDirectory(dir=call_log.parent, prefix="media dir ") as tmp:
        directory = Path(tmp)
        first = directory / "result_format-1.png"
        first.write_bytes(b"leave this file alone")
        extracted = json.loads(output("envelope", "--media-dir", tmp))
        assert first.read_bytes() == b"leave this file alone"
        for index, (filename, data) in enumerate(
            [("result_format-2.png", b"\x01\x02"), ("result_format-3.bin", b"\x03\x04")], 1
        ):
            block = extracted["content"][index]
            assert "data" not in block
            path = Path(block.pop("path"))
            assert path == directory / filename
            assert path.read_bytes() == data
            assert path.stat().st_mode & 0o777 == 0o600
            block["data"] = result["content"][index]["data"]
        assert extracted == result

        before = call_log.read_bytes()
        for invalid in [directory / "missing", first]:
            proc = subprocess.run(
                [tool, f"--media-dir={invalid}", "--value=envelope"],
                capture_output=True,
                timeout=10,
            )
            assert proc.returncode == 2 and b"existing directory" in proc.stderr
            assert not proc.stdout
        assert call_log.read_bytes() == before
        proc = subprocess.run(
            [tool, f"--media-dir={tmp}", "--value=invalid-media"],
            capture_output=True,
            timeout=10,
        )
        assert proc.returncode == 3 and b"invalid media base64" in proc.stderr
        assert not proc.stdout
        assert call_log.read_bytes() == before + b"result_format\n"


def check_cache(root, call_log):
    def calls(name):
        return call_log.read_text().splitlines().count(name)

    resources = root / "resources/cache/fixture"
    shared = resources / "shared"
    with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
        assert list(pool.map(lambda _: shared.read_text(), range(6))) == ["1"] * 6
    assert os.getxattr(shared, "user.mcp.mime_type") == b"text/plain"
    assert (resources / "default").read_text() == (resources / "default").read_text() == "1"
    assert [(resources / "zero").read_text() for _ in range(2)] == ["1", "2"]
    assert (resources / "short").read_text() == "1"
    time.sleep(0.08)
    assert (resources / "short").read_text() == "2"

    lookup = root / "tools/lookup"
    original = {"foo": 1, "meta": {"a": 1, "b": 2}}
    assert invoke(lookup, original) == original
    pretty = subprocess.check_output(
        [lookup, "--pretty", '{"meta":{"b":2,"a":1},"foo":1}'], text=True
    )
    assert calls("lookup") == 2
    assert json.loads(pretty) == original
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
        results = list(pool.map(lambda _: invoke(lookup, original), range(4)))
    assert calls("lookup") == 6
    assert results == [original] * 4

    old = shared.read_text()
    with shared.open("rb") as snapshot:
        # The kernel can hold FUSE attributes for one second.
        time.sleep(1.1)
        before = shared.stat()
        writes = calls("do_stuff")
        for _ in range(2):
            invoke(root / "tools/do_stuff", {})
        assert calls("do_stuff") == writes + 2
        assert shared.read_text() == str(int(old) + 1) and snapshot.read() == old.encode()
        time.sleep(1.1)
        after = shared.stat()
        assert after.st_size == before.st_size
        assert after.st_mtime_ns > before.st_mtime_ns

    unchanged = root / "resources/foo/a/b/c"
    assert unchanged.read_text() == "foo://a/b/c\n"
    before = unchanged.stat()
    # This resource has a zero server TTL, so opening it fetches fresh bytes.
    assert unchanged.read_text() == "foo://a/b/c\n"
    time.sleep(1.1)
    assert unchanged.stat().st_mtime_ns == before.st_mtime_ns

    for name, error_field in [("fail", "isError"), ("rpc_error", "error")]:
        before = calls(name)
        result = invoke(root / f"tools/{name}", {}, expected=1)
        assert result == invoke(root / f"tools/{name}", {}, "--json", expected=1)
        assert result["error"]["outcome"] == "failed"
        if error_field == "error":
            assert result["error"] == {
                "outcome": "failed",
                "message": "tool rpc error",
                "code": -32042,
                "data": {"fixture": True},
            }
        else:
            assert result["isError"] is True
        assert calls(name) == before + 2
        print(f"{name}: exit 1 (failed), RPC code {result['error'].get('code')}")


def check_resource_notifications(root):
    resources = root / "resources/cache/fixture"

    def subscriptions():
        return set(json.loads((resources / "watch_ready").read_text()))

    assert not subscriptions()
    shared = resources / "shared"
    other = resources / "default"
    first_shared = shared.read_text()
    first_other = other.read_text()
    deadline = time.monotonic() + 5
    while subscriptions() != {"cache://fixture/shared", "cache://fixture/default"}:
        assert time.monotonic() < deadline, "resource subscription missing"
        time.sleep(0.01)
    # Acknowledge first, then warm both entries after the subscription setup invalidation.
    while shared.read_text() == first_shared or other.read_text() == first_other:
        assert time.monotonic() < deadline, "subscription did not invalidate initial bytes"
        time.sleep(0.01)
    other_cached = other.read_text()
    for _ in range(2):
        old = shared.read_text()
        assert (resources / "watch_update").read_text() == "subscribed"
        while shared.read_text() == old:
            assert time.monotonic() < deadline, "resource update did not invalidate cached bytes"
            time.sleep(0.01)
        assert shared.read_text() == str(int(old) + 1)
        assert other.read_text() == other_cached

    for n in range(12):
        (resources / f"scan{n}").read_text()
    recent = {f"cache://fixture/scan{n}" for n in range(4, 12)}
    deadline = time.monotonic() + 5
    while subscriptions() != recent:
        assert time.monotonic() < deadline, "resource subscriptions did not rotate"
        time.sleep(0.01)


def check_concurrent_requests(root, gate, call_log):
    tools = root / "tools"

    def check_independent_requests():
        assert "lookup" in os.listdir(tools)
        lookup = tools / "lookup"
        script = lookup.read_bytes()
        assert script.startswith(b"#!/bin/bash\n")
        assert lookup.stat().st_size == len(script)
        assert os.getxattr(lookup, "user.mcp.name") == b"lookup"
        assert (root / "resources/foo/a/b/c").read_text() == "foo://a/b/c\n"
        assert invoke(lookup, {"foo": 2}) == {"foo": 2}

    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        held = pool.submit(invoke, tools / "do_stuff", {"foo": 1})
        try:
            eventually(lambda: (gate / "started").exists(), "tool never reached MCP")
            pool.submit(check_independent_requests).result(timeout=10)
            assert not held.done()
            with contextlib.ExitStack() as stack:
                tool = tools / "do_stuff"
                frame = b"\x02\0\0\0{}".ljust(4096, b"\0")
                append = (1 << 30) | (len(frame) << 16) | (ord("M") << 8) | 0x70
                run = (ord("M") << 8) | 0x71

                def hold(file):
                    fcntl.ioctl(file, append, frame)
                    assert fcntl.ioctl(file, run) == 0

                def lookup():
                    proc = subprocess.run(
                        [tools / "lookup", "--json", "{}"], capture_output=True, timeout=5
                    )
                    result = json.loads(proc.stdout)
                    if proc.returncode == 0:
                        assert result["structuredContent"] == {}
                        return True
                    assert proc.returncode == 4, (proc.returncode, proc.stderr, result)
                    error = result["error"]
                    assert error["outcome"] == "not_sent"
                    assert "concurrent tool call limit" in error["message"]
                    return False

                before = call_log.read_text().splitlines().count("lookup")
                for _ in range(62):
                    hold(stack.enter_context(tool.open("rb")))
                with tool.open("rb") as last:
                    hold(last)
                    assert not lookup()
                    assert call_log.read_text().splitlines().count("lookup") == before
                eventually(lookup, "released call did not return its slot")
                assert call_log.read_text().splitlines().count("lookup") == before + 1
        finally:
            (gate / "release").touch()
        assert held.result(timeout=5) == {"foo": 1}


def eventually(condition, description, timeout=5):
    deadline = time.monotonic() + timeout
    while not condition():
        assert time.monotonic() < deadline, description
        time.sleep(0.01)


def check_call_outcomes(root):
    calls = root / "outcome-calls"
    requests = root / "outcome-requests"
    with mounted(
        root / "outcomes",
        ("--request-timeout", "1", "--resource", "cache://fixture/stall"),
        ("--sleep-tool", "--stall-read-once", "--call-log", calls, "--request-log", requests),
    ) as (path, _):
        resources = path / "resources/cache/fixture"
        shared = resources / "shared"
        assert shared.read_text() == shared.read_text() == "1"
        sleep = path / "tools/sleep"
        error = invoke(sleep, {"seconds": 2}, expected=3)["error"]
        assert error["outcome"] == "unknown" and "timeout" in error["message"]
        print("timeout: exit 3 (unknown)")
        assert shared.read_text() == "2"
        assert shared.read_text() == "3"
        eventually(lambda: "sleep completed" in calls.read_text(), "timed-out call never completed")

        barrier = threading.Barrier(4)

        def read_stalled():
            barrier.wait(timeout=1)
            try:
                return (resources / "stall").read_text()
            except OSError as error:
                return error.errno

        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            batch = [pool.submit(read_stalled) for _ in range(4)]
            assert [read.result(timeout=2) for read in batch] == [errno.EIO] * 4
        assert (resources / "stall").read_text() == "2"

    with mounted(
        root / "abandon",
        server_args=("--sleep-tool", "--call-log", calls, "--request-log", requests),
    ) as (path, _):
        baseline = requests.read_text().splitlines().count("notifications/cancelled")
        started = calls.read_text().splitlines().count("sleep")
        with subprocess.Popen([path / "tools/sleep", "--seconds", "3"]) as helper:
            try:
                eventually(
                    lambda: calls.read_text().splitlines().count("sleep") == started + 1,
                    "tool did not start",
                )
            finally:
                helper.kill()
            assert helper.wait(timeout=1) == -signal.SIGKILL
            eventually(
                lambda: requests.read_text().splitlines().count("notifications/cancelled")
                == baseline + 1,
                "no MCP cancellation after helper RELEASE",
                timeout=1,
            )
        print("killed helper: fixture received notifications/cancelled")

    for mode, flags, name, args, limit, diagnostic in [
        ("oversized", ("--oversize-tool",), "oversize", {}, 5, "exceeded the 16 MiB line size limit"),
        ("blocked", ("--stop-reading-after", "lookup"), "do_stuff", {"value": "x" * 262144}, 1, "timeout"),
        ("closed-stdin", ("--close-stdin-after", "lookup"), "do_stuff", {}, 5, "failed while writing"),
    ]:
        with mounted(
            root / mode, ("--request-timeout", str(limit)), flags, expect_exit=1
        ) as (path, daemon):
            if mode != "oversized":
                assert invoke(path / "tools/lookup", {}) == {}
            started = time.monotonic()
            error = invoke(path / f"tools/{name}", args, expected=3)["error"]
            elapsed = time.monotonic() - started
            assert elapsed < (limit + 1 if mode == "blocked" else 2), (mode, elapsed)
            assert (error["outcome"], diagnostic in error["message"]) == ("unknown", True)
            assert daemon.wait(timeout=2) == 1
            assert not os.path.ismount(path)
            assert b"disconnected" in daemon.stderr.read()
            print(f"{mode}: exit 3 (unknown) in {elapsed:.2f}s; daemon unmounted and exited 1")


def check_merged_catalog(root):
    servers = {"alpha": "alpha", "tools": "~server-tools"}
    assert {p.name for p in root.iterdir()} == {
        "alpha",
        "~server-tools",
        "tools",
        "resources",
        "skills",
        "search",
    }
    assert set(run_search(root, "--tools", "do_stuff")) == {
        "tools/alpha:do_stuff",
        "tools/tools:do_stuff",
    }
    tools = root / "tools"
    resources = root / "resources/cache/fixture"
    skills = root / "skills/org"
    assert not (tools / "do_stuff").exists()
    assert not (resources / "shared").exists()
    assert not (skills / "demo").exists()

    for name, directory in servers.items():
        server = root / directory
        original_tool = server / "tools/do_stuff"
        merged_tool = tools / f"{name}:do_stuff"
        for tool in (original_tool, merged_tool):
            assert os.getxattr(tool, "user.mcp.name") == b"do_stuff"
            assert invoke(tool, {}) == {"fixture": f"{name}:do_stuff"}
        assert invoke(tools / f"{name}_only", {}) == {"fixture": f"{name}:{name}_only"}
        assert (root / f"resources/foo/a/{name}_only").read_text() == f"foo://a/{name}_only\n"

        original_skill = server / "skills/org/demo"
        merged_skill = skills / f"{name}:demo"
        original_file = original_skill / "SKILL.md"
        assert original_file.samefile(merged_skill / "SKILL.md")
        assert original_file.samefile(server / "resources/skill/org/demo/SKILL.md")
        assert original_file.stat().st_nlink == 4
        assert original_file.read_bytes() == (merged_skill / "SKILL.md").read_bytes()
        assert (merged_skill / "ref/a.txt").read_text() == f"Support: {name}\n"
        assert (skills / f"{name}_only/SKILL.md").is_file()

    assert not (skills / "alpha:demo/SKILL.md").samefile(skills / "tools:demo/SKILL.md")
    for name, directory in servers.items():
        assert (root / directory / "resources/cache/fixture/shared").read_text() == f"{name}:1"
        assert (resources / f"{name}:shared").read_text() == f"{name}:1"
    invoke(tools / "alpha:do_stuff", {})
    assert (resources / "alpha:shared").read_text() == "alpha:2"
    assert (resources / "tools:shared").read_text() == "tools:1"


@contextlib.contextmanager
def mounted(path, mount_args=(), server_args=(), *, named_servers=(), expect_exit=0, argv=None, env=None):
    path.mkdir(exist_ok=True)
    command = [sys.argv[1], "mount"]
    if named_servers:
        command.append(path)
        for name in named_servers:
            command.extend(
                [
                    "--server",
                    name,
                    "stdio://",
                    "--resource",
                    f"foo://a/{name}_only",
                    "--command",
                    *sys.argv[2:],
                    "--fixture-name",
                    name,
                ]
            )
    else:
        command.extend(["stdio://", path, *mount_args, "--", *sys.argv[2:], *server_args])
    proc = subprocess.Popen(argv or command, stderr=subprocess.PIPE if expect_exit else None, env=env)
    try:
        deadline = time.monotonic() + 30
        while not os.path.ismount(path):
            if proc.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError(f"mount failed, daemon exit {proc.poll()}")
            time.sleep(0.05)
        yield path, proc
    finally:
        try:
            if os.path.ismount(path):
                # Detach the private mount before waiting for its last open handle to close.
                subprocess.run(["fusermount3", "-uz", "--", path], check=True, timeout=10)
            proc.wait(timeout=5)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            if proc.stderr is not None:
                proc.stderr.close()
    assert proc.returncode == expect_exit


def check_lifecycle(root):
    for sig in (signal.SIGTERM, signal.SIGINT):
        with mounted(root) as (_, daemon):
            # Pin the mount without issuing FUSE flush on close after shutdown.
            fd = os.open(root / "search", os.O_PATH)
            try:
                daemon.send_signal(sig)
                assert daemon.wait(timeout=2) == 0
                assert list(root.iterdir()) == []
            finally:
                os.close(fd)

    with mounted(root, named_servers=("fixture",), expect_exit=1) as (_, daemon):
        tasks = Path(f"/proc/{daemon.pid}/task")
        [child] = [
            int(pid)
            for children in tasks.glob("*/children")
            for pid in children.read_text().split()
        ]
        os.kill(child, signal.SIGKILL)
        assert daemon.wait(timeout=2) == 1
        assert list(root.iterdir()) == []
        assert daemon.stderr.read().decode().splitlines() == [
            'mcpfs-fusefs: MCP server "fixture" disconnected'
        ]


def check_policy(tmp):
    program = tmp / "policy"
    log = tmp / "policy-calls"
    program.write_text("#!/bin/sh\nexit 0\n")
    program.chmod(0o700)
    with mounted(tmp / "policy-mount", ("--policy-command", program), ("--call-log", log)) as (
        root,
        _,
    ):
        resource = root / "resources/cache/fixture/shared"
        assert resource.read_text() == "1"
        tool = root / "tools/do_stuff"
        timeout_script = (
            'cat >/dev/null; echo $$ >"$0.pid"; '
            '/bin/sleep 30 & echo $! >"$0.sleeper"; wait "$!"'
        )
        early_exit = '(/bin/sleep 30; cat >/dev/null) & echo $! >"$0.sleeper"; exit 0'
        for body, arguments in [
            (None, {}),
            ("cat >/dev/null; echo policy-secret; echo policy-secret >&2; exit 1", {}),
            ("cat >/dev/null; kill -TERM $$", {}),
            (timeout_script, {}),
            (early_exit, {}),
            ("exit 0", {}),
            ("exit 0", {"value": "x" * 131072}),
        ]:
            if body is None:
                program.unlink()
            else:
                program.write_text("#!/bin/sh\n" + body + "\n")
                program.chmod(0o700)
            reply = invoke(tool, arguments, expected=4)
            assert reply == {"error": {"message": "tool call denied by policy", "outcome": "not_sent"}}
            assert not log.exists()
            assert resource.read_text() == "1"
            suffixes = {
                early_exit: (".sleeper",),
                timeout_script: (".pid", ".sleeper"),
            }
            for suffix in suffixes.get(body, ()):
                pid = int(program.with_suffix(suffix).read_text())
                with contextlib.suppress(ProcessLookupError):
                    fd = os.pidfd_open(pid)
                    try:
                        if not select.select([fd], [], [], 2)[0]:
                            signal.pidfd_send_signal(fd, signal.SIGKILL)
                            raise AssertionError("policy process survived group cleanup")
                    finally:
                        os.close(fd)

        program.write_text(
            f"#!{sys.executable}\n"
            "import json, sys\n"
            "document = json.load(sys.stdin)\n"
            "sys.exit(not (len(sys.argv) == 1 and document == {"
            "'version': 1, 'server': None, 'tool': 'lookup', "
            "'arguments': {'foo': 123}}))\n"
        )
        invoke(tool, {"foo": 123}, expected=4)
        assert invoke(root / "tools/lookup", {"foo": 123}) == {"foo": 123}
        assert log.read_text().splitlines() == ["lookup"]
        assert resource.read_text() == "2"


def check_invalid_legacy_token(tmp):
    mountpoint = tmp / "invalid-token"
    mountpoint.mkdir()
    for token in [b"", b"\xff", b"invalid secret"]:
        proc = subprocess.run(
            [sys.argv[1], "mount", "http://127.0.0.1:0/mcp", mountpoint],
            env=os.environb | {b"MCPFS_BEARER_TOKEN": token},
            capture_output=True,
            timeout=10,
        )
        assert proc.returncode == 1
        assert b'missing or invalid bearer token in "MCPFS_BEARER_TOKEN"' in proc.stderr
        assert b"invalid secret" not in proc.stderr
        assert not os.path.ismount(mountpoint)


def check_credential_environment(tmp):
    token = tmp / "fixture-token"
    token.write_text("fixture-auth")
    program = tmp / "credential"
    program.write_text(
        "#!/bin/sh\n"
        'test "$#" = 0 && test -z "${TZ+x}${MCPFS_BEARER_TOKEN+x}" || exit 1\n'
        "if IFS= read -r line; then exit 1; fi\n"
        "printf 'fixture-auth\\n'\n"
    )
    program.chmod(0o700)
    mountpoint = tmp / "credential-mount"
    with subprocess.Popen(
        [*sys.argv[2:], "--http", "--require-token-file", token], stdout=subprocess.PIPE
    ) as fixture:
        try:
            assert select.select([fixture.stdout], [], [], 10)[0], "HTTP fixture did not start"
            uri = f"http://127.0.0.1:{int(fixture.stdout.readline())}/mcp"
            args = [
                sys.argv[1], "mount", mountpoint,
                "--server", "dynamic", uri, "--bearer-token-command", program,
                "--server", "fixed", uri, "--bearer-token-env", "TZ",
            ]
            env = dict(os.environ, TZ="fixture-auth", MCPFS_BEARER_TOKEN="unrelated-secret")
            with mounted(mountpoint, argv=args, env=env) as (root, _):
                assert invoke(root / "dynamic/tools/lookup", {}) == {}
                assert invoke(root / "fixed/tools/lookup", {}) == {}
        finally:
            fixture.terminate()


def main():
    with tempfile.TemporaryDirectory() as tmp:
        call_log = Path(tmp) / "calls"
        request_log = Path(tmp) / "requests"
        # Force the kernel to request more than one page of directory entries.
        wide_names = [f"entry-{i:03}-{'x' * 116}" for i in range(512)]
        wide_resources = tuple(
            arg for name in wide_names for arg in ("--resource", f"wide://fixture/{name}")
        )
        with mounted(
            Path(tmp) / "mount with spaces",
            ("--resource", "param://one", *wide_resources),
            ("--call-log", call_log, "--request-log", request_log),
        ) as (root, _):
            assert os.listdir(root / "resources/wide/fixture") == wide_names
            check(root, call_log, request_log)
        with mounted(Path(tmp) / "tools-only", server_args=("--tools-only",)) as (root, _):
            assert {p.name for p in root.iterdir()} == {"search", "tools"}
            assert not (root / "resources").exists() and not (root / "skills").exists()
        with mounted(Path(tmp) / "empty", server_args=("--empty-lists",)) as (root, _):
            assert {p.name for p in root.iterdir()} == {"search"}
            assert run_search(root, "lookup") == []
        for protocol in ("--modern", "--legacy"):
            with mounted(Path(tmp) / protocol, server_args=("--watch", protocol)) as (root, _):
                check_resource_notifications(root)
        gate = Path(tmp) / "gate"
        gate.mkdir()
        gate_calls = gate / "calls"
        with mounted(
            Path(tmp) / "concurrent", server_args=("--hold-tool", gate, "--call-log", gate_calls)
        ) as (root, _):
            check_concurrent_requests(root, gate, gate_calls)
        with mounted(Path(tmp) / "merged", named_servers=("alpha", "tools")) as (root, _):
            check_merged_catalog(root)
        check_lifecycle(Path(tmp) / "lifecycle")
        check_call_outcomes(Path(tmp))
        check_policy(Path(tmp))
        check_invalid_legacy_token(Path(tmp))
        check_credential_environment(Path(tmp))


if __name__ == "__main__":
    main()
