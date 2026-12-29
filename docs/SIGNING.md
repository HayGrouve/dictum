# Signing updates

Dictum updates itself from this repository's releases. The owner can sign each release with a key that
stays on their own computer. Versions with the public key built in install only updates signed with it.

The public keys are in `crates/dictum/assets/update-keys.txt`. The first key in that file switches
signing on, starting with the version that is built from it.

## What a signature means

The files are built by CI, and the owner signs them afterwards. So a signature says: the owner
released exactly this file, as this version, for this platform.

- It covers: a file changed or swapped after it was signed, a release that somebody else published,
  an old version offered as a new one, and one platform's file offered as another's.
- It does not cover how the file came about. What goes into the build, that is the source, the
  dependencies, the CI workflow and GitHub's machines, is trusted as it is, and signing the result
  doesn't make it any safer. That is what the two checks before signing are for (below).

The signatures are [minisign](https://jedisct1.github.io/minisign/) files, Ed25519, one next to each
download (`dictum-windows-x64.zip.minisig`). The version and the file name are in the signed comment.

## Once: make the keys

You need a computer that is yours (WSL is fine) with

- `minisign`: `sudo apt install minisign` on Ubuntu and WSL, `brew install minisign` on a Mac;
- `gh`, the GitHub command line, signed in to an account that can publish releases here:
  `gh auth login`, and `gh auth status` to check;
- a clone of this repository, with `git`.

Make **two** keys: one to sign with, and a spare in case the first is lost. Give them different
passwords, and put them on two USB sticks. (In WSL, a stick that Windows shows as `E:` is mounted with
`sudo mkdir -p /mnt/e && sudo mount -t drvfs E: /mnt/e`.)

```sh
scripts/release-signing.sh new-key /mnt/e/dictum-update.key
scripts/release-signing.sh new-key /mnt/f/dictum-update-spare.key
```

Each time you choose a password, and the script prints the public key, a line that starts with `RW`.

**Back them up.** A key is a small text file, of no use without its password. Keep a copy of each
file on a second stick or on paper, and both passwords in your password manager. Keep the spare in
another place than the first. A secret key and its password never go to GitHub, CI, cloud storage or a
chat, not even a private one.

**Try them out.** Sign something once with each file that may have to do the job one day: the spare,
and the copy of each key, put back from its backup into a folder of its own. That shows that the file
is whole and that the password is the right one, while there is still time to make another key. Take
the public key that belongs to it:

```sh
echo test > /tmp/trial.txt
minisign -S -s /mnt/f/dictum-update-spare.key -x /tmp/trial.minisig -m /tmp/trial.txt
minisign -V -P RW… -x /tmp/trial.minisig -m /tmp/trial.txt
```

It has to say *Signature and comment signature verified*. Delete the copies that you put back for this.

Then, in a pull request, add **both public keys** to `crates/dictum/assets/update-keys.txt`, each on a
line of its own. A test checks that they can be read.

## Every release

With a key in the file, CI leaves each release as a draft, which neither people nor Dictum can see.

1. Bump the version in a pull request, merge it, and tag the merge commit (see
   [Releasing](../README.md#releasing)).
2. Wait for CI. It builds, tests, signs the macOS app and makes a **draft** release.
3. Get the files:

   ```sh
   scripts/release-signing.sh download 0.11.0 ~/dictum-0.11.0
   ```

4. Check two things. They take a minute, and your signature is worth as much as they are:
   - **The changes are yours.** `git log --stat v0.10.0..v0.11.0`, with the previous version first,
     shows only what you know, and `git rev-parse v0.11.0^{commit}` is the commit you tagged.
   - **The files are from that build.** On GitHub, open Actions and the CI run of the tag. It must be
     for the same commit. Its summary, and the log of the job *Publish release*, have the SHA-256
     checksums of both files. They must be the ones the next step prints before it asks you to go on.
5. Sign and publish. Signing asks for the password once per file, and checks the signatures with the
   keys that the tag `v0.11.0` lists. Publishing checks that again, and that the version before it
   accepts them too, and that GitHub has the very files you signed.

   ```sh
   scripts/release-signing.sh sign /mnt/e/dictum-update.key 0.11.0 ~/dictum-0.11.0
   scripts/release-signing.sh publish 0.11.0 ~/dictum-0.11.0
   ```

6. Take the stick out. *Check for updates* sees the release from now on.

If there is a draft, a tag or a commit that you don't know, or a checksum differs, don't sign. Change
your GitHub password and find out where it came from first.

A release published without signatures is not offered by versions with a key; they say that it isn't
signed. Sign and publish it as above.

## The first signed version

People get to it by updating as usual: versions without a key ignore the `.minisig` files. From then
on, their Dictum wants a signature on every update.

Anybody can check a download by hand, with a public key from `update-keys.txt`. The trusted comment
that minisign prints must name the version and the file you wanted:

```sh
minisign -Vm dictum-windows-x64.zip -P RW…
```

## Replacing a key

Every installed version trusts the keys it was built with, and only those. A key that they don't know
yet can't sign their next update. So a new key takes **two steps**, in two releases:

1. **List it.** Add the new public key to `update-keys.txt`, and take out the one it replaces. Sign this
   release with a key that the previous version has as well and that stays in the file: usually the
   spare.
2. **Use it.** From the next release on, the new key can sign. People who skipped the first step don't
   know it yet, so go on signing with the key that everybody has for as long as you can, and keep the
   new one as the spare.

`publish` checks this: it looks up the keys built into the previous release and refuses to publish
what that version would not accept.

**A key or its password is lost.** Do the two steps, signing with the other key.

**A key was stolen, or may have been.** The same, at once. Installed versions trust the stolen key
until they are updated, so say in the release notes that the update matters.

**Both are lost.** Installed versions keep working, but nothing can be signed that they accept. Make
two new keys, list only those, and tell people in the README and the release notes to download the next
version by hand once. `publish` refuses this release, for the reason above; add the `.minisig` files
with `gh release upload` and publish the draft on GitHub yourself.

Don't take all keys out of the file to get around this: installed versions would still want a
signature.
