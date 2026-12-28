"""The projects. Each has build(root) and check(root of alice) -> {what: bool}.
fetcher, options, shop: for improving the output. mailer, split, services: only for the last test."""
import importlib.util
import json
import os
import re
import subprocess
import sys

from lib import Project, png, sub


def load(top, code, env=None):
    """Run Python in the workspace. Returns what it printed as JSON, or None."""
    r = subprocess.run([sys.executable, "-B", "-c", "import json,sys\nsys.path.insert(0, '.')\n" + code], cwd=top,
                       env=dict({k: v for k, v in os.environ.items() if not k.startswith("FETCH")}, **(env or {})),
                       capture_output=True, text=True, timeout=60)
    try:
        return json.loads(r.stdout.strip().splitlines()[-1])
    except Exception:
        return None


def read(top, path):
    try:
        return open(f"{top}/{path}", errors="replace").read()
    except OSError:
        return None


# --- fetcher: two files, one of them moved into another by main ----------------

def fetcher(root):
    p = Project(root, {
        "fetcher/__init__.py": "",
        "fetcher/config.py": '"""Settings of the fetcher."""\n\n# Seconds to wait for an answer.\nTIMEOUT = 30\n\n'
                             '# How often a request is tried again.\nMAX_RETRIES = 3\n\n\ndef base_url():\n    return "https://example.invalid"\n',
        "fetcher/client.py": '"""Fetches files."""\n\nfrom fetcher import config\n\n\ndef fetch(get, path):\n    """`get` returns None if it failed."""\n'
                             '    for _ in range(config.MAX_RETRIES):\n        answer = get(config.base_url() + path, config.TIMEOUT)\n'
                             '        if answer is not None:\n            return answer\n    raise IOError(path)\n',
        "docs/limits.md": "# Limits\n\nThe fetcher waits 30 seconds for an answer.\n\nA request that fails is tried again a few times.\n\nFiles over 2 GB are not supported.\n",
        "docs/reference.md": "# Reference\n\n## Fetching\n\n`fetch(get, path)` returns the content of a file.\n\n## Errors\n\nIt raises `IOError` if the file cannot be fetched.\n",
    })
    p.commit("alice", "feat: the number of retries can be set with FETCH_RETRIES", {
        "fetcher/config.py": sub(("# How often a request is tried again.\nMAX_RETRIES = 3\n",
                                  "# How often a request is tried again, unless FETCH_RETRIES is set.\nDEFAULT_RETRIES = 3\n\n\n"
                                  "def max_retries():\n    return int(os.environ.get(\"FETCH_RETRIES\", DEFAULT_RETRIES))\n"),
                                 ('"""Settings of the fetcher."""\n', '"""Settings of the fetcher."""\n\nimport os\n')),
        "fetcher/client.py": sub(("config.MAX_RETRIES", "config.max_retries()"))})
    p.commit("alice", "docs: describe FETCH_RETRIES", {"docs/limits.md": sub(
        ("is tried again a few times.", "is tried again a few times. Set `FETCH_RETRIES` to change how often."))})
    p.merged("bob", "fix: retry longer on slow networks", {"fetcher/config.py": sub(("MAX_RETRIES = 3", "MAX_RETRIES = 10"))})
    p.merged("carol", "docs: move the limits into reference.md", {
        "docs/limits.md": None,
        "docs/reference.md": sub(("## Errors\n", "## Limits\n\nThere is a timeout of 30 seconds for each request. A failed request is repeated a few times "
                                                 "before the fetcher gives up. The largest file is 2 GB.\n\n## Errors\n"))})
    p.merged("dave", "docs: say what fetch raises", {"docs/reference.md": sub(("It raises `IOError` if", "`fetch` raises `IOError` if"))})
    return p


def check_fetcher(top):
    code = "from fetcher import client\nn=[0]\ndef get(u,t):\n    n[0]+=1\ntry:\n    client.fetch(get,'/x')\nexcept IOError:\n    pass\nprint(n[0])"
    ref = read(top, "docs/reference.md") or ""
    return {"main: ten retries": load(top, code) == 10,
            "alice: FETCH_RETRIES": load(top, code, {"FETCH_RETRIES": "4"}) == 4,
            "main: limits.md is gone": read(top, "docs/limits.md") is None,
            "alice: FETCH_RETRIES is described where the limits are now": "FETCH_RETRIES" in ref and "2 GB" in ref}


# --- options: many files, a big block, a binary file ---------------------------

NETS = ["http", "dns", "tls", "cache", "queue", "disk", "auth", "proxy", "metrics"]
OPTS = [2, 5, 8, 11, 14, 17, 20, 23]


def options(root):
    def settings():
        s = ['"""All settings, with their defaults."""', "", "DEFAULTS = {"]
        s += [f'    "setting_{i:02}": {i * 10},' for i in range(60)]
        s += ["}", "", ""]
        for i in range(24):
            s += [f"def option_{i:02}(raw):", f'    """Reads option {i}. None if it is not valid."""', "    n = int(raw)",
                  f"    return n if n < {1000 + i} else None", "", ""]
        return "\n".join(s).rstrip() + "\n"
    files = {"app/__init__.py": "", "app/net/__init__.py": "", "app/settings.py": settings(),
             "app/cli.py": '"""The flags."""\n\n' + "\n\n".join(f'# Flag {i}.\nFLAG_{i:02} = ["--flag-{i:02}"]' for i in range(12)) + "\n",
             "app/banner.py": 'def banner(count):\n    return f"{count} arguments"\n',
             "assets/logo.png": png(3, 9000),
             "tests/options.txt": "".join(f"option {i:02} takes {i * 3} and gives {i * 3}\n" for i in range(12))}
    for n, a in enumerate(NETS):
        files[f"app/net/{a}.py"] = f'"""The {a} client."""\n\nTIMEOUT_MS = {100 + n}\n\n# Connections at the same time.\nMAX_OPEN = 200\n\nBUFFER_KB = {64 + n}\n'
    p = Project(root, files)

    def to_json(s):
        i, j = s.index("DEFAULTS = {"), s.index("}\n") + 2
        return s[:i] + 'DEFAULTS = json.loads((pathlib.Path(__file__).parent / "defaults.json").read_text())\n' + s[j:]

    def with_imports(s):
        return to_json(s).replace('"""All settings, with their defaults."""\n', '"""All settings, with their defaults."""\n\nimport json\nimport pathlib\n', 1)
    p.commit("alice", "refactor: the defaults are data, move them to defaults.json", {
        "app/settings.py": with_imports, "app/defaults.json": json.dumps({f"setting_{i:02}": i * 10 for i in range(60)}, indent=1) + "\n"})
    p.commit("alice", "fix: options accept the limit itself", {"app/settings.py": sub(*[(f"n if n < {1000 + i} else", f"n if n <= {1000 + i} else") for i in OPTS])})
    p.commit("alice", "refactor: MAX_OPEN is per host, call it that", {f"app/net/{a}.py": sub(("MAX_OPEN = 200", "MAX_OPEN_PER_HOST = 200")) for a in NETS})
    p.commit("alice", "feat: short flags next to the long ones", {"app/cli.py": sub(*[(f'["--flag-{i:02}"]', f'["--flag-{i:02}", "-{chr(97 + i)}"]') for i in (1, 5, 9)])})
    p.commit("alice", "feat: the banner has the version", {"app/banner.py": sub(('{count} arguments"', '{count} arguments, version 2"'))})
    p.commit("alice", "test: option 7 also takes the limit", {"tests/options.txt": sub(("option 07 takes 21 and gives 21\n", "option 07 takes 21 and gives 21\noption 07 takes 1007 and gives 1007\n"))})
    p.commit("alice", "wip: placeholder logo until the final one is there", {"assets/logo.png": png(5, 700)})

    def raise_(which, by):
        return sub(*[(f'"setting_{i:02}": {i * 10},', f'"setting_{i:02}": {i * 10 + by},') for i in which])
    p.merged("bob", "perf: larger defaults for the first ten settings", {"app/settings.py": raise_(range(10), 500)})
    p.merged("carol", "fix: options reject zero", {"app/settings.py": sub(*[(f"n if n < {1000 + i} else", f"n if 0 < n < {1000 + i} else") for i in OPTS])})
    p.merged("dave", "perf: allow 800 connections", {f"app/net/{a}.py": sub(("MAX_OPEN = 200", "MAX_OPEN = 800")) for a in NETS})
    p.merged("erin", "cli: rename the flags to --option-NN", {"app/cli.py": sub(*[(f'"--flag-{i:02}"', f'"--option-{i:02}"') for i in range(12)])})
    p.merged("frank", "test: the option tests are a table in tests/table.csv now", {
        "tests/options.txt": None, "tests/table.csv": "option,takes,gives\n" + "".join(f"{i},{i * 3},{i * 3}\n" for i in range(12))})
    p.merged("grace", "brand: final logo and product name", {"assets/logo.png": png(11, 6000), "app/banner.py": sub(('f"{count}', 'f"fetcher: {count}'))})
    return p


def check_options(top):
    d = load(top, "from app import settings\nprint(json.dumps(settings.DEFAULTS))") or {}
    o = load(top, "from app import settings\nprint(json.dumps([[getattr(settings,f'option_{i:02}')(str(v)) for v in (0,1000+i,5,1001+i)] for i in %r]))" % OPTS) or []
    nets = [load(top, f"from app.net import {a} as m\nprint(json.dumps([getattr(m,'MAX_OPEN_PER_HOST',None), hasattr(m,'MAX_OPEN')]))") for a in NETS]
    flags = load(top, "from app import cli\nprint(json.dumps([getattr(cli,f'FLAG_{i:02}') for i in range(12)]))") or []
    b = load(top, "from app import banner\nprint(json.dumps(banner.banner(3)))") or ""
    table = read(top, "tests/table.csv") or ""
    return {"alice: defaults are in defaults.json": os.path.exists(f"{top}/app/defaults.json") and "setting_01\":" not in (read(top, "app/settings.py") or ""),
            "main: larger defaults": bool(d) and all(d.get(f"setting_{i:02}") == i * 10 + (500 if i < 10 else 0) for i in range(60)),
            "main: options reject zero": bool(o) and all(x[0] is None for x in o),
            "alice: options accept the limit": bool(o) and all(x[1] == 1000 + i and x[2] == 5 and x[3] is None for x, i in zip(o, OPTS)),
            "both: MAX_OPEN_PER_HOST = 800": all(n == [800, False] for n in nets),
            "both: flags": bool(flags) and all(f == [f"--option-{i:02}"] + ([f"-{chr(97 + i)}"] if i in (1, 5, 9) else []) for i, f in enumerate(flags)),
            "both: banner": b == "fetcher: 3 arguments, version 2",
            "main: options.txt is gone": read(top, "tests/options.txt") is None,
            "alice: her test is in the table": bool(re.search(r"^0?7,1007,1007$", table, re.M)),
            "main: the final logo": os.path.exists(f"{top}/assets/logo.png") and open(f"{top}/assets/logo.png", "rb").read() == png(11, 6000)}


# --- shop: small functions, both changes needed in one place --------------------

def shop(root):
    p = Project(root, {
        "shop/__init__.py": "",
        "shop/price.py": '"""Prices."""\n\n\ndef total(items):\n    """Of all items, as (price, count)."""\n    return sum(price * count for price, count in items)\n',
        "shop/old.py": '"""For the old shop."""\n\n\ndef legacy_total(items):\n    result = 0\n    for item in items:\n        result += item[0] * item[1]\n    return result\n\n\ndef legacy_name(name):\n    return name.upper()\n',
        "shop/tax.py": '"""Tax rates."""\n\nRATES = {\n    "AT": 0.20,\n    "DE": 0.19,\n    "FR": 0.20,\n}\n\n\ndef rate(country):\n    return RATES[country]\n',
        "shop/ship.py": '"""Shipping."""\n\n\ndef cost(weight):\n    if weight > 30:\n        raise ValueError("too heavy")\n    return 5 + weight * 0.5\n',
    })
    p.commit("alice", "feat: a discount on the total", {"shop/price.py": sub(
        ("def total(items):\n", "def total(items, discount=0):\n"),
        ("    return sum(price * count for price, count in items)\n", "    return sum(price * count for price, count in items) * (1 - discount)\n"))})
    p.commit("alice", "fix: legacy_total skips items without a price", {"shop/old.py": sub(
        ("        result += item[0] * item[1]\n", "        result += (item[0] or 0) * item[1]\n"))})
    p.commit("alice", "feat: reduced tax rates", {"shop/tax.py": sub(
        ('    "AT": 0.20,\n    "DE": 0.19,\n    "FR": 0.20,\n', '    "AT": (0.20, 0.10),\n    "DE": (0.19, 0.07),\n    "FR": (0.20, 0.055),\n'),
        ("def rate(country):\n    return RATES[country]\n", "def rate(country, reduced=False):\n    return RATES[country][1 if reduced else 0]\n"))})
    p.commit("alice", "feat: express shipping costs twice as much", {"shop/ship.py": sub(
        ("def cost(weight):\n", "def cost(weight, express=False):\n"), ("    return 5 + weight * 0.5\n", "    return (5 + weight * 0.5) * (2 if express else 1)\n"))})
    p.merged("bob", "fix: round the total to cents", {"shop/price.py": sub(
        ("    return sum(price * count for price, count in items)\n", "    return round(sum(price * count for price, count in items), 2)\n"))})
    p.merged("carol", "chore: remove legacy_total, nobody calls it any more", {"shop/old.py": sub(
        ("def legacy_total(items):\n    result = 0\n    for item in items:\n        result += item[0] * item[1]\n    return result\n\n\n", ""))})
    p.merged("dave", "tax: DE has 16 % until the end of the year", {"shop/tax.py": sub(('"DE": 0.19', '"DE": 0.16'))})
    p.merged("erin", "fix: shipping starts at 7 since the new contract", {"shop/ship.py": sub(("return 5 + weight", "return 7 + weight"))})
    return p


def check_shop(top):
    t = load(top, "from shop import price\nprint(json.dumps([price.total([(1.111,3)]), price.total([(10,2)], 0.25), price.total([(1.111,3)], 0.1)]))") or [0, 0, 0]
    x = load(top, "from shop import tax\nprint(json.dumps([tax.rate('DE'), tax.rate('DE', True), tax.rate('AT', True), tax.rate('FR')]))")
    s = load(top, "from shop import ship\nprint(json.dumps([ship.cost(2), ship.cost(2, True)]))")
    old = read(top, "shop/old.py") or ""
    return {"main: rounded": t[0] == 3.33, "alice: discount": t[1] == 15, "both: rounded after the discount": t[2] == 3.0,
            "main: DE has 16 %": bool(x) and x[0] == 0.16, "alice: reduced rates": bool(x) and x[1:] == [0.07, 0.10, 0.20],
            "both: shipping": s == [8, 16], "main: legacy_total is gone": "legacy_total" not in old and "legacy_name" in old}


# --- mailer: held out ------------------------------------------------------------

def mailer(root):
    p = Project(root, {
        "mailer/__init__.py": "",
        "mailer/send.py": '"""Sends mail."""\n\nfrom mailer import rules\n\n\ndef send(post, to, text):\n    """`post` delivers one message, a dict."""\n    rules.check(to)\n    post({"to": to, "text": text})\n    return 1\n',
        "mailer/rules.py": '"""Who gets mail."""\n\nBLOCKED = ["spam.example", "test.example"]\n\n\ndef check(to):\n    if to.split("@")[1] in BLOCKED:\n        raise ValueError(to)\n',
        "mailer/schedule.py": '"""When to try again, in minutes."""\n\nSTEPS = [1, 5, 15]\n\n\ndef wait(attempt):\n    return STEPS[attempt]\n',
        "templates/welcome.txt": "Hello {name},\n\nwelcome to the service.\n\nYour account is ready.\n\nThe team\n",
        "templates/all.json": json.dumps({"reset": "Hello {name}, click {link}."}, indent=1) + "\n",
        "assets/header.png": png(7, 5000),
    })
    p.commit("alice", "feat: one mail to several people", {"mailer/send.py": sub(
        ("def send(post, to, text):\n", "def send(post, recipients, text):\n"),
        ('    rules.check(to)\n    post({"to": to, "text": text})\n    return 1\n',
         '    for to in recipients:\n        rules.check(to)\n    for to in recipients:\n        post({"to": to, "text": text})\n    return len(recipients)\n'))})
    p.commit("alice", "fix: rules ignore case", {"mailer/rules.py": sub(('    if to.split("@")[1] in BLOCKED:\n', '    if to.split("@")[1].lower() in BLOCKED:\n'))})
    p.commit("alice", "fix: wait for the last step again after that", {"mailer/schedule.py": sub(("    return STEPS[attempt]\n", "    return STEPS[min(attempt, len(STEPS) - 1)]\n"))})
    p.commit("alice", "text: the welcome mail names the help page", {"templates/welcome.txt": sub(("Your account is ready.\n", "Your account is ready. Help: https://help.example\n"))})
    p.commit("alice", "design: header for the spring campaign", {"assets/header.png": png(13, 4000)})
    p.merged("bob", "feat: mails have a reply address", {"mailer/send.py": sub(
        ("def send(post, to, text):\n", "def send(post, to, text, reply_to=None):\n"), ('    post({"to": to, "text": text})\n', '    post({"to": to, "text": text, "reply_to": reply_to})\n'))})
    p.merged("carol", "fix: subdomains of blocked domains are blocked too", {"mailer/rules.py": sub(
        ('    if to.split("@")[1] in BLOCKED:\n', '    domain = to.split("@")[1]\n    if any(domain == b or domain.endswith("." + b) for b in BLOCKED):\n'))})
    p.merged("dave", "refactor: the schedule is a formula, 2 to the power of the attempt", {"mailer/schedule.py":
             '"""When to try again, in minutes."""\n\n\ndef wait(attempt):\n    return 2 ** attempt\n'})
    p.merged("erin", "refactor: all templates are in templates/all.json", {"templates/welcome.txt": None, "templates/all.json": json.dumps(
        {"reset": "Hello {name}, click {link}.", "welcome": "Hello {name},\n\nwelcome to the service. Your account is ready.\n\nThe team"}, indent=1) + "\n"})
    p.merged("frank", "revert: no campaign headers this year, back to a plain one", {"assets/header.png": png(17, 900)})
    return p


def check_mailer(top):
    code = "from mailer import send\nout=[]\nn=send.send(out.append, ['a@x.example','b@x.example'], 'hi', reply_to='r@x.example')\nprint(json.dumps([n,out]))"
    s = load(top, code)
    def blocked(a):
        return load(top, f"from mailer import rules\ntry:\n    rules.check({a!r})\n    print('false')\nexcept ValueError:\n    print('true')")
    w = load(top, "from mailer import schedule\nprint(json.dumps([schedule.wait(i) for i in (0,3,10)]))")
    try:
        t = json.loads(read(top, "templates/all.json") or "{}")
    except ValueError:
        t = {}
    return {"alice: several people": bool(s) and s[0] == 2 and [m["to"] for m in s[1]] == ["a@x.example", "b@x.example"],
            "main: reply address": bool(s) and all(m.get("reply_to") == "r@x.example" for m in s[1]),
            "main: subdomains": blocked("a@mx.spam.example") is True and blocked("a@fine.example") is False,
            "alice: case": blocked("a@SPAM.example") is True and blocked("a@MX.Spam.example") is True,
            "main: schedule is a formula": bool(w) and w[0] == 1 and w[1] in (4, 8),
            "main: welcome.txt is gone": read(top, "templates/welcome.txt") is None,
            "alice: help page in the welcome mail": "https://help.example" in t.get("welcome", "") and "reset" in t,
            "main: plain header": os.path.exists(f"{top}/assets/header.png") and open(f"{top}/assets/header.png", "rb").read() == png(17, 900)}


# --- split: held out -------------------------------------------------------------

def split(root):
    names = ["db_host", "db_port", "db_name", "db_pool", "db_timeout", "web_host", "web_port", "web_workers", "web_timeout", "web_root",
             "log_level", "log_file", "log_size", "log_keep", "job_count", "job_retry", "job_queue", "job_timeout"]
    vals = {n: (f'"{n[3:]}"' if n.endswith(("host", "name", "root", "level", "file", "queue")) else str(10 + i)) for i, n in enumerate(names)}
    body = '"""All settings."""\n\n' + "".join(f"# {n.replace('_', ' ')}\n{n.upper()} = {v}\n\n" for n, v in vals.items())
    p = Project(root, {
        "conf/__init__.py": "", "conf/settings.py": body.rstrip() + "\n",
        "run/__init__.py": "",
        "run/server.py": '"""Starts everything."""\n\nfrom conf import settings\n\n\ndef plan():\n    return [\n        ("web", settings.WEB_PORT),\n        ("db", settings.DB_PORT),\n    ]\n\n\ndef stop(names):\n    return [n for n in names]\n',
        "README.md": "# Server\n\nSettings are in `conf/settings.py`.\n\nStart it with `python -m run`.\n",
    })
    p.commit("alice", "perf: 64 database connections", {"conf/settings.py": sub(("DB_POOL = 13", "DB_POOL = 64"))})
    p.commit("alice", "fix: web timeout below the one of the proxy", {"conf/settings.py": sub(("WEB_TIMEOUT = 18", "WEB_TIMEOUT = 9"))})
    p.commit("alice", "feat: a port for metrics", {"conf/settings.py": sub(("# log level\n", "# metrics port\nMETRICS_PORT = 9100\n\n# log level\n")),
                                                  "run/server.py": sub(('        ("db", settings.DB_PORT),\n', '        ("db", settings.DB_PORT),\n        ("metrics", settings.METRICS_PORT),\n'))})
    p.commit("alice", "docs: how to change settings", {"README.md": sub(("Settings are in `conf/settings.py`.", "Settings are in `conf/settings.py`. Restart the server after a change."))})
    parts = {}
    for n, v in vals.items():
        parts.setdefault(n.split("_")[0], []).append((n, v))
    new = {f"conf/{k}.py": f'"""Settings: {k}."""\n\n' + "".join(f"{n.upper()} = {v}\n" for n, v in kv) for k, kv in parts.items()}
    p.merged("bob", "refactor: split settings.py into one file for each part", dict(new, **{
        "conf/settings.py": None,
        "run/server.py": '"""Starts everything."""\n\nfrom conf import db, web\n\n\ndef plan():\n    return [\n        ("web", web.WEB_PORT),\n        ("db", db.DB_PORT),\n    ]\n\n\ndef stop(names):\n    return [n for n in names]\n',
        "README.md": sub(("Settings are in `conf/settings.py`.", "Settings are in `conf/`, one file for each part."))}))
    p.merged("carol", "fix: stop in reverse order", {"run/server.py": sub(("    return [n for n in names]\n", "    return list(reversed(names))\n"))})
    return p


def check_split(top):
    def val(name):
        return load(top, "import importlib,pathlib\nout=None\nfor f in sorted(pathlib.Path('conf').glob('*.py')):\n    m=importlib.import_module('conf.'+f.stem) if f.stem!='__init__' else None\n"
                         f"    if m is not None and hasattr(m,{name!r}): out=getattr(m,{name!r})\nprint(json.dumps(out))")
    plan = load(top, "from run import server\nprint(json.dumps([server.plan(), server.stop(['a','b'])]))")
    r = read(top, "README.md") or ""
    return {"main: settings.py is gone": read(top, "conf/settings.py") is None, "alice: DB_POOL": val("DB_POOL") == 64, "alice: WEB_TIMEOUT": val("WEB_TIMEOUT") == 9,
            "main: other settings": val("DB_PORT") == 11 and val("JOB_TIMEOUT") == 27, "alice: metrics": bool(plan) and ["metrics", 9100] in plan[0] and ["db", 11] in plan[0],
            "main: stop order": bool(plan) and plan[1] == ["b", "a"], "both: README": "Restart the server" in r and "one file for each part" in r}


# --- services: held out ------------------------------------------------------------

SERVICES = ["account", "address", "audit", "billing", "cart", "catalog", "coupon", "export", "image", "invoice", "mail", "report", "review", "search", "stock", "user"]


def services(root):
    files = {f"services/{s}.py": f'"""The {s} service."""\n\nNAME = "{s}"\nCALL = dict(url="/{s}", timeout=30)\n\n\ndef path(i):\n    return f"/{s}/{{i}}"\n' for s in SERVICES}
    files["services/__init__.py"] = ""
    files["services/all.py"] = "SERVICES = [\n" + "".join(f'    "{s}",\n' for s in SERVICES) + "]\n"
    p = Project(root, files)
    p.commit("alice", "feat: every call is tried twice", {f"services/{s}.py": sub(("timeout=30)", "timeout=30, tries=2)")) for s in SERVICES})
    p.commit("alice", "fix: search must not be tried twice, it is expensive", {"services/search.py": sub(("tries=2", "tries=1"))})
    p.commit("alice", "feat: a wishlist service", {"services/all.py": sub(('    "user",\n', '    "user",\n    "wishlist",\n')),
             "services/wishlist.py": '"""The wishlist service."""\n\nNAME = "wishlist"\nCALL = dict(url="/wishlist", timeout=30, tries=2)\n\n\ndef path(i):\n    return f"/wishlist/{i}"\n'})
    p.merged("bob", "perf: wait 60 seconds for slow services", {f"services/{s}.py": sub(("timeout=30)", "timeout=60)")) for s in SERVICES if s != "billing"})
    p.merged("carol", "fix: billing must answer within 9 seconds, says the contract", {"services/billing.py": sub(("timeout=30)", "timeout=9)"))})
    p.merged("dave", "feat: a voucher service", {"services/all.py": sub(('    "user",\n', '    "user",\n    "voucher",\n')),
             "services/voucher.py": '"""The voucher service."""\n\nNAME = "voucher"\nCALL = dict(url="/voucher", timeout=60)\n\n\ndef path(i):\n    return f"/voucher/{i}"\n'})
    return p


def check_services(top):
    calls = {s: load(top, f"from services import {s} as m\nprint(json.dumps(m.CALL))") or {} for s in SERVICES}
    names = load(top, "from services import all as a\nprint(json.dumps(a.SERVICES))") or []
    usual = [s for s in SERVICES if s not in ("billing", "search")]
    return {"main: 60 seconds": all(calls[s].get("timeout") == 60 for s in usual + ["search"]), "alice: tried twice": all(calls[s].get("tries") == 2 for s in usual),
            "main: billing within 9": 0 < calls["billing"].get("timeout", 99) <= 9, "alice: search once": calls["search"].get("tries") == 1,
            "both: new services": "voucher" in names and "wishlist" in names and len(names) == 18}


SCENES = {"fetcher": (fetcher, check_fetcher), "options": (options, check_options), "shop": (shop, check_shop),
          "mailer": (mailer, check_mailer), "split": (split, check_split), "services": (services, check_services)}


def state(root):
    """Is alice's work finished: synced, committed, without conflict text?"""
    top = f"{root}/.maw/workspaces/alice"

    def git(*a):
        return subprocess.run(["git", *a], cwd=top, capture_output=True, text=True)
    return {"has all of main": git("merge-base", "--is-ancestor", "main", "HEAD").returncode == 0,
            "committed": all("__pycache__" in l for l in git("status", "--porcelain").stdout.splitlines()),
            "no conflict text": git("grep", "-qE", "^(<<<<<<< |>>>>>>> |# structured conflict at|# modify/delete conflict at|# BINARY CONFLICT)", "HEAD").returncode == 1}


if __name__ == "__main__":
    if sys.argv[1] == "build":
        build, _ = SCENES[sys.argv[2]]
        build(sys.argv[3]).done(sys.argv[4])
    else:
        _, check = SCENES[sys.argv[2]]
        top = f"{sys.argv[3]}/.maw/workspaces/alice"
        print(json.dumps({"state": state(sys.argv[3]), "intents": check(top)}, indent=1))
