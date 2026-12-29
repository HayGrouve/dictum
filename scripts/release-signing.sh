#!/bin/sh
# Signs releases with a key that only you have. The whole story, with backups and lost keys, is in
# docs/SIGNING.md.
#   scripts/release-signing.sh new-key KEY-FILE            create a key (asks for a password)
#   scripts/release-signing.sh download VERSION FOLDER     get the files of a release, draft or not
#   scripts/release-signing.sh sign KEY-FILE VERSION FOLDER    sign them
#   scripts/release-signing.sh publish VERSION FOLDER      upload the signatures and publish
#
# Needs minisign (Ubuntu and WSL: sudo apt install minisign; macOS: brew install minisign), git, and
# to download and publish gh, signed in (gh auth login). Run it on your own computer only, never in CI.
set -eu

repository=HayGrouve/dictum
files="dictum-windows-x64.zip dictum-macos-arm64.zip"
root=$(dirname "$0")/..
keys=crates/dictum/assets/update-keys.txt

fail() {
    echo "$*" >&2
    exit 1
}

usage() {
    sed -n '4,7s/^# *//p' "$0" >&2
    exit 2
}

need() {
    command -v "$1" >/dev/null || fail "$1 is not installed; see the top of $0"
}

confirm() {
    printf '%s Type yes to go on: ' "$1"
    read -r answer
    [ "$answer" = yes ] || fail "stopped"
}

# "v1.2.3" or "1.2.3" as "1.2.3".
version_of() {
    version=${1#v}
    echo "$version" | grep -Eqx '(0|[1-9][0-9]*)(\.(0|[1-9][0-9]*)){2}' || fail "\"$1\" is not a version like 0.11.0"
    echo "$version"
}

# Makes the folder $1. It is taken away again if it is still empty when the script ends.
make_folder() {
    made=$1
    first_made=$1
    while [ ! -e "$(dirname "$first_made")" ]; do first_made=$(dirname "$first_made"); done
    trap remove_empty EXIT
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM
    mkdir -p "$made"
}

# Only folders that this script made, and rmdir only takes empty ones.
remove_empty() {
    while rmdir "$made" 2>/dev/null && [ "$made" != "$first_made" ]; do made=$(dirname "$made"); done
}

sha256() {
    if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d ' ' -f 1
}

# The keys in a list like assets/update-keys.txt, as signature.rs reads them.
public_keys() {
    sed 's/^[[:space:]]*//; s/[[:space:]]*$//; /^#/d; /^$/d'
}

# The keys built into the release tagged $1, as GitHub has it. Whatever is checked out here may be
# older or newer. Nothing if that version has no list of keys, or an empty one.
keys_of() {
    git -C "$root" fetch --quiet origin "refs/tags/$1:refs/tags/$1" ||
        fail "cannot get the tag $1 from GitHub, to see which keys it has built in"
    git -C "$root" cat-file -e "$1:$keys" 2>/dev/null || return 0
    git -C "$root" show "$1:$keys" | public_keys
}

# Sets $built_in to the keys built into the version to sign.
get_built_in() {
    built_in=$(keys_of "v$version")
    [ -n "$built_in" ] || fail "there is no public key in $keys of v$version"
}

# What signature.rs expects in the trusted comment.
comment() {
    echo "dictum v$version $1"
}

# Whether $file in $folder is signed as $version with one of the keys $1.
signed_with() {
    for public in $1; do
        if signed=$(minisign -V -H -Q -P "$public" -x "$folder/$file.minisig" -m "$folder/$file" 2>/dev/null) &&
            [ "$signed" = "$(comment "$file")" ]; then
            return 0
        fi
    done
    return 1
}

# Checks every signature in $folder like Dictum will, with the keys $built_in.
verify() {
    for file in $files; do
        [ -f "$folder/$file" ] && [ -f "$folder/$file.minisig" ] || fail "$file or its signature is missing in $folder"
        signed_with "$built_in" ||
            fail "$file is not signed as Dictum $version with a key that v$version lists in $keys"
        echo "good signature: $file, $version"
    done
}

# Checks them with the keys built into the release before this one: that is what the people who will
# update have, and it knows no key that was added since.
verify_for_previous() {
    previous=$(gh release list --repo "$repository" --limit 50 --exclude-drafts --exclude-pre-releases \
        --json tagName --jq "[.[].tagName | select(. != \"v$version\")][0] // empty")
    [ -n "$previous" ] || return 0
    known=$(keys_of "$previous")
    # One without keys takes the update as it is.
    [ -n "$known" ] || return 0
    for file in $files; do
        signed_with "$known" || fail "Not published: $file is signed with a key that Dictum $previous doesn't know, so
everybody who has that version would refuse this update.
Sign it again with a key that $previous has built in. A new key can only sign once a release that
lists it, signed with an old key, is out: see \"Replacing a key\" in docs/SIGNING.md."
    done
    echo "Dictum $previous accepts these signatures"
}

new_key() {
    key=$1
    need minisign
    [ ! -e "$key" ] && [ ! -e "$key.pub" ] || fail "$key or $key.pub already exists; not replacing it"
    folder=$(dirname "$key")
    [ -d "$folder" ] || make_folder "$folder"
    if git -C "$folder" rev-parse --git-dir >/dev/null 2>&1; then
        fail "$key would be inside a Git repository; keep the key somewhere else"
    fi
    echo "Choose a long password: with the key file and its password, anybody can sign updates."
    # Since version 2, minisign makes another kind of key unless told otherwise.
    case $(minisign -v 2>&1) in
        "minisign 0."*) ed25519= ;;
        *) ed25519=-E ;;
    esac
    (umask 077 && minisign -G $ed25519 -s "$key" -p "$key.pub")
    public=$(sed -n 2p "$key.pub")
    case $public in
        RW*) ;;
        *) fail "that is not an Ed25519 key; is this minisign too old or too new?" ;;
    esac
    cat <<EOF

The secret key is in $key. Back it up now, and never put it on GitHub (docs/SIGNING.md).
The public key, for a line of its own in crates/dictum/assets/update-keys.txt:

$public
EOF
}

download() {
    need gh
    [ ! -e "$folder" ] || fail "$folder already exists; choose another folder, or delete it first"
    make_folder "$folder"
    for file in $files; do
        gh release download "v$version" --repo "$repository" --pattern "$file" --dir "$folder"
    done
    echo "The files of Dictum $version are in $folder."
}

sign() {
    key=$1
    need minisign
    need git
    [ -f "$key" ] || fail "there is no key at $key"
    for file in $files; do
        [ -f "$folder/$file" ] || fail "$file is missing in $folder"
        echo "$(sha256 "$folder/$file")  $file"
    done
    # Before the password: without the tag there is nothing to check the signatures with.
    get_built_in
    echo
    echo "Your signature makes every Dictum trust these files. Sign only a release that you tagged"
    echo "yourself just now, and whose changes you know. The checksums above must be the ones that the"
    echo "tag's CI run shows in the job \"Publish release\"."
    confirm "Sign them as Dictum $version?"
    for file in $files; do
        rm -f "$folder/$file.minisig"
        minisign -S -s "$key" -x "$folder/$file.minisig" -t "$(comment "$file")" \
            -c "signature of Dictum $version" -m "$folder/$file"
    done
    verify
}

publish() {
    need minisign
    need gh
    need git
    get_built_in
    verify
    verify_for_previous
    # Exactly what was signed must be what people will download.
    for file in $files; do
        online=$(gh release view "v$version" --repo "$repository" --json assets \
            --jq ".assets[] | select(.name == \"$file\") | .digest")
        [ "$online" = "sha256:$(sha256 "$folder/$file")" ] ||
            fail "$file on GitHub is not the file you signed (GitHub says ${online:-it is missing})"
    done
    confirm "Publish Dictum $version for everybody?"
    for file in $files; do
        gh release upload "v$version" "$folder/$file.minisig" --repo "$repository" --clobber
    done
    gh release edit "v$version" --repo "$repository" --draft=false --latest
    echo "Dictum $version is out."
}

case ${1:-} in
    new-key)
        [ $# -eq 2 ] || usage
        new_key "$2"
        ;;
    sign)
        [ $# -eq 4 ] || usage
        version=$(version_of "$3")
        folder=$4
        sign "$2"
        ;;
    download | publish)
        [ $# -eq 3 ] || usage
        version=$(version_of "$2")
        folder=$3
        "$1"
        ;;
    *) usage ;;
esac
