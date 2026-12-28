"""`maw ws conflicts alice` in one of three layouts, from git data only.
args: <layout a|b|c> <repo root> <meta.json> [--file <path>]"""
import difflib
import json
import os
import re
import subprocess
import sys
import tempfile

LAYOUT, ROOT, META = sys.argv[1:4]
ONLY = sys.argv[5] if len(sys.argv) > 5 and sys.argv[4] == "--file" else None
WHO = json.load(open(META))
W = f"{ROOT}/.maw/workspaces/alice"
BIG = 10 ** 9
LINES, PLACES, FILES, COMMITS = (BIG, BIG, BIG, BIG) if ONLY else (10, 3, 3, 3)
TEXT = re.compile(rb"^(<<<<<<< |# structured conflict at|# modify/delete conflict at|# BINARY CONFLICT)", re.M)


def git(*args, ok=(0,)):
    r = subprocess.run(["git", *args], cwd=W, capture_output=True)
    if r.returncode not in ok:
        sys.exit(f"git {args}: {r.stderr.decode()}")
    return r.stdout.decode(errors="replace")


def blob(c, p):
    r = subprocess.run(["git", "show", f"{c}:{p}"], cwd=W, capture_output=True)
    return r.stdout if r.returncode == 0 else None


def original(head):
    """The commit that HEAD was replayed from, if a sync left conflicts."""
    c = head
    for _ in range(50):
        r = subprocess.run(["git", "show", f"refs/manifold/conflicts/{c}:commits.json"], cwd=W, capture_output=True)
        if r.returncode == 0:
            return json.loads(r.stdout)[c]["source"], True
        up = subprocess.run(["git", "rev-parse", "-q", "--verify", f"{c}^"], cwd=W, capture_output=True, text=True)
        if up.returncode:
            break
        c = up.stdout.strip()
    return head, False


MAIN = git("rev-parse", "main").strip()
HEAD = git("rev-parse", "HEAD").strip()
MINE, SYNCED = original(HEAD)
BASE = git("merge-base", MAIN, MINE).strip()
paths = [p for p in git("merge-tree", "--write-tree", "--name-only", "--no-messages", MAIN, MINE, ok=(0, 1)).split("\n")[1:] if p]
if SYNCED:
    def is_open(p):
        try:
            return bool(TEXT.search(open(f"{W}/{p}", "rb").read()))
        except OSError:
            return False
    paths = [p for p in paths if is_open(p)]
if not paths:
    print("alice does not conflict with main.")
    sys.exit(0)
if ONLY:
    if ONLY not in paths:
        sys.exit(f"{ONLY} is not in conflict. These are: {', '.join(paths)}")
ALL = paths
paths = [ONLY] if ONLY else paths


class Commit:
    known = {}

    def __new__(cls, oid, tip):
        if oid not in cls.known:
            self = super().__new__(cls)
            self.id = git("rev-parse", "--short=7", oid).strip()
            self.subject = git("log", "-1", "--format=%s", oid).strip()
            who = WHO.get(self.subject) if tip == MAIN else None
            self.text = f'{self.id} "{self.subject}"' + (f" (merged from {who})" if who else "")
            cls.known[oid] = self
        return cls.known[oid]


def commits(tip, path, lines=None):
    """[(commit, number of lines)] that made these lines of this side's version, else all of the file."""
    touching = git("log", "--format=%H", f"{BASE}..{tip}", "--", path).split()
    count = {}
    if lines:
        for l in git("blame", "-s", "-l", "-L", f"{lines[0]},{lines[1]}", f"{BASE}..{tip}", "--", path).splitlines():
            if not l.startswith("^"):
                count[l.split()[0]] = count.get(l.split()[0], 0) + 1
    return [(Commit(c, tip), count.get(c)) for c in touching if c in count or not count]


def moved_to(tip, path):
    """What the commit that deleted the file did to others."""
    c = git("log", "-1", "--format=%H", "--diff-filter=D", f"{BASE}..{tip}", "--", path).strip()
    if not c:
        return ""
    others = [l.split("\t") for l in git("diff-tree", "--no-commit-id", "--name-status", "-r", c).splitlines()]
    others = [f"{'added' if s == 'A' else 'changed'} {p}" for s, p in others if p != path and s in "AM"]
    return "" if not others else "The same commit " + ", ".join(few(others, 4)) + "."


def few(items, n):
    return items if len(items) <= n + 1 else items[:n] + [f"and {len(items) - n} more"]


def split_places(path):
    versions = [blob(c, path) or b"" for c in (MAIN, BASE, MINE)]
    with tempfile.TemporaryDirectory() as t:
        names = [os.path.join(t, str(i)) for i in range(3)]
        for n, v in zip(names, versions):
            open(n, "wb").write(v)
        text = subprocess.run(["git", "merge-file", "-p", "--diff3", "-L", "M", "-L", "B", "-L", "A", *names], capture_output=True).stdout.decode().splitlines()
    lines = [v.decode().splitlines() for v in versions]
    at = [0, 0, 0]
    out, i = [], 0

    def find(which, part):
        for k in range(at[which], len(lines[which]) + 1):
            if part and lines[which][k:k + len(part)] == part:
                at[which] = k + len(part)
                return k + 1
        return None
    while i < len(text):
        if text[i] != "<<<<<<< M":
            i += 1
            continue
        j, k, e = text.index("||||||| B", i), text.index("=======", i), text.index(">>>>>>> A", i)
        m, b, a = text[i + 1:j], text[j + 1:k], text[k + 1:e]
        fm, fa = find(0, m), find(2, a)
        # Without the lines at the edges that nobody changed.
        cut = 0
        while m and b and a and m[0] == b[0] == a[0]:
            m, b, a, cut = m[1:], b[1:], a[1:], cut + 1
        while m and b and a and m[-1] == b[-1] == a[-1]:
            m, b, a = m[:-1], b[:-1], a[:-1]
        rm = (fm + cut, fm + cut + len(m) - 1) if fm and m else None
        ra = (fa + cut, fa + cut + len(a) - 1) if fa and a else None
        out.append(Place(path, m, b, a, commits(MAIN, path, rm), commits(MINE, path, ra), ra))
        i = e + 1
    return out


class Place:
    def __init__(self, path, m, b, a, by_main, by_alice, ra):
        self.path, self.m, self.b, self.a, self.by_main, self.by_alice, self.ra = path, m, b, a, by_main, by_alice, ra

    def where(self, words=True):
        if not self.ra:
            return "alice removed the lines" if words else ""
        a, b = self.ra
        if words:
            return f"alice's line {a}" if a == b else f"alice's lines {a}-{b}"
        return f"{a}" if a == b else f"{a}-{b}"

    def key(self):
        return tuple(c.id for c, _ in self.by_main), tuple(c.id for c, _ in self.by_alice)


class File:
    def __init__(self, path):
        self.path = path
        self.m, self.b, self.a = (blob(c, path) for c in (MAIN, BASE, MINE))
        self.by_main, self.by_alice = commits(MAIN, path), commits(MINE, path)
        self.places = []
        if self.m is None or self.a is None:
            self.kind = "gone"
        elif b"\0" in self.m + self.a:
            self.kind = "binary"
        else:
            self.kind, self.places = "text", split_places(path)

    def key(self):
        return tuple(c.id for c, _ in self.by_main), tuple(c.id for c, _ in self.by_alice)


def diff(old, new):
    ls = list(difflib.unified_diff(old, new, lineterm="", n=0))[2:]
    return [(l[0], l[1:]) for l in ls if not l.startswith("@@")]


def short_diff(old, new):
    """The changed lines with - and +, at most LINES of them."""
    ls = diff(old, new)
    if len(ls) <= LINES:
        return [f"{s} {t}" for s, t in ls]
    minus, plus = [t for s, t in ls if s == "-"], [t for s, t in ls if s == "+"]
    if len(plus) <= LINES - 3:
        return [f"- {minus[0]}", f"- ... and {len(minus) - 1} more lines"] + [f"+ {t}" for t in plus]
    if len(minus) <= LINES - 3:
        return [f"- {t}" for t in minus] + [f"+ {plus[0]}", f"+ ... and {len(plus) - 1} more lines"]
    if LAYOUT in ("e", "f"):
        if len(minus) == len(plus):
            # Lines that were changed one by one.
            out = []
            for a, b in list(zip(minus, plus))[:3]:
                out += [f"- {a}", f"+ {b}"]
            return out + [f"... and {len(minus) - 3} more lines changed"]
        # Whole hunks, as many as fit.
        out, hunks = [], []
        for sign, t in ls:
            if not hunks or (sign == "-" and hunks[-1][-1][0] == "+"):
                hunks.append([])
            hunks[-1].append((sign, t))
        k = 0
        while k < len(hunks) and len(out) + len(hunks[k]) <= LINES - 3:
            out += [f"{a} {b}" for a, b in hunks[k]]
            k += 1
        left = sum(max(sum(a == "-" for a, _ in h), sum(a == "+" for a, _ in h)) for h in hunks[k:])
        if out:
            return out + [f"... and {left} more changed lines"]
        lines = [f"{a} {b}" for a, b in ls]
        return lines[:LINES - 3] + [f"... and {len(lines) - LINES + 3} more lines"]
    return [f"- {minus[0]}", f"+ {plus[0]}", f"... {max(len(minus), len(plus)) - 1} more lines are changed"]


def by_lines(by):
    many = len(by) > 1 and all(n for _, n in by)
    return few([c.text + (f": {n} line{'s' if n > 1 else ''}" if many else "") for c, n in by], COMMITS)


def lines_of(b):
    return b.decode(errors="replace").splitlines()


def what_happened(f, side):
    """For a file as a whole: lines that say what one side did."""
    tip, now = (MAIN, f.m) if side == "main" else (MINE, f.a)
    if now is None:
        return ["deleted the file" + (". " + moved_to(tip, f.path) if moved_to(tip, f.path) else "")]
    if b"\0" in now:
        return [f"changed it, {len(now) / 1000:.1f} kB now"]
    return short_diff(lines_of(f.b or b""), lines_of(now))


# --- the layouts -------------------------------------------------------------

def head():
    n = len(ALL)
    first = git("log", "--reverse", "--format=%H", f"{BASE}..{MAIN}", "--", *ALL).split()[0]
    ago = len(git("rev-list", "--first-parent", f"{first}..{MAIN}").split()) + 1
    first = Commit(first, MAIN).id
    s = "" if n == 1 else "s"
    if ONLY:
        return f"alice conflicts with main in {n} file{s}. This is all of {ONLY}."
    return f"alice conflicts with main in {n} file{s}. The first conflict came with {first}, {ago} merge{'s' if ago != 1 else ''} ago."


def layout_a(files):
    pad = " " * 11

    def side(label, text, by, before=None):
        h = f"  {label + ':':<9}"
        if before is not None and len(text) > LINES:
            ch = diff(before, text)
            n = max(sum(s == "-" for s, _ in ch), sum(s == "+" for s, _ in ch))
            plus = next(t for s, t in ch if s == "+")
            minus = next(t for s, t in ch if s == "-")
            return [h + f"{n} of these {len(before)} lines changed, for example"] + [pad + "  - " + minus, pad + "  + " + plus] + [pad + b for b in by_lines(by)]
        if before is None and len(text) > LINES:
            return [h + f"{len(text)} lines"]
        text = text or ["(no lines)"]
        return [h + text[0]] + [pad + l for l in text[1:]] + [pad + b for b in by_lines(by)]
    out = []
    order = sorted(files, key=lambda f: (-max(1, len(f.places)), f.path))
    detailed = order if len(order) <= FILES + 1 else order[:FILES]
    for f in detailed:
        out.append("")
        if f.kind != "text":
            out.append(f.path)
            for label, by in (("main", f.by_main), ("alice", f.by_alice)):
                ls = what_happened(f, label)
                out.append(f"  {label + ':':<9}" + ls[0])
                out += [pad + l for l in ls[1:]] + [pad + b for b in by_lines(by)]
            continue
        many = len(f.places) > 1
        if many:
            out.append(f"{f.path}, {len(f.places)} places")
        shown = f.places if len(f.places) <= PLACES + 1 else f.places[:PLACES]
        for p in shown:
            out.append(f"  {p.where()}" if many else f"{f.path}, {p.where()}")
            ls = side("before", p.b, []) + side("main", p.m, p.by_main, p.b) + side("alice", p.a, p.by_alice, p.b)
            out += [("  " if many else "") + l for l in ls]
        if len(f.places) > len(shown):
            out += ["  " + l for l in more_places(f.places[len(shown):], shown)]
            out.append(f"  All of it: maw ws conflicts alice --file {f.path}")
    rest = [f for f in order if f not in detailed]
    return out + short_list(rest)


def more_places(rest, shown):
    out, groups = [], {}
    for p in rest:
        groups.setdefault(p.key(), []).append(p)
    for key, ps in groups.items():
        like = next((p for p in shown if p.key() == key), None)
        n = f"{len(ps)} more place{'s' if len(ps) > 1 else ''}"
        why = f"of the same two changes as {like.where()}" if like else f"(main: {', '.join(key[0])}, alice: {', '.join(key[1])})"
        out.append(f"{n} {why}: alice's lines " + ", ".join(p.where(False) for p in ps))
    return out


def short_list(rest):
    if not rest:
        return []
    out, seen = ["", "Also in conflict:"], {}
    w = max(len(f.path) for f in rest)
    for f in rest:
        by_m = f.places[0].by_main if len(f.places) == 1 else f.by_main
        by_a = f.places[0].by_alice if len(f.places) == 1 else f.by_alice
        for c, _ in by_m + by_a:
            seen[c.id] = c.text
        what = {"gone": "", "binary": "binary"}.get(f.kind, f"{len(f.places)} places" if len(f.places) > 1 else (f.places[0].where() if f.places else ""))
        m = ("deleted by " if f.m is None else "") + ", ".join(c.id for c, _ in by_m)
        a = ("deleted by " if f.a is None else "") + ", ".join(c.id for c, _ in by_a)
        out.append(f"  {f.path:<{w}}  {what:<17} main: {m:<18}  alice: {a}")
    out.append("  These commits:")
    out += [f"    {t}" for t in seen.values()]
    out.append("  All of one file: maw ws conflicts alice --file <path>")
    return out


def two_diffs(pad, m, by_m, a, by_a):
    out = []
    for label, ls, by in (("main", m, by_m), ("alice", a, by_a)):
        texts = by_lines(by) if by is not None else []
        if texts:
            out.append(f"{pad}{label + ':':<7}{texts[0]}")
            out += [f"{pad}       {t}" for t in texts[1:]]
        else:
            out.append(f"{pad}{label}:")
        out += [f"{pad}    {l}" for l in ls]
    return out


def layout_b(files):
    out = []
    order = sorted(files, key=lambda f: (-max(1, len(f.places)), f.path))
    detailed = order if len(order) <= FILES + 1 else order[:FILES]
    for f in detailed:
        out.append("")
        if f.kind != "text":
            out.append(f.path + (", binary" if f.kind == "binary" else ""))
            out += two_diffs("  ", what_happened(f, "main"), f.by_main, what_happened(f, "alice"), f.by_alice)
            continue
        many = len(f.places) > 1
        if many:
            out.append(f"{f.path}, {len(f.places)} places")
        shown = f.places if len(f.places) <= PLACES + 1 else f.places[:PLACES]
        for p in shown:
            out.append(f"  {p.where()}" if many else f"{f.path}, {p.where()}")
            out += two_diffs("    " if many else "  ", short_diff(p.b, p.m), p.by_main, short_diff(p.b, p.a), p.by_alice)
        if len(f.places) > len(shown):
            out += ["  " + l for l in more_places(f.places[len(shown):], shown)]
            out.append(f"  All of it: maw ws conflicts alice --file {f.path}")
    rest = [f for f in order if f not in detailed]
    return out + short_list(rest)


def layout_c(files):
    groups = {}
    for f in files:
        if f.kind == "text":
            for p in f.places:
                groups.setdefault(p.key(), []).append(p)
        else:
            groups.setdefault(f.key(), []).append(f)
    out = []
    if not ONLY and len(files) > 1:
        out.append("Files: " + ", ".join(f.path for f in files))
    order = sorted(groups.values(), key=lambda g: -len(g))
    for n, g in enumerate(order, 1):
        first = g[0]
        out.append("")
        out.append(f"{n}. main:  " + by_lines(first.by_main)[0])
        out += [" " * (len(str(n)) + 9) + t for t in by_lines(first.by_main)[1:]]
        pad = " " * (len(str(n)) + 2)
        out.append(f"{pad}alice: " + by_lines(first.by_alice)[0])
        out += [pad + " " * 7 + t for t in by_lines(first.by_alice)[1:]]

        def name(x):
            return x.path + (f":{x.where(False)}" if isinstance(x, Place) and x.ra else "")
        out.append(f"{pad}{name(first)}" + (f", and {len(g) - 1} more place{'s' if len(g) > 2 else ''}" if len(g) > 1 else ""))
        if isinstance(first, Place):
            m, a = short_diff(first.b, first.m), short_diff(first.b, first.a)
        else:
            m, a = what_happened(first, "main"), what_happened(first, "alice")
        out += two_diffs(pad + "  ", m, None, a, None)
        if len(g) > 1:
            by_path = {}
            for x in g[1:]:
                by_path.setdefault(x.path, []).append(x)
            texts = [p + (":" + ",".join(x.where(False) for x in xs) if isinstance(xs[0], Place) else "") for p, xs in by_path.items()]
            out.append(f"{pad}  The same in: " + ", ".join(texts))
    if not ONLY:
        out += ["", "The numbers after a file are alice's lines. All of one file: maw ws conflicts alice --file <path>"]
    return out


def foot(files):
    out = [""]
    n = 1
    if SYNCED:
        out.append("The conflict markers are in alice's files. To resolve:")
    else:
        out += ["alice's files are as they were. To resolve:", "  1. maw ws sync alice",
                "     Writes both versions into each of these files, with conflict markers. To go back: maw ws sync alice --undo"]
        n = 2
    out += [f"  {n}. {'Then, for' if n == 2 else 'For'} each file, either",
            f"     - edit it until no marker is left: {W}/<file>",
            "       This is the way to keep what both sides wanted.",
            "     - or take one side wherever the two conflict. The rest of the file stays merged:",
            "       maw ws resolve alice --keep main <file>",
            "       maw ws resolve alice --keep alice <file>"]
    for f in files:
        if f.kind == "gone":
            who, other = ("main", "alice") if f.m is None else ("alice", "main")
            out.append(f"     {f.path}: --keep {who} deletes it, and {other}'s change with it. --keep {other} keeps the file.")
    for f in files:
        if f.kind == "binary":
            out.append(f"     {f.path}: binary, so only --keep.")
    return out + [f'  {n + 1}. maw exec alice -- git commit -am "fix: resolve conflicts with main"']


def context(p):
    """The line that git takes for the start of the function around a place."""
    if not p.ra:
        return ""
    lines = lines_of(blob(MINE, p.path))
    for l in reversed(lines[:p.ra[0] - 1]):
        if re.match(r"[A-Za-z_$]", l):
            inside = lines[p.ra[0] - 1][:1] in (" ", "\t")
            return f", in: {l.rstrip()[:90]}" if inside else ""
    return ""


def marker_line(path, nth):
    try:
        ls = open(f"{W}/{path}", errors="replace").read().splitlines()
    except OSError:
        return None
    at = [i + 1 for i, l in enumerate(ls) if l.startswith("<<<<<<< ")]
    return at[nth] if nth < len(at) else None


def only_header(path):
    b = open(f"{W}/{path}", "rb").read()
    return not re.search(rb"^<<<<<<< ", b, re.M)


def moved_text(tip, path):
    """What the commit that deleted the file added to others, shortened."""
    c = git("log", "-1", "--format=%H", "--diff-filter=D", f"{BASE}..{tip}", "--", path).strip()
    if not c:
        return []
    out = []
    for l in git("diff-tree", "--no-commit-id", "--name-status", "-r", c).splitlines():
        s, p = l.split("\t")
        if p == path or s not in "AM":
            continue
        old, new = blob(f"{c}^", p) or b"", blob(c, p)
        if b"\0" in new:
            continue
        plus = [t for sign, t in diff(lines_of(old), lines_of(new)) if sign == "+" and t.strip()]
        out.append((("added " if s == "A" else "changed ") + p, plus))
    return out


def side_d(f, which):
    tip, now = (MAIN, f.m) if which == "main" else (MINE, f.a)
    if now is not None:
        return what_happened(f, which)
    others = moved_text(tip, f.path)
    out = ["deleted the file" + (", and in the same commit" if others else "")]
    limit = BIG if ONLY else 4
    for what, plus in others[:3]:
        out.append(f"{what}:")
        out += ["  + " + t for t in plus[:limit]] + ([f"  + ... and {len(plus) - limit} more lines"] if len(plus) > limit else [])
    if len(others) > 3:
        out.append(f"and changed {len(others) - 3} more files")
    return out


def edit(path, old, new):
    """What changed, without numbers and the name of the file: the same for places that change in the same way."""
    stem = os.path.basename(path).split(".")[0]

    def words(ls):
        text = "\n".join(ls).replace(stem, "@")
        return re.findall(r"\w+|\s+|[^\w\s]", re.sub(r"\d+", "0", text))
    a, b = words(old), words(new)
    ops = difflib.SequenceMatcher(None, a, b, autojunk=False).get_opcodes()
    return tuple(("".join(a[i:j]), "".join(b[k:l])) for op, i, j, k, l in ops if op != "equal")


def way(p):
    return p.key() + (edit(p.path, p.b, p.m), edit(p.path, p.b, p.a))


def layout_f(files):
    """Groups by the two commits; in each, one example of every way they collide."""
    groups = {}
    for f in files:
        for x in f.places or [f]:
            groups.setdefault(x.key() if f.kind == "text" else (f.path,), []).append(x)
    nth = {id(p): i for f in files for i, p in enumerate(f.places)}
    out = [] if ONLY or len(files) == 1 else ["  " + ", ".join(f.path for f in files)]

    def at(x):
        if not isinstance(x, Place):
            return ""
        if SYNCED:
            line = None if only_header(x.path) else marker_line(x.path, nth[id(x)])
            return str(line) if line else ""
        return x.where(False)

    def name(x):
        return x.path + (f":{at(x)}" if at(x) else "")

    def names(xs):
        by_path = {}
        for x in xs:
            by_path.setdefault(x.path, []).append(at(x))
        return ", ".join(p + (":" + ",".join(w for w in ws if w) if any(ws) else "") for p, ws in by_path.items())
    for n, g in enumerate(sorted(groups.values(), key=lambda g: -len(g)), 1):
        pad = " " * (len(str(n)) + 2)
        first = g[0]
        out.append("")
        for k, (label, by) in enumerate((("main: ", first.by_main), ("alice:", first.by_alice))):
            texts = by_lines(by)
            out += [(f"{n}. " if k == 0 else pad) + f"{label} {texts[0]}"] + [f"{pad}       {t}" for t in texts[1:]]
        ways = {}
        for x in g:
            ways.setdefault(way(x) if isinstance(x, Place) and not ONLY else id(x), []).append(x)
        ways = sorted(ways.values(), key=lambda w: -len(w)) if not ONLY else list(ways.values())
        shown = ways if ONLY or len(ways) <= PLACES + 1 else ways[:PLACES]
        for w in shown:
            x = w[0]
            out.append(f"{pad}{name(x)}" + (context(x) if isinstance(x, Place) else ", binary" if x.kind == "binary" else ""))
            if isinstance(x, Place):
                m, a = short_diff(x.b, x.m), short_diff(x.b, x.a)
            else:
                m, a = side_d(x, "main"), side_d(x, "alice")
            for label, ls in (("main: ", m), ("alice:", a)):
                out += [f"{pad}  {label if i == 0 else '      '} {l}" for i, l in enumerate(ls)]
            if len(w) > 1:
                out.append(f"{pad}  In the same way: {names(w[1:])}")
        rest = [x for w in ways[len(shown):] for x in w]
        if rest:
            out.append(f"{pad}Also, in other ways: {names(rest)}")
    return out


def layout_d(files):
    groups = {}
    for f in files:
        for x in f.places or [f]:
            groups.setdefault(x.key() if f.kind == "text" else (f.path,), []).append(x)
    out = []
    if not ONLY and len(files) > 1:
        out.append("  " + ", ".join(f.path for f in files))
    nth = {}
    for f in files:
        for i, p in enumerate(f.places):
            nth[id(p)] = i

    def name(x):
        if not isinstance(x, Place):
            return x.path
        if SYNCED:
            if only_header(x.path):
                return x.path
            at = marker_line(x.path, nth[id(x)])
            return f"{x.path}:{at}" if at else x.path
        return x.path + (f":{x.where(False)}" if x.ra else "")
    for n, g in enumerate(sorted(groups.values(), key=lambda g: -len(g)), 1):
        shown = g if ONLY else g[:1]
        for k, x in enumerate(shown):
            pad = " " * (len(str(n)) + 2)
            out += ["", (f"{n}. " if k == 0 else pad) + name(x) + (context(x) if isinstance(x, Place) else ", binary" if x.kind == "binary" else "")]
            if isinstance(x, Place):
                m, a = short_diff(x.b, x.m), short_diff(x.b, x.a)
            else:
                m, a = side_d(x, "main"), side_d(x, "alice")
            for label, by, ls in (("main: ", x.by_main, m), ("alice:", x.by_alice, a)):
                texts = by_lines(by)
                out += [f"{pad}{label} {texts[0]}"] + [f"{pad}       {t}" for t in texts[1:]] + [f"{pad}    {l}" for l in ls]
        if len(g) > len(shown):
            by_path = {}
            for x in g[len(shown):]:
                by_path.setdefault(x.path, []).append(name(x)[len(x.path) + 1:])
            out.append(f"{pad}The same two commits also meet in: " + ", ".join(p + (":" + ",".join(w for w in ws if w) if any(ws) else "") for p, ws in by_path.items()))
    if not ONLY and any(len(f.places) > 1 for f in files) or len(files) > 3:
        out += ["", "Everything about one file: maw ws conflicts alice --file <file>"]
    return out


def foot_d(files):
    out = ["", "To resolve:"]
    n = 1
    if not SYNCED:
        out += ["  1. maw ws sync alice", "     Takes in main's changes. Then both versions of each place are in the file, between conflict markers. (To go back: maw ws sync alice --undo)"]
        n = 2
    out += [f"  {n}. Edit the files so that they have what both sides want. They are in {W}",
            "     Delete the conflict markers, and also the header that maw puts at the top (\"# structured conflict at ...\" and the lines with blob ids).",
            "     In the markers, main's version is called \"epoch\"."]
    for f in files:
        if f.kind == "gone":
            who, other = ("main", "alice") if f.m is None else ("alice", "main")
            out.append(f"     {f.path}: {who} deleted it. To keep {other}'s change, put it where the content is now. Then delete the file: maw ws resolve alice --keep {who} {f.path}")
    b = [f.path for f in files if f.kind == "binary"]
    if b:
        out.append(f"     {', '.join(b)}: binary, so choose one side: maw ws resolve alice --keep main {b[0]} (or --keep alice)")
    out.append("     If one side is right in the whole file: maw ws resolve alice --keep main <file> (or --keep alice). The other side's changes above are dropped.")
    out.append(f'  {n + 1}. maw exec alice -- git commit -am "fix: resolve conflicts with main"')
    if SYNCED:
        h = [f.path for f in files if f.kind == "text" and only_header(f.path)]
        if h:
            out += ["", f"Only maw's header is left at the top of: {', '.join(h)}"]
    return out


def foot_e(files):
    out = ["", "The numbers are lines of alice's files as they are now." + (" All about one file: maw ws conflicts alice --file <file>" if not ONLY else ""), "", "To resolve:"]
    n = 1
    if not SYNCED:
        out += ["  1. maw ws sync alice",
                "     Takes in all of main and replays alice's commits. The files above then have conflict markers. (To go back: maw ws sync alice --undo)"]
        n = 2
    out += [f"  {n}. Edit the files so that they have what both sides want. They are in {W}",
            "     Between the markers are main's version (called \"epoch\"), the one before (\"base\") and alice's.",
            "     Delete the markers, and the lines that maw puts at the top of the file (\"# ... conflict at ...\" and those below it with ids).",
            "     If something belongs into another file now, put it there, also if that file has no conflict."]
    for f in files:
        if f.kind == "gone":
            who = "main" if f.m is None else "alice"
            out.append(f"     {f.path}: {who} deleted it. If that is right: maw ws resolve alice --keep {who} {f.path}")
    b = [f.path for f in files if f.kind == "binary"]
    for p in b:
        out.append(f"     {p}: binary, take one side: maw ws resolve alice --keep main {p} (or --keep alice)")
    if any(f.kind == "text" for f in files):
        out.append("     --keep main or --keep alice also works for the other files, but it drops what the other side did in these places.")
    out.append(f'  {n + 1}. maw exec alice -- git commit -am "fix: resolve conflicts with main"')
    out.append("     With that commit the conflicts are resolved. Nothing else is needed.")
    if SYNCED:
        h = [f.path for f in files if f.kind == "text" and only_header(f.path)]
        if h:
            out += ["", f"Only the lines that maw put at the top are left in: {', '.join(h)}"]
    return out


files = [File(p) for p in paths]
if LAYOUT in ("e", "f"):
    n = len(ALL)
    h = f"alice conflicts with main in {n} file{'s' if n != 1 else ''}"
    h += f". This is all about {ONLY}." if ONLY else ":" if n > 1 else "."
    body = layout_f(files) if LAYOUT == "f" else layout_d(files)
    while body and body[-1].startswith("Everything about one file"):
        body = body[:-2]
    print("\n".join([h] + body + foot_e(files)))
    sys.exit(0)
if LAYOUT == "d":
    n = len(ALL)
    first = git("log", "--reverse", "--format=%H", f"{BASE}..{MAIN}", "--", *ALL).split()[0]
    ago = len(git("rev-list", "--first-parent", f"{first}..{MAIN}").split()) + 1
    h = f"alice conflicts with main in {n} file{'s' if n != 1 else ''}, since {ago} merge{'s' if ago != 1 else ''} ago"
    if ONLY:
        h += f". This is all about {ONLY}."
    else:
        h += ":" if n > 1 else "."
    print("\n".join([h] + layout_d(files) + foot_d(files)))
    sys.exit(0)
print("\n".join([head()] + {"a": layout_a, "b": layout_b, "c": layout_c}[LAYOUT](files) + foot(files)))
