"""args: <out dir>...: results of the tasks, by arm; what was lost; with --words: what the agents said."""
import collections
import glob
import json
import statistics as st
import sys

words = "--words" in sys.argv
for d in [a for a in sys.argv[1:] if a != "--words"]:
    rs = [json.load(open(f)) for f in sorted(glob.glob(d + "/*.json"))]
    arms = [a for a in ("current", "a", "b", "c", "d", "e", "f", "new") if any(r["arm"] == a for r in rs)]
    print(f"\n== {d}")
    print(f"{'arm':<9}{'runs':>5}{'all right':>11}{'intents kept':>14}{'turns':>8}{'seconds':>9}{'tokens out':>12}{'cost $':>8}{'git log/show/diff etc.':>4}")
    for a in arms:
        x = [r for r in rs if r["arm"] == a]
        full = sum(all(r.get("intents", {"x": 0}).values()) and all(r.get("state", {"x": 0}).values()) for r in x)
        kept = sum(sum(r.get("intents", {}).values()) for r in x)
        n = sum(len(r.get("intents", {})) for r in x)
        med = lambda k: st.mean(r[k] for r in x)
        print(f"{a:<9}{len(x):>5}{f'{full}/{len(x)}':>11}{f'{kept}/{n}':>14}{med('turns'):>8.1f}{med('seconds'):>9.0f}{med('out_tokens'):>12.0f}{sum(r['cost'] or 0 for r in x):>8.2f}")
    for scene in dict.fromkeys(r["scene"] for r in rs):
        print(f"  {scene:<9}" + "  ".join(f"{a}: {sum(all(r.get('intents', {'x': 0}).values()) and all(r.get('state', {'x': 0}).values()) for r in rs if r['arm'] == a and r['scene'] == scene)}"
                                          f"/{sum(r['arm'] == a and r['scene'] == scene for r in rs)} ({st.mean([r['turns'] for r in rs if r['arm'] == a and r['scene'] == scene] or [0]):.0f} turns)" for a in arms))
    lost = collections.Counter()
    for r in rs:
        for k, v in {**r.get("intents", {}), **r.get("state", {})}.items():
            if not v:
                lost[(r["arm"], r["scene"], k)] += 1
    for (a, s, k), n in sorted(lost.items()):
        print(f"  lost: {a:<8} {s:<9} {n}x {k}")
    if words:
        for a in arms:
            print(f"\n--- {a}")
            for r in rs:
                if r["arm"] == a:
                    t = r["reply"]
                    try:
                        p = json.loads(t[t.index("{"):t.rindex("}") + 1])["output_problems"]
                    except Exception:
                        p = [t[-400:]]
                    for q in p[:4]:
                        print(f"  {r['scene']}: {q[:330]}")
