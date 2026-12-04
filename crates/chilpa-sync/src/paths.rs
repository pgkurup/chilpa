use crate::{invalid, Result};
use serde::{Deserialize, Deserializer, Serialize};

/// A portable, slash-separated path relative to the selected sync root.
/// I validate on deserialization as well as at the transport boundary.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct RelativePath(String);

impl RelativePath {
    pub fn new(text: impl Into<String>) -> Result<Self> {
        let text = text.into();
        if text.is_empty() || text.len() > 1024 || text.split('/').any(|s| !valid_component(s)) {
            return Err(invalid("invalid portable device path"));
        }
        Ok(Self(text))
    }
    pub fn as_str(&self) -> &str { &self.0 }
    pub fn parent(&self) -> Option<Self> { self.0.rsplit_once('/').map(|(p, _)| Self(p.into())) }
    pub fn filename(&self) -> &str { self.0.rsplit('/').next().unwrap() }
}
impl<'de> Deserialize<'de> for RelativePath {
    fn deserialize<D: Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        Self::new(String::deserialize(de)?).map_err(serde::de::Error::custom)
    }
}
impl std::fmt::Display for RelativePath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}

fn reserved(text: &str) -> bool {
    let stem = text.split('.').next().unwrap_or("").to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|p| stem.strip_prefix(p).is_some_and(|s| s.len() == 1 && matches!(s.as_bytes()[0], b'1'..=b'9')))
}
fn valid_component(text: &str) -> bool {
    !text.is_empty() && text != "." && text != ".." && text.len() <= 240
        && !text.ends_with(['.', ' ']) && !reserved(text)
        && !text.chars().any(|c| c.is_control() || "/\\:*?\"<>|".contains(c))
}

const COMPONENT_BYTE_LIMIT: usize = 120;
const MEDIA_TITLE_CHAR_LIMIT: usize = 45;

pub fn component(text: &str) -> String {
    sanitized_component(text, COMPONENT_BYTE_LIMIT, usize::MAX)
}

pub(crate) fn media_filename(title: &str, extension: &str) -> String {
    // At most 45 four-byte characters plus a dot and a 16-byte extension fit a portable path component.
    format!("{}.{extension}", sanitized_component(title.trim(), usize::MAX, MEDIA_TITLE_CHAR_LIMIT))
}

fn portable_char(c: char) -> char {
    if c.is_control() || "/\\:*?\"<>|".contains(c) { '_' } else { c }
}

fn sanitized_component(text: &str, byte_limit: usize, char_limit: usize) -> String {
    let mut out = String::new();
    for c in text.chars().take(char_limit) {
        let c = portable_char(c);
        if out.len() + c.len_utf8() > byte_limit { break; }
        out.push(c);
    }
    let out = out.trim().trim_end_matches(['.', ' ']);
    if out.is_empty() || out == "." || out == ".." { return "Unknown".into(); }
    if reserved(out) {
        let end = out.floor_char_boundary(byte_limit - 1)
            .min(out.char_indices().nth(char_limit - 1).map_or(out.len(), |(index, _)| index));
        format!("_{}", out[..end].trim_end_matches(['.', ' ']))
    } else { out.into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_filename_uses_only_the_portable_title_and_audio_extension() {
        assert_eq!(media_filename(" Blue in Green ", "mp3"), "Blue in Green.mp3");
        assert_eq!(media_filename("Blue in Green", "flac"), "Blue in Green.flac");
        assert_eq!(media_filename("A: B?", "m4a"), "A_ B_.m4a");
        assert_eq!(media_filename("...", "flac"), "Unknown.flac");
        assert_eq!(media_filename("CON", "flac"), "_CON.flac");
        assert_eq!(media_filename("Title", "abcdefghijklmnop"), "Title.abcdefghijklmnop");
        assert_eq!(media_filename(&"a".repeat(45), "mp3"), format!("{}.mp3", "a".repeat(45)));
        assert_eq!(media_filename(&"a".repeat(46), "flac"), format!("{}.flac", "a".repeat(45)));
        let name = media_filename(&"界".repeat(80), "flac");
        assert_eq!(name, format!("{}.flac", "界".repeat(45)));
        assert!(RelativePath::new(name).is_ok());
        let reserved = media_filename(&format!("CON.{}", "界".repeat(45)), "flac");
        assert_eq!(reserved, format!("_CON.{}.flac", "界".repeat(40)));
        assert!(RelativePath::new(reserved).is_ok());
    }
}
