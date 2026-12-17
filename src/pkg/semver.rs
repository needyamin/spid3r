//! Semantic versioning (`Version`) and constraint matching (`Constraint`)
//! with standard SemVer caret (`^0.x` / `^x.y.z`), tilde (`~`), comparator
//! (`>=`, `<=`, `>`, `<`, `=`), wildcard (`*`), and compound (`>=1.0, <2.0`)
//! ranges (fixes B3).

use std::cmp::Ordering;
use std::fmt;

/// One dot-separated pre-release identifier (SemVer 2.0.0 §9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreId {
    Numeric(u64),
    Alpha(String),
}

impl fmt::Display for PreId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PreId::Numeric(n) => write!(f, "{}", n),
            PreId::Alpha(s) => write!(f, "{}", s),
        }
    }
}

/// A SemVer 2.0.0 version: `major.minor.patch[-prerelease][+build]`.
///
/// PKG-04: pre-release and build metadata are parsed and pre-release
/// precedence follows §11 (numeric identifiers compare numerically, a
/// pre-release is lower than its release, build metadata is ignored for
/// precedence and equality).
#[derive(Debug, Clone)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PreId>,
    pub build: Vec<String>,
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Version {}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(other.pre.iter()) {
                        let ord = match (a, b) {
                            (PreId::Numeric(x), PreId::Numeric(y)) => x.cmp(y),
                            (PreId::Numeric(_), PreId::Alpha(_)) => Ordering::Less,
                            (PreId::Alpha(_), PreId::Numeric(_)) => Ordering::Greater,
                            (PreId::Alpha(x), PreId::Alpha(y)) => x.cmp(y),
                        };
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            })
    }
}

fn valid_ident_chars(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl Version {
    /// Parse `1.2.3`, `1.2` (`1.2.0`), or `1` (`1.0.0`), optionally followed by
    /// `-prerelease` and/or `+build` metadata (SemVer 2.0.0).
    pub fn parse(text: &str) -> Result<Version, String> {
        let trimmed = text.trim();
        // Split off build metadata first (`+`), then pre-release (`-`).
        let (without_build, build_str) = match trimmed.split_once('+') {
            Some((v, b)) => (v, Some(b)),
            None => (trimmed, None),
        };
        let (core, pre_str) = match without_build.split_once('-') {
            Some((v, p)) => (v, Some(p)),
            None => (without_build, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.is_empty()) {
            return Err(format!("malformed version '{}'", text));
        }
        let mut nums = [0u64; 3];
        for (i, p) in parts.iter().enumerate() {
            if !p.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("malformed version '{}' (component '{}')", text, p));
            }
            nums[i] = p
                .parse()
                .map_err(|_| format!("malformed version '{}' (component '{}')", text, p))?;
        }
        let mut pre = Vec::new();
        if let Some(p) = pre_str {
            if p.is_empty() {
                return Err(format!("malformed version '{}' (empty pre-release)", text));
            }
            for id in p.split('.') {
                if !valid_ident_chars(id) {
                    return Err(format!(
                        "malformed version '{}' (invalid pre-release identifier '{}')",
                        text, id
                    ));
                }
                if id.bytes().all(|b| b.is_ascii_digit()) {
                    if id.len() > 1 && id.starts_with('0') {
                        return Err(format!(
                            "malformed version '{}' (numeric pre-release identifier '{}' has a leading zero)",
                            text, id
                        ));
                    }
                    let n = id.parse::<u64>().map_err(|_| {
                        format!("malformed version '{}' (pre-release number '{}')", text, id)
                    })?;
                    pre.push(PreId::Numeric(n));
                } else {
                    pre.push(PreId::Alpha(id.to_string()));
                }
            }
        }
        let mut build = Vec::new();
        if let Some(b) = build_str {
            if b.is_empty() {
                return Err(format!(
                    "malformed version '{}' (empty build metadata)",
                    text
                ));
            }
            for id in b.split('.') {
                if !valid_ident_chars(id) {
                    return Err(format!(
                        "malformed version '{}' (invalid build identifier '{}')",
                        text, id
                    ));
                }
                build.push(id.to_string());
            }
        }
        Ok(Version {
            major: nums[0],
            minor: nums[1],
            patch: nums[2],
            pre,
            build,
        })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            write!(f, "-")?;
            for (i, id) in self.pre.iter().enumerate() {
                if i > 0 {
                    write!(f, ".")?;
                }
                write!(f, "{}", id)?;
            }
        }
        if !self.build.is_empty() {
            write!(f, "+{}", self.build.join("."))?;
        }
        Ok(())
    }
}

/// A version constraint declared on a dependency or compiler requirement.
#[derive(Debug, Clone, PartialEq)]
pub enum Constraint {
    /// `^x.y.z`: standard SemVer compatibility range.
    Caret(Version),
    /// `~x.y.z`: same major & minor, at least patch.
    Tilde(Version),
    /// `>=x.y.z`.
    AtLeast(Version),
    /// `<=x.y.z`.
    AtMost(Version),
    /// `>x.y.z`.
    Greater(Version),
    /// `<x.y.z`.
    Less(Version),
    /// `=x.y.z` (or bare `x.y.z`).
    Exact(Version),
    /// `*` (matches any valid version).
    Any,
    /// Comma-separated compound AND constraint (e.g. `>=1.0.0, <2.0.0`).
    All(Vec<Constraint>),
}

impl Constraint {
    /// Parse `^1.2.3`, `~1.2.3`, `>=1.2`, `<=2.0`, `>1.0`, `<2.0`, `=1.2.3`,
    /// bare `1.2.3`, `*`, or comma-separated combinations (`>=1.0.0, <2.0.0`).
    pub fn parse(text: &str) -> Result<Constraint, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("empty version constraint".to_string());
        }
        // PKG-04: comma-separated AND (`>=1.0, <2.0`) and space-separated AND
        // (`>=1.0 <2.0`) are both accepted.
        let items: Vec<&str> = if trimmed.contains(',') {
            trimmed.split(',').map(str::trim).collect()
        } else if trimmed.split_whitespace().count() > 1 {
            trimmed.split_whitespace().collect()
        } else {
            vec![trimmed]
        };
        if items.len() > 1 {
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                if item.is_empty() {
                    return Err(format!("malformed compound constraint '{}'", text));
                }
                parts.push(Self::parse_single(item)?);
            }
            return Ok(Constraint::All(parts));
        }
        Self::parse_single(items[0])
    }

    fn parse_single(text: &str) -> Result<Constraint, String> {
        let text = text.trim();
        if text == "*" {
            return Ok(Constraint::Any);
        }
        if let Some(rest) = text.strip_prefix('^') {
            return Ok(Constraint::Caret(Version::parse(rest)?));
        }
        // PKG-04: `~>` is a tilde alias.
        if let Some(rest) = text.strip_prefix("~>") {
            return Ok(Constraint::Tilde(Version::parse(rest)?));
        }
        if let Some(rest) = text.strip_prefix('~') {
            return Ok(Constraint::Tilde(Version::parse(rest)?));
        }
        if let Some(rest) = text.strip_prefix(">=") {
            return Ok(Constraint::AtLeast(Version::parse(rest)?));
        }
        if let Some(rest) = text.strip_prefix("<=") {
            return Ok(Constraint::AtMost(Version::parse(rest)?));
        }
        if let Some(rest) = text.strip_prefix('>') {
            return Ok(Constraint::Greater(Version::parse(rest)?));
        }
        if let Some(rest) = text.strip_prefix('<') {
            return Ok(Constraint::Less(Version::parse(rest)?));
        }
        let rest = text.strip_prefix('=').unwrap_or(text);
        Ok(Constraint::Exact(Version::parse(rest)?))
    }

    /// Does `v` satisfy this constraint?
    ///
    /// PKG-04: a pre-release version only satisfies a comparator whose own
    /// version carries a pre-release on the same `major.minor.patch` tuple
    /// (SemVer 2.0.0 convention: pre-releases are excluded unless requested).
    pub fn matches(&self, v: &Version) -> bool {
        let pre_ok = |want: &Version| -> bool {
            v.pre.is_empty()
                || (!want.pre.is_empty()
                    && v.major == want.major
                    && v.minor == want.minor
                    && v.patch == want.patch)
        };
        match self {
            Constraint::Exact(want) => pre_ok(want) && v == want,
            Constraint::AtLeast(want) => pre_ok(want) && v >= want,
            Constraint::AtMost(want) => pre_ok(want) && v <= want,
            Constraint::Greater(want) => pre_ok(want) && v > want,
            Constraint::Less(want) => pre_ok(want) && v < want,
            Constraint::Any => v.pre.is_empty(),
            Constraint::Tilde(want) => {
                pre_ok(want)
                    && v.major == want.major
                    && v.minor == want.minor
                    && v.patch >= want.patch
            }
            Constraint::Caret(want) => {
                if !pre_ok(want) {
                    return false;
                }
                if want.major > 0 {
                    v.major == want.major && (v.minor, v.patch) >= (want.minor, want.patch)
                } else if want.minor > 0 {
                    v.major == 0 && v.minor == want.minor && v.patch >= want.patch
                } else {
                    v == want
                }
            }
            Constraint::All(parts) => parts.iter().all(|c| c.matches(v)),
        }
    }

    /// Parse `ver` and evaluate [`Constraint::matches`].
    pub fn matches_version_text(&self, ver: &str) -> Result<bool, String> {
        let parsed = Version::parse(ver)?;
        Ok(self.matches(&parsed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caret_zero_minor_and_patch_follow_semver() {
        let c02 = Constraint::parse("^0.2.1").unwrap();
        assert!(c02.matches(&Version::parse("0.2.1").unwrap()));
        assert!(c02.matches(&Version::parse("0.2.9").unwrap()));
        assert!(!c02.matches(&Version::parse("0.2.0").unwrap()));
        assert!(!c02.matches(&Version::parse("0.3.0").unwrap()));

        let c003 = Constraint::parse("^0.0.3").unwrap();
        assert!(c003.matches(&Version::parse("0.0.3").unwrap()));
        assert!(!c003.matches(&Version::parse("0.0.4").unwrap()));
        assert!(!c003.matches(&Version::parse("0.1.0").unwrap()));
    }

    #[test]
    fn tilde_and_compound_ranges_match_correctly() {
        let tilde = Constraint::parse("~1.2.3").unwrap();
        assert!(tilde.matches(&Version::parse("1.2.3").unwrap()));
        assert!(tilde.matches(&Version::parse("1.2.9").unwrap()));
        assert!(!tilde.matches(&Version::parse("1.3.0").unwrap()));

        let range = Constraint::parse(">=1.0.0, <2.0.0").unwrap();
        assert!(range.matches(&Version::parse("1.0.0").unwrap()));
        assert!(range.matches(&Version::parse("1.9.9").unwrap()));
        assert!(!range.matches(&Version::parse("2.0.0").unwrap()));
        assert!(!range.matches(&Version::parse("0.9.9").unwrap()));
    }

    /// PKG-04: pre-release/build metadata parse, ordering follows SemVer §11,
    /// and pre-releases are excluded from plain constraints.
    #[test]
    fn prerelease_and_build_metadata_follow_semver_2() {
        let a = Version::parse("1.0.0-alpha").unwrap();
        let b = Version::parse("1.0.0-alpha.1").unwrap();
        let c = Version::parse("1.0.0-beta").unwrap();
        let d = Version::parse("1.0.0").unwrap();
        assert!(a < b && b < c && c < d);
        assert_eq!(
            Version::parse("1.0.0-alpha.1").unwrap(),
            a.clone().max(b.clone())
        );
        // Build metadata is ignored for precedence/equality but preserved.
        let e = Version::parse("1.0.0+build.5").unwrap();
        assert_eq!(d, e);
        assert_eq!(e.to_string(), "1.0.0+build.5");
        assert_eq!(a.to_string(), "1.0.0-alpha");
        assert_eq!(
            Version::parse("1.0.0-rc.1+sha.abc").unwrap().to_string(),
            "1.0.0-rc.1+sha.abc"
        );
        // Malformed identifiers are rejected.
        assert!(Version::parse("1.0.0-").is_err());
        assert!(Version::parse("1.0.0+").is_err());
        assert!(Version::parse("1.0.0-01").is_err());
        assert!(Version::parse("1.0.0-a_b").is_err());
        // Pre-releases are excluded from plain constraints unless requested.
        let plain = Constraint::parse(">=1.0.0").unwrap();
        assert!(!plain.matches(&Version::parse("1.1.0-beta").unwrap()));
        let requested = Constraint::parse(">=1.0.0-alpha").unwrap();
        assert!(requested.matches(&Version::parse("1.0.0-beta").unwrap()));
        // Space-separated compound and `~>` alias.
        let spaced = Constraint::parse(">=1.0.0 <2.0.0").unwrap();
        assert!(spaced.matches(&Version::parse("1.5.0").unwrap()));
        assert!(!spaced.matches(&Version::parse("2.0.0").unwrap()));
        let tilde_alias = Constraint::parse("~>1.2.3").unwrap();
        assert!(tilde_alias.matches(&Version::parse("1.2.4").unwrap()));
    }
}
