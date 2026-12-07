#!/usr/bin/bash
set -euo pipefail
umask 022

if [[ $# != 2 || ( "$1" != --ci-smoke && "$1" != --distribute ) ]]; then
    echo 'Usage: bash packaging/fedora/build-alpha.sh --ci-smoke|--distribute OUTPUT_DIRECTORY' >&2
    exit 2
fi

build_mode=$1
top=$(realpath -m "$2")
repo=$(git rev-parse --show-toplevel)
full_revision=$(git -C "$repo" rev-parse HEAD)
short_revision=${full_revision:0:12}
mkdir -p "$top/output"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
source="$work/aphelion-source"
rpm="$work/rpmbuild"
mkdir -p "$source" "$rpm/SOURCES" "$rpm/RPMS" "$rpm/SRPMS"
git -C "$repo" archive "$full_revision" | tar -xf - -C "$source"
cd "$source"

if [[ "$build_mode" == --distribute ]]; then
    # Never substitute an unreviewed license or regenerate a release lockfile.
    for required in LICENSE packaging/fedora/license.spdx packaging/fedora/REDISTRIBUTION.md packaging/fedora/ALPHA-VALIDATION.md Cargo.lock; do
        if [[ ! -s "$required" ]]; then
            printf 'Fedora alpha is blocked: %s must be committed first. See packaging/fedora/README.md.\n' "$required" >&2
            exit 1
        fi
    done
    license=$(cat packaging/fedora/license.spdx)
    license_re='^[A-Za-z0-9.+() -]+$'
    # Protect the generated spec; this check does not replace license review.
    if [[ ! "$license" =~ $license_re || "$license" == *Unreviewed-CI-Only* ]]; then
        echo 'packaging/fedora/license.spdx must contain one approved SPDX expression' >&2
        exit 1
    fi
    distributable=1
    channel=alpha1
else
    # This marker identifies an unreviewed build and does not grant a license.
    license=LicenseRef-Aphelion-Unreviewed-CI-Only
    distributable=0
    channel=dev
    if [[ ! -f Cargo.lock ]]; then
        cargo generate-lockfile
    fi
fi
printf '%s\n' "$full_revision" > SOURCE-REVISION

mkdir -p .cargo
if [[ -e .cargo/config.toml || -e .cargo/config ]]; then
    echo 'Vendor setup would replace a repository Cargo configuration; review it first' >&2
    exit 1
fi
cargo vendor --locked vendor > .cargo/config.toml
notice_args=()
if [[ "$distributable" == 1 ]]; then notice_args+=(--require-reviewed-inputs); fi
python3 packaging/fedora/collect-rust-notices.py "${notice_args[@]}"
SOURCE_DATE_EPOCH=$(git -C "$repo" show -s --format=%ct "$full_revision")
export SOURCE_DATE_EPOCH
tar --sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner \
    -C "$work" -cf - aphelion-source | gzip -n > "$rpm/SOURCES/aphelion-source.tar.gz"

# Render metadata into the spec so the SRPM can be rebuilt independently.
sed -e "s/@APHELION_CHANNEL@/$channel/g" -e "s/@APHELION_REVISION@/$short_revision/g" \
    -e "s/@APHELION_LICENSE@/$license/g" \
    -e "s/@APHELION_DISTRIBUTABLE@/$distributable/g" \
    packaging/fedora/aphelion.spec > "$work/aphelion.spec"
rpmbuild -ba --target x86_64 --define "_topdir $rpm" "$work/aphelion.spec"

shopt -s nullglob
bin=("$rpm/RPMS/x86_64"/aphelion-[0-9]*.rpm)
src=("$rpm/SRPMS"/aphelion-*.src.rpm)
if [[ ${#bin[@]} != 1 || ${#src[@]} != 1 ]]; then
    echo 'Expected exactly one Aphelion binary RPM and one source RPM' >&2
    exit 1
fi
install -m0644 "${bin[0]}" "${src[0]}" SOURCE-REVISION "$top/output/"
