//! What things are called: repositories, tags and digests.
//!
//! Names and digests become part of a path on disk, so nothing else can be made from what a client
//! sent.

use std::fmt::{self, Display, Write};
use std::str::FromStr;

use ring::digest::{Context, SHA256, SHA512};
use telegraph::tenant::{key, DEFAULT};

const LONGEST_TENANT: usize = 63;
const LONGEST_NAME: usize = 128;

/// The versions of one thing, such as `shop/resize`. Without a tenant it is the default one's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repository {
    tenant: String,
    name: String,
}

impl Repository {
    /// The full name, as policies and lines about it have it.
    pub fn about(&self) -> String {
        format!("goodshed:{}:repository/{}", self.tenant, self.name)
    }

    pub fn tenant(&self) -> &str {
        &self.tenant
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Display for Repository {
    fn fmt(&self, to: &mut fmt::Formatter<'_>) -> fmt::Result {
        to.write_str(&key(&self.tenant, &self.name))
    }
}

impl FromStr for Repository {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (tenant, name) = text.split_once('/').unwrap_or((DEFAULT, text));
        let simple = tenant.len() <= LONGEST_TENANT && !tenant.contains(['.', '_']);
        if !simple || !part(tenant) {
            return Err("a tenant is up to 63 lowercase letters and digits, with `-` between them");
        }
        if name.contains('/') {
            return Err("a name has one or two parts, such as shop/resize");
        }
        if name.len() > LONGEST_NAME || !part(name) {
            return Err(
                "a name is up to 128 lowercase letters and digits, with `-`, `_` or `.` between them",
            );
        }
        Ok(Self {
            tenant: tenant.into(),
            name: name.into(),
        })
    }
}

/// The standard's rule: `[a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*`.
fn part(text: &str) -> bool {
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let between =
        |text: &str| matches!(text, "" | "." | "_" | "__") || text.chars().all(|c| c == '-');
    text.starts_with(plain) && text.ends_with(plain) && text.split(plain).all(between)
}

/// A name for an image, which can move to another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag(String);

impl Tag {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Tag {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let allowed = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
        let good = (1..=128).contains(&text.len())
            && text.bytes().all(allowed)
            && !text.starts_with(['.', '-']);
        let problem = "a tag is up to 128 letters, digits, `.`, `_` and `-`";
        good.then(|| Self(text.into())).ok_or(problem)
    }
}

impl FromStr for Algorithm {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "sha256" => Ok(Self::Sha256),
            "sha512" => Ok(Self::Sha512),
            _ => Err("a digest is made with sha256 or sha512"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm {
    Sha256,
    Sha512,
}

impl Algorithm {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sha256 => "sha256",
            Self::Sha512 => "sha512",
        }
    }
}

/// The hash of some content, which is the content's name: `sha256:4b1d…`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Digest {
    algorithm: Algorithm,
    hex: String,
}

impl Digest {
    pub fn of(algorithm: Algorithm, content: &[u8]) -> Self {
        let mut hash = Hash::new(algorithm);
        hash.add(content);
        hash.digest()
    }

    pub fn algorithm(&self) -> Algorithm {
        self.algorithm
    }

    pub fn hex(&self) -> &str {
        &self.hex
    }
}

impl Display for Digest {
    fn fmt(&self, to: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(to, "{}:{}", self.algorithm.as_str(), self.hex)
    }
}

impl FromStr for Digest {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (algorithm, length, hex) = if let Some(hex) = text.strip_prefix("sha256:") {
            (Algorithm::Sha256, 64, hex)
        } else if let Some(hex) = text.strip_prefix("sha512:") {
            (Algorithm::Sha512, 128, hex)
        } else {
            return Err("a digest starts with sha256: or sha512:");
        };
        let allowed = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        if hex.len() != length || !hex.bytes().all(allowed) {
            return Err("a digest has 64 or 128 lowercase hexadecimal digits");
        }
        Ok(Self {
            algorithm,
            hex: hex.into(),
        })
    }
}

/// Computes a digest bit by bit.
#[derive(Clone)]
pub struct Hash {
    algorithm: Algorithm,
    so_far: Context,
}

impl Hash {
    pub fn new(algorithm: Algorithm) -> Self {
        let so_far = Context::new(match algorithm {
            Algorithm::Sha256 => &SHA256,
            Algorithm::Sha512 => &SHA512,
        });
        Self { algorithm, so_far }
    }

    pub fn algorithm(&self) -> Algorithm {
        self.algorithm
    }

    pub fn add(&mut self, bytes: &[u8]) {
        self.so_far.update(bytes);
    }

    /// The digest of what was added so far. More can still follow.
    pub fn digest(&self) -> Digest {
        let mut hex = String::new();
        for byte in self.so_far.clone().finish().as_ref() {
            let _ = write!(hex, "{byte:02x}");
        }
        let algorithm = self.algorithm;
        Digest { algorithm, hex }
    }
}

/// How a client names an image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reference {
    Tag(Tag),
    Digest(Digest),
}

impl FromStr for Reference {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        // A tag cannot have a `:`.
        if text.contains(':') {
            text.parse().map(Self::Digest)
        } else {
            text.parse().map(Self::Tag)
        }
    }
}
