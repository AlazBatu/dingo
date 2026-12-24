---
name: release
description: Releases a new version of Dingo - version numbers, README, pictures, packages, release notes, GitHub release, website and the check of what users get. Use when the user wants to prepare, build, publish or check a Dingo release, asks what has to be updated for a new version, or says "sürüm çıkar", "yayınla", "0.x.y'yi hazırla", "GitHub sayfasını güncelle".
---

# Release Dingo

`scripts/release.py` does the mechanical parts and refuses to go on when something does not fit.
Do not do its work by hand. If it lacks something, change the script.

Two steps reach users, and each needs the user's yes in this conversation: **publish** (step 6)
and **the site** (step 7). One yes can cover both if you named both. Everything before that is a
branch, a pull request and a draft.

To only check the current state, run `python3 scripts/release.py live` and report what fails.

## 1. Start

1. `git fetch`, then a branch `release-X.Y.Z` that contains `origin/main` and the work to release.
2. Choose the number: a fix is `0.1.2` → `0.1.3`, new features `0.1.x` → `0.2.0`. A security fix
   does not wait for other work.
3. `python3 scripts/release.py bump X.Y.Z`
4. `python3 scripts/release.py review` ends with branches that hold work this release lacks. Other
   sessions leave fixes there without telling anyone. Ask the user about each one you do not take.

## 2. What users read

`python3 scripts/release.py review` lists the commits since the last release and the texts and
pictures that may be out of date. Open every one it names and compare it with the app, not with
the diff. "Up to date" is a result to report, not to assume.

- **README.md**: features, install steps, supported tools, limits. Try the commands you touch.
- **Pictures** in `assets/readme/`: when the look changed, run `python3 scripts/readme_pictures.py`
  and look at every result. It uses demo data only and also makes `website/img/`.
  `python3 scripts/readme_film.py` records the film at the top of the README; watch it to the end.
  The social preview (repository Settings → General) is set by hand. Never use the user's own projects, names or paths.
- **Website text** in `website/index.html`, and the install box when an installer changed.
- **About box** on GitHub: description, topics, link. `gh repo edit`.

A place that names the version and is not in `PLACES` in `scripts/release.py` will be forgotten
next time. Link to `releases/latest` instead, or add it to `PLACES`.

## 3. Check and package

Run the checks in `AGENTS.md`, commit, push, open a pull request. Start both at once:

- the pull request runs CI on all three systems. CI does not run on a branch without one.
- `gh workflow run package.yml --ref release-X.Y.Z` builds the packages. Each system's package can
  be downloaded as soon as its own job ends. macOS often waits for a machine; the others do not.

A commit after this point means a new package run: the script accepts only packages of the exact
commit. A red CI is a stop, also when it looks like a flaky test. Find the reason.

Changes to installers, voice packs, certificates or processes behave differently on Windows. Have
someone try the Windows package on a real computer, best one on a company network. CI has every
developer tool installed and hides what a normal computer lacks.

## 4. Release notes

Write them to a file outside git, such as `.audit/release-X.Y.Z.md`. Take the last release as the
pattern: `gh release view --json body --jq .body`. In this order:

1. One sentence: who should install this and why.
2. Security, then new, then fixed. Say what the user notices, not which module changed.
3. What to do after the update, if anything, and what still does not work.
4. Install steps for each system. Replace the version in every file name.

There is no `CHANGELOG`: the notes on GitHub are the only copy.

## 5. Draft

```sh
python3 scripts/release.py draft --run <package run id> --notes .audit/release-X.Y.Z.md
```

It downloads the packages, checks each against its checksum and uploads them as a draft. Install
at least the package for this computer from it and open the app, with a scratch `HOME` and
`DINGO_HOME`.

## 6. Publish

Tell the user the version, what is in it, what was tested and what was not. Wait for the yes.

```sh
python3 scripts/release.py publish
```

It publishes the draft as the latest release and moves `main` to it right after, because the
installers on `main` name the version.

## 7. Site

`DINGO_SITE_HOST=<ssh host> ./scripts/deploy-site.sh`. A push to `main` does not update the site.
Ask the user for the host if the variable is not set.

## 8. What users get

1. `python3 scripts/release.py live` has to pass completely.
2. Install with the real command from the README into a scratch `HOME`, and see that the previous
   version offers the update.
3. The release is done when both work. Report what was not tested, by name.

If something is wrong after publishing, do not replace files of a published release: installers
and users have their checksums. Fix it and release the next number.
