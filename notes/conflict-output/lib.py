"""Building example projects with a workspace alice that conflicts with main."""
import json
import os
import subprocess

REAL_MAW = os.environ.get("REAL_MAW", "/home/bob/.cargo/bin/maw")


class Project:
    def __init__(self, root, files):
        self.root = root
        self.who = {}
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        self.env.update(GIT_AUTHOR_NAME="dev", GIT_AUTHOR_EMAIL="dev@example.invalid",
                        GIT_COMMITTER_NAME="dev", GIT_COMMITTER_EMAIL="dev@example.invalid")
        os.makedirs(root)
        self.run("git", "init", "-q", "-b", "main", ".")
        for path, data in files.items():
            self.write(root, path, data)
        self.run("git", "add", "-A")
        self.run("git", "commit", "-qm", "initial import")
        self.maw("init")
        self.run("git", "add", "-A")
        self.run("git", "commit", "-qm", "chore: set up maw", ok=False)
        self.maw("epoch", "sync")
        self.run("git", "config", "hook.maw-conflicts.enabled", "false")
        self.run("git", "config", "user.name", "dev")
        self.run("git", "config", "user.email", "dev@example.invalid")
        self.maw("ws", "create", "alice", "--from", "main")

    def run(self, *args, cwd=None, ok=True):
        r = subprocess.run(args, cwd=cwd or self.root, env=self.env, capture_output=True, text=True)
        if ok and r.returncode != 0:
            raise RuntimeError(f"{args}: {r.stdout}{r.stderr}")
        return r.stdout

    def maw(self, *args):
        return self.run(REAL_MAW, *args)

    def ws(self, name):
        return f"{self.root}/.maw/workspaces/{name}"

    def write(self, top, path, data):
        full = f"{top}/{path}"
        os.makedirs(os.path.dirname(full), exist_ok=True)
        if data is None:
            os.remove(full)
        elif isinstance(data, bytes):
            open(full, "wb").write(data)
        else:
            open(full, "w").write(data)

    def commit(self, name, msg, files):
        top = self.ws(name)
        for path, data in files.items():
            self.write(top, path, data(open(f"{top}/{path}").read()) if callable(data) else data)
        self.run("git", "add", "-A", cwd=top)
        self.run("git", "commit", "-qm", msg, cwd=top)

    def merged(self, name, msg, files):
        """Somebody else's work, which is in main now."""
        self.maw("ws", "create", name, "--from", "main")
        self.commit(name, msg, files)
        self.maw("ws", "merge", name, "--into", "default", "--destroy", "--message", msg)
        self.who[msg] = name

    def done(self, meta):
        json.dump(self.who, open(meta, "w"))


def sub(*pairs):
    def edit(s):
        for old, new in pairs:
            assert s.count(old) == 1, (old, s.count(old))
            s = s.replace(old, new)
        return s
    return edit


def png(seed, size):
    return b"\x89PNG\r\n\x1a\n" + bytes((i * seed + i // 7) % 256 for i in range(size))
