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

pub fn component(text: &str) -> String {
    sanitized_component(text, 120)
}

pub(crate) const MEDIA_FILENAME_LIMIT: usize = 15;

pub(crate) fn media_filename(title: &str, extension: &str) -> Result<String> {
    // The extension is validated ASCII. Always leave room for a nonempty title.
    let limit = MEDIA_FILENAME_LIMIT.checked_sub(1 + extension.len()).filter(|&n| n > 0)
        .ok_or_else(|| invalid("selected media extension is too long for a 15-character device filename"))?;
    let mut title: String = title.trim().chars().take(limit).map(portable_char).collect();
    title.truncate(title.trim_end_matches(['.', ' ']).len());
    if title.is_empty() { title.push_str(&"Unknown"[..limit.min("Unknown".len())]); }
    if reserved(&title) {
        let end = title.char_indices().nth(limit - 1).map_or(title.len(), |(i, _)| i);
        title.truncate(end);
        title.truncate(title.trim_end_matches(['.', ' ']).len());
        title.insert(0, '_');
    }
    Ok(format!("{title}.{extension}"))
}

pub(crate) fn previous_media_filename(title: &str, extension: &str) -> String {
    format!("{}.{extension}", sanitized_component(title, 120 - 1 - extension.len()))
}

fn portable_char(c: char) -> char {
    if c.is_control() || "/\\:*?\"<>|".contains(c) { '_' } else { c }
}

fn sanitized_component(text: &str, limit: usize) -> String {
    let mut out = String::new();
    for c in text.chars() {
        let c = portable_char(c);
        if out.len() + c.len_utf8() > limit { break; }
        out.push(c);
    }
    let out = out.trim().trim_end_matches(['.', ' ']);
    if out.is_empty() || out == "." || out == ".." { return "Unknown".into(); }
    if reserved(out) {
        let end = out.floor_char_boundary(limit - 1);
        format!("_{}", out[..end].trim_end_matches(['.', ' ']))
    } else { out.into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_filename_uses_only_the_portable_title_and_audio_extension() {
        assert_eq!(media_filename(" Blue in Green ", "mp3").unwrap(), "Blue in Gre.mp3");
        assert_eq!(media_filename("Blue in Green", "flac").unwrap(), "Blue in Gr.flac");
        assert_eq!(media_filename("A: B?", "m4a").unwrap(), "A_ B_.m4a");
        assert_eq!(media_filename("...", "flac").unwrap(), "Unknown.flac");
        assert_eq!(media_filename("CON", "flac").unwrap(), "_CON.flac");
        assert!(media_filename("Title", "abcdefghijklmn").is_err());
        let name = media_filename(&"界".repeat(80), "flac").unwrap();
        assert_eq!(name, format!("{}.flac", "界".repeat(10)));
        assert!(name.chars().count() == MEDIA_FILENAME_LIMIT && RelativePath::new(name).is_ok());
    }
}
