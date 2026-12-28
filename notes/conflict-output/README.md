# What `maw ws conflicts` should print (bn-2xei4)

Tested on 2026-12-27 with agents (Bob's idea). `render.py f` is the proposal, as a prototype that
reads git; `a` to `e` are the ones before it. `task.py` gives an agent a project with a conflict
(`scenes.py`, six of them) in a sandbox and checks afterwards what is left of both sides.
`quiz.py` asks agents that see only the output.

## Results

| model | output | runs | all right | steps | seconds | tokens written |
|---|---|---|---|---|---|---|
| haiku | current | 27 (6 projects) | 27 | 12.8 | 49 | 7398 |
| haiku | a | 27 (6 projects) | 27 | 9.8 | 40 | 5552 |
| haiku | b | 12 (3 projects) | 12 | 10.8 | 44 | 6531 |
| haiku | c | 27 (6 projects) | 27 | 8.7 | 39 | 5376 |
| haiku | d | 12 (3 projects) | 12 | 12.2 | 43 | 6593 |
| haiku | e | 27 (6 projects) | 27 | 7.8 | 35 | 4559 |
| haiku | f | 24 (6 projects) | 24 | 8.5 | 36 | 4794 |
| sonnet | current | 27 (6 projects) | 27 | 6.7 | 36 | 3038 |
| sonnet | a | 27 (6 projects) | 27 | 5.6 | 35 | 2933 |
| sonnet | b | 12 (3 projects) | 12 | 5.6 | 33 | 2769 |
| sonnet | c | 27 (6 projects) | 27 | 5.5 | 34 | 2742 |
| sonnet | d | 12 (3 projects) | 12 | 5.4 | 31 | 2612 |
| sonnet | e | 24 (6 projects) | 24 | 5.5 | 33 | 2514 |
| sonnet | f | 24 (6 projects) | 24 | 5.2 | 33 | 2511 |

The quiz on mailer, split and services, whose questions were written before any output for them was
seen (right answers, 5 agents each): Sonnet today 35 %, a 100 %, f 100 %. Haiku today 22 %, a 90 %, f 91 %.

- All agents resolved all conflicts, also with today's output: after the sync both versions are in
  the file, and they read the commits themselves. A better output saves work, it did not save changes.
- The new layouts do not differ much. f explains all files of a large conflict and is short.
- Two checks were too strict at first (billing in services, the schedule in mailer) and were
  corrected for all runs. f was changed once after the last three projects were seen.

### The real command

`scenes2.py` has three more projects: main made a directory of a file that alice changed; alice moved
a file into two others that main changed, and main changed how lines end; an earlier sync that was
resolved in part. Sonnet, four runs of each. `new` is `maw ws conflicts` as in this change, `task.py`
with NEW_MAW.

| output | runs | all right | steps | seconds | tokens written |
|---|---|---|---|---|---|
| 1.0.0-pre.26 | 12 | 12 | 6.2 | 28 | 2071 |
| new, first version | 12 | 12 | 5.5 | 28 | 2092 |
| new, as it is now | 12 | 12 | 5.3 | 28 | 1863 |

So on these projects nobody made a mistake with either, and the time is the same. With the first
version the agents missed: the older of two commits of main that changed the same line; that a file
has conflict markers of an earlier sync; that `--keep main` for a file in place of a directory commits
before alice's change is anywhere. The command says these now.

## What the agents found, besides the layout

- The files have lines at the top that maw writes ("# structured conflict at ..."). Nobody says
  that they have to go, and one agent committed them.
- main is called "epoch" in the markers, in `maw ws sync` and in `--keep`.
- `maw ws sync` gives other instructions than `maw ws conflicts`, and prints them twice.
- `maw ws resolve --keep` counts files that were edited by hand as open, and `maw exec` says
  CONFLICT before the commit that resolves it. Agents then looked for a step that does not exist.
- If main deleted a file, show what the same commit added elsewhere.
- Put places together only if they change in the same way, not if the commits are the same.

## Example: 14 files

```
alice conflicts with main in 14 files:
  app/banner.py, app/cli.py, app/net/auth.py, app/net/cache.py, app/net/disk.py, app/net/dns.py, app/net/http.py, app/net/metrics.py, app/net/proxy.py, app/net/queue.py, app/net/tls.py, app/settings.py, assets/logo.png, tests/options.txt

1. main:  20979fa "perf: allow 800 connections" (merged from dave)
   alice: 9e1a842 "refactor: MAX_OPEN is per host, call it that"
   app/net/auth.py:6
     main:  - MAX_OPEN = 200
            + MAX_OPEN = 800
     alice: - MAX_OPEN = 200
            + MAX_OPEN_PER_HOST = 200
     In the same way: app/net/cache.py:6, app/net/disk.py:6, app/net/dns.py:6, app/net/http.py:6, app/net/metrics.py:6, app/net/proxy.py:6, app/net/queue.py:6, app/net/tls.py:6

2. main:  7893a08 "fix: options reject zero" (merged from carol)
   alice: d214430 "fix: options accept the limit itself"
   app/settings.py:24, in: def option_02(raw):
     main:  -     return n if n < 1002 else None
            +     return n if 0 < n < 1002 else None
     alice: -     return n if n < 1002 else None
            +     return n if n <= 1002 else None
     In the same way: app/settings.py:42,60,78,96,114,132,150

3. main:  19bd9cb "cli: rename the flags to --option-NN" (merged from erin)
   alice: 8d9e27e "feat: short flags next to the long ones"
   app/cli.py:7
     main:  - FLAG_01 = ["--flag-01"]
            + FLAG_01 = ["--option-01"]
     alice: - FLAG_01 = ["--flag-01"]
            + FLAG_01 = ["--flag-01", "-b"]
   app/cli.py:19
     main:  - FLAG_05 = ["--flag-05"]
            + FLAG_05 = ["--option-05"]
     alice: - FLAG_05 = ["--flag-05"]
            + FLAG_05 = ["--flag-05", "-f"]
   app/cli.py:31
     main:  - FLAG_09 = ["--flag-09"]
            + FLAG_09 = ["--option-09"]
     alice: - FLAG_09 = ["--flag-09"]
            + FLAG_09 = ["--flag-09", "-j"]

4. main:  3b30272 "brand: final logo and product name" (merged from grace)
   alice: 6c20927 "feat: the banner has the version"
   app/banner.py:2, in: def banner(count):
     main:  -     return f"{count} arguments"
            +     return f"fetcher: {count} arguments"
     alice: -     return f"{count} arguments"
            +     return f"{count} arguments, version 2"

5. main:  70dfb47 "perf: larger defaults for the first ten settings" (merged from bob)
   alice: 0b1d9ae "refactor: the defaults are data, move them to defaults.json"
   app/settings.py:3-6
     main:  -     "setting_00": 0,
            +     "setting_00": 500,
            -     "setting_01": 10,
            +     "setting_01": 510,
            -     "setting_02": 20,
            +     "setting_02": 520,
            ... and 7 more lines changed
     alice: - DEFAULTS = {
            - ... and 61 more lines
            + import json
            + import pathlib
            +
            + DEFAULTS = json.loads((pathlib.Path(__file__).parent / "defaults.json").read_text())

6. main:  3b30272 "brand: final logo and product name" (merged from grace)
   alice: 3bff710 "wip: placeholder logo until the final one is there"
   assets/logo.png, binary
     main:  changed it, 6.0 kB now
     alice: changed it, 0.7 kB now

7. main:  12efd51 "test: the option tests are a table in tests/table.csv now" (merged from frank)
   alice: 1c77d50 "test: option 7 also takes the limit"
   tests/options.txt
     main:  deleted the file, and in the same commit
            added tests/table.csv:
              + option,takes,gives
              + 0,0,0
              + 1,3,3
              + 2,6,6
              + ... and 9 more lines
     alice: + option 07 takes 1007 and gives 1007

The numbers are lines of alice's files as they are now. All about one file: maw ws conflicts alice --file <file>

To resolve:
  1. maw ws sync alice
     Takes in all of main and replays alice's commits. The files above then have conflict markers. (To go back: maw ws sync alice --undo)
  2. Edit the files so that they have what both sides want. They are in /path/to/repo/.maw/workspaces/alice
     Between the markers are main's version (called "epoch"), the one before ("base") and alice's.
     Delete the markers, and the lines that maw puts at the top of the file ("# ... conflict at ..." and those below it with ids).
     If something belongs into another file now, put it there, also if that file has no conflict.
     tests/options.txt: main deleted it. If that is right: maw ws resolve alice --keep main tests/options.txt
     assets/logo.png: binary, take one side: maw ws resolve alice --keep main assets/logo.png (or --keep alice)
     --keep main or --keep alice also works for the other files, but it drops what the other side did in these places.
  3. maw exec alice -- git commit -am "fix: resolve conflicts with main"
     With that commit the conflicts are resolved. Nothing else is needed.
```
