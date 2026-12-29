#!/usr/bin/env python3
"""Whether an unpacked source archive of the mail server may be published.

  source_check.py <source-dir> <private-words-file>

Looks for what must not get out: code under Stalwart's enterprise licence alone, libraries that may
not be passed on, secrets, and names from the private list (one a line, whole words, `#` for a
remark), which is the operator's own and never in this repository. Prints every fault.
"""
import json
import os
import re
import subprocess
import sys
import tempfile
import tomllib
from concurrent.futures import ThreadPoolExecutor

NEEDED = [
    "README.md", "CHANGES.md", "BUILD.md", "build.sh", "Cargo.toml", "Cargo.lock",
    "LICENSES/AGPL-3.0-only.txt", "crates/main/Cargo.toml", "vendor",
]
# Would run, post or speak for upstream in a repository of ours, or are notes for agents.
UNWANTED = re.compile(
    r"^(\.github|\.gitlab.*|CNAME|img|install\.sh|SECURITY.*|CONTRIBUTING.*)(/|$)"
    # Could tell gitleaks what to pass over.
    r"|(^|/)\.gitleaks[^/]*$"
    r"|(^|/)(AGENTS|CLAUDE|GEMINI)(\.local)?\.md$|(^|/)\.(claude|cursor|git)(/|$)|(^|/)\.env$"
)
SPDX = re.compile(r"SPDX-License-Identifier:([^\n]*?)(?:\*/|-->|$)", re.M)
SEL = "LicenseRef-SEL"
# May be passed on with source, as we do.
FREE = {
    "0BSD", "AGPL-3.0-only", "Apache-2.0", "BSD-1-Clause", "BSD-2-Clause", "BSD-3-Clause",
    "BSL-1.0", "CC0-1.0", "CDLA-Permissive-2.0", "ISC", "MIT", "MIT-0", "MPL-2.0", "Unicode-3.0",
    "Unlicense", "Zlib", "bzip2-1.0.6",
}
# Examples in upstream's own text that look like secrets: (file, gitleaks rule).
EXAMPLES = {
    ("CHANGELOG.md", "curl-auth-user"),
    ("crates/smtp-proto/src/response/generate.rs", "generic-api-key"),
}
# A library, and as much ours as the rest.
OUR_LIBRARY = "vendor/rhypedb"
HOME = re.compile(rb"/home/(?!user\b|stalwart\b)[a-z][a-z0-9_-]*/")


def free(expression):
    """Whether an SPDX expression leaves a choice in which every licence is in FREE."""
    tokens = re.findall(r"\(|\)|[^\s()/]+|/", expression)
    tokens = ["OR" if t == "/" else t for t in tokens]
    at = 0

    def either():
        nonlocal at
        ok = both()
        while at < len(tokens) and tokens[at] == "OR":
            at += 1
            ok = both() or ok
        return ok

    def both():
        nonlocal at
        ok = one()
        while at < len(tokens) and tokens[at] == "AND":
            at += 1
            ok = one() and ok
        return ok

    def one():
        nonlocal at
        if at >= len(tokens):
            raise ValueError(expression)
        token = tokens[at]
        at += 1
        if token == "(":
            ok = either()
            if at >= len(tokens) or tokens[at] != ")":
                raise ValueError(expression)
            at += 1
            return ok
        # An exception only ever permits more.
        if at + 1 < len(tokens) and tokens[at] == "WITH":
            at += 2
        return token in FREE

    ok = either()
    if at != len(tokens):
        raise ValueError(expression)
    return ok


def passes(expression):
    """As `free`; no for what isn't there or can't be read."""
    try:
        return bool(expression) and free(expression)
    except ValueError:
        return False


def files(root):
    for folder, dirs, names in os.walk(root):
        dirs.sort()
        for name in sorted(names) + [d for d in dirs if os.path.islink(os.path.join(folder, d))]:
            path = os.path.join(folder, name)
            yield os.path.relpath(path, root), path


def private_words(path):
    with open(path, encoding="utf-8") as f:
        words = [line.strip() for line in f]
    words = [w for w in words if w and not w.startswith("#")]
    if not words:
        raise SystemExit(f"source_check: {path} names no private words")
    return words


def check_words(root, words):
    """Whole words, also beside a `_`, in the libraries too, as one of them is ours. grep, some at once,
    as it is near 1 GB."""
    names = [name for name, path in files(root) if not os.path.islink(path)]
    any_word = "|".join(re.sub(r"([^A-Za-z0-9 _-])", r"\\\1", word) for word in words)
    pattern = f"(^|[^A-Za-z0-9])({any_word})($|[^A-Za-z0-9])"
    command = ["grep", "-aioEHZ", "-e", pattern, "--"]

    def search(some):
        done = subprocess.run(command + some, cwd=root, capture_output=True, env={"LC_ALL": "C"})
        # 1 is nothing found.
        if done.returncode > 1:
            raise SystemExit(f"source_check: grep failed: {done.stderr[-500:].decode()}")
        found = {tuple(line.split(b"\0", 1)) for line in done.stdout.splitlines()}
        return sorted((os.fsdecode(n), w.decode("utf-8", "replace").lower()) for n, w in found if w)

    with ThreadPoolExecutor(4) as pool:
        for found in pool.map(search, [names[i : i + 500] for i in range(0, len(names), 500)]):
            for name, word in found:
                yield f"{name}: private word {word!r}"
    for name, _ in files(root):
        if any(word.lower() in name.lower() for word in words):
            yield f"{name}: private word in the name"


def check_files(root):
    for name, path in files(root):
        ours = not name.startswith("vendor/")
        if ours and UNWANTED.search(name):
            yield f"{name}: doesn't belong in our repository"
        if os.path.islink(path):
            target = os.path.normpath(os.path.join(os.path.dirname(name), os.readlink(path)))
            if os.path.isabs(target) or target.startswith(".."):
                yield f"{name}: a link out of the source"
            continue
        if not ours and not name.startswith(OUR_LIBRARY):
            continue
        with open(path, "rb") as f:
            data = f.read()
        for found in {m.group().decode() for m in HOME.finditer(data)}:
            yield f"{name}: somebody's home, {found}"
        # Any marked licence, a file's or a snippet's, must leave a choice besides the enterprise one.
        for licence in SPDX.findall(data.decode("utf-8", "replace")):
            if SEL in licence and not passes(licence):
                yield f"{name}: under the enterprise licence alone"


def check_libraries(vendor):
    for name in sorted(os.listdir(vendor)):
        with open(os.path.join(vendor, name, "Cargo.toml"), "rb") as f:
            package = tomllib.load(f)["package"]
        licence = package.get("license")
        if not passes(licence):
            yield f"vendor/{name}: licence {licence!r} isn't known to let us pass it on"


def check_secrets(root):
    """gitleaks on all but others' libraries, which are published already, test keys and all."""
    with tempfile.TemporaryDirectory() as tmp:
        view, report = os.path.join(tmp, "source"), os.path.join(tmp, "report.json")
        # Its own rules, whatever the source or the environment says.
        rules = os.path.join(tmp, "rules.toml")
        with open(rules, "w") as f:
            f.write("[extend]\nuseDefault = true\n")
        env = {k: v for k, v in os.environ.items() if not k.startswith("GITLEAKS")}
        # Hard links or copies, not links: gitleaks doesn't follow those.
        subprocess.run(
            ["rsync", "-a", "--include=/vendor/", f"--include=/{OUR_LIBRARY}*/", "--exclude=/vendor/*",
             # Cargo's hashes, which look like keys.
             "--exclude=/vendor/*/.cargo-checksum.json",
             f"--link-dest={root}", f"{root}/", view], check=True
        )
        done = subprocess.run(
            ["gitleaks", "dir", "--no-banner", "--redact", "--exit-code=0", "--config", rules,
             "--ignore-gitleaks-allow", "-f", "json", "-r", report, view],
            capture_output=True, text=True, cwd=tmp, env=env,
        )
        if done.returncode != 0:
            raise SystemExit(f"source_check: gitleaks failed: {done.stderr[-500:]}")
        with open(report) as f:
            for leak in json.load(f):
                name = os.path.relpath(leak["File"], view)
                if (name, leak["RuleID"]) not in EXAMPLES:
                    yield f"{name}:{leak['StartLine']}: looks like a secret ({leak['RuleID']})"


def faults(root, words):
    for name in NEEDED:
        if not os.path.exists(os.path.join(root, name)):
            yield f"{name}: missing"
    yield from check_files(root)
    yield from check_words(root, words)
    yield from check_libraries(os.path.join(root, "vendor"))
    yield from check_secrets(root)


def main():
    if len(sys.argv) != 3:
        raise SystemExit(__doc__)
    root = os.path.realpath(sys.argv[1])
    found = list(faults(root, private_words(sys.argv[2])))
    for fault in found:
        print(f"source_check: {fault}", file=sys.stderr)
    if found:
        raise SystemExit(1)
    print("source_check: nothing found that may not be published")


if __name__ == "__main__":
    main()
