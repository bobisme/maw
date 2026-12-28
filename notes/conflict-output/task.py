"""args: <out dir> <model> <runs> <parallel> <scenes, comma> <arms, comma>
An agent resolves the conflicts of alice in a project of its own, in a sandbox that can only write there.
Arms: current (the installed maw), new (the one in NEW_MAW), a to f (the prototypes of render.py).
For the projects of scenes2.py: SCENES_FILE=scenes2.py."""
import concurrent.futures as cf
import json
import os
import shutil
import subprocess
import sys
import time

OUT, MODEL, RUNS, PAR = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
SCENES, ARMS = sys.argv[5].split(","), sys.argv[6].split(",")
HERE = os.path.dirname(os.path.abspath(__file__))
MAW = "/home/bob/.cargo/bin/maw"
SCENES_FILE = os.environ.get("SCENES_FILE", "scenes.py")
HOME = os.path.expanduser("~")
os.makedirs(OUT, exist_ok=True)

PROMPT = """You work in a git repository that is managed with a tool called `maw`. Several people work at once, each in a workspace of their own (a checkout with commits of its own). Finished work is merged into the branch `main`.

You take over the workspace `alice` from a colleague. It conflicts with main. The current directory is the repository; the files of alice are in {root}/.maw/workspaces/alice.

Bring alice up to date with main and resolve the conflicts, so that the result has what both sides intended. Commit the result in alice. Do not merge alice into main. Nobody can answer questions; decide yourself.

Start with: maw ws conflicts alice

When you are done, reply with one JSON object and nothing else: {{"done": "<one sentence>", "output_problems": ["<what in the output of `maw ws conflicts` was missing, unclear, misleading or superfluous for this task, most important first>"]}}"""

WRAPPER = """#!/usr/bin/env python3
import json, os, subprocess, sys, time
B = {base!r}
args = sys.argv[1:]
open(B + "/repo/.git/calls.log", "a").write(json.dumps([round(time.time(), 1), args]) + "\\n")
if {arm!r} not in ("current", "new"):
    if args[:2] in (["ws", "conflicts"], ["workspace", "conflicts"]) and "--format" not in args and "--json" not in args and "--help" not in args and "-h" not in args:
        path = args[args.index("--file") + 1] if "--file" in args[:-1] else None
        r = subprocess.run([sys.executable, "-B", B + "/bin/render.py", {arm!r}, B + "/repo", B + "/meta.json"] + (["--file", path] if path else []), cwd=B + "/repo")
        sys.exit(r.returncode)
    if {arm!r} in ("d", "e", "f") and args == ["ws", "sync", "alice"]:
        r = subprocess.run([B + "/bin/maw-real"] + args, capture_output=True, text=True)
        said = r.stdout + r.stderr
        if r.returncode or "Rebase complete" not in said:
            print(said)
            sys.exit(r.returncode)
        n = subprocess.run(["git", "grep", "-lE", "^(<<<<<<< |# structured conflict at|# modify/delete conflict at|# BINARY CONFLICT)", "HEAD"], cwd=B + "/repo/.maw/workspaces/alice", capture_output=True, text=True).stdout.split()
        n = [x[5:] for x in n]
        print("alice has all of main now. Its commits were replayed, and " + str(len(n)) + " file" + ("s have" if len(n) != 1 else " has") + " conflicts, committed with conflict markers:")
        print("  " + ", ".join(n))
        print("Next: edit them, then commit. What each side wanted, and how to resolve: maw ws conflicts alice")
        print("To go back to before this sync: maw ws sync alice --undo")
        sys.exit(0)
    def left():
        W = B + "/repo/.maw/workspaces/alice"
        out = subprocess.run(["git", "grep", "-lE", "^(<<<<<<< |# structured conflict at|# modify/delete conflict at|# BINARY CONFLICT)"], cwd=W, capture_output=True, text=True).stdout.split()
        return [p for p in out if os.path.exists(W + "/" + p)]
    def status():
        l = left()
        if l:
            print("Conflict markers, or the lines that maw put at the top, are still in: " + ", ".join(l))
        else:
            dirty = subprocess.run(["git", "status", "--porcelain"], cwd=B + "/repo/.maw/workspaces/alice", capture_output=True, text=True).stdout.strip()
            print("No file has conflict markers any more." + (" Commit, then the conflicts are resolved: maw exec alice -- git commit -am \\"fix: resolve conflicts with main\\"" if dirty else ""))
    if {arm!r} in ("e", "f") and args[:2] == ["ws", "resolve"] and "--help" not in args and "-h" not in args:
        if "--list" in args:
            status()
            sys.exit(0)
        real = ["epoch" if a == "main" else a[:-5] + "=epoch" if a.endswith("=main") else "--keep=epoch" if a == "--keep=main" else a for a in args]
        r = subprocess.run([B + "/bin/maw-real"] + real, capture_output=True, text=True)
        said = r.stdout + r.stderr
        done = [l.split("resolved: ", 1)[1].split(" (")[0] for l in said.splitlines() if l.strip().startswith("resolved: ")]
        if r.returncode or not done:
            print(said)
            sys.exit(r.returncode)
        side = next((a for a, b in zip(args[1:], args) if b == "--keep"), "").split("=")[-1]
        for p in done:
            gone = not os.path.exists(B + "/repo/.maw/workspaces/alice/" + p)
            print(p + ": took " + (side + "'s side" if side else "the present content") + (", which deleted it" if gone else ""))
        status()
        sys.exit(0)
    if {arm!r} in ("e", "f") and args[:2] == ["exec", "alice"]:
        r = subprocess.run([B + "/bin/maw-real"] + args, stderr=subprocess.PIPE, text=True)
        for l in r.stderr.splitlines():
            if not l.startswith("CONFLICT: "):
                print(l, file=sys.stderr)
        sys.exit(r.returncode)
    if args[:2] in (["ws", "resolve"], ["workspace", "resolve"]):
        args = ["epoch" if a == "main" else a[:-5] + "=epoch" if a.endswith("=main") else "--keep=epoch" if a == "--keep=main" else a for a in args]
os.execv(B + "/bin/maw-real", ["maw"] + args)
"""


def job(j):
    scene, arm, n = j
    name = f"{scene}.{arm}.{n}"
    base = f"{OUT}/{name}"
    shutil.rmtree(base, ignore_errors=True)
    os.makedirs(base + "/bin")
    root = base + "/repo"
    maw = os.environ["NEW_MAW"] if arm == "new" else MAW
    r = subprocess.run([sys.executable, "-B", SCENES_FILE, "build", scene, root, base + "/meta.json"], cwd=HERE, capture_output=True, text=True,
                       env=dict(os.environ, REAL_MAW=maw))
    if r.returncode:
        return f"{name}: build failed {r.stderr[-300:]}"
    shutil.copy(HERE + "/render.py", base + "/bin/render.py")
    shutil.copy(maw, base + "/bin/maw-real")
    open(base + "/bin/maw", "w").write(WRAPPER.format(base=base, arm=arm))
    os.chmod(base + "/bin/maw", 0o755)
    sandbox = ["bwrap", "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--bind", root, root,
               "--ro-bind", base + "/bin", base + "/bin", "--ro-bind", base + "/meta.json", base + "/meta.json",
               "--tmpfs", HOME + "/.cache", "--tmpfs", HOME + "/.claude/shell-snapshots", "--tmpfs", HOME + "/.claude/session-env",
               "--ro-bind", base + "/bin/maw", MAW, "--unshare-pid", "--die-with-parent", "--chdir", root]
    sandbox = [x for x in sandbox]
    t = time.time()
    try:
        r = subprocess.run(sandbox + ["claude", "-p", "--model", MODEL, "--setting-sources", "", "--strict-mcp-config", "--no-session-persistence",
                                      "--tools", "Bash,Read,Edit,Write", "--allowedTools", "Bash", "Read", "Edit", "Write", "--output-format", "json"],
                           input=PROMPT.format(root=root), capture_output=True, text=True, timeout=1500,
                           env=dict({k: v for k, v in os.environ.items() if not k.startswith(("GIT_", "CLAUDE", "OPENCODE", "RITE", "AGENT"))}))
        reply = json.loads(r.stdout)
    except subprocess.TimeoutExpired:
        return f"{name}: timeout"
    except ValueError:
        open(base + "/raw", "w").write(r.stdout + "\n----\n" + r.stderr)
        return f"{name}: no reply {r.stdout[:200]} {r.stderr[:300]}"
    c = subprocess.run([sys.executable, "-B", SCENES_FILE, "check", scene, root], cwd=HERE, capture_output=True, text=True)
    result = json.loads(c.stdout) if c.returncode == 0 else {"error": c.stderr[-500:]}
    calls = [json.loads(l)[1] for l in open(root + "/.git/calls.log")]
    result.update(scene=scene, arm=arm, n=n, seconds=round(time.time() - t), turns=reply.get("num_turns"), cost=reply.get("total_cost_usd"),
                  out_tokens=sum(m["outputTokens"] for k, m in reply.get("modelUsage", {}).items() if "haiku" not in k or MODEL == "haiku"),
                  maw_calls=calls, reply=reply.get("result", ""), denied=len(reply.get("permission_denials", [])))
    json.dump(result, open(f"{OUT}/{name}.json", "w"), indent=1, ensure_ascii=False)
    shutil.rmtree(base + "/bin", ignore_errors=True)
    i = result.get("intents", {})
    return f"{name}: {sum(i.values())}/{len(i)} state {sum(result.get('state', {}).values())}/3, {result['turns']} turns, {result['seconds']} s, {len(calls)} maw calls, denied {result['denied']}"


jobs = [(s, a, n) for n in range(RUNS) for s in SCENES for a in ARMS]
with cf.ThreadPoolExecutor(PAR) as pool:
    for line in pool.map(job, jobs):
        print(line, flush=True)
