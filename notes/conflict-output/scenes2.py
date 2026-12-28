"""Three more projects, for the test of the real command. See scenes.py.
ops: main made a directory of a file. moved: alice moved a file that main changed, and
main changed how lines end. half: an earlier sync, resolved in part, and main went on."""
import json
import subprocess
import sys

from lib import Project, sub
from scenes import load, read, state


# --- ops ---------------------------------------------------------------------------

def ops(root):
    p = Project(root, {
        "deploy": '#!/bin/sh\n# Usage: deploy <host>\nset -e\nhost=$1\n\necho "build"\n\n# The host gets the new version.\necho "copy to $host"\n\necho "restart $host"\n',
        "Makefile": "test:\n\techo test\n\ndeploy:\n\tsh deploy $(HOST)\n",
        "README.md": "# Operations\n\nTo deploy: `make deploy HOST=<host>`.\n",
    })
    p.commit("alice", "feat: deploy checks the host before it copies", {"deploy": sub(
        ('# The host gets the new version.\necho "copy to $host"\n', '# The host gets the new version, if it is up.\necho "check $host"\necho "copy to $host"\n'))})
    p.commit("alice", "fix: do not restart with a broken copy", {"deploy": sub(('echo "restart $host"\n', 'echo "verify $host"\necho "restart $host"\n'))})
    p.commit("alice", "chore: no deploy without tests", {"Makefile": sub(("deploy:\n", "deploy: test\n"))})
    p.merged("bob", "refactor: deploy is a directory with one script for each job", {
        "deploy": None,
        "deploy/run.sh": '#!/bin/sh\n# Usage: deploy/run.sh <host>\nset -e\nhost=$1\n\nsh "$(dirname "$0")/build.sh"\n\n# The host gets the new version.\necho "copy to $host"\n\necho "restart $host"\n',
        "deploy/build.sh": '#!/bin/sh\necho "build"\n',
        "Makefile": sub(("\tsh deploy $(HOST)", "\tsh deploy/run.sh $(HOST)"))})
    p.merged("carol", "feat: tell the channel about a deploy", {"deploy/run.sh": lambda s: s + 'echo "tell the channel"\n'})
    return p


def check_ops(top):
    r = subprocess.run(["sh", "deploy/run.sh", "h1"], cwd=top, capture_output=True, text=True)
    said = r.stdout.split("\n")[:-1]
    make = read(top, "Makefile") or ""
    return {"main: scripts in a directory": read(top, "deploy/build.sh") is not None and "build.sh" in (read(top, "deploy/run.sh") or ""),
            "main: tells the channel": said[-1:] == ["tell the channel"],
            "alice: checks before the copy": "check h1" in said and said.index("check h1") < said.index("copy to h1"),
            "alice: verifies before the restart": "verify h1" in said and said.index("copy to h1") < said.index("verify h1") < said.index("restart h1"),
            "both: Makefile": "deploy: test\n" in make and "deploy/run.sh $(HOST)" in make}


# --- moved -------------------------------------------------------------------------

def moved(root):
    slug = 'def slug(title):\n    """For addresses."""\n    keep = [c if c.isalpha() else "-" for c in title.lower()]\n    return "".join(keep).strip("-")\n'
    short = 'def short(text, length):\n    """At most `length` characters."""\n    if len(text) <= length:\n        return text\n    return text[:length]\n'
    p = Project(root, {
        "lib/__init__.py": "",
        "lib/text.py": f'"""Helpers for text."""\n\n\n{slug}\n\n{short}',
        "lib/page.py": '"""Pages."""\n\nfrom lib import text\n\n\ndef page(title, body):\n    return {"address": text.slug(title), "preview": text.short(body, 20)}\n',
        "data/names.csv": "id,name\n1,Ada\n2,Grace\n3,Edsger\n",
    })
    p.commit("alice", "refactor: no text.py, but one file for each purpose", {
        "lib/text.py": None,
        "lib/address.py": f'"""Addresses of pages."""\n\n\n{slug}',
        "lib/preview.py": f'"""Previews of pages."""\n\n\n{short}',
        "lib/page.py": sub(("from lib import text\n", "from lib import address, preview\n"), ("text.slug(", "address.slug("), ("text.short(", "preview.short("))})
    p.commit("alice", "data: full names", {"data/names.csv": sub(("1,Ada\n", "1,Ada Lovelace\n"), ("2,Grace\n", "2,Grace Hopper\n"))})
    p.merged("bob", "fix: addresses keep digits", {"lib/text.py": sub(("c.isalpha()", "c.isalnum()"))})
    p.merged("carol", "feat: a shortened text ends with three dots", {"lib/text.py": sub(("    return text[:length]\n", '    return text[: length - 3] + "..."\n'))})
    p.merged("dave", "feat: previews of 30 characters", {"lib/page.py": sub(("text.short(body, 20)", "text.short(body, 30)"))})
    p.merged("erin", "fix: the import needs CRLF in names.csv", {"data/names.csv": lambda s: s.encode().replace(b"\n", b"\r\n")})
    return p


def check_moved(top):
    x = load(top, "from lib import page\nprint(json.dumps([page.page('Top 10', 'x'), page.page('a', 'y' * 40)]))") or [{}, {}]
    try:
        names = open(f"{top}/data/names.csv", "rb").read()
    except OSError:
        names = b""
    return {"alice: text.py is gone": read(top, "lib/text.py") is None and read(top, "lib/address.py") is not None,
            "main: digits": x[0].get("address") == "top-10", "main: three dots": (x[1].get("preview") or "").endswith("y..."),
            "main: 30 characters": len(x[1].get("preview") or "") == 30,
            "main: CRLF": names.count(b"\n") > 0 and names.count(b"\n") == names.count(b"\r\n"),
            "alice: full names": b"1,Ada Lovelace" in names and b"2,Grace Hopper" in names and b"3,Edsger" in names}


# --- half --------------------------------------------------------------------------

def half(root):
    p = Project(root, {
        "app/__init__.py": "",
        "app/limits.py": '"""Who can do how much."""\n\n\ndef allowed(user, count):\n    return count < 100\n\n\ndef left(count):\n    return max(0, 100 - count)\n',
        "app/labels.py": '"""What the page says."""\n\nLABELS = {\n    "save": "Save",\n    "stop": "Stop",\n    "limit": "You reached the limit.",\n}\n',
        "app/notes.py": '"""Notes."""\n\n\ndef add(notes, text):\n    return notes + [text]\n',
    })
    p.commit("alice", "feat: admins have no limit", {"app/limits.py": sub(("    return count < 100\n", '    return user.startswith("admin") or count < 100\n'))})
    p.commit("alice", "text: a friendlier save button", {"app/labels.py": sub(('"save": "Save"', '"save": "Save changes"'))})
    p.merged("bob", "fix: the limit itself is allowed", {"app/limits.py": sub(("    return count < 100\n", "    return count <= 100\n"))})
    p.merged("carol", "text: capitals on all buttons", {"app/labels.py": sub(('"save": "Save"', '"save": "SAVE"'), ('"stop": "Stop"', '"stop": "STOP"'))})
    p.maw("ws", "sync", "alice")
    # Of the two files with a conflict, alice resolved one, and went on with her work.
    p.commit("alice", "fix: resolve the conflict in labels.py", {"app/labels.py": '"""What the page says."""\n\nLABELS = {\n    "save": "SAVE CHANGES",\n    "stop": "STOP",\n    "limit": "You reached the limit.",\n}\n'})
    p.commit("alice", "feat: notes have a number", {"app/notes.py": sub(("    return notes + [text]\n", '    return notes + [f"{len(notes) + 1}. {text}"]\n'))})
    p.merged("dave", "feat: everybody can do 250", {"app/limits.py": sub(("count <= 100", "count <= 250"), ("100 - count", "250 - count"))})
    p.merged("erin", "fix: no empty notes", {"app/notes.py": sub(("    return notes + [text]\n", "    return notes + [text] if text else notes\n"))})
    return p


def check_half(top):
    a = load(top, "from app import limits as l\nprint(json.dumps([l.allowed('admin1', 10**6), l.allowed('x', 250), l.allowed('x', 251), l.left(0)]))") or [None] * 4
    labels = load(top, "from app import labels\nprint(json.dumps(labels.LABELS))") or {}
    n = load(top, "from app import notes\nprint(json.dumps([notes.add(['1. a'], 'b'), notes.add(['1. a'], '')]))") or [None, None]
    return {"alice: admins have no limit": a[0] is True, "main: 250, and 250 is allowed": a[1] is True and a[2] is False, "main: what is left": a[3] == 250,
            "both: labels": labels == {"save": "SAVE CHANGES", "stop": "STOP", "limit": "You reached the limit."},
            "alice: numbered notes": n[0] == ["1. a", "2. b"], "main: no empty notes": n[1] == ["1. a"]}


SCENES = {"ops": (ops, check_ops), "moved": (moved, check_moved), "half": (half, check_half)}

if __name__ == "__main__":
    if sys.argv[1] == "build":
        SCENES[sys.argv[2]][0](sys.argv[3]).done(sys.argv[4])
    else:
        top = f"{sys.argv[3]}/.maw/workspaces/alice"
        print(json.dumps({"state": state(sys.argv[3]), "intents": SCENES[sys.argv[2]][1](top)}, indent=1))
