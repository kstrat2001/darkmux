//! (#3561) One pinned build of a managed runtime, keyed by (runtime, version, platform). Only a pinned build
//! is downloaded, and it installs only when its archive hashes to the pinned SHA-256.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Version {
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Version {
            major,
            minor,
            patch,
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pin {
    pub runtime: &'static str,
    pub version: Version,
    /// Node's LTS codename, lowercase, as `.nvmrc`'s `lts/<codename>` names it.
    pub line: &'static str,
    /// As `darkmux_platform::Platform::node_release_platform` names this host.
    pub platform: &'static str,
    pub url: &'static str,
    /// Lowercase hex.
    pub sha256: &'static str,
    /// The folder in the archive that holds `bin`.
    pub top: &'static str,
    /// (#3831) A regular file, never a link: Python's is `python3.13`, which `python3` links to.
    pub program: &'static str,
}

impl Pin {
    pub fn dir_name(&self) -> String {
        format!("{}-{}-{}", self.runtime, self.version, self.platform)
    }

    pub fn archive(&self) -> &'static str {
        self.url.rsplit('/').next().unwrap_or(self.url)
    }
}
