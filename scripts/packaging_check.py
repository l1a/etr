#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 l1a
"""Offline guards for packaging/: templates still template, and every channel agrees.

WHAT THIS IS FOR
----------------
etr publishes to six places -- crates.io, GitHub releases, the AUR, COPR, a Homebrew tap
and a Windows Scoop bucket -- and each one restates the project's one-line summary and its
licence in its own vocabulary. `packaging/metadata.toml` is where those are written; this
asserts that every channel's copy still says what that file says.

It deliberately does NOT check versions or checksums, because those are not written down
anywhere: the templates carry `@VERSION@`/`@SHA...@` sentinels and
`scripts/render_packaging.py` fills them in at publish time. What IS checked is that the
sentinels are still present -- a template that has quietly become a concrete file would
render "successfully" while publishing a frozen version. That is the failure this pair of
scripts exists to make unrepresentable, approached from both ends.

WHY EVERY CHECK IS OFFLINE
--------------------------
`just check` runs this on every machine in the fleet, including Windows and macOS hosts with
no `sh` and nothing from Git's usr/bin on PATH. A guard that needs the network is a guard
that gets skipped, and a skipped guard is the thing being defended against.

`--sync-github` is the one exception and is never run by `check`: it PUSHES the About box
text to the repository, so it is an explicit, separate act (`just github-metadata`).
"""

from __future__ import annotations

import argparse
import datetime
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import textwrap
from pathlib import Path

TEMPLATE_VERSION = 1

# The copr.yml step whose missing-credentials branch the self-test executes, and the repo on
# which a missing credential must FAIL rather than skip. See `creds_step_outcome`.
CREDS_STEP = "Configure copr-cli"
CANONICAL_REPO = "l1a/etr"

REPO_ROOT = Path(__file__).resolve().parent.parent

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover - only on Python < 3.11
    print(
        "error: this needs Python 3.11+ for tomllib (found "
        f"{sys.version_info.major}.{sys.version_info.minor})",
        file=sys.stderr,
    )
    raise SystemExit(1)

SENTINEL_RE = re.compile(r"@[A-Z0-9_]+@")

# rpm changelog months are always these three-letter English abbreviations, independent of
# the machine's locale -- which is why they are spelled out rather than parsed with
# strptime("%b"), whose output follows LC_TIME and would misparse on a non-English host.
MONTHS = {
    "Jan": 1, "Feb": 2, "Mar": 3, "Apr": 4, "May": 5, "Jun": 6,
    "Jul": 7, "Aug": 8, "Sep": 9, "Oct": 10, "Nov": 11, "Dec": 12,
}

# Each template, and the sentinels it MUST still contain. Naming them individually rather
# than "at least one sentinel" is the point: the AUR pair restates five checksums, and a
# PKGBUILD that lost one of them would still look templated.
REQUIRED_SENTINELS = {
    "packaging/aur/PKGBUILD.in": [
        "@VERSION@",
        "@SHA_ETR_X86_64@",
        "@SHA_ETRS_X86_64@",
        "@SHA_ETR_AARCH64@",
        "@SHA_ETRS_AARCH64@",
        "@SHA_EXTRAS@",
    ],
    "packaging/aur/SRCINFO.in": [
        "@VERSION@",
        "@SHA_ETR_X86_64@",
        "@SHA_ETRS_X86_64@",
        "@SHA_ETR_AARCH64@",
        "@SHA_ETRS_AARCH64@",
        "@SHA_EXTRAS@",
    ],
    "packaging/copr/etr.spec": ["@VERSION@"],
    "packaging/deb/control.in": [
        "@VERSION@",
        "@ARCH@",
        "@INSTALLED_SIZE@",
        "@SHLIBS_DEPENDS@",
    ],
    "packaging/homebrew/etr.rb": ["@VERSION@", "@SHA256@"],
    "packaging/scoop/etr.json": ["@VERSION@", "@SHA256_X86_64@", "@SHA256_ARM64@"],
}


class CheckError(Exception):
    """A packaging guard failed."""


def load_metadata(root: Path = REPO_ROOT) -> dict:
    return tomllib.loads((root / "packaging" / "metadata.toml").read_text(encoding="utf-8"))


def _read(root: Path, rel: str) -> str:
    return (root / rel).read_text(encoding="utf-8")


# --------------------------------------------------------------------------------------
# Individual guards. Each returns a list of problems rather than raising, so one run
# reports everything wrong instead of only the first thing.
# --------------------------------------------------------------------------------------


def check_sentinels(root: Path = REPO_ROOT) -> list[str]:
    """Every template still carries the sentinels the renderer substitutes."""
    problems = []
    for rel, required in REQUIRED_SENTINELS.items():
        try:
            text = _read(root, rel)
        except FileNotFoundError:
            problems.append(f"{rel}: missing")
            continue
        for token in required:
            if token not in text:
                problems.append(
                    f"{rel}: lost its {token} sentinel. If a released value was pasted in, "
                    "revert it -- rendering happens at publish time, not in the repo."
                )
    return problems


def check_short_summary(meta: dict) -> list[str]:
    """Rules for the short one-liner, asserted here so a tap push cannot be the first to know.

    These are `brew audit`'s rules and they are not obvious, which is why `short_summary`
    exists separately from `summary`: the long form is 84 characters (over both brew's 80 and
    rpmlint's 79) and reads as prose rather than as a package description.
    """
    problems = []
    desc = meta["short_summary"]
    if len(desc) > 80:
        problems.append(f"short_summary: {len(desc)} chars, brew audit caps it at 80")
    if re.match(r"^(a|an|the)\s", desc, re.I):
        problems.append(f"short_summary: starts with an article, which brew audit rejects: {desc!r}")
    if desc.endswith("."):
        problems.append("short_summary: ends with a full stop, which brew audit rejects")
    if re.search(r"\betr\b", desc, re.I):
        problems.append("short_summary: contains the formula's own name, which brew audit rejects")
    return problems


def check_channels_agree(meta: dict, root: Path = REPO_ROOT) -> list[str]:
    """Every channel's committed copy of the summary and licence matches metadata.toml."""
    problems = []
    summary = meta["summary"]
    license_id = meta["license"]

    # crates.io reads Cargo.toml. `description` may say MORE than the summary, but it must
    # begin with it -- the one-liner crates.io shows is the first thing users read.
    cargo = _read(root, "Cargo.toml")
    m = re.search(r'^description\s*=\s*"([^"]*)"', cargo, re.M)
    if not m:
        problems.append("Cargo.toml: no description field")
    elif not m.group(1).startswith(summary):
        problems.append(
            f"Cargo.toml description does not begin with metadata.toml's summary.\n"
            f"    summary: {summary!r}\n    Cargo.toml: {m.group(1)!r}"
        )
    m = re.search(r'^license\s*=\s*"([^"]*)"', cargo, re.M)
    if not m:
        problems.append("Cargo.toml: no license field")
    elif m.group(1) != license_id:
        problems.append(f"Cargo.toml license is {m.group(1)!r}, metadata.toml says {license_id!r}")

    # AUR PKGBUILD: pkgdesc="..." and license=('...')
    pkgbuild = _read(root, "packaging/aur/PKGBUILD.in")
    m = re.search(r'^pkgdesc="([^"]*)"', pkgbuild, re.M)
    if not m:
        problems.append("PKGBUILD.in: no pkgdesc")
    elif m.group(1) != summary:
        problems.append(f"PKGBUILD.in pkgdesc is {m.group(1)!r}, metadata.toml says {summary!r}")
    m = re.search(r"^license=\('([^']*)'\)", pkgbuild, re.M)
    if not m:
        problems.append("PKGBUILD.in: no license")
    elif m.group(1) != license_id:
        problems.append(f"PKGBUILD.in license is {m.group(1)!r}, metadata.toml says {license_id!r}")

    # .SRCINFO restates both. It is generated from the same render, but it is a SEPARATE
    # template, so nothing except this check stops the two drifting apart in the repo.
    srcinfo = _read(root, "packaging/aur/SRCINFO.in")
    m = re.search(r"^\s*pkgdesc = (.*)$", srcinfo, re.M)
    if not m:
        problems.append("SRCINFO.in: no pkgdesc")
    elif m.group(1).strip() != summary:
        problems.append(
            f"SRCINFO.in pkgdesc is {m.group(1).strip()!r}, metadata.toml says {summary!r}"
        )
    m = re.search(r"^\s*license = (.*)$", srcinfo, re.M)
    if m and m.group(1).strip() != license_id:
        problems.append(
            f"SRCINFO.in license is {m.group(1).strip()!r}, metadata.toml says {license_id!r}"
        )

    # COPR spec: Summary: and License:
    #
    # The SHORT form, not `summary`: rpmlint reports `summary-too-long` above 79 characters
    # and the long one is 84. The length is re-asserted here against the file rather than
    # only against metadata.toml, so a hand-edit to the spec is caught too.
    spec = _read(root, "packaging/copr/etr.spec")
    m = re.search(r"^Summary:\s+(.*)$", spec, re.M)
    if not m:
        problems.append("etr.spec: no Summary:")
    else:
        got = m.group(1).strip()
        if got != meta["short_summary"]:
            problems.append(
                f"etr.spec Summary: is {got!r}, metadata.toml short_summary says "
                f"{meta['short_summary']!r}"
            )
        if len(got) > 79:
            problems.append(
                f"etr.spec Summary: is {len(got)} chars; rpmlint reports summary-too-long "
                "above 79"
            )
    m = re.search(r"^License:\s+(.*)$", spec, re.M)
    if not m:
        problems.append("etr.spec: no License:")
    elif m.group(1).strip() != license_id:
        problems.append(f"etr.spec License: is {m.group(1).strip()!r}, expected {license_id!r}")

    # Homebrew formula: desc and license
    brew = _read(root, "packaging/homebrew/etr.rb")
    m = re.search(r'^\s*desc\s+"([^"]*)"', brew, re.M)
    if not m:
        problems.append("etr.rb: no desc")
    elif m.group(1) != meta["short_summary"]:
        problems.append(
            f"etr.rb desc is {m.group(1)!r}, metadata.toml says {meta['short_summary']!r}"
        )
    m = re.search(r'^\s*license\s+"([^"]*)"', brew, re.M)
    if not m:
        problems.append("etr.rb: no license")
    elif m.group(1) != license_id:
        problems.append(f"etr.rb license is {m.group(1)!r}, metadata.toml says {license_id!r}")

    # Scoop manifest: description and license
    scoop = json.loads(_read(root, "packaging/scoop/etr.json"))
    if scoop.get("description") != summary:
        problems.append(
            f"etr.json description is {scoop.get('description')!r}, metadata.toml says {summary!r}"
        )
    if scoop.get("license") != license_id:
        problems.append(
            f"etr.json license is {scoop.get('license')!r}, metadata.toml says {license_id!r}"
        )

    # Debian control template: first line of Description: and DEP-5 copyright License:
    deb_ctrl = _read(root, "packaging/deb/control.in")
    m = re.search(r"^Description:\s*(.+)$", deb_ctrl, re.M)
    if not m:
        problems.append("control.in: no Description:")
    else:
        got = m.group(1).strip()
        if got != meta["short_summary"]:
            problems.append(
                f"control.in Description: is {got!r}, metadata.toml short_summary says "
                f"{meta['short_summary']!r}"
            )
        if len(got) > 80:
            problems.append(f"control.in Description: is {len(got)} chars; limit is 80")

    deb_copy = _read(root, "packaging/deb/copyright")
    m = re.search(r"^License:\s*(.+)$", deb_copy, re.M)
    if not m:
        problems.append("deb copyright: no License:")
    elif m.group(1).strip() != license_id:
        problems.append(
            f"deb copyright License: is {m.group(1).strip()!r}, metadata.toml says {license_id!r}"
        )

    return problems


def check_locked_not_dropped(root: Path = REPO_ROOT) -> list[str]:
    """Both source-building channels still pin dependency resolution.

    COPR and Homebrew build with network access and no vendored dependencies, so Cargo.lock
    is the ONLY thing tying what gets resolved to what CI tested. Dropping `--locked` would
    not fail anything -- it would silently start resolving fresh dependencies at package
    build time, which is exactly the kind of change that is invisible until it breaks.
    """
    problems = []
    spec = _read(root, "packaging/copr/etr.spec")
    if not re.search(r"^cargo build --release --locked\s*$", spec, re.M):
        problems.append("etr.spec: `cargo build --release --locked` is gone -- never drop --locked")
    if not re.search(r"^cargo test --release --locked\s*$", spec, re.M):
        problems.append("etr.spec: the %check no longer runs `cargo test --release --locked`")

    brew = _read(root, "packaging/homebrew/etr.rb")
    # Asserting `std_cargo_args` rather than the literal flag: that helper is what SUPPLIES
    # --locked, and writing the flag out explicitly alongside it makes cargo refuse the build
    # ("the argument '--locked' cannot be used multiple times").
    if "std_cargo_args" not in brew:
        problems.append(
            "etr.rb: no std_cargo_args -- it is what passes --locked (and --root/--path)"
        )
    if re.search(r'"--locked"', brew):
        problems.append(
            "etr.rb: --locked is passed explicitly AND by std_cargo_args; cargo rejects the "
            "duplicate outright"
        )
    return problems


def check_both_binaries(root: Path = REPO_ROOT) -> list[str]:
    """Every channel installs etr AND etrs.

    etr is the two-binary case, and every packaging template in this family was written for
    a single binary. A channel that ships only the client looks completely healthy -- it
    installs, it runs, `--version` works -- and simply cannot host a session.
    """
    problems = []
    spec = _read(root, "packaging/copr/etr.spec")
    for b in ("etr", "etrs"):
        if f"%{{_bindir}}/{b}" not in spec:
            problems.append(f"etr.spec: %files does not list %{{_bindir}}/{b}")
        if f"man1/{b}.1*" not in spec:
            problems.append(f"etr.spec: %files does not glob man1/{b}.1* (rpm gzips man pages)")

    brew = _read(root, "packaging/homebrew/etr.rb")
    for b in ("etr", "etrs"):
        if f'man1.install "man/{b}.1"' not in brew:
            problems.append(f"etr.rb: does not install man/{b}.1")
        if f'bin/"{b}"' not in brew:
            problems.append(f"etr.rb: never references bin/{b}")

    pkgbuild = _read(root, "packaging/aur/PKGBUILD.in")
    for b in ("etr", "etrs"):
        if f'"${{pkgdir}}/usr/bin/{b}"' not in pkgbuild:
            problems.append(f"PKGBUILD.in: package() does not install /usr/bin/{b}")
    return problems


# Where each artefact must land in an Arch package, and the path inside etr-extras.tar.gz it
# comes from. Both halves are asserted: a `source` that drifts from the tarball's layout fails
# the build on a user's machine, and a missing `dest` silently ships a package without it --
# which is the state this guard was written to end.
AUR_EXTRAS = (
    ("man/etr.1", "/usr/share/man/man1/etr.1"),
    ("man/etrs.1", "/usr/share/man/man1/etrs.1"),
    ("completions/bash/etr", "/usr/share/bash-completion/completions/etr"),
    ("completions/bash/etrs", "/usr/share/bash-completion/completions/etrs"),
    ("completions/zsh/_etr", "/usr/share/zsh/site-functions/_etr"),
    ("completions/zsh/_etrs", "/usr/share/zsh/site-functions/_etrs"),
    ("completions/fish/etr.fish", "/usr/share/fish/vendor_completions.d/etr.fish"),
    ("completions/fish/etrs.fish", "/usr/share/fish/vendor_completions.d/etrs.fish"),
    ("completions/nushell/50etr-completions.nu", "/usr/share/nushell/vendor/autoload/50etr-completions.nu"),
    ("completions/nushell/50etrs-completions.nu", "/usr/share/nushell/vendor/autoload/50etrs-completions.nu"),
)


def check_spec_and_deb_payload(root: Path = REPO_ROOT) -> list[str]:
    """Assert RPM spec and DEB builder install the full payload without known pitfalls."""
    problems: list[str] = []

    spec = _read(root, "packaging/copr/etr.spec")
    for token, label in (
        ("50etr-completions.nu", "etr nushell completion"),
        ("50etrs-completions.nu", "etrs nushell completion"),
        ("256x256/apps/etr.png", "256x256 hicolor icon"),
        ("512x512/apps/etr.png", "512x512 hicolor icon"),
        ("scalable/apps/etr.svg", "scalable hicolor icon"),
        ("%{_pkgdocdir}/README.md", "explicit %{_pkgdocdir}/README.md"),
        ("%{_pkgdocdir}/examples/etr.desktop", "example etr.desktop"),
    ):
        if token not in spec:
            problems.append(f"etr.spec: missing {label} ({token!r})")
    if re.search(r"^%doc\s+README\.md\s*$", spec, re.M):
        problems.append(
            "etr.spec: bare relative `%doc README.md` wipes %{_pkgdocdir} and would delete "
            "examples/etr.desktop; install explicitly into %{buildroot}%{_pkgdocdir}/"
        )

    deb = _read(root, "scripts/build_deb.py")
    if "site-functions" in deb:
        problems.append(
            "scripts/build_deb.py: references `site-functions`, which is not on Debian/Ubuntu zsh "
            "$fpath; use usr/share/zsh/vendor-completions"
        )
    for token, label in (
        ("usr/share/zsh/vendor-completions", "Debian zsh vendor-completions dir"),
        ("usr/share/nushell/vendor/autoload/50{bin}-completions.nu", "nushell completion path"),
        ('"etr", "etrs"', "both etr and etrs binaries"),
        (".1.gz", "gzipped man pages"),
        ("256x256/apps/etr.png", "256x256 hicolor icon"),
        ("512x512/apps/etr.png", "512x512 hicolor icon"),
        ("scalable/apps/etr.svg", "scalable hicolor icon"),
        ("examples", "examples/etr.desktop"),
        ("README.md", "README.md"),
        ("copyright", "DEP-5 copyright"),
    ):
        if token not in deb:
            problems.append(f"scripts/build_deb.py: missing {label} ({token!r})")

    return problems


def check_aur_ships_extras(root: Path = REPO_ROOT) -> list[str]:
    """The AUR package installs the man pages and completions, from the tarball CI packs.

    Until v0.10.2 `etr-terminal-bin` installed the two binaries and nothing else, while COPR
    and Homebrew shipped all three kinds of artefact. Nothing noticed, because every guard
    here asked about binaries. This one asks about the rest.

    It checks BOTH ends of a contract that spans two files which cannot see each other: the
    tarball is packed by `.github/workflows/release.yml` and unpacked by the PKGBUILD, so a
    path renamed in one and not the other builds fine here and fails on a user's machine. The
    workflow is matched on its literal `cp`/`tar` lines rather than parsed as YAML, because
    what matters is the shell that actually runs.
    """
    problems = []

    pkgbuild = _read(root, "packaging/aur/PKGBUILD.in")
    for source, dest in AUR_EXTRAS:
        if f'"${{srcdir}}/{source}"' not in pkgbuild:
            problems.append(f"PKGBUILD.in: package() never reads {source} from the extras tarball")
        if f'"${{pkgdir}}{dest}"' not in pkgbuild:
            problems.append(f"PKGBUILD.in: package() does not install {dest}")

    # package() must not EXECUTE a downloaded binary: that is what breaks whenever the build
    # host's architecture differs from the target's, and it is the whole reason the extras
    # tarball exists. Checked structurally, on the package() body only.
    body = pkgbuild.partition("package() {")[2]
    for forbidden in ("--completions", "$CARCH} --", "/etr --", "/etrs --"):
        if forbidden in body:
            problems.append(
                f"PKGBUILD.in: package() appears to run a downloaded binary ({forbidden!r}); "
                "completions come from the extras tarball precisely so it does not have to"
            )

    rel = ".github/workflows/release.yml"
    try:
        workflow = _read(root, rel)
    except FileNotFoundError:
        return [*problems, f"{rel}: missing"]

    if "dist/etr-extras.tar.gz" not in workflow:
        problems.append(f"{rel}: nothing packs dist/etr-extras.tar.gz")
    if "pattern: release-*" not in workflow:
        problems.append(
            f"{rel}: the release job does not restrict its download to `release-*`, so the "
            "raw completions artifacts would be published as loose assets"
        )
    # The tarball is packed from these two directories; the per-file names inside them come
    # from the generation step, which is asserted by shell shape rather than by listing eight
    # paths twice.
    if "tar -czf dist/etr-extras.tar.gz -C extras man completions" not in workflow:
        problems.append(f"{rel}: etr-extras.tar.gz is not packed with the `man`/`completions` layout")
    if "diff -r" not in workflow:
        problems.append(
            f"{rel}: nothing compares the two architectures' completions, so shipping one "
            "arch-independent copy is unproven"
        )
    for shell_gen in ('--completions bash    > "completions/bash/$b"',
                      '--completions zsh     > "completions/zsh/_$b"',
                      '--completions fish    > "completions/fish/$b.fish"',
                      '--completions nushell > "completions/nushell/50${b}-completions.nu"'):
        if shell_gen not in workflow:
            problems.append(f"{rel}: completions are not generated as `{shell_gen}`")

    return problems


def check_changelog_dates(root: Path = REPO_ROOT) -> list[str]:
    """Every `%changelog` entry's weekday must match its date.

    rpm writes changelog dates as `* <Day> <Mon> <DD> <YYYY> …` and rpmbuild warns
    `bogus date in %changelog` when the weekday disagrees with the date. It is only a warning,
    so it does not fail a build -- which is exactly why it needs a check here: the v0.9.0 COPR
    build carried `Sat Sep 13 2026` for a Sunday, and the package shipped regardless.

    **The generator was never the problem, and that is the interesting part.**
    `render_packaging.prepend_changelog` derives the weekday with `strftime`, so an entry it
    writes is always right. But it is deliberately idempotent -- on finding an entry for the
    version already present it declines to add a second -- so the hand-written seed entry it
    skipped over kept its wrong weekday. The guard therefore has to read the committed file,
    not the rendered output, because that is where a human can still get it wrong.
    """
    problems = []
    rel = "packaging/copr/etr.spec"
    try:
        text = _read(root, rel)
    except FileNotFoundError:
        return [f"{rel}: missing"]

    # Anchored to the line start and requiring the full `* Day Mon DD YYYY` shape, so prose
    # containing an asterisk (or a `%description` bullet) is never mistaken for an entry.
    entry_re = re.compile(
        r"^\* (?P<dow>Mon|Tue|Wed|Thu|Fri|Sat|Sun) "
        r"(?P<mon>Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) "
        r"(?P<day>\d{2}) (?P<year>\d{4}) ",
        re.M,
    )
    found = 0
    for m in entry_re.finditer(text):
        found += 1
        try:
            actual = datetime.date(
                int(m.group("year")),
                MONTHS[m.group("mon")],
                int(m.group("day")),
            )
        except ValueError:
            problems.append(
                f"{rel}: changelog entry has an impossible date: "
                f"{m.group('mon')} {m.group('day')} {m.group('year')}"
            )
            continue
        expected = actual.strftime("%a")
        if expected != m.group("dow"):
            problems.append(
                f"{rel}: changelog entry '{m.group(0).strip()}' says {m.group('dow')} but "
                f"{actual.isoformat()} is a {expected} -- rpmbuild warns 'bogus date in "
                f"%changelog'. Hand-written entries are the only ones that can be wrong; "
                f"render_packaging.py derives the weekday."
            )
    if found == 0:
        problems.append(f"{rel}: no %changelog entries matched -- has the format changed?")
    return problems


def check_copr_project_text(meta: dict, root: Path = REPO_ROOT) -> list[str]:
    """The COPR project page's Markdown renders as prose, not as code blocks.

    COPR renders a line indented four or more spaces as a code block, so a paragraph that
    happens to be indented silently becomes a grey monospace box on the public project page.
    Fenced blocks are exempt, which is why the state machine below tracks them.
    """
    problems = []
    for key in ("description", "instructions"):
        rel = meta["copr"][key]
        try:
            text = _read(root, rel)
        except FileNotFoundError:
            problems.append(f"metadata.toml [copr] {key} points at {rel}, which does not exist")
            continue
        if not text.strip():
            problems.append(f"{rel}: empty")
        in_fence = False
        for n, line in enumerate(text.splitlines(), 1):
            if line.lstrip().startswith("```"):
                in_fence = not in_fence
                continue
            if in_fence or not line.strip():
                continue
            if line.startswith("    "):
                problems.append(
                    f"{rel}:{n}: indented 4+ spaces outside a fence -- COPR renders this as a "
                    f"code block: {line[:50]!r}"
                )
    return problems


def step_run_script(workflow_text: str, step_name: str) -> str:
    """The dedented `run: |` body of the workflow step called `step_name`.

    Read as text rather than through a YAML library, which `just check` cannot assume is
    installed. Raises CheckError when the step or its `run: |` block is missing, so a renamed
    step fails the check instead of being skipped.
    """
    lines = workflow_text.splitlines()
    name_re = re.compile(rf"^\s*-\s+name:\s*{re.escape(step_name)}\s*$")
    start = next((i for i, line in enumerate(lines) if name_re.match(line)), None)
    if start is None:
        raise CheckError(f"workflow has no step named {step_name!r}")
    for j in range(start + 1, len(lines)):
        if re.match(r"^\s*-\s+name:", lines[j]):
            break
        m = re.match(r"^(\s*)run:\s*\|\s*$", lines[j])
        if m:
            indent = len(m.group(1))
            body = []
            for line in lines[j + 1:]:
                if line.strip() and len(line) - len(line.lstrip()) <= indent:
                    break
                body.append(line)
            return textwrap.dedent("\n".join(body)) + "\n"
    raise CheckError(f"step {step_name!r} has no `run: |` block")


def creds_step_outcome(
    script: str, repo: str, *, creds: dict[str, str] | None = None
) -> tuple[int, str, str, bool]:
    """Run the credentials step's script the way Actions would, in a throwaway HOME.

    Returns (exit code, combined output, what it appended to $GITHUB_ENV, whether it wrote
    ~/.config/copr). The step is local only: it writes a config file and makes no network
    call, so running it for real is both safe and the only way to test what it DOES rather
    than what it says.
    """
    with tempfile.TemporaryDirectory() as home:
        github_env = os.path.join(home, "github_env")
        env = {
            "PATH": os.environ.get("PATH", ""),
            "HOME": home,
            "GITHUB_ENV": github_env,
            "GITHUB_REPOSITORY": repo,
        }
        if creds:
            env.update(creds)
        proc = subprocess.run(
            ["bash", "-c", script],
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        written = ""
        if os.path.isfile(github_env):
            with open(github_env, encoding="utf-8") as fh:
                written = fh.read()
        wrote_config = os.path.isfile(os.path.join(home, ".config", "copr"))
        return proc.returncode, proc.stdout + proc.stderr, written, wrote_config


def check_copr_creds_step(workflow_text: str) -> list[str]:
    """Problems with the COPR credentials guard; empty means both halves hold.

    A missing credential must be a RED check on the canonical repo and a quiet skip only on a
    fork. The guard used to skip everywhere, and rusticprofile, which carries the identical
    guard, ran green for weeks with its secrets never added, submitting nothing.
    """
    problems: list[str] = []
    script = step_run_script(workflow_text, CREDS_STEP)
    for forbidden in ("buildscm", "copr-cli modify"):
        if forbidden in script:
            problems.append(
                f"{CREDS_STEP!r} extraction leaked into a later step ({forbidden!r} present)"
            )
            return problems

    code, out, genv, _ = creds_step_outcome(script, CANONICAL_REPO, creds=None)
    if code == 0:
        problems.append(
            f"{CANONICAL_REPO} without credentials exits 0: a green run that rebuilds nothing"
        )
    if "::error::" not in out:
        problems.append(f"{CANONICAL_REPO} without credentials prints no ::error:: annotation")
    if "skip=true" in genv:
        problems.append(f"{CANONICAL_REPO} without credentials still marks the rebuild skipped")

    # Partial credentials (one secret empty) must also fail on the canonical repo.
    code, _, genv, _ = creds_step_outcome(
        script,
        CANONICAL_REPO,
        creds={"COPR_LOGIN": "login", "COPR_USERNAME": "user", "COPR_TOKEN": ""},
    )
    if code == 0 or "skip=true" in genv:
        problems.append(f"{CANONICAL_REPO} with an empty COPR_TOKEN did not fail")

    code, out, genv, _ = creds_step_outcome(script, "someone/etr", creds=None)
    if code != 0:
        problems.append(
            f"a fork without credentials fails (exit {code}); it must skip: {out.strip()}"
        )
    if "skip=true" not in genv:
        problems.append("a fork without credentials does not set skip=true")

    code, out, genv, wrote = creds_step_outcome(
        script,
        CANONICAL_REPO,
        creds={"COPR_LOGIN": "login", "COPR_USERNAME": "user", "COPR_TOKEN": "token"},
    )
    if code != 0 or not wrote or "skip=false" not in genv:
        problems.append(
            f"{CANONICAL_REPO} WITH credentials does not configure copr-cli "
            f"(exit {code}, config written: {wrote}, GITHUB_ENV {genv!r})"
        )
    return problems


def check_copr_workflow(root: Path = REPO_ROOT) -> list[str]:
    """Run `check_copr_creds_step` against `.github/workflows/copr.yml` when POSIX bash exists."""
    if os.name == "nt" or not shutil.which("bash"):
        return []
    rel = ".github/workflows/copr.yml"
    try:
        workflow_text = _read(root, rel)
    except FileNotFoundError:
        return [f"{rel}: missing"]
    return check_copr_creds_step(workflow_text)


def check_github_metadata(meta: dict) -> list[str]:
    """The About-box text obeys GitHub's limits, checked offline before any push."""
    problems = []
    gh = meta["github"]
    if len(gh["description"]) > 350:
        problems.append(f"[github] description is {len(gh['description'])} chars; GitHub caps 350")
    topics = gh["topics"]
    if len(topics) > 20:
        problems.append(f"[github] {len(topics)} topics; GitHub allows at most 20")
    for t in topics:
        if not re.fullmatch(r"[a-z0-9][a-z0-9-]*", t):
            problems.append(f"[github] topic {t!r} is not lowercase letters/digits/hyphens")
        if len(t) > 50:
            problems.append(f"[github] topic {t!r} is longer than 50 characters")
    return problems


def run_all(root: Path = REPO_ROOT) -> list[str]:
    meta = load_metadata(root)
    return [
        *check_sentinels(root),
        *check_short_summary(meta),
        *check_channels_agree(meta, root),
        *check_locked_not_dropped(root),
        *check_both_binaries(root),
        *check_spec_and_deb_payload(root),
        *check_aur_ships_extras(root),
        *check_changelog_dates(root),
        *check_copr_project_text(meta, root),
        *check_copr_workflow(root),
        *check_github_metadata(meta),
    ]


# --------------------------------------------------------------------------------------
# --sync-github
# --------------------------------------------------------------------------------------


def sync_github(meta: dict, *, dry_run: bool) -> int:
    """Push the About-box description and topics, then read them back.

    Reading back is the point: `gh repo edit` exits 0 on a request the API accepted and
    partially applied, and topics in particular are set as a whole list. Only a read proves
    the repository now says what metadata.toml says.
    """
    gh = meta["github"]
    repo = "l1a/etr"
    current = json.loads(
        subprocess.run(
            ["gh", "repo", "view", repo, "--json", "description,repositoryTopics"],
            capture_output=True,
            text=True,
            check=True,
        ).stdout
    )
    cur_desc = current.get("description") or ""
    cur_topics = sorted(
        t["name"] for t in (current.get("repositoryTopics") or [])
    )
    want_topics = sorted(gh["topics"])

    print(f"description  now: {cur_desc!r}")
    print(f"             want: {gh['description']!r}")
    print(f"topics       now: {cur_topics}")
    print(f"             want: {want_topics}")
    if cur_desc == gh["description"] and cur_topics == want_topics:
        print("GitHub metadata already matches packaging/metadata.toml")
        return 0
    if dry_run:
        print("--dry-run: nothing was changed")
        return 0

    cmd = ["gh", "repo", "edit", repo, "--description", gh["description"]]
    for t in gh["topics"]:
        cmd += ["--add-topic", t]
    for t in cur_topics:
        if t not in gh["topics"]:
            cmd += ["--remove-topic", t]
    subprocess.run(cmd, check=True)

    after = json.loads(
        subprocess.run(
            ["gh", "repo", "view", repo, "--json", "description,repositoryTopics"],
            capture_output=True,
            text=True,
            check=True,
        ).stdout
    )
    ok = (after.get("description") or "") == gh["description"] and sorted(
        t["name"] for t in (after.get("repositoryTopics") or [])
    ) == want_topics
    if not ok:
        print("error: GitHub does not match metadata.toml after the edit", file=sys.stderr)
        return 1
    print("GitHub description and topics synced and verified")
    return 0


# --------------------------------------------------------------------------------------
# Self-test
# --------------------------------------------------------------------------------------


def _self_test() -> int:
    import tempfile

    failures: list[str] = []

    def check(name: str, cond: bool, detail: str = "") -> None:
        if not cond:
            failures.append(f"{name}: {detail}")

    meta = load_metadata()

    # Positive: the live tree passes. If this fails the tree is genuinely wrong, and the
    # message says which guard.
    live = run_all()
    check("live tree clean", not live, "; ".join(live))

    # Negative controls. Each mutates a COPY of the real metadata or a fake tree, so the
    # guard is watched FAILING -- a check never seen to fail is not known to work.
    bad = dict(meta)
    bad["short_summary"] = "A reconnecting remote shell"
    check("short_summary article rejected", bool(check_short_summary(bad)), "leading article allowed")
    bad["short_summary"] = "Reconnecting remote shell over QUIC."
    check("short_summary full stop rejected", bool(check_short_summary(bad)), "trailing stop allowed")
    bad["short_summary"] = "etr reconnecting shell"
    check("short_summary own name rejected", bool(check_short_summary(bad)), "formula name allowed")
    bad["short_summary"] = "x" * 81
    check("short_summary length rejected", bool(check_short_summary(bad)), "81 chars allowed")

    bad = dict(meta)
    bad["summary"] = "something else entirely"
    check("summary drift caught", bool(check_channels_agree(bad)), "a drifted summary passed")
    bad = dict(meta)
    bad["license"] = "MIT"
    check("licence drift caught", bool(check_channels_agree(bad)), "a drifted licence passed")

    # Mutate copies of packaging/deb/*, packaging/copr/etr.spec, and scripts/build_deb.py
    # so every new parity/payload guard is watched failing individually.
    with tempfile.TemporaryDirectory() as td:
        fake = Path(td)
        for rel in (
            "Cargo.toml",
            "packaging/aur/PKGBUILD.in",
            "packaging/aur/SRCINFO.in",
            "packaging/copr/etr.spec",
            "packaging/deb/control.in",
            "packaging/deb/copyright",
            "packaging/homebrew/etr.rb",
            "packaging/scoop/etr.json",
            "scripts/build_deb.py",
        ):
            dst = fake / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_text(_read(REPO_ROOT, rel), encoding="utf-8")

        check("channels positive control", not check_channels_agree(meta, fake))
        ctrl_path = fake / "packaging/deb/control.in"
        orig_ctrl = ctrl_path.read_text(encoding="utf-8")
        ctrl_path.write_text(
            orig_ctrl.replace(meta["short_summary"], "Some other summary"), encoding="utf-8"
        )
        check(
            "deb control summary drift caught",
            any("control.in Description:" in p for p in check_channels_agree(meta, fake)),
        )
        ctrl_path.write_text(orig_ctrl, encoding="utf-8")

        copy_path = fake / "packaging/deb/copyright"
        orig_copy = copy_path.read_text(encoding="utf-8")
        copy_path.write_text(
            orig_copy.replace(f"License: {meta['license']}", "License: MIT"), encoding="utf-8"
        )
        check(
            "deb copyright licence drift caught",
            any("deb copyright License:" in p for p in check_channels_agree(meta, fake)),
        )
        copy_path.write_text(orig_copy, encoding="utf-8")

        check("spec and deb payload positive control", not check_spec_and_deb_payload(fake))

        spec_path = fake / "packaging/copr/etr.spec"
        orig_spec = spec_path.read_text(encoding="utf-8")
        spec_path.write_text(
            orig_spec.replace("%doc %{_pkgdocdir}/README.md", "%doc README.md"), encoding="utf-8"
        )
        check(
            "bare %doc README.md caught",
            any("wipes %{_pkgdocdir}" in p for p in check_spec_and_deb_payload(fake)),
        )
        spec_path.write_text(
            orig_spec.replace("50etrs-completions.nu", "removed"), encoding="utf-8"
        )
        check(
            "spec missing nushell completion caught",
            any("etrs nushell completion" in p for p in check_spec_and_deb_payload(fake)),
        )
        spec_path.write_text(
            orig_spec.replace("256x256/apps/etr.png", "removed"), encoding="utf-8"
        )
        check(
            "spec missing icon caught",
            any("256x256 hicolor icon" in p for p in check_spec_and_deb_payload(fake)),
        )
        spec_path.write_text(orig_spec, encoding="utf-8")

        deb_path = fake / "scripts/build_deb.py"
        orig_deb = deb_path.read_text(encoding="utf-8")
        deb_path.write_text(
            orig_deb.replace("usr/share/zsh/vendor-completions", "usr/share/zsh/site-functions"),
            encoding="utf-8",
        )
        probs = check_spec_and_deb_payload(fake)
        check("deb site-functions regression caught", any("site-functions" in p for p in probs))
        deb_path.write_text(orig_deb.replace("256x256/apps/etr.png", "removed"), encoding="utf-8")
        check(
            "deb missing icon caught",
            any("256x256 hicolor icon" in p for p in check_spec_and_deb_payload(fake)),
        )
        deb_path.write_text(orig_deb, encoding="utf-8")

    bad = dict(meta)
    bad["github"] = dict(meta["github"], description="x" * 351)
    check("github description length", bool(check_github_metadata(bad)), "351 chars allowed")
    bad["github"] = dict(meta["github"], topics=["Not-Lower"])
    check("github topic case", bool(check_github_metadata(bad)), "uppercase topic allowed")
    bad["github"] = dict(meta["github"], topics=[f"t{i}" for i in range(21)])
    check("github topic count", bool(check_github_metadata(bad)), "21 topics allowed")

    # A template that lost its sentinel must be reported. Built as a throwaway tree rather
    # than by editing the real one.
    with tempfile.TemporaryDirectory() as td:
        fake = Path(td)
        for rel in REQUIRED_SENTINELS:
            p = fake / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text("pkgver=0.1.2\n", encoding="utf-8")
        problems = check_sentinels(fake)
        check(
            "sentinel loss caught",
            len(problems) >= len(REQUIRED_SENTINELS),
            f"only {len(problems)} problems for {len(REQUIRED_SENTINELS)} gutted templates",
        )
        # And a missing file must be reported rather than crashing the run.
        (fake / "packaging/copr/etr.spec").unlink()
        check("missing template caught", any("missing" in p for p in check_sentinels(fake)))

    # The changelog weekday guard, watched failing on the exact defect it was written for.
    # v0.9.0 really did ship `Sat Sep 13 2026` for a Sunday, and rpmbuild only warned.
    with tempfile.TemporaryDirectory() as td:
        fake = Path(td)
        (fake / "packaging/copr").mkdir(parents=True)
        spec = fake / "packaging/copr/etr.spec"

        spec.write_text(
            "%changelog\n* Sun Sep 13 2026 X <x@y> - 0.9.0-1\n- ok\n", encoding="utf-8"
        )
        check("changelog correct weekday passes", not check_changelog_dates(fake),
              f"a correct entry was flagged: {check_changelog_dates(fake)}")

        spec.write_text(
            "%changelog\n* Sat Sep 13 2026 X <x@y> - 0.9.0-1\n- the v0.9.0 defect\n",
            encoding="utf-8",
        )
        problems = check_changelog_dates(fake)
        check("changelog wrong weekday caught", len(problems) == 1, f"got {problems}")

        # An impossible date must be reported rather than crash the whole run.
        spec.write_text("%changelog\n* Mon Feb 30 2026 X <x@y> - 1.0-1\n- nope\n", encoding="utf-8")
        check("changelog impossible date caught", bool(check_changelog_dates(fake)))

        # Prose containing an asterisk is not a changelog entry and must not be parsed as one.
        spec.write_text(
            "%description\n* a bulleted line\n\n%changelog\n* Sun Sep 13 2026 X <x@y> - 1.0-1\n",
            encoding="utf-8",
        )
        check("changelog ignores prose asterisks", not check_changelog_dates(fake),
              f"prose was parsed as an entry: {check_changelog_dates(fake)}")

        # A file with no entries at all is a format change, not a pass.
        spec.write_text("Name: etr\n", encoding="utf-8")
        check("changelog absence caught", bool(check_changelog_dates(fake)))

    # The COPR indent trap, in both directions.
    with tempfile.TemporaryDirectory() as td:
        fake = Path(td)
        (fake / "packaging/copr").mkdir(parents=True)
        m = {"copr": {"description": "packaging/copr/d.md", "instructions": "packaging/copr/i.md"}}
        (fake / "packaging/copr/d.md").write_text("fine prose\n", encoding="utf-8")
        (fake / "packaging/copr/i.md").write_text("    indented prose\n", encoding="utf-8")
        problems = check_copr_project_text(m, fake)
        check("copr indent caught", len(problems) == 1, f"expected 1 problem, got {problems}")
        # A fenced code block is legitimate and must NOT be reported.
        (fake / "packaging/copr/i.md").write_text(
            "prose\n\n```\n    deeply indented code\n```\n", encoding="utf-8"
        )
        check("copr fence exempt", not check_copr_project_text(m, fake), "fenced code flagged")

    # The AUR extras guard, watched failing on each way it can be defeated. Mutations are made
    # on a COPY of the real files, so every control runs against the text actually shipped
    # rather than a hand-written stand-in that could drift from it.
    real_pkgbuild = _read(REPO_ROOT, "packaging/aur/PKGBUILD.in")
    real_workflow = _read(REPO_ROOT, ".github/workflows/release.yml")

    def _extras_tree(td: str, *, pkgbuild: str, workflow: str) -> Path:
        fake = Path(td)
        (fake / "packaging/aur").mkdir(parents=True)
        (fake / ".github/workflows").mkdir(parents=True)
        (fake / "packaging/aur/PKGBUILD.in").write_text(pkgbuild, encoding="utf-8")
        (fake / ".github/workflows/release.yml").write_text(workflow, encoding="utf-8")
        return fake

    with tempfile.TemporaryDirectory() as td:
        fake = _extras_tree(td, pkgbuild=real_pkgbuild, workflow=real_workflow)
        check("extras positive control", not check_aur_ships_extras(fake),
              f"the real files were flagged: {check_aur_ships_extras(fake)}")

    # One dropped completion must be named by its destination, not merely counted. This is the
    # exact state the package was in before v0.10.2, one file at a time.
    with tempfile.TemporaryDirectory() as td:
        gutted = real_pkgbuild.replace(
            '    install -Dm644 "${srcdir}/completions/zsh/_etrs"      '
            '"${pkgdir}/usr/share/zsh/site-functions/_etrs"\n',
            "",
        )
        check("extras mutation applied", gutted != real_pkgbuild, "the zsh line no longer matches")
        fake = _extras_tree(td, pkgbuild=gutted, workflow=real_workflow)
        problems = check_aur_ships_extras(fake)
        check("extras dropped completion caught",
              any("/usr/share/zsh/site-functions/_etrs" in p for p in problems),
              f"got {problems}")

    # A man page dropped the same way.
    with tempfile.TemporaryDirectory() as td:
        gutted = real_pkgbuild.replace(
            '    install -Dm644 "${srcdir}/man/etrs.1" "${pkgdir}/usr/share/man/man1/etrs.1"\n', ""
        )
        check("extras man mutation applied", gutted != real_pkgbuild, "the man line no longer matches")
        fake = _extras_tree(td, pkgbuild=gutted, workflow=real_workflow)
        check("extras dropped man page caught",
              any("/usr/share/man/man1/etrs.1" in p for p in check_aur_ships_extras(fake)))

    # Regressing to running the downloaded binary must be refused, however plausible it looks.
    with tempfile.TemporaryDirectory() as td:
        regressed = real_pkgbuild.replace(
            '    install -Dm644 "${srcdir}/completions/bash/etr"       '
            '"${pkgdir}/usr/share/bash-completion/completions/etr"',
            '    "${pkgdir}/usr/bin/etr" --completions bash '
            '> "${pkgdir}/usr/share/bash-completion/completions/etr"',
        )
        check("extras regression mutation applied", regressed != real_pkgbuild)
        fake = _extras_tree(td, pkgbuild=regressed, workflow=real_workflow)
        check("extras binary execution caught",
              any("run a downloaded binary" in p for p in check_aur_ships_extras(fake)),
              f"got {check_aur_ships_extras(fake)}")

    # Losing the cross-architecture comparison makes one shipped copy unproven.
    with tempfile.TemporaryDirectory() as td:
        undiffed = real_workflow.replace("diff -r", "true #", 1)
        check("extras diff mutation applied", "diff -r" not in undiffed,
              "release.yml still contains a `diff -r`")
        fake = _extras_tree(td, pkgbuild=real_pkgbuild, workflow=undiffed)
        check("extras missing arch comparison caught",
              any("compares the two architectures" in p for p in check_aur_ships_extras(fake)))

    # And losing the `release-*` filter would publish the raw completions as loose assets.
    with tempfile.TemporaryDirectory() as td:
        unfiltered = real_workflow.replace("          pattern: release-*\n", "")
        check("extras pattern mutation applied", unfiltered != real_workflow)
        fake = _extras_tree(td, pkgbuild=real_pkgbuild, workflow=unfiltered)
        check("extras unfiltered download caught",
              any("release-*" in p for p in check_aur_ships_extras(fake)))

    # --- the copr.yml credentials guard, EXECUTED rather than read ------------------------
    # Needs a POSIX bash. On Windows `bash` may resolve to WSL's launcher, which would run
    # the step somewhere else entirely, so say so rather than pass silently.
    if os.name == "nt" or not shutil.which("bash"):
        print("packaging_check.py: credentials-guard checks skipped (no POSIX bash here)")
    else:
        live_copr_wf = _read(REPO_ROOT, ".github/workflows/copr.yml")
        live_copr_problems = check_copr_creds_step(live_copr_wf)
        check("live copr.yml credentials guard", not live_copr_problems, f"got {live_copr_problems}")

        # The old guard, which skipped on every repo. It must be caught, and caught for the
        # canonical-repo reason: a fork skipping is correct and must not be what fires.
        old_guard = textwrap.dedent("""\
            jobs:
              copr:
                steps:
                  - name: Configure copr-cli
                    run: |
                      set -euo pipefail
                      if [ -z "${COPR_LOGIN:-}" ] || [ -z "${COPR_TOKEN:-}" ] || [ -z "${COPR_USERNAME:-}" ]; then
                        echo "::notice::COPR credentials not configured; skipping the rebuild"
                        echo "skip=true" >> "$GITHUB_ENV"
                        exit 0
                      fi
                      mkdir -p ~/.config
                      echo "[copr-cli]" > ~/.config/copr
                      echo "skip=false" >> "$GITHUB_ENV"

                  - name: Next step
                    run: |
                      echo "must not be read as part of the step above (copr-cli modify / buildscm)"
            """)
        probs = check_copr_creds_step(old_guard)
        check(
            "skip-everywhere guard detected",
            any("exits 0" in p for p in probs),
            f"got {probs}",
        )
        check(
            "a fork skipping is not what fires",
            not any("fork" in p for p in probs),
            f"got {probs}",
        )
        extracted = step_run_script(old_guard, CREDS_STEP)
        check(
            "the step body stops at the next step",
            "must not be read" not in extracted and "buildscm" not in extracted,
            extracted,
        )
        try:
            step_run_script(old_guard, "No such step")
            check("missing step raises", False, "step_run_script accepted a missing step")
        except CheckError:
            pass

    if failures:
        for f in failures:
            print(f"  FAIL {f}", file=sys.stderr)
        print(f"packaging_check.py self-test FAILED ({len(failures)})", file=sys.stderr)
        return 1
    print(f"packaging_check.py self-test passed (template v{TEMPLATE_VERSION})")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--self-test", action="store_true", help="run built-in tests and exit")
    ap.add_argument(
        "--sync-github",
        action="store_true",
        help="push the About-box description and topics from metadata.toml, then verify",
    )
    ap.add_argument("--dry-run", action="store_true", help="with --sync-github: show, change nothing")
    args = ap.parse_args()

    if args.self_test:
        return _self_test()

    try:
        meta = load_metadata()
        if args.sync_github:
            # Never push text that fails the offline guards.
            problems = run_all()
            if problems:
                for p in problems:
                    print(f"  {p}", file=sys.stderr)
                print("refusing to sync GitHub while packaging checks fail", file=sys.stderr)
                return 1
            return sync_github(meta, dry_run=args.dry_run)
        problems = run_all()
    except (CheckError, FileNotFoundError, KeyError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    if problems:
        for p in problems:
            print(f"  {p}", file=sys.stderr)
        print(f"packaging checks FAILED ({len(problems)})", file=sys.stderr)
        return 1
    print("packaging: templates intact, every channel agrees with metadata.toml")
    return 0


if __name__ == "__main__":
    sys.exit(main())
