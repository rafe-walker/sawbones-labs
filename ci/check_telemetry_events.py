#!/usr/bin/env python3
"""Every `ev=` event name the SAW tools emit is on a closed list (telemetry brief, item 9).

The list is the table in docs/telemetry-events.md: one row per event name,
`| `name` | component | levels | meaning |`. This check finds each event name in
the non-test source of crates/*/src and fails when

  * a name in the code is not in the table (the message names the file and line),
  * a name in the table no longer appears in the code,
  * the component in the code differs from the table, or a literal level in the
    code is not among the table's levels.

What counts as a use, in code that is not a comment and not inside the trailing
`#[cfg(test)] mod`:
  * `Event::new(LEVEL, "comp", "name")` (any formatting, also over several lines),
  * `.line(LEVEL, "comp", "name")`, the logline.rs helper,
  * `log(LEVEL, "name", ...)`, the daemon's and the spawner's `log` helpers
    (component `sawd` in sawbones-mvp-host, `spawner` in saw-driver-spawn),
  * `.write("driver.x", ...)` and `.lines("driver.x", ...)`, the driver text log
    (component `driver`, level `info`),
  * literal `ev=name` text in a string.

Files under tests/ and the sawbones-telemetry crate itself (the formatter; its
tests use synthetic names such as `x` and `e`) are not scanned.

Usage: ci/check_telemetry_events.py [--self-test] [ROOT]
"""
import re
import sys
from pathlib import Path

DOC = "docs/telemetry-events.md"
NAME = r"[a-z][a-z0-9_]*(?:\.[a-z0-9_]+)*"
LEVELS = ("error", "warn", "info", "debug")

# (regex, groups): `lv` level text, `comp` component literal, `name` event name.
PATTERNS = [
    re.compile(r'Event::new\(\s*(?P<lv>[^"]*?),\s*"(?P<comp>[^"]+)"\s*,\s*"(?P<name>' + NAME + r')"'),
    re.compile(r'\.line\(\s*(?P<lv>[^"]*?),\s*"(?P<comp>[^"]+)"\s*,\s*"(?P<name>' + NAME + r')"'),
    re.compile(r'\blog\(\s*(?P<lv>[^",]+?)\s*,\s*"(?P<name>' + NAME + r')"'),
    re.compile(r'\.(?:write|lines)\(\s*"(?P<name>driver\.[a-z.]+)"'),
    re.compile(r'\bev=(?P<name>' + NAME + r')'),
]


def code_of(text):
    """The source without comment lines and without a trailing test module."""
    m = re.search(r"^#\[cfg\(test\)\]\s*\n\s*mod\s", text, re.M)
    if m:
        text = text[: m.start()]
    return "\n".join(
        "" if re.match(r"\s*//", line) else line for line in text.split("\n")
    )


def default_comp(path):
    if path.endswith("saw-driver-spawn.rs"):
        return "spawner"
    if path.startswith("crates/sawbones-mvp-host/"):
        return "sawd"
    return None


def uses_in(path, text):
    """Yield (line, name, comp or None, set of literal levels) for one file."""
    code = code_of(text)
    for i, pat in enumerate(PATTERNS):
        for m in pat.finditer(code):
            g = m.groupdict()
            if i == 3:
                comp, lv = "driver", {"info"}
            else:
                comp = g.get("comp") or (default_comp(path) if i == 2 else None)
                lv = {x.lower() for x in re.findall(r"Level::(Error|Warn|Info|Debug)", g.get("lv") or "")}
            yield code.count("\n", 0, m.start("name")) + 1, g["name"], comp, lv


def scan(root, files=None):
    """name -> list of (file, line, comp, levels)."""
    found = {}
    if files is None:
        files = {}
        for p in sorted(Path(root).glob("crates/*/src/**/*.rs")):
            rel = str(p.relative_to(root))
            if rel.startswith("crates/sawbones-telemetry/") or "/tests/" in rel:
                continue
            files[rel] = p.read_text()
    for rel, text in files.items():
        for line, name, comp, lv in uses_in(rel, text):
            found.setdefault(name, []).append((rel, line, comp, lv))
    return found


def parse_doc(text):
    """name -> (components, levels, line) from the table rows."""
    rows = {}
    for n, line in enumerate(text.split("\n"), 1):
        m = re.match(r"\|\s*`(" + NAME + r")`\s*\|([^|]*)\|([^|]*)\|", line)
        if m:
            comps = {c.strip() for c in m.group(2).split(",") if c.strip()}
            lvls = {c.strip() for c in m.group(3).split(",") if c.strip()}
            rows[m.group(1)] = (comps, lvls, n)
    return rows


def check_text(found, doc_text):
    doc = parse_doc(doc_text)
    errors = []
    for name in sorted(found):
        uses = found[name]
        if name not in doc:
            f, line, _, _ = uses[0]
            errors.append(
                f"::error file={f},line={line}::event name `{name}` is not in {DOC}; "
                f"add a row for it (the closed list of `ev=` names)"
            )
            continue
        comps, lvls, _ = doc[name]
        for f, line, comp, lv in uses:
            if comp and comp not in comps:
                errors.append(
                    f"::error file={f},line={line}::event `{name}` is emitted by component "
                    f"`{comp}`, but {DOC} lists {sorted(comps)}"
                )
            bad = lv - lvls
            if bad:
                errors.append(
                    f"::error file={f},line={line}::event `{name}` is emitted at level "
                    f"{sorted(bad)}, but {DOC} lists {sorted(lvls)}"
                )
    for name, (_, _, n) in sorted(doc.items()):
        if name not in found:
            errors.append(
                f"::error file={DOC},line={n}::event name `{name}` is listed but no longer "
                "appears in the code; remove the row (or restore the event)"
            )
    return errors


def check(root):
    doc_path = Path(root) / DOC
    if not doc_path.is_file():
        return [f"::error file={DOC}::the closed list of event names is missing"]
    found = scan(root)
    errors = check_text(found, doc_path.read_text())
    if not found:
        errors.append("::error::no event names found in crates/*/src; the extraction is broken")
    return errors


GOOD_SRC = """\
//! ev=in.a.comment
pub fn a() -> String {
    Event::new(Level::Info, "sawd", "metrics").line()
}
fn b(x: bool) -> String {
    Fields::default().text("k", "v").line(
        if x { Level::Info } else { Level::Warn },
        "driver_host",
        "driver.exit",
    )
}
fn c() {
    crate::sawdlog::log(
        Level::Warn,
        "store.unavailable",
        &msg,
    );
    dlog.write("driver.log", &text, &stats);
}
fn d() -> &'static str { "saw1 lvl=info comp=sawd ev=daemon.listening" }
#[cfg(test)]
mod tests {
    fn t() { Event::new(Level::Info, "x", "synthetic.name").line(); }
}
"""
GOOD_DOC = """\
| Event | Component | Levels | Meaning |
| --- | --- | --- | --- |
| `metrics` | sawd | info | counters |
| `driver.exit` | driver_host | info, warn | the driver ended |
| `store.unavailable` | sawd | warn | the store is down |
| `driver.log` | driver | info | driver text |
| `daemon.listening` | sawd | info | up |
"""


def self_test():
    files = {"crates/sawbones-mvp-host/src/a.rs": GOOD_SRC}
    found = scan(None, files)
    assert sorted(found) == [
        "daemon.listening", "driver.exit", "driver.log", "metrics", "store.unavailable",
    ], sorted(found)
    assert check_text(found, GOOD_DOC) == [], check_text(found, GOOD_DOC)
    # An unknown name fails and names the file and the name.
    bad = dict(files)
    bad["crates/sawbones-mvp-host/src/b.rs"] = 'fn f() { Event::new(\n Level::Info,\n "sawd",\n "made.up",\n).line(); }'
    errs = check_text(scan(None, bad), GOOD_DOC)
    assert len(errs) == 1 and "b.rs" in errs[0] and "`made.up`" in errs[0], errs
    # A name that left the code is flagged in the doc.
    errs = check_text(found, GOOD_DOC + "| `old.event` | sawd | info | gone |\n")
    assert len(errs) == 1 and DOC in errs[0] and "`old.event`" in errs[0], errs
    # A wrong component or level is flagged.
    errs = check_text(found, GOOD_DOC.replace("| sawd | info | counters", "| broker | info | counters"))
    assert len(errs) == 1 and "metrics" in errs[0], errs
    errs = check_text(found, GOOD_DOC.replace("info, warn", "info"))
    assert len(errs) == 1 and "driver.exit" in errs[0], errs
    # Comment-only and test-only names are not uses.
    assert "in.a.comment" not in found and "synthetic.name" not in found
    print("self-test ok")


def main(argv):
    if "--self-test" in argv:
        self_test()
        return 0
    roots = [a for a in argv if not a.startswith("-")]
    errors = check(roots[0] if roots else ".")
    for e in errors:
        print(e)
    if errors:
        return 1
    print("telemetry event names match docs/telemetry-events.md")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
