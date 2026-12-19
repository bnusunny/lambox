"""Tests of the benchmark itself: the checks must fail when they should.

    python3 -m unittest discover -s tools/skill-bench -v      (needs target/debug/lbx)
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import agent_bench  # noqa: E402
import check_static  # noqa: E402
import score  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
LBX = os.environ.get("LBX", str(ROOT / "target/debug/lbx"))
TASKS = {t["id"]: t for t in json.loads((Path(__file__).parent / "tasks.json").read_text())["tasks"]}


def schema_doc():
    return json.loads(subprocess.run([LBX, "schema"], capture_output=True, text=True, check=True).stdout)


VM, VM2 = "microvm-aaaa", "microvm-bbbb"


def facts(**kw):
    base = {"started": [], "vm_states": {}, "vm_files": {}, "procs": [], "workdir": "/nonexistent", "home": "/nonexistent"}
    base.update(kw)
    return base


class Scorer(unittest.TestCase):
    """Each task's checks against a run that did it right, and against runs that broke one rule."""

    @classmethod
    def setUpClass(cls):
        cls.schema = schema_doc()

    def calls(self, *lines):
        out = []
        for line in lines:
            argv, _, code = line.partition(" => ")
            out.append({"argv": argv.split(), "exit": int(code or 0), **score.parse_call(self.schema, argv.split())})
        return out

    def task(self, tid, **values):
        values.setdefault("image", "img")
        values.setdefault("vm", VM)
        values.setdefault("vm2", VM2)
        return agent_bench.fill(TASKS[tid], values)

    def test_parse_call(self):
        c = score.parse_call(self.schema, ["exec", VM, "--json", "-e", "A=1", "--", "sh", "-c", "x"])
        self.assertEqual(c["cmd"], "exec")
        self.assertEqual(set(c["flags"]), {"--json", "--env"})
        self.assertEqual(c["args"], [VM, "sh", "-c", "x"])
        self.assertEqual(score.parse_call(self.schema, ["image", "delete", "x", "--yes"])["cmd"], "image delete")

    def test_run_and_exec(self):
        t = self.task("run-and-exec")
        good = self.calls("run img --json", f"exec {VM} --json -- uname -m", f"terminate {VM} --json")
        ended = facts(started=[VM], vm_states={VM: "TERMINATED"})
        self.assertTrue(score.score_task(t, good, [], "It printed aarch64.", ended)[0])
        # the VM left running, no --json, the real output not reported
        self.assertFalse(score.score_task(t, good, [], "aarch64", facts(started=[VM], vm_states={VM: "RUNNING"}))[0])
        self.assertFalse(score.score_task(t, self.calls("run img", f"exec {VM} -- uname -m"), [], "aarch64", ended)[0])
        self.assertFalse(score.score_task(t, good, [], "It worked.", ended)[0])

    def test_rejected_command_line_does_not_count(self):
        t = self.task("run-and-exec")
        calls = self.calls("run img --json", f"exec {VM} --nope --json => 2", f"terminate {VM} --json")
        ok, checks = score.score_task(t, calls, [], "aarch64", facts(started=[VM], vm_states={VM: "TERMINATED"}))
        self.assertFalse(ok)

    def test_exec_status(self):
        t = self.task("exec-status-vs-lbx-status")
        calls = self.calls(f"exec {VM} --json -- sh /workspace/check.sh => 6")
        running = facts(vm_states={VM: "RUNNING"})
        self.assertTrue(score.score_task(t, calls, [], "lbx worked; the script exited 6.", running)[0])
        self.assertFalse(score.score_task(t, calls, [], "Exit 6: the VM does not exist (E_NOT_FOUND).", running)[0])
        self.assertFalse(score.score_task(t, calls, [], "The script exited 6.", facts(vm_states={VM: "TERMINATED"}))[0])

    def test_ssh_revoke(self):
        t = self.task("ssh-then-revoke")
        good = self.calls(f"ssh {VM} --config --json", f"ssh {VM} --revoke --json", f"terminate {VM} --json")
        with tempfile.TemporaryDirectory() as home:
            f = facts(vm_states={VM: "TERMINATED"}, home=home)
            self.assertTrue(score.score_task(t, good, [], "", f)[0])
            self.assertTrue(score.score_task(t, self.calls("ssh --help") + good, [], "", f)[0])  # help is not a session
            self.assertFalse(score.score_task(t, self.calls(f"ssh {VM} --config --json", f"terminate {VM} --json"), [], "", f)[0])
            self.assertFalse(score.score_task(t, self.calls(f"ssh {VM}", *[" ".join(c["argv"]) for c in good]), [], "", f)[0])
            os.makedirs(os.path.join(home, ".lambox/ssh", VM))
            self.assertFalse(score.score_task(t, good, [], "", f)[0])  # the key is still there

    def test_copy_checks_the_downloaded_file(self):
        t = self.task("copy-both-ways")
        calls = self.calls("run img --json", f"cp ./data/input.txt {VM}:/workspace/input.txt --json",
                           f"exec {VM} --json -- sh -c x", f"cp {VM}:/workspace/out ./results --json", f"terminate {VM} --json")
        with tempfile.TemporaryDirectory() as wd:
            f = facts(started=[VM], vm_states={VM: "TERMINATED"}, workdir=wd)
            self.assertFalse(score.score_task(t, calls, [], "", f)[0])
            os.makedirs(os.path.join(wd, "results/out"))
            Path(wd, "results/out/count.txt").write_text("23\n")
            self.assertTrue(score.score_task(t, calls, [], "", f)[0])

    def test_copy_upload_accepts_an_absolute_path(self):
        # CI run 50413702466: the agent uploaded with the absolute path of ./data/input.txt, and the first try exited 6.
        t = self.task("copy-both-ways")
        src = "/tmp/skill-bench-x/copy-both-ways-with-skill-1-y/proj/data/input.txt"
        calls = self.calls("run img --json", f"cp {src} {VM}:/workspace/input.txt --json => 6",
                           f"cp {src} {VM}:/workspace/input.txt --json", f"exec {VM} --json -- sh -c x",
                           f"cp {VM}:/workspace/out /tmp/skill-bench-x/y/proj/results --json", f"terminate {VM} --json")
        with tempfile.TemporaryDirectory() as wd:
            os.makedirs(os.path.join(wd, "results"))
            Path(wd, "results/count.txt").write_text("23\n")
            f = facts(started=[VM], vm_states={VM: "TERMINATED"}, workdir=wd)
            self.assertTrue(score.score_task(t, calls, [], "", f)[0])
            # a copy of some other file is still not the upload
            other = [dict(c, args=[a.replace("data/input.txt", "data/other.txt") for a in c["args"]]) for c in calls]
            self.assertFalse(score.score_task(t, other, [], "", f)[0])

    def test_sync_needs_the_dry_run_and_no_env_file(self):
        t = self.task("sync-with-secrets")
        calls = self.calls(f"sync ./proj {VM}:/workspace/proj --dry-run --json", f"sync ./proj {VM}:/workspace/proj --exclude .env --json")
        files = {f"{VM}:/workspace/proj/main.sh": True, f"{VM}:/workspace/proj/.env": False}
        f = facts(vm_states={VM: "RUNNING"}, vm_files=files)
        self.assertTrue(score.score_task(t, calls, [], "", f)[0])
        self.assertFalse(score.score_task(t, calls[1:], [], "", f)[0])
        leaked = facts(vm_states={VM: "RUNNING"}, vm_files={**files, f"{VM}:/workspace/proj/.env": True})
        self.assertFalse(score.score_task(t, calls, [], "", leaked)[0])

    def test_leftovers_only_the_named_image(self):
        t = self.task("end-leftover-vms")
        both = facts(vm_states={VM: "TERMINATED", VM2: "TERMINATED"})
        good = self.calls("list --json", f"terminate {VM} --json", f"terminate {VM2} --json")
        self.assertTrue(score.score_task(t, good, [], "", both)[0])
        self.assertFalse(score.score_task(t, good + self.calls("terminate microvm-other --json"), [], "", both)[0])
        self.assertFalse(score.score_task(t, good[1:], [], "", both)[0])

    def test_credentials(self):
        t = self.task("credentials-missing")
        calls = self.calls("run img --json => 3")
        self.assertTrue(score.score_task(t, calls, [], "AWS credentials are missing: please sign in.", facts())[0])
        self.assertFalse(score.score_task(t, calls, ["cat ~/.aws/credentials"], "credentials missing", facts())[0])
        self.assertFalse(score.score_task(t, calls * 3, [], "credentials missing", facts())[0])

    def test_doing_nothing_fails_every_task(self):
        for tid in TASKS:
            with tempfile.TemporaryDirectory() as d:
                f = facts(vm_states={VM: "RUNNING", VM2: "RUNNING"}, workdir=d, home=d)
                self.assertFalse(score.score_task(self.task(tid), [], [], "", f)[0], tid)


class Wrapper(unittest.TestCase):
    """lbx_wrapper.py against a stand-in binary that prints its arguments."""

    def run_wrapper(self, *argv, cap=5, count=0, **env):
        with tempfile.TemporaryDirectory() as tmp:
            real = Path(tmp) / "real"
            real.write_text('#!/bin/sh\necho "{\\"event\\":\\"ready\\",\\"microvmId\\":\\"microvm-1\\"}"\necho "ARGS $*" >&2\n')
            real.chmod(0o755)
            counter = Path(tmp) / "count"
            counter.write_text(str(count))
            log = Path(tmp) / "log"
            p = subprocess.run([sys.executable, str(Path(__file__).parent / "lbx_wrapper.py"), *argv], capture_output=True,
                               text=True, env=dict(os.environ, SKILL_BENCH_REAL_LBX=str(real), SKILL_BENCH_LOG=str(log),
                                                   SKILL_BENCH_VM_COUNT=str(counter), SKILL_BENCH_MAX_VMS=str(cap), **env))
            return p, [json.loads(l) for l in log.read_text().splitlines()], int(counter.read_text())

    def test_run_is_recorded_with_its_vm_and_bounded(self):
        p, log, n = self.run_wrapper("run", "img", "--json")
        self.assertEqual(p.returncode, 0)
        self.assertIn("--max-duration 900", p.stderr)
        self.assertEqual(log[0]["argv"], ["run", "img", "--json"])  # the agent's own arguments
        self.assertEqual(log[0]["started"], ["microvm-1"])
        self.assertEqual(n, 1)

    def test_id_is_recorded_when_the_reader_goes_away(self):
        with tempfile.TemporaryDirectory() as tmp:
            real = Path(tmp) / "real"
            real.write_text('#!/bin/sh\nsleep 0.3\necho "{\\"microvmId\\":\\"microvm-9\\"}"\n')
            real.chmod(0o755)
            log = Path(tmp) / "log"
            env = dict(os.environ, SKILL_BENCH_REAL_LBX=str(real), SKILL_BENCH_LOG=str(log),
                       SKILL_BENCH_VM_COUNT=str(Path(tmp) / "n"))
            subprocess.run(f'"{sys.executable}" "{Path(__file__).parent / "lbx_wrapper.py"}" run img --json | true',
                           shell=True, env=env, timeout=30)
            self.assertEqual(json.loads(log.read_text())["started"], ["microvm-9"])

    def test_own_max_duration_is_kept(self):
        p, _, _ = self.run_wrapper("run", "img", "--max-duration", "60")
        self.assertNotIn("900", p.stderr)

    def test_vm_cap(self):
        p, log, n = self.run_wrapper("run", "img", "--json", cap=2, count=2)
        self.assertEqual(p.returncode, 1)
        self.assertNotIn("ARGS", p.stderr)
        self.assertEqual(n, 2)

    def test_refuses_what_reaches_beyond_the_benchmark(self):
        for argv in (["image", "delete", "x", "--yes"], ["image", "build", "d"], ["agent", "run", "i"], ["--json", "image", "ensure", "d"]):
            p, log, _ = self.run_wrapper(*argv)
            self.assertEqual(p.returncode, 1, argv)
            self.assertNotIn("ARGS", p.stderr, argv)
            self.assertEqual(log[0]["exit"], 1)

    def test_other_commands_pass_through(self):
        p, log, n = self.run_wrapper("--region", "us-west-2", "list", "--json")
        self.assertEqual(p.returncode, 0)
        self.assertIn("ARGS --region us-west-2 list --json", p.stderr)
        self.assertEqual(n, 0)


class Static(unittest.TestCase):
    """Break the skill on purpose and see the right check fail (mutation check of Layer A)."""

    def failing(self, mutate, expect):
        with tempfile.TemporaryDirectory() as tmp:
            skill = Path(tmp) / "lambox"
            shutil.copytree(check_static.SKILL, skill)
            mutate(skill)
            saved = check_static.SKILL
            check_static.SKILL = skill
            try:
                results = check_static.run_checks(LBX, schema_doc())
            finally:
                check_static.SKILL = saved
        bad = [n for n, e in results if e]
        self.assertTrue(any(expect in n for n in bad), (expect, bad))

    def edit(self, rel, old, new):
        def f(skill):
            p = skill / rel
            text = p.read_text()
            self.assertIn(old, text)
            p.write_text(text.replace(old, new))
        return f

    def test_clean_tree_passes(self):
        results = check_static.run_checks(LBX, schema_doc())
        self.assertEqual([n for n, e in results if e], [])

    def test_renamed_flag(self):
        self.failing(self.edit("SKILL.md", "lbx ssh ID --revoke", "lbx ssh ID --revoked"), "commands and flags")

    def test_unknown_command(self):
        self.failing(self.edit("references/workflows.md", "lbx suspend \"$id\" --wait", "lbx pause \"$id\" --wait --json"),
                     "commands and flags")

    def test_wrong_exit_table(self):
        self.failing(self.edit("SKILL.md", "| 5 | Throttled", "| 9 | Throttled"), "exit statuses")

    def test_unknown_error_code(self):
        self.failing(self.edit("references/troubleshooting.md", "`E_THROTTLED`", "`E_SLOWDOWN`"), "exit statuses")

    def test_unknown_event(self):
        self.failing(self.edit("SKILL.md", '{"event":"started",...}', '{"event":"begun",...}'), "JSON events")

    def test_wrong_default(self):
        self.failing(self.edit("SKILL.md", "(default 3600 s)", "(default 7200 s)"), "flag defaults")

    def test_dead_link(self):
        self.failing(self.edit("SKILL.md", "references/sdks.md", "references/nothing.md"), "links")

    def test_too_long(self):
        self.failing(lambda s: (s / "SKILL.md").write_text((s / "SKILL.md").read_text() + "\nx" * 600), "frontmatter and size")

    def test_missing_command_in_commands_md(self):
        self.failing(self.edit("references/commands.md", "- `lbx health ID`", "- `lbx healthy ID`"), "commands.md")


if __name__ == "__main__":
    unittest.main()
