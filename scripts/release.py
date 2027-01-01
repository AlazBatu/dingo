#!/usr/bin/env python3
"""The mechanical parts of a Dingo release. The maintainer's `docs/release.md` has the whole procedure.

    scripts/release.py bump 0.1.3          write the version everywhere it has to be
    scripts/release.py check               every place names the same version (CI runs this)
    scripts/release.py review              what changed since the last release, and the texts and
                                           pictures that may no longer be true
    scripts/release.py draft --run <id> --notes <file>
                                           draft GitHub release from a finished package run
    scripts/release.py publish             publish the draft and move `main` to it
    scripts/release.py live                what users get now: release, installers, site, About box

Only `draft` and `publish` change anything outside this checkout. They need `gh`.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
REPO = "AlazBatu/dingo"
SITE = "https://dingo.baturella.com"
RAW = f"https://raw.githubusercontent.com/{REPO}/main"
NUMBER = r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.]+)?"

# Every place that names the version. Each pattern matches once per file.
PLACES = [
    ("Cargo.toml", rf'(?m)^version = "({NUMBER})"$'),
    ("Cargo.lock", rf'name = "dingo-cli"\nversion = "({NUMBER})"'),
    ("Cargo.lock", rf'name = "dingo-core"\nversion = "({NUMBER})"'),
    ("Cargo.lock", rf'name = "dingo-mask"\nversion = "({NUMBER})"'),
    ("desktop/Cargo.toml", rf'(?m)^version = "({NUMBER})"$'),
    ("desktop/Cargo.lock", rf'name = "dingo-desktop"\nversion = "({NUMBER})"'),
    ("desktop/tauri.conf.json", rf'"version": "({NUMBER})"'),
    ("website/install.sh", rf"DINGO_VERSION:-({NUMBER})\}}"),
    ("website/install.ps1", rf"else \{{ '({NUMBER})' \}}"),
    ("website/index.html", rf"const VERSION='({NUMBER})'"),
]
# These link to the newest release. The page builds its direct downloads from the VERSION in PLACES.
UNPINNED = ["README.md", "website/index.html"]

ASSETS = [
    "dingo-cli-{v}-linux-x64-unsigned.tar.gz",
    "dingo-cli-{v}-macos-arm64-unsigned.tar.gz",
    "dingo-cli-{v}-windows-x64-unsigned.zip",
    "dingo-desktop-{v}-linux-x64-unsigned.AppImage",
    "dingo-desktop-{v}-linux-x64-unsigned.deb",
    "dingo-desktop-{v}-macos-arm64-unsigned.dmg",
    "dingo-desktop-{v}-windows-x64-unsigned.exe",
]

UI = "crates/dingo-cli/src/web/index.html"
# What a change to the paths on the left can make untrue on the right.
COVERED_BY = [
    ([UI, "desktop/icons"], "pictures: assets/readme/, website/img/, and the social preview in the repository settings"),
    (["crates/dingo-core/src/trust.rs", "crates/dingo-core/src/cli_settings.rs", "crates/dingo-core/src/cli_settings", "crates/dingo-core/src/skipped.rs"], "README.md, What a trust approval covers"),
    (["crates/dingo-core/src/rewind.rs", "crates/dingo-core/src/rewind"], "README.md, What an undo changes"),
    (["crates/dingo-core/src/sandbox.rs"], "README.md, What the sandbox lets a command write"),
    (["crates/dingo-cli/src/web/voice_packs.rs", "crates/dingo-cli/src/web/meetings.rs", "crates/dingo-cli/src/web/tts.rs", "desktop/tinyasr-helper"], "README.md, Private On-Device Voice & Meetings; THIRD_PARTY_NOTICES.md"),
    (["crates/dingo-core/src/adapter.rs", "crates/dingo-core/src/providers.rs"], "README.md, Supported Backends"),
    (["crates/dingo-cli/src/main.rs"], "README.md, commands and exit codes"),
    (["website/install.sh", "website/install.ps1"], "README.md, Install; website/README.md; the install box in website/index.html"),
    (["desktop/src", "desktop/build.rs", "desktop/tauri.conf.json"], "desktop/README.md"),
    ([".github/workflows", "scripts/ci"], ".github/workflows/README.md"),
]


class ReleaseError(Exception):
    pass


def run(*command: str, check: bool = True) -> str:
    result = subprocess.run(command, cwd=ROOT, capture_output=True, text=True)
    if check and result.returncode != 0:
        raise ReleaseError(f"{' '.join(command)}: {(result.stderr or result.stdout).strip()}")
    return result.stdout.rstrip()


def gh_json(*command: str):
    return json.loads(run("gh", *command))


def versions(root: Path = ROOT) -> dict[str, str]:
    """The version that each place names."""
    found = {}
    for file, pattern in PLACES:
        matches = re.findall(pattern, (root / file).read_text(encoding="utf-8"))
        label = file
        if file.endswith(".lock"):
            label += " " + re.search(r'name = "([\w-]+)"', pattern).group(1)
        if len(matches) != 1:
            raise ReleaseError(f"{label}: expected one version, found {len(matches)}. Update PLACES in scripts/release.py.")
        found[label] = matches[0]
    return found


def current_version(root: Path = ROOT) -> str:
    named = versions(root)
    if len(set(named.values())) != 1:
        lines = "\n".join(f"  {version}  {place}" for place, version in named.items())
        raise ReleaseError(f"the places name different versions:\n{lines}\nRun scripts/release.py bump <version>.")
    return next(iter(named.values()))


def check(root: Path = ROOT) -> str:
    version = current_version(root)
    for file in UNPINNED:
        pinned = re.search(rf"releases/(?:tag|download)/v?{NUMBER}", (root / file).read_text(encoding="utf-8"))
        if pinned:
            raise ReleaseError(f"{file}: {pinned.group(0)} names one release. Link to releases/latest.")
    return version


def bump(version: str, root: Path = ROOT) -> None:
    if not re.fullmatch(NUMBER, version):
        raise ReleaseError(f"not a version: {version}")
    versions(root)
    for file, pattern in PLACES:
        path = root / file
        with path.open(encoding="utf-8", newline="") as handle:
            text = handle.read()
        match = re.search(pattern, text)
        text = text[: match.start(1)] + version + text[match.end(1):]
        with path.open("w", encoding="utf-8", newline="") as handle:
            handle.write(text)
    check(root)


def last_tag() -> str:
    return run("git", "describe", "--tags", "--abbrev=0", "--match", "v*", "HEAD")


def review() -> None:
    tag = last_tag()
    changed = run("git", "diff", "--name-only", tag, "HEAD").splitlines()
    print(f"Commits since {tag}:")
    print(run("git", "log", "--no-merges", "--format=  %h %s", f"{tag}..HEAD") or "  none")

    print("\nRead these again, because what they describe changed:")
    hits = 0
    for sources, target in COVERED_BY:
        touched = [f for f in changed if any(f == s or f.startswith(f"{s}/") for s in sources)]
        if touched:
            hits += 1
            print(f"  {target}\n      {', '.join(touched[:4])}{' ...' if len(touched) > 4 else ''}")
    if not hits:
        print("  none")

    print("\nPictures and the UI commits made after them:")
    for folder in ("assets/readme", "website/img"):
        taken = run("git", "log", "-1", "--format=%H %cs", "--", folder).split()
        newer = run("git", "log", "--format=%h", f"{taken[0]}..HEAD", "--", UI, "desktop/icons").splitlines()
        verdict = f"{len(newer)} UI commits since, open them next to the app" if newer else "up to date"
        print(f"  {folder}: from {taken[1]}, {verdict}")


    print("\nFinished work that this release does not contain. Merge it or know why not:")
    left = 0
    since = run("git", "log", "-1", "--format=%ct", tag)
    refs = run("git", "for-each-ref", "--format=%(refname:short) %(committerdate:unix) %(committerdate:short)", "refs/heads", "refs/remotes/origin")
    for name, when, day in (line.split() for line in refs.splitlines()):
        missing = run("git", "log", "--no-merges", "--format=%s", f"HEAD..{name}").splitlines()
        # Older branches were left behind on purpose or went in another way.
        if missing and int(when) > int(since) - 7 * 24 * 3600:
            left += 1
            print(f"  {name} ({day}): {missing[0]}{f' and {len(missing) - 1} more' if len(missing) > 1 else ''}")
    if not left:
        print("  none")


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def collect_assets(source: Path, version: str) -> list[Path]:
    """The packages in `source`, checked against its SHA256SUMS.txt, plus a list of only those."""
    manifest = {}
    for line in (source / "SHA256SUMS.txt").read_text(encoding="utf-8").splitlines():
        digest, _, name = line.partition(" ")
        manifest[name.strip().lstrip("*")] = digest
    files = [source / name.format(v=version) for name in ASSETS]
    for file in files:
        if not file.is_file():
            raise ReleaseError(f"the package run has no {file.name}")
        if manifest.get(file.name) != sha256(file):
            raise ReleaseError(f"checksum mismatch: {file.name}")
    extra = [f.name for f in source.glob("dingo-*") if f not in files]
    if extra:
        raise ReleaseError(f"unexpected packages, add them to ASSETS or build again: {', '.join(sorted(extra))}")
    sums = source / "release" / "SHA256SUMS.txt"
    sums.parent.mkdir()
    sums.write_text("".join(f"{manifest[f.name]}  {f.name}\n" for f in files), encoding="utf-8", newline="\n")
    return [*files, sums]


def pushed_head() -> str:
    if run("git", "status", "--porcelain"):
        raise ReleaseError("commit or remove the changes in this checkout first")
    run("git", "fetch", "--quiet", "origin")
    head = run("git", "rev-parse", "HEAD")
    if not run("git", "branch", "-r", "--contains", head):
        raise ReleaseError("push this commit first")
    return head


def release_info(tag: str) -> dict | None:
    fields = "isDraft,targetCommitish,assets,url"
    result = subprocess.run(["gh", "release", "view", tag, "-R", REPO, "--json", fields], cwd=ROOT, capture_output=True, text=True)
    if result.returncode == 0:
        return json.loads(result.stdout)
    if "not found" in result.stderr:
        return None
    raise ReleaseError(result.stderr.strip())


def draft(run_id: str, notes: Path, replace: bool) -> None:
    version, head = check(), pushed_head()
    tag = f"v{version}"
    existing = release_info(tag)
    if existing and not existing["isDraft"]:
        raise ReleaseError(f"{tag} is published already, take the next number")
    if existing and not replace:
        raise ReleaseError(f"{tag} has a draft already, use --replace for a new one")
    text = notes.read_text(encoding="utf-8")
    wrong = sorted({f for f in re.findall(rf"dingo-(?:cli|desktop)-({NUMBER}?)-(?:macos|windows|linux)", text) if f != version})
    if wrong:
        raise ReleaseError(f"{notes}: file names of version {', '.join(wrong)}")
    built = gh_json("run", "view", run_id, "-R", REPO, "--json", "conclusion,headSha,workflowName")
    if built["workflowName"] != "Package (manual)" or built["conclusion"] != "success":
        raise ReleaseError(f"run {run_id} is {built['workflowName']}, {built['conclusion'] or 'not finished'}")
    if built["headSha"] != head:
        raise ReleaseError(f"run {run_id} built {built['headSha'][:7]}, this checkout is {head[:7]}")
    with tempfile.TemporaryDirectory(prefix="dingo-release-") as raw:
        print("Downloading the packages...")
        run("gh", "run", "download", run_id, "-R", REPO, "-n", "dingo-packages-all", "-D", raw)
        files = collect_assets(Path(raw), version)
        print(f"{len(files) - 1} packages match their checksums. Uploading...")
        if existing:
            run("gh", "release", "delete", tag, "-R", REPO, "--yes")
        url = run("gh", "release", "create", tag, "-R", REPO, "--draft", "--target", head, "--title", f"Dingo {tag}", "--notes-file", str(notes.resolve()), *map(str, files))
    print(f"Draft: {url}")


def ci_failures(commit: str) -> list[str]:
    runs = gh_json("run", "list", "-R", REPO, "-c", commit, "-w", "CI", "--json", "conclusion,status,url")
    if not runs:
        return ["CI did not run"]
    # Newest first. A run that failed once and passed on the same commit has passed.
    return [] if any(r["conclusion"] == "success" for r in runs) else [f"CI is {runs[0]['conclusion'] or runs[0]['status']}: {runs[0]['url']}"]


def publish() -> None:
    version, head = check(), pushed_head()
    tag = f"v{version}"
    info = release_info(tag)
    if not info:
        raise ReleaseError(f"{tag} has no draft. Run scripts/release.py draft first.")
    if not info["isDraft"]:
        raise ReleaseError(f"{tag} is published already")
    if info["targetCommitish"] != head:
        raise ReleaseError(f"the draft is for {info['targetCommitish'][:7]}, this checkout is {head[:7]}")
    if len(info["assets"]) != len(ASSETS) + 1:
        raise ReleaseError(f"the draft has {len(info['assets'])} files, expected {len(ASSETS) + 1}")
    if run("git", "merge-base", "origin/main", head) != run("git", "rev-parse", "origin/main"):
        raise ReleaseError("main has commits that this release does not have. Merge them, then package again.")
    failures = ci_failures(head)
    if failures:
        raise ReleaseError(failures[0])
    run("gh", "release", "edit", tag, "-R", REPO, "--draft=false", "--latest")
    # The install scripts on main name the version, so main moves right after the packages exist.
    run("git", "push", "origin", f"{head}:refs/heads/main")
    print(f"Published {tag} and moved main to {head[:7]}.\nNow deploy the site, then run scripts/release.py live.")


def fetch(url: str) -> str:
    # curl, because Python from python.org has no certificates until its owner installs them.
    command = ["curl", "-fsSL", "--max-time", "20", "-H", "Cache-Control: no-cache", url]
    result = subprocess.run(command, capture_output=True)
    if result.returncode != 0:
        raise ReleaseError(result.stderr.decode("utf-8", "replace").strip())
    return result.stdout.decode("utf-8", "replace")


def live() -> bool:
    run("git", "fetch", "--quiet", "origin")
    results: list[tuple[bool, str]] = []

    def expect(what: str, test) -> None:
        try:
            problem = test()
        except (ReleaseError, OSError, KeyError) as error:
            problem = str(error)
        results.append((not problem, f"{what}: {problem}" if problem else what))

    latest = gh_json("api", f"repos/{REPO}/releases/latest")
    version = latest["tag_name"].removeprefix("v")
    print(f"Latest release: v{version}")

    def assets():
        have = {a["name"] for a in latest["assets"]}
        missing = {n.format(v=version) for n in ASSETS} | {"SHA256SUMS.txt"}
        return ", ".join(sorted(missing - have)) and f"missing {', '.join(sorted(missing - have))}"

    def main_file(name: str) -> str:
        return subprocess.run(["git", "show", f"origin/main:{name}"], cwd=ROOT, capture_output=True, check=True).stdout.decode()

    def installer(base: str, name: str, pattern: str):
        found = re.search(pattern, fetch(f"{base}/{name}"))
        return None if found and found.group(1) == version else f"installs {found.group(1) if found else 'an unknown version'}"

    def main_ci():
        newest = gh_json("run", "list", "-R", REPO, "-b", "main", "-w", "CI", "-L", "1", "--json", "conclusion,status,url")[0]
        return None if newest["conclusion"] == "success" else f"{newest['conclusion'] or newest['status']}, {newest['url']}"

    patterns = {Path(f).name: p for f, p in PLACES if f.startswith("website/")}
    expect("release has every package", assets)
    expect("main is the released commit or newer", lambda: None if run("git", "merge-base", "origin/main", f"v{version}", check=False) == run("git", "rev-list", "-n1", f"v{version}") else "the tag is not on main")
    expect("CI on main, which the README badge shows", main_ci)
    for name, pattern in patterns.items():
        expect(f"{name} from GitHub", lambda n=name, p=pattern: installer(f"{RAW}/website", n, p))
        expect(f"{name} from the site", lambda n=name, p=pattern: installer(SITE, n, p))
    expect("site shows the page on main", lambda: None if fetch(f"{SITE}/") == main_file("website/index.html") else "an older page, run scripts/deploy-site.sh")
    expect("About box links to the site", lambda: None if gh_json("repo", "view", REPO, "--json", "homepageUrl")["homepageUrl"].rstrip("/") == SITE else "no link, run gh repo edit --homepage")
    for ok, line in results:
        print(f"{'ok  ' if ok else 'FAIL'}  {line}")
    return all(ok for ok, _ in results)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("bump").add_argument("version")
    for name in ("check", "review", "publish", "live"):
        commands.add_parser(name)
    drafting = commands.add_parser("draft")
    drafting.add_argument("--run", required=True)
    drafting.add_argument("--notes", required=True, type=Path)
    drafting.add_argument("--replace", action="store_true", help="delete an unpublished draft of the same version")
    args = parser.parse_args(argv)
    try:
        if args.command == "bump":
            bump(args.version)
            print(f"Every place names {args.version} now.")
        elif args.command == "check":
            print(f"Every place names {check()}.")
        elif args.command == "review":
            review()
        elif args.command == "draft":
            draft(args.run, args.notes, args.replace)
        elif args.command == "publish":
            publish()
        elif args.command == "live":
            return 0 if live() else 1
    except ReleaseError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
