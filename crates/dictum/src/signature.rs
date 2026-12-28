//! Signatures of updates. The owner signs the files of each release, which CI has built, with a key
//! that stays on their own computer (docs/SIGNING.md). A valid signature means that the owner released
//! exactly this file as this version. It says nothing about how the file was made: that is as
//! trustworthy as the source, its dependencies and the CI run.
//!
//! The format is minisign's (<https://jedisct1.github.io/minisign/>), in its Ed25519 variant: a
//! `.minisig` file next to each download signs the BLAKE2b hash of the file, and a second signature
//! covers the first one together with a "trusted comment". That comment names the version and the
//! file, so neither an old release nor another platform's file passes for this one.

use std::fmt;

use anyhow::{Context, Result, ensure};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use blake2::{Blake2b512, Digest};
use ed25519_dalek::{Signature, VerifyingKey};

use crate::update::Version;

/// The public keys built into this version.
const KEYS: &str = include_str!("../assets/update-keys.txt");

/// What is appended to a file's name for its signature.
pub const SUFFIX: &str = ".minisig";
const TRUSTED_COMMENT: &str = "trusted comment: ";

/// The keys an update may be signed with.
#[derive(Debug, Clone, Copy)]
pub struct Keys(&'static str);

impl Keys {
    pub fn built_in() -> Self {
        Self(KEYS)
    }

    /// Keys listed like in `assets/update-keys.txt`.
    #[cfg(test)]
    pub fn listed(list: String) -> Self {
        Self(list.leak())
    }

    fn lines(self) -> impl Iterator<Item = &'static str> {
        self.0.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#'))
    }

    /// Whether updates must be signed. A key that can't be read counts too: a mistake in the list
    /// must not switch the check off.
    pub fn required(self) -> bool {
        self.lines().next().is_some()
    }

    /// Checks that `signature`, the contents of a `.minisig` file, is by one of these keys and for
    /// exactly this `file` as the download `name` of `version`.
    pub fn verify(self, file: &[u8], signature: &str, version: Version, name: &str) -> Result<()> {
        let signature = Minisig::parse(signature).context("its signature can't be read")?;
        let key = self
            .lines()
            .filter_map(|line| PublicKey::parse(line).ok())
            .find(|key| key.id == signature.key_id)
            .context("it is signed with a key that this version of Dictum doesn't know")?;
        let hash = Blake2b512::digest(file);
        ensure!(
            key.key.verify_strict(&hash, &signature.file).is_ok(),
            "its signature doesn't match the download"
        );
        let signed_comment = [&signature.file.to_bytes(), signature.comment.as_bytes()].concat();
        ensure!(
            key.key.verify_strict(&signed_comment, &signature.global).is_ok(),
            "the comment in its signature was changed"
        );
        ensure!(
            signature.comment == comment(version, name),
            "its signature is for something else: {:?}",
            signature.comment
        );
        Ok(())
    }
}

/// What the trusted comment of a signature has to say (scripts/release-signing.sh writes it).
fn comment(version: Version, name: impl fmt::Display) -> String {
    format!("dictum v{version} {name}")
}

/// Signature algorithm (2 bytes), key id (8 bytes), then the key or signature itself.
fn decode<const N: usize>(text: &str) -> Result<([u8; 2], [u8; 8], [u8; N])> {
    let bytes = BASE64_STANDARD.decode(text.trim()).context("not base64")?;
    ensure!(bytes.len() == 10 + N, "wrong length");
    let (head, rest) = bytes.split_at(10);
    let (algorithm, id) = head.split_at(2);
    Ok((algorithm.try_into()?, id.try_into()?, rest.try_into()?))
}

struct PublicKey {
    id: [u8; 8],
    key: VerifyingKey,
}

impl PublicKey {
    fn parse(line: &str) -> Result<Self> {
        let (algorithm, id, key) = decode::<32>(line)?;
        ensure!(&algorithm == b"Ed", "not an Ed25519 key");
        Ok(Self { id, key: VerifyingKey::from_bytes(&key)? })
    }
}

struct Minisig<'a> {
    key_id: [u8; 8],
    /// Of the file's hash.
    file: Signature,
    comment: &'a str,
    /// Of `file` and `comment`.
    global: Signature,
}

impl<'a> Minisig<'a> {
    fn parse(text: &'a str) -> Result<Self> {
        let mut lines = text.lines();
        let mut line = || lines.next().context("it is cut off");
        line()?; // the untrusted comment
        let (algorithm, key_id, file) = decode::<64>(line()?)?;
        // Not "Ed", the old variant that signs the file and not its hash.
        ensure!(&algorithm == b"ED", "not an Ed25519 signature of a hash");
        let comment = line()?.strip_prefix(TRUSTED_COMMENT).context("no trusted comment")?;
        let global = BASE64_STANDARD.decode(line()?.trim()).context("not base64")?;
        Ok(Self {
            key_id,
            file: Signature::from_bytes(&file),
            comment,
            global: Signature::from_slice(&global).context("wrong length")?,
        })
    }
}

/// Keys that live as long as a test.
#[cfg(test)]
pub mod testing {
    use ed25519_dalek::{Signer, SigningKey};

    use super::*;

    pub struct Key {
        pub id: [u8; 8],
        key: SigningKey,
    }

    impl Key {
        /// The same key for the same `seed`.
        pub fn new(seed: u8) -> Self {
            Self { id: [seed; 8], key: SigningKey::from_bytes(&[seed; 32]) }
        }

        /// As listed in `assets/update-keys.txt`.
        pub fn public(&self) -> String {
            BASE64_STANDARD.encode([b"Ed", &self.id[..], self.key.verifying_key().as_bytes()].concat())
        }

        /// The `.minisig` file for `file`, with any comment.
        pub fn sign_as(&self, file: &[u8], comment: &str) -> String {
            let signature = self.key.sign(&Blake2b512::digest(file)).to_bytes();
            let global = self.key.sign(&[&signature, comment.as_bytes()].concat()).to_bytes();
            format!(
                "untrusted comment: test\n{}\n{TRUSTED_COMMENT}{comment}\n{}\n",
                BASE64_STANDARD.encode([b"ED", &self.id[..], &signature].concat()),
                BASE64_STANDARD.encode(global)
            )
        }

        pub fn sign(&self, file: &[u8], version: Version, name: &str) -> String {
            self.sign_as(file, &comment(version, name))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::Key;
    use super::*;

    const ZIP: &str = "dictum-windows-x64.zip";

    fn version(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    fn keys(keys: &[&Key]) -> Keys {
        Keys::listed(keys.iter().map(|k| k.public() + "\n").collect())
    }

    /// Whatever is in the list can be used: a typo would lock everybody out of updates.
    #[test]
    fn the_built_in_keys_are_valid() {
        let mut ids = Vec::new();
        for line in Keys::built_in().lines() {
            let key = PublicKey::parse(line).unwrap_or_else(|e| panic!("{line}: {e:#}"));
            assert!(!ids.contains(&key.id), "{line} is listed twice");
            ids.push(key.id);
        }
    }

    #[test]
    fn signatures_are_needed_as_soon_as_there_is_a_key() {
        for (list, required) in
            [("", false), ("# RWQf\n\n  # more\n", false), ("RWQf", true), ("# a\n oops \n", true)]
        {
            assert_eq!(Keys::listed(list.into()).required(), required, "{list:?}");
        }
        // One that can't be read lets nothing through.
        let signature = Key::new(1).sign(b"zip", version("1.2.3"), ZIP);
        assert!(Keys::listed("oops".into()).verify(b"zip", &signature, version("1.2.3"), ZIP).is_err());
    }

    #[test]
    fn a_signature_is_for_one_file_of_one_version() {
        let (key, spare) = (Key::new(1), Key::new(2));
        let trusted = keys(&[&key, &spare]);
        let signature = key.sign(b"zip", version("1.2.3"), ZIP);
        trusted.verify(b"zip", &signature, version("1.2.3"), ZIP).unwrap();
        let windows_lines = signature.replace('\n', "\r\n");
        trusted.verify(b"zip", &windows_lines, version("1.2.3"), ZIP).unwrap();
        // Any of the keys will do.
        let by_spare = spare.sign(b"zip", version("1.2.3"), ZIP);
        trusted.verify(b"zip", &by_spare, version("1.2.3"), ZIP).unwrap();

        let refused = |file: &[u8], signature: &str, v: &str, name: &str, why: &str| {
            let error = format!("{:#}", trusted.verify(file, signature, version(v), name).unwrap_err());
            assert!(error.contains(why), "{error} does not say {why:?}");
        };
        refused(b"zip!", &signature, "1.2.3", ZIP, "doesn't match the download");
        refused(b"", &signature, "1.2.3", ZIP, "doesn't match the download");
        // An old release dressed up as a new one, and the other platform's file.
        refused(b"zip", &signature, "9.0.0", ZIP, "for something else: \"dictum v1.2.3");
        refused(b"zip", &signature, "1.2.3", "dictum-macos-arm64.zip", "for something else");
        let relabelled = signature.replace("v1.2.3", "v9.0.0");
        refused(b"zip", &relabelled, "9.0.0", ZIP, "comment in its signature was changed");
        // Somebody else's key, also one that claims to be ours.
        refused(b"zip", &Key::new(3).sign(b"zip", version("1.2.3"), ZIP), "1.2.3", ZIP, "doesn't know");
        let mut forger = Key::new(3);
        forger.id = key.id;
        refused(b"zip", &forger.sign(b"zip", version("1.2.3"), ZIP), "1.2.3", ZIP, "doesn't match");
        // Not a signature at all, or only part of one.
        for text in ["", "Not Found", "a\nb\nc\nd\n", "a\nUlc=\ntrusted comment: x\nUlc=\n"] {
            refused(b"zip", text, "1.2.3", ZIP, "can't be read");
        }
        let lines: Vec<&str> = signature.lines().collect();
        for kept in 0..lines.len() {
            refused(b"zip", &lines[..kept].join("\n"), "1.2.3", ZIP, "can't be read");
        }
    }

    /// Made by minisign itself (0.11, and 2.0.1 with an Ed25519 key) through
    /// scripts/release-signing.sh, with a throwaway key.
    #[test]
    fn signatures_by_minisign_are_accepted() {
        for (file, key, signature) in [
            (
                "windows 0.11\n",
                "RWT7Oz4DIayv1XHydNr/k9/XUvCNHqGkmLomeVvvrwUe+qBwkblkI8sM",
                "untrusted comment: signature of Dictum 0.11.0\n\
                 RUT7Oz4DIayv1bq3JbVQi25icu8dNc94r6nKB5AuLLNZ3RAlw0ItuwVPXWS+mRtUy9fpUUcwRy4y6g5wwiReuboxDwkMttQxSQ0=\n\
                 trusted comment: dictum v0.11.0 dictum-windows-x64.zip\n\
                 Di6/AqxorFFFCkrxceAJnskJ1oOjpobBRoeWJEuQdm0dNdJ4iWOw9DcRzFPlwwayXDu31di4V6uQT2GpR4eDCA==\n",
            ),
            (
                "windows 2.0.1\n",
                "RWRMSsvmNj+P1EWIo3mHYMDaejE2zRQIAFEUtaMx57FsQ7OIQcV6Lb/e",
                "untrusted comment: signature of Dictum 0.11.0\n\
                 RURMSsvmNj+P1LOViun6RJ+OOr9gsmYosZW1a/PfXjA51NRDar1ZgHqco6Df0lG54bNz9Q4kzvLRv35t6k2On31lKG/lqF5LFAg=\n\
                 trusted comment: dictum v0.11.0 dictum-windows-x64.zip\n\
                 t4sbviLMroX0OSoOTBuhfiC8eo/eVuDhCqfqA08NPRCQ71kBwUnCU1i1F3v6iceHydpROFJgLZ6DRhGvP/8uAg==\n",
            ),
        ] {
            let keys = Keys::listed(key.into());
            keys.verify(file.as_bytes(), signature, version("0.11.0"), ZIP).unwrap();
            assert!(keys.verify(b"changed", signature, version("0.11.0"), ZIP).is_err());
            assert!(keys.verify(file.as_bytes(), signature, version("0.12.0"), ZIP).is_err());
        }
    }
}
