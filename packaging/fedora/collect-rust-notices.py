#!/usr/bin/python3
"""Collect exact vendored notice payloads; do not infer license clearance."""
import argparse
import hashlib
import json
import shutil
import tomllib
from pathlib import Path

PREFIXES = ("license", "licence", "copying", "copyright", "notice", "authors", "patents")
ASN1_REVISION = "a20e5f7319c896737ad0f2557037817b91ad854f"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--require-reviewed-inputs", action="store_true")
    args = parser.parse_args()
    root = Path.cwd()
    vendored = root / "vendor"
    bundle = root / "THIRD-PARTY-RUST"
    bundle.mkdir()
    lock = tomllib.loads((root / "Cargo.lock").read_text())
    expected = {(p["name"], p["version"]) for p in lock["package"] if "source" in p}
    covered = set()
    unresolved = []
    rows = []
    for crate in sorted(vendored.iterdir()):
        pkg = tomllib.loads((crate / "Cargo.toml").read_text())["package"]
        key = (pkg["name"], pkg["version"])
        if key in covered:
            raise ValueError(f"duplicate vendored package: {key}")
        paths = {p.relative_to(crate) for p in crate.rglob("*")
                 if p.is_file() and p.name.lower().startswith(PREFIXES)}
        missing_declared = False
        stated = pkg.get("license-file")
        if stated:
            rel = Path(stated)
            if rel.is_absolute() or ".." in rel.parts or not (crate / rel).is_file():
                missing_declared = True
            else:
                paths.add(rel)
        files = {}
        dest = bundle / crate.name
        for rel in sorted(paths):
            resolved = (crate / rel).resolve(strict=True)
            if not resolved.is_relative_to(crate.resolve()):
                raise ValueError(f"notice points outside its vendored crate: {key} / {rel}")
            output = dest / rel
            output.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(resolved, output)
            files[rel.as_posix()] = hashlib.sha256(output.read_bytes()).hexdigest()
        fallback = None
        if not files and key == ("asn1-rs-impl", "0.2.0"):
            vcs = json.loads((crate / ".cargo_vcs_info.json").read_text())
            if vcs.get("git", {}).get("sha1") != ASN1_REVISION or vcs.get("path_in_vcs") != "impl":
                raise ValueError("asn1-rs-impl fallback no longer matches the vendored revision")
            fallback = f"https://github.com/rusticata/asn1-rs/tree/{ASN1_REVISION}"
            dest.mkdir()
            for name in ("LICENSE-MIT", "LICENSE-APACHE"):
                output = dest / name
                shutil.copyfile(root / "packaging/fedora/upstream-notices/asn1-rs-impl-0.2.0" / name, output)
                files[name] = hashlib.sha256(output.read_bytes()).hexdigest()
        if not files or missing_declared:
            unresolved.append(f"{key[0]}@{key[1]}")
        covered.add(key)
        rows.append({"vendor_directory": crate.name, "name": key[0], "version": key[1],
                     "declared_license": pkg.get("license"), "repository": pkg.get("repository"),
                     "upstream_texts_from": fallback, "declared_notice_missing": missing_declared,
                     "notice_sha256": files})

    if covered != expected:
        raise ValueError(f"vendored package inventory differs from lock: {sorted(covered ^ expected)}")
    (bundle / "inventory.json").write_text(json.dumps({
        "scope": "Vendored Rust sources only; file presence is not a license clearance decision.",
        "cargo_lock_sha256": hashlib.sha256((root / "Cargo.lock").read_bytes()).hexdigest(),
        "packages": rows, "needs_notice_review": unresolved,
    }, indent=2, sort_keys=True) + "\n")
    print(f"Rust notice inventory: {len(rows)} packages, {len(unresolved)} without recognized texts")
    for name in unresolved:
        print(f"RPM_NOTICE_NEEDS_REVIEW {name}")
    if args.require_reviewed_inputs and unresolved:
        raise SystemExit("Public package blocked: resolve missing vendored notices before redistribution.")


if __name__ == "__main__":
    main()
