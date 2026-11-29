//! Ed25519 keys for the server's clients, read from the files OpenSSH
//! keeps them in.
//!
//! A server given public keys ([`crate::Server::authorized_keys`]) sends
//! every client a [`Challenge`]; the client that answers with a signature
//! one of those keys verifies ([`SecretKey::answer`]) has authority over
//! the radio, and takes control of it from a client that has none.
//!
//! What this proves and what it does not: that whoever opened the
//! connection held the key. The stream after it is `rtl_tcp`'s, in the
//! clear and unsigned — on a network where others can alter traffic, they
//! can alter this.

use std::string::String;
use std::vec::Vec;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

use crate::rtl::{self, Command};
use crate::sdr::Challenge;

/// OpenSSH's name for an Ed25519 key.
const KEY_TYPE: &str = "ssh-ed25519";

/// Why a key could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyError {
    /// No Ed25519 key here (another type of key, or none).
    NotEd25519,
    /// The private key is under a passphrase. A key for this needs none:
    /// `ssh-keygen -t ed25519 -N "" -f <file>`.
    Encrypted,
    /// Not the format it claims to be.
    Malformed(&'static str),
}

impl core::fmt::Display for KeyError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            KeyError::NotEd25519 => write!(f, "not an Ed25519 key (ssh-ed25519)"),
            KeyError::Encrypted => write!(
                f,
                "the key is under a passphrase; make one without: ssh-keygen -t ed25519 -N \"\" -f <file>"
            ),
            KeyError::Malformed(what) => write!(f, "malformed key: {what}"),
        }
    }
}

impl core::error::Error for KeyError {}

/// A key the server takes proof of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicKey(VerifyingKey);

impl PublicKey {
    pub fn from_bytes(bytes: &[u8; 32]) -> Result<PublicKey, KeyError> {
        VerifyingKey::from_bytes(bytes)
            .map(PublicKey)
            .map_err(|_| KeyError::Malformed("not a point on the curve"))
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        self.0.to_bytes()
    }

    /// A public key as OpenSSH writes one: a line of `id_ed25519.pub` or
    /// of `authorized_keys` (`ssh-ed25519 AAAA… comment`; options before
    /// the type are passed over).
    pub fn from_openssh(line: &str) -> Result<PublicKey, KeyError> {
        let mut words = line.split_whitespace().skip_while(|&w| w != KEY_TYPE);
        let blob = words.nth(1).ok_or(KeyError::NotEd25519)?;
        let blob = base64(blob).ok_or(KeyError::Malformed("base64"))?;
        let mut wire = Wire(&blob);
        if wire.string() != Some(KEY_TYPE.as_bytes()) {
            return Err(KeyError::NotEd25519);
        }
        let key = wire.string().and_then(|k| k.try_into().ok());
        PublicKey::from_bytes(key.ok_or(KeyError::Malformed("the key is not 32 bytes"))?)
    }

    /// Whether `signature` is this key's of the challenge.
    pub fn verifies(&self, challenge: &Challenge, signature: &[u8; 64]) -> bool {
        self.0
            .verify_strict(&challenge.message(), &Signature::from_bytes(signature))
            .is_ok()
    }
}

/// Every Ed25519 key of an `authorized_keys` file (or of several `.pub`
/// files put together). Blank lines, `#` comments and keys of other
/// types are passed over.
pub fn authorized_keys(text: &str) -> Result<Vec<PublicKey>, KeyError> {
    let mut keys = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match PublicKey::from_openssh(line) {
            Ok(key) => keys.push(key),
            Err(KeyError::NotEd25519) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(keys)
}

/// A key a client proves itself with.
#[derive(Clone)]
pub struct SecretKey(SigningKey);

impl core::fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("SecretKey").field(&self.public()).finish()
    }
}

impl SecretKey {
    /// The key from its 32-byte seed.
    pub fn from_bytes(seed: &[u8; 32]) -> SecretKey {
        SecretKey(SigningKey::from_bytes(seed))
    }

    /// A private key file as `ssh-keygen` writes one (`id_ed25519`:
    /// `-----BEGIN OPENSSH PRIVATE KEY-----`), without a passphrase.
    pub fn from_openssh(pem: &str) -> Result<SecretKey, KeyError> {
        const BEGIN: &str = "-----BEGIN OPENSSH PRIVATE KEY-----";
        const END: &str = "-----END OPENSSH PRIVATE KEY-----";
        let body = pem
            .split_once(BEGIN)
            .and_then(|(_, rest)| rest.split_once(END))
            .ok_or(KeyError::Malformed("not an OpenSSH private key"))?
            .0;
        let blob = base64(body).ok_or(KeyError::Malformed("base64"))?;
        let rest = blob
            .strip_prefix(b"openssh-key-v1\0")
            .ok_or(KeyError::Malformed("not openssh-key-v1"))?;
        let short = KeyError::Malformed("cut short");
        let mut wire = Wire(rest);
        let cipher = wire.string().ok_or(short)?;
        let _kdf = wire.string().ok_or(short)?;
        let _kdf_options = wire.string().ok_or(short)?;
        if cipher != b"none" {
            return Err(KeyError::Encrypted);
        }
        if wire.u32() != Some(1) {
            return Err(KeyError::Malformed("not one key"));
        }
        let _public = wire.string().ok_or(short)?;
        let mut private = Wire(wire.string().ok_or(short)?);
        if private.u32().ok_or(short)? != private.u32().ok_or(short)? {
            return Err(KeyError::Malformed("the check words differ"));
        }
        if private.string().ok_or(short)? != KEY_TYPE.as_bytes() {
            return Err(KeyError::NotEd25519);
        }
        let _public = private.string().ok_or(short)?;
        // The seed, then the public key again.
        let pair: &[u8; 64] = private
            .string()
            .and_then(|k| k.try_into().ok())
            .ok_or(KeyError::Malformed("the key is not 64 bytes"))?;
        SigningKey::from_keypair_bytes(pair)
            .map(SecretKey)
            .map_err(|_| KeyError::Malformed("the halves of the key do not match"))
    }

    /// The key a server is given for this one.
    pub fn public(&self) -> PublicKey {
        PublicKey(self.0.verifying_key())
    }

    /// The signature of a challenge.
    pub fn sign(&self, challenge: &Challenge) -> [u8; 64] {
        self.0.sign(&challenge.message()).to_bytes()
    }

    /// The `rtl_tcp` commands that answer a challenge ([`rtl::proof`]):
    /// send them, in order, and this connection has authority. (In
    /// `SDR0` the signature goes as it is, in [`crate::sdr::Ask::Prove`].)
    pub fn answer(&self, challenge: &Challenge) -> [Command; rtl::PROOF_COMMANDS] {
        rtl::proof(&self.sign(challenge))
    }
}

/// A challenge no client has seen before.
pub(crate) fn challenge() -> std::io::Result<Challenge> {
    let mut nonce = [0u8; 32];
    getrandom::fill(&mut nonce).map_err(std::io::Error::other)?;
    Ok(Challenge { nonce })
}

/// SSH's wire encoding: big-endian words, strings behind their length.
struct Wire<'a>(&'a [u8]);

impl<'a> Wire<'a> {
    fn u32(&mut self) -> Option<u32> {
        let (word, rest) = self.0.split_first_chunk::<4>()?;
        self.0 = rest;
        Some(u32::from_be_bytes(*word))
    }

    fn string(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        let (s, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some(s)
    }
}

/// Base64 (the standard alphabet), white space passed over, padding
/// optional.
fn base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut bits, mut have) = (0u32, 0u32);
    for c in text.bytes().filter(|c| !c.is_ascii_whitespace()) {
        let six = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        bits = bits << 6 | six as u32;
        have += 6;
        if have >= 8 {
            have -= 8;
            out.push((bits >> have) as u8);
        }
    }
    Some(out)
}

/// A key's bytes as text, for a log.
impl core::fmt::Display for PublicKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let hex: String = self.to_bytes()[..8]
            .iter()
            .map(|b| std::format!("{b:02x}"))
            .collect();
        write!(f, "ed25519:{hex}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as Process;

    #[test]
    fn base64_reads_what_openssh_writes() {
        assert_eq!(base64("").unwrap(), b"");
        assert_eq!(base64("Zg==").unwrap(), b"f");
        assert_eq!(base64("Zm8=").unwrap(), b"fo");
        assert_eq!(base64("Zm9v\nYmFy").unwrap(), b"foobar");
        assert_eq!(base64("+/+/").unwrap(), [0xfb, 0xff, 0xbf]);
        assert_eq!(base64("Zm9v!"), None);
    }

    #[test]
    fn a_key_answers_its_own_challenge_and_no_other() {
        let (key, other) = (
            SecretKey::from_bytes(&[1; 32]),
            SecretKey::from_bytes(&[2; 32]),
        );
        let (asked, another) = (Challenge { nonce: [3; 32] }, Challenge { nonce: [4; 32] });
        let signature = key.sign(&asked);
        assert!(key.public().verifies(&asked, &signature));
        assert!(!other.public().verifies(&asked, &signature));
        assert!(!key.public().verifies(&another, &signature));
        assert_eq!(key.answer(&asked), rtl::proof(&signature));
        assert_eq!(
            PublicKey::from_bytes(&key.public().to_bytes()),
            Ok(key.public())
        );
    }

    #[test]
    fn authorized_keys_keeps_the_ed25519_lines() {
        // The public half of the all-ones seed, as OpenSSH writes it.
        let key = SecretKey::from_bytes(&[1; 32]).public();
        let mut blob = Vec::new();
        for part in [KEY_TYPE.as_bytes(), &key.to_bytes()] {
            blob.extend_from_slice(&(part.len() as u32).to_be_bytes());
            blob.extend_from_slice(part);
        }
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let text: String = blob
            .chunks(3)
            .flat_map(|c| {
                let n = (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32;
                [18, 12, 6, 0].map(|s| ALPHABET[(n >> s) as usize & 63] as char)
            })
            .collect();
        let file = std::format!(
            "# the radio's keys\n\nssh-rsa AAAAB3NzaC1yc2E someone@else\n\
             ssh-ed25519 {text} control@desk\nno-pty,command=\"x y\" ssh-ed25519 {text}\n"
        );
        assert_eq!(authorized_keys(&file), Ok(std::vec![key.clone(), key]));
        assert_eq!(
            authorized_keys("ssh-ed25519 AAAA!"),
            Err(KeyError::Malformed("base64"))
        );
        assert_eq!(
            PublicKey::from_openssh("ssh-rsa AAAA"),
            Err(KeyError::NotEd25519)
        );
    }

    /// Against the real thing: a pair `ssh-keygen` makes reads as a pair,
    /// and one under a passphrase is refused as such. Passed over where
    /// there is no `ssh-keygen`.
    #[test]
    fn ssh_keygens_files_are_read() {
        let dir = std::env::temp_dir().join(std::format!("sdr-net-keys-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let made = |name: &str, passphrase: &str| {
            let path = dir.join(name);
            let done = Process::new("ssh-keygen")
                .args([
                    "-q",
                    "-t",
                    "ed25519",
                    "-C",
                    "sdr-net test",
                    "-N",
                    passphrase,
                    "-f",
                ])
                .arg(&path)
                .status();
            matches!(done, Ok(s) if s.success()).then_some(path)
        };
        if let (Some(plain), Some(locked)) = (made("plain", ""), made("locked", "a passphrase")) {
            let read = |p: &std::path::Path| std::fs::read_to_string(p).unwrap();
            let secret = SecretKey::from_openssh(&read(&plain)).expect("the private key");
            let public = PublicKey::from_openssh(&read(&plain.with_extension("pub")))
                .expect("the public key");
            assert_eq!(secret.public(), public);
            let asked = Challenge { nonce: [9; 32] };
            assert!(public.verifies(&asked, &secret.sign(&asked)));
            assert_eq!(
                SecretKey::from_openssh(&read(&locked)).map(|_| ()),
                Err(KeyError::Encrypted)
            );
            assert_eq!(
                SecretKey::from_openssh(&read(&plain.with_extension("pub"))).map(|_| ()),
                Err(KeyError::Malformed("not an OpenSSH private key"))
            );
        } else {
            std::eprintln!("no ssh-keygen: not run");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
