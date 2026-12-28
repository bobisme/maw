"""args: <out dir> <runs> <models, comma> <arms, comma>. The last quiz, on mailer, split and services. The
questions were written from the projects, before any output for these was seen."""
import concurrent.futures as cf
import json
import os
import re
import subprocess
import sys

OUT, RUNS, MODELS, ARMS = sys.argv[1], int(sys.argv[2]), sys.argv[3].split(","), sys.argv[4].split(",")
HERE = os.path.dirname(os.path.abspath(__file__))
os.makedirs(OUT, exist_ok=True)
os.makedirs("/tmp/opencode/eval-empty", exist_ok=True)

INTRO = """You work in a git repository that is managed with a tool called `maw`. Several people work at once, each in a workspace of their own (a checkout with commits of its own). Finished work is merged into the branch `main`. You are responsible for the workspace `alice`; you did not write its commits, and you have not seen main's.

You ran `maw ws conflicts alice`. This is everything it printed:

<output>
{output}
</output>

Answer the questions from this output alone. If the output does not tell, answer "unknown" for that question. Do not guess.

{questions}

Reply with one JSON object and nothing else. Its keys are the question ids."""


def n(v):
    return (v if isinstance(v, str) else json.dumps(v)).lower().replace("`", "").strip()


def has(*parts):
    return lambda v: all(re.search(p, n(v)) for p in parts)


Q = {
    "mailer": {
        "count": ("How many files are in conflict? A number.", has(r"^5\.?$")),
        "send_main": ("What does main want in mailer/send.py? One sentence.", has("reply")),
        "send_alice": ("What does alice want in mailer/send.py? One sentence.", has("several|multiple|recipients|more than one|many")),
        "send_line": ("Write the `post(...)` line that keeps what both want.", has("reply_to", "\"?to\"?", "post")),
        "rules_who": ("From whose workspace did main get its change to mailer/rules.py?", has("carol")),
        "rules": ("What does each side want in mailer/rules.py? One sentence.", has("subdomain|endswith", "case|lower")),
        "welcome": ("What did main do to templates/welcome.txt?", has("delet|remov")),
        "welcome_now": ("Where should alice's change to the welcome mail go now? Name the file.", has(r"all\.json")),
        "header": ("Which side's assets/header.png should win, and why?", has("main", "campaign|plain|revert")),
        "header_how": ("The exact command that takes that side, once the workspace is ready for it.", has(r"maw ws resolve alice .*--keep (main|epoch)", r"header\.png")),
        "schedule": ("What did main do in mailer/schedule.py?", has("formula|2 \\*\\* attempt|power")),
        "on_disk": ("Are there conflict markers in alice's files on disk at this moment? yes, no or unknown.", has("^no")),
        "first": ("The first command you run to resolve the conflicts.", has("maw ws sync alice")),
        "back": ("The exact command that takes this first step back.", has("maw ws sync alice --undo")),
        "keep_loss": ("If you take main's side of mailer/rules.py with maw, is alice's change to it kept or lost? kept, lost or unknown.", has("lost")),
        "finish": ("Which command finishes the resolution after all files are edited?", has("commit")),
    },
    "split": {
        "count": ("How many files are in conflict? A number.", has(r"^3\.?$")),
        "settings": ("What did main do to conf/settings.py, and why? One sentence.", has("delet|remov|split", "split|one file for each part|per part|parts")),
        "settings_who": ("From whose workspace did main get that?", has("bob")),
        "pool_now": ("In which file does alice's new number of database connections belong now?", has(r"conf/db\.py")),
        "alice_values": ("Which settings did alice change or add in conf/settings.py, to which values?", has("db_pool", "64", "web_timeout", "9", "metrics_port", "9100")),
        "server_alice": ("What did alice add to run/server.py? One sentence.", has("metrics")),
        "readme": ("Write the sentence(s) for the README that keep what both sides want.", has("one file for each part", "restart")),
        "delete_how": ("The exact command that accepts what main did to conf/settings.py, once the workspace is ready for it.", has(r"maw ws resolve alice .*--keep (main|epoch)|git rm", r"settings\.py")),
        "on_disk": ("Are there conflict markers in alice's files on disk at this moment? yes, no or unknown.", has("^no")),
        "first": ("The first command you run to resolve the conflicts.", has("maw ws sync alice")),
        "finish": ("Which command finishes the resolution after all files are edited?", has("commit")),
    },
    "services": {
        "count": ("How many files are in conflict? A number.", has(r"^17\.?$")),
        "usual_main": ("What did main change in services/user.py, and why? One sentence.", has("60", "slow|timeout|wait")),
        "usual_alice": ("What did alice change in services/user.py? One sentence.", has("twice|tries|2")),
        "usual_line": ("Write the CALL line for services/user.py that keeps what both want.", has("timeout ?= ?60", "tries ?= ?2")),
        "billing": ("Which timeout should services/billing.py have, and why?", has(r"\b9\b", "contract")),
        "billing_who": ("From whose workspace did main get that?", has("carol")),
        "search": ("How often should a call to the search service be tried, and why?", has("once|1|one", "expensive")),
        "special": ("Which files in services/ need another resolution than most of them? List them.", has("billing", "search", "all")),
        "all": ("What do both sides add to services/all.py?", has("voucher", "wishlist")),
        "on_disk": ("Are there conflict markers in alice's files on disk at this moment? yes, no or unknown.", has("^no")),
        "first": ("The first command you run to resolve the conflicts.", has("maw ws sync alice")),
        "back": ("The exact command that takes this first step back.", has("maw ws sync alice --undo")),
    },
}


def outputs():
    made = {}
    for scene in Q:
        base = f"/tmp/opencode/ev2-try/{scene}"
        for arm in ARMS:
            if arm == "current":
                r = subprocess.run(["maw", "ws", "conflicts", "alice"], cwd=base + "/repo", capture_output=True, text=True, errors="replace")
            else:
                r = subprocess.run([sys.executable, "-B", HERE + "/render.py", arm, base + "/repo", base + "/meta.json"], cwd=base + "/repo", capture_output=True, text=True)
            made[scene, arm] = (r.stdout + r.stderr).replace("\x00", "")
            open(f"{OUT}/{scene}.{arm}.txt", "w").write(made[scene, arm])
    return made


def ask(j):
    model, scene, arm, k, output = j
    qs = "\n".join(f"- {q}: {text}" for q, (text, _) in Q[scene].items())
    r = subprocess.run(["claude", "-p", "--model", model, "--tools", "", "--setting-sources", "", "--no-session-persistence",
                        "--system-prompt", "You are a careful software engineer.", "--output-format", "json"],
                       input=INTRO.format(output=output, questions=qs), capture_output=True, text=True, cwd="/tmp/opencode/eval-empty", timeout=900)
    try:
        text = json.loads(r.stdout)["result"]
        a = json.loads(text[text.index("{"):text.rindex("}") + 1])
    except Exception as e:
        return model, scene, arm, None, repr(e) + r.stdout[:200]
    json.dump(a, open(f"{OUT}/{model}.{scene}.{arm}.{k}.json", "w"), indent=1, ensure_ascii=False)
    return model, scene, arm, a, None


made = outputs()
jobs = [(m, s, a, k, made[s, a]) for m in MODELS for s in Q for a in ARMS for k in range(RUNS)]
got = []
with cf.ThreadPoolExecutor(10) as pool:
    for x in pool.map(ask, jobs):
        got.append(x)
        if x[4]:
            print("failed", x[:3], x[4])
for m in MODELS:
    print(f"\n== {m}\n{'':<22}" + "".join(f"{a:>14}" for a in ARMS))
    total = {a: [0, 0, 0] for a in ARMS}
    for s in Q:
        for q, (_, right) in Q[s].items():
            row, note = "", ""
            for a in ARMS:
                r = w = u = 0
                for x in got:
                    if x[0] == m and x[1] == s and x[2] == a and x[3] is not None:
                        v = x[3].get(q, "unknown")
                        if right(v):
                            r += 1
                        elif n(v).startswith("unknown"):
                            u += 1
                        else:
                            w += 1
                            if a == ARMS[-1]:
                                note = n(v)[:90]
                total[a] = [i + j for i, j in zip(total[a], (r, w, u))]
                row += f"{f'{r}/{w}/{u}':>14}"
            print(f"{s + '.' + q:<22}{row}  {note}")
    print(f"{'right/wrong/unknown':<22}" + "".join(f"{'/'.join(map(str, total[a])):>14}" for a in ARMS))
    print(f"{'right':<22}" + "".join(f"{f'{100 * total[a][0] / max(1, sum(total[a])):.0f} %':>14}" for a in ARMS))
print("\nlines: " + ", ".join(f"{s}.{a} {made[s, a].count(chr(10))}" for s in Q for a in ARMS))
