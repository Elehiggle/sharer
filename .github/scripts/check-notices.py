"""Check that THIRD-PARTY-NOTICES.txt names every crate whose license asks for that.

Run it in the root of the repository. A crate needs an entry if it is compiled into ShareR on some
system and is not available under a license that the notices cover for all crates together. It also
needs one if a file of it has a license of its own that asks for a notice.
"""

import json
import re
import subprocess
import sys
from pathlib import Path

NOTICES = Path("THIRD-PARTY-NOTICES.txt")

TARGETS = [
    "x86_64-unknown-linux-gnu",
    "x86_64-pc-windows-msvc",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
]

# The notices have the texts of the first two. The others ask for nothing beside a program.
COVERED = {
    "MIT",
    "Apache-2.0",
    "0BSD",
    "BSL-1.0",
    "CC0-1.0",
    "MIT-0",
    "Unlicense",
    "Zlib",
}

# What files say that came from elsewhere, under a license that asks for a notice.
FOREIGN = re.compile(
    rb"BSD-style license|Redistribution and use in source and binary forms", re.IGNORECASE
)

SOURCES = {".rs", ".c", ".cc", ".cpp", ".h", ".m", ".asm", ".S", ".hlsl"}

# Crates with such files that need no entry in a list of crates.
CHECKED = {
    "freetype-sys": "the checksums are compiled only to debug FreeType",
    "libsqlite3-sys": "SQLCipher is not compiled",
    "sharer": "its folder also has what others were built from",
    "ultrahdr-sys": "section 5 names what it contains",
}


def is_covered(expression):
    """Whether an SPDX expression leaves a choice that needs no entry."""
    tokens = re.findall(r"[()/]|[A-Za-z0-9.+-]+", expression)

    def alternatives():
        covered = requirements()

        while tokens and tokens[0] in ("OR", "/"):
            tokens.pop(0)
            covered = requirements() or covered

        return covered

    def requirements():
        covered = license_or_group()

        while tokens and tokens[0] == "AND":
            tokens.pop(0)
            covered = license_or_group() and covered

        return covered

    def license_or_group():
        token = tokens.pop(0)

        if token == "(":
            covered = alternatives()
            tokens.pop(0)

            return covered

        # An exception only takes conditions away.
        if tokens and tokens[0] == "WITH":
            del tokens[:2]

        return token in COVERED

    return bool(tokens) and alternatives()


def compiled_crates():
    """Give name, version and license of everything that a desktop build contains somewhere."""
    command = ["cargo", "tree", "--locked", "--features", "desktop"]
    command += [f"--target={target}" for target in TARGETS]
    command += ["--edges", "normal,no-proc-macro", "--prefix", "none", "--format", "{p}|{l}"]
    tree = subprocess.run(command, check=True, stdout=subprocess.PIPE, text=True).stdout

    for line in tree.splitlines():
        package, separator, expression = line.partition("|")

        if separator:
            name, version = package.split()[:2]

            yield name, version.removeprefix("v"), expression.removesuffix("(*)").strip()


def source_folders():
    """Give the folder of every crate of a desktop build by its name and version."""
    command = ["cargo", "metadata", "--locked", "--features", "desktop"]
    command += ["--format-version", "1"]
    metadata = subprocess.run(command, check=True, stdout=subprocess.PIPE).stdout

    return {
        (package["name"], package["version"]): Path(package["manifest_path"]).parent
        for package in json.loads(metadata)["packages"]
    }


def foreign_file(folder):
    """Find a file that is not under the license that the crate states."""
    for path in sorted(folder.rglob("*")):
        parts = path.relative_to(folder).parts

        if path.suffix in SOURCES and not {"tests", "examples", "benches"}.intersection(parts):
            if FOREIGN.search(path.read_bytes()):
                return Path(*parts)

    return None


def named_crates(notices):
    """Read the lists that begin with "Crates:" and hold nothing but names."""
    lists = re.findall(r"^Crates: ([\w, \n-]+?)\n\n", notices, re.MULTILINE)

    return {name for names in lists for name in re.split(r",\s*", names)}


def main():
    named = named_crates(NOTICES.read_text(encoding="utf-8"))
    locked = set(re.findall(r'^name = "(.+)"$', Path("Cargo.lock").read_text(), re.MULTILINE))
    folders = source_folders()
    faults = []

    for name, version, expression in sorted(set(compiled_crates())):
        if name in named:
            continue

        if not is_covered(expression):
            faults.append(
                f"{NOTICES} does not name {name}, which is under {expression or 'no license'}"
            )
        # Where the license leaves a choice, the files repeat the part that nobody has to choose.
        elif name not in CHECKED and "BSD" not in expression:
            path = foreign_file(folders[name, version])

            if path:
                faults.append(f"{NOTICES} does not name {name}, which has another license in {path}")

    faults += [
        f"{NOTICES} names {name}, which is not in Cargo.lock" for name in sorted(named - locked)
    ]

    if faults:
        sys.exit("\n".join(faults))


if __name__ == "__main__":
    main()
