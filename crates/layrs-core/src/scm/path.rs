use super::error::{Result, ScmError};
use serde::{Deserialize, Deserializer, Serialize};
use std::fmt;
use unicode_normalization::UnicodeNormalization;

fn is_nfc(value: &str) -> bool {
    value.nfc().eq(value.chars())
}

fn validate_component(value: &str) -> Result<()> {
    if value.is_empty() || value == "." || value == ".." {
        return Err(ScmError::InvalidPath(
            "empty, dot and dot-dot components are forbidden".into(),
        ));
    }
    // ASCII text is its own NFC form, one scalar per byte: the same checks
    // without running the normalizer.
    let ascii = value.is_ascii();
    if (if ascii {
        value.len()
    } else {
        value.chars().count()
    }) > 255
    {
        return Err(ScmError::InvalidPath(
            "component exceeds 255 Unicode scalars".into(),
        ));
    }
    if value.contains(['/', '\\', '\0']) {
        return Err(ScmError::InvalidPath(
            "component contains a forbidden separator or NUL".into(),
        ));
    }
    if !ascii && !is_nfc(value) {
        return Err(ScmError::NonNfc(value.to_owned()));
    }
    Ok(())
}

/// Refuses a path that a disk may open inside `.git` or `.layrs`. To ask before
/// writing a path or recording a new one, not before reading one recorded
/// already. The same on every platform, as in git: Linux writes to these disks
/// too.
pub fn refuse_metadata(path: &str) -> Result<()> {
    let Some(name) = path.split('/').find(|name| is_metadata_name(name)) else {
        return Ok(());
    };
    Err(ScmError::InvalidPath(format!(
        "Layrs neither records nor writes {path:?}: some disks open `.git` or `.layrs` under the \
         name {name:?}, rename it"
    )))
}

/// Whether some disk opens `.git` or `.layrs` under this name: in any case,
/// with characters that HFS+ or ext4 ignores, by the short name NTFS gives them,
/// or before a colon, final dots or final spaces, which Windows drops.
fn is_metadata_name(name: &str) -> bool {
    // Almost every name stops here: a checkout checks hundreds of thousands.
    if name.starts_with(|c: char| c.is_ascii() && c != '.') && !name.contains('~') {
        return false;
    }
    let name = name.split(':').next().unwrap_or(name);
    let mut name = name.trim_end_matches(['.', ' ']).to_uppercase();
    if is_short_name(&name) {
        return true;
    }
    name.retain(|c| !is_invisible(c));
    matches!(name.as_str(), ".GIT" | ".LAYRS")
}

/// Unicode's `Default_Ignorable_Code_Point`.
fn is_invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}'
        | '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}'
        | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fff8}'
        | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
        | '\u{e0000}'..='\u{e0fff}')
}

/// Whether a disk may give this short name to `.git` or `.layrs`: `GIT~1` (up to 4
/// on Windows, to 9 for the FAT of Linux), or, once other names took these, two
/// letters and the checksum that Windows makes of the long name (`GI2837~1`), cut
/// when the number grows (`GI283~10`). The checksums are those of the lower-case
/// names, as git and Layrs create them.
fn is_short_name(name: &str) -> bool {
    let Some((base, number)) = name.split_once('~') else {
        return false;
    };
    let first = number.len() == 1 && matches!(base, "GIT" | "LAYRS");
    let later = name.len() == 8
        && base.len() > 2
        && ["GI2837", "LAF781"].iter().any(|sum| sum.starts_with(base));
    (first || later) && !number.starts_with('0') && number.bytes().all(|byte| byte.is_ascii_digit())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct RepoPathComponent(String);

impl RepoPathComponent {
    pub fn parse(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        validate_component(&value)?;
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RepoPathComponent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for RepoPathComponent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Self::parse(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct RepoPath(String);

impl RepoPath {
    pub fn parse(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        Self::check(&value)?;
        Ok(Self(value))
    }

    /// Whether `value` is a valid path (`parse` without keeping it).
    pub fn check(value: &str) -> Result<()> {
        if value.is_empty()
            || (if value.is_ascii() {
                value.len()
            } else {
                value.chars().count()
            }) > 32_768
            || value.starts_with('/')
        {
            return Err(ScmError::InvalidPath(
                "path must be a non-empty relative path".into(),
            ));
        }
        if value.len() >= 2
            && value.as_bytes()[0].is_ascii_alphabetic()
            && value.as_bytes()[1] == b':'
        {
            return Err(ScmError::InvalidPath("drive prefixes are forbidden".into()));
        }
        for component in value.split('/') {
            validate_component(component)?;
        }
        Ok(())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RepoPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for RepoPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Self::parse(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::{is_metadata_name, refuse_metadata};

    #[test]
    fn every_name_that_opens_metadata_is_known_and_no_other() {
        for name in [
            ".git",
            ".GIT",
            ".Layrs",
            "git~1",
            "GIT~4",
            "LAYRS~9",
            "gi2837~1",
            "LAF781~9",
            "GI283~10",
            "laf~1000",
            ".g\u{200c}it",
            "\u{feff}.git",
            ".layrs\u{206f}",
            ".g\u{ad}i\u{fe0f}t\u{e0001}",
            ".layr\u{17f}",
            ".git.",
            ".git ",
            ".layrs. .",
            ".layrs::$INDEX_ALLOCATION",
            "git~1 ",
        ] {
            assert!(is_metadata_name(name), "{name:?}");
        }
        for name in [
            "git",
            ".gitignore",
            ".git.old",
            "...",
            ":.git",
            ".git~1",
            "git~",
            "git~0",
            "git~old",
            "git~1.txt",
            "git~1~",
            "notes~1",
            "gitk~1",
            "git~12",
            "git~2024",
            "gif~2024",
            "layrs~12",
            "layrs~backup",
            "gi2837~",
            "gi283~1",
            "gi283~01",
            "gi283~1a",
            "gi7eba~1",
            "la~12345",
            "~1234567",
            "git\u{200c}~1",
            ".g\u{e9}it",
            "\u{200c}",
        ] {
            assert!(!is_metadata_name(name), "{name:?}");
        }
        refuse_metadata("docs/notes~1.txt").unwrap();
        let refused = refuse_metadata("docs/.g\u{200c}it/x").unwrap_err();
        assert!(
            refused.to_string().contains(r#"the name ".g\u{200c}it""#),
            "{refused}"
        );
    }
}
