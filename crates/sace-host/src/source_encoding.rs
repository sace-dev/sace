//! Map source bytes to Unicode for analysis without guessing legacy encodings.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

/// Repo-relative policy file for explicit legacy source encodings.
pub const SOURCE_ENCODINGS_PATH: &str = ".sace-encodings";

/// A bound for the policy file itself, independent of source file size.
pub const SOURCE_ENCODINGS_MAX_BYTES: u64 = 1 << 20;

/// Encoding for a source file. The file's original bytes are independent of its decoded text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SourceEncoding {
    /// UTF-8 with any leading BOM kept as part of the source.
    #[default]
    Utf8,
    /// ISO-8859-1, with each byte mapping to its same-numbered Unicode code point.
    Latin1,
}

/// A byte sequence that cannot be analyzed as source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceDecodeError {
    /// A NUL byte marks opaque content.
    Binary(usize),
    /// UTF-8 decoding failed here and no legacy encoding was declared.
    InvalidUtf8(usize),
}

impl fmt::Display for SourceDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Binary(offset) => write!(f, "NUL byte at offset {offset}"),
            Self::InvalidUtf8(offset) => write!(f, "invalid UTF-8 at offset {offset}"),
        }
    }
}

/// A character that cannot be represented in the selected source encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceEncodeError {
    /// Offset within the analyzed UTF-8 text.
    pub offset: usize,
    /// The character at that offset.
    pub character: char,
}

impl fmt::Display for SourceEncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "character {:?} cannot be written in ISO-8859-1",
            self.character
        )
    }
}

fn latin1_byte((offset, character): (usize, char)) -> Result<u8, SourceEncodeError> {
    u8::try_from(u32::from(character)).map_err(|_| SourceEncodeError { offset, character })
}

impl SourceEncoding {
    /// Whether a prefix proves a source is opaque. A partial UTF-8 character at the end
    /// of the prefix is inconclusive.
    pub fn is_opaque_prefix(self, prefix: &[u8]) -> bool {
        prefix.contains(&0)
            || (self == Self::Utf8
                && std::str::from_utf8(prefix).is_err_and(|error| error.error_len().is_some()))
    }

    /// Count text bytes without buffering the source. NUL or invalid text in the declared
    /// encoding returns `None`.
    ///
    /// # Errors
    /// Propagates failure to read the source.
    pub fn text_source_len(self, mut source: impl Read) -> io::Result<Option<u64>> {
        let mut buffer = [0; 8192];
        let mut carry = 0;
        let mut length = 0_u64;
        loop {
            let count = source.read(&mut buffer[carry..])?;
            if count == 0 {
                return Ok((carry == 0).then_some(length));
            }
            length = length.saturating_add(count as u64);
            let end = carry + count;
            if buffer[..end].contains(&0) {
                return Ok(None);
            }
            carry = 0;
            if self == Self::Utf8
                && let Err(partial) = std::str::from_utf8(&buffer[..end])
            {
                if partial.error_len().is_some() {
                    return Ok(None);
                }
                let consumed = partial.valid_up_to();
                buffer.copy_within(consumed..end, 0);
                carry = end - consumed;
            }
        }
    }

    /// Decode text losslessly. A declared encoding still rejects NUL-containing files.
    pub fn decode(self, bytes: Vec<u8>) -> Result<String, SourceDecodeError> {
        if bytes.contains(&0) {
            let offset = bytes.iter().position(|byte| *byte == 0).unwrap_or_default();
            return Err(SourceDecodeError::Binary(offset));
        }
        match self {
            Self::Utf8 => String::from_utf8(bytes)
                .map_err(|error| SourceDecodeError::InvalidUtf8(error.utf8_error().valid_up_to())),
            Self::Latin1 => {
                let extra = bytes.iter().filter(|byte| !byte.is_ascii()).count();
                let mut text = String::with_capacity(bytes.len() + extra);
                text.extend(bytes.into_iter().map(char::from));
                Ok(text)
            }
        }
    }

    /// Count the encoded bytes without allocating a second buffer, rejecting unrepresentable
    /// characters.
    pub fn encoded_len(self, text: &str) -> Result<usize, SourceEncodeError> {
        match self {
            Self::Utf8 => Ok(text.len()),
            Self::Latin1 => {
                let mut bytes = 0;
                for character in text.char_indices() {
                    latin1_byte(character)?;
                    bytes += 1;
                }
                Ok(bytes)
            }
        }
    }

    /// Encode analyzed text for writing source bytes. An unrepresentable edit fails explicitly.
    pub fn encode(self, text: String) -> Result<Vec<u8>, SourceEncodeError> {
        match self {
            Self::Utf8 => Ok(text.into_bytes()),
            Self::Latin1 => text.char_indices().map(latin1_byte).collect(),
        }
    }
}

/// Exact-path legacy encoding declarations. Every other path is UTF-8.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceEncodings(BTreeSet<String>);

impl SourceEncodings {
    /// Read the encoding policy. A missing policy uses UTF-8 for every path.
    pub fn load(root: &Path) -> Result<Self, String> {
        let path = root.join(SOURCE_ENCODINGS_PATH);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Err(format!("{SOURCE_ENCODINGS_PATH} must be a regular file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(format!("read {SOURCE_ENCODINGS_PATH}: {error}")),
        }
        let mut bytes = Vec::new();
        fs::File::open(path)
            .and_then(|file| {
                file.take(SOURCE_ENCODINGS_MAX_BYTES + 1)
                    .read_to_end(&mut bytes)
            })
            .map_err(|error| format!("read {SOURCE_ENCODINGS_PATH}: {error}"))?;
        Self::from_bytes(&bytes)
    }

    /// Parse UTF-8 project policy bytes, as read from a checkout or a pinned source revision.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > SOURCE_ENCODINGS_MAX_BYTES {
            return Err(format!(
                "{SOURCE_ENCODINGS_PATH} exceeds {SOURCE_ENCODINGS_MAX_BYTES} bytes"
            ));
        }
        let text = std::str::from_utf8(bytes)
            .map_err(|error| format!("{SOURCE_ENCODINGS_PATH}: {error}"))?;
        Self::parse(text)
    }

    /// Parse `latin-1 PATH` declarations. Paths use repository-relative spellings.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut paths = BTreeSet::new();
        for (line, entry) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            let entry = entry.trim();
            if entry.is_empty() || entry.starts_with('#') {
                continue;
            }
            let error = |detail| format!("{SOURCE_ENCODINGS_PATH}:{}: {detail}", line + 1);
            let Some(("latin-1", path)) = entry.split_once(char::is_whitespace) else {
                return Err(error("expected `latin-1 PATH`"));
            };
            let path = path.trim_start();
            if !super::discovery::plain_relative(path) || path == SOURCE_ENCODINGS_PATH {
                return Err(error(
                    "expected a plain source path relative to the project root",
                ));
            }
            if !paths.insert(path.to_owned()) {
                return Err(error("duplicate source path"));
            }
        }
        Ok(Self(paths))
    }

    /// Declared encoding for `path` or UTF-8.
    pub fn for_path(&self, path: &str) -> SourceEncoding {
        if self.0.contains(path) {
            SourceEncoding::Latin1
        } else {
            SourceEncoding::Utf8
        }
    }

    /// Repo-relative paths explicitly declared in this policy.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_non_nul_latin1_byte_round_trips() {
        let hostile_bytes = (1..=u8::MAX).collect::<Vec<_>>();
        let text = SourceEncoding::Latin1
            .decode(hostile_bytes.clone())
            .unwrap();
        assert_eq!(SourceEncoding::Latin1.encode(text).unwrap(), hostile_bytes);
        assert_eq!(
            SourceEncoding::Latin1.decode(vec![0xff, 0, 0xfe]),
            Err(SourceDecodeError::Binary(1))
        );
        assert_eq!(
            SourceEncoding::Utf8.decode(vec![0xff]),
            Err(SourceDecodeError::InvalidUtf8(0))
        );
        assert!(SourceEncoding::Latin1.encode("😀".to_owned()).is_err());
        assert!(!SourceEncoding::Latin1.is_opaque_prefix(b"caf\xe9"));
        assert!(SourceEncoding::Utf8.is_opaque_prefix(b"caf\xe9!"));
        assert!(!SourceEncoding::Utf8.is_opaque_prefix(b"caf\xc3"));
        assert!(SourceEncoding::Latin1.is_opaque_prefix(b"\xe9\0"));
    }

    #[test]
    fn stream_detection_preserves_split_characters_and_finds_opaque_suffixes() {
        let mut bytes = vec![b'a'; 8191];
        bytes.extend_from_slice("é".as_bytes());
        assert_eq!(
            SourceEncoding::Utf8
                .text_source_len(bytes.as_slice())
                .unwrap(),
            Some(8193)
        );
        bytes.pop();
        assert_eq!(
            SourceEncoding::Utf8
                .text_source_len(bytes.as_slice())
                .unwrap(),
            None
        );
        assert_eq!(
            SourceEncoding::Latin1
                .text_source_len(bytes.as_slice())
                .unwrap(),
            Some(8192)
        );
        bytes.push(0);
        assert_eq!(
            SourceEncoding::Latin1
                .text_source_len(bytes.as_slice())
                .unwrap(),
            None
        );
    }

    #[test]
    fn declarations_are_exact_and_invalid_rules_report_the_line() {
        let encoding = SourceEncodings::parse(
            "\u{feff}# legacy imports\r\nlatin-1 assets/File with spaces.FIL\r\n",
        )
        .unwrap();
        assert_eq!(
            encoding.for_path("assets/File with spaces.FIL"),
            SourceEncoding::Latin1
        );
        assert_eq!(
            encoding.for_path("assets/file with spaces.FIL"),
            SourceEncoding::Utf8
        );
        for rule in [
            "latin-1",
            "latin-1 ../outside",
            "latin-1 C:/outside",
            "latin-1 .sace-encodings",
            "utf-16 x",
        ] {
            assert!(
                SourceEncodings::parse(&format!("# header\n{rule}"))
                    .unwrap_err()
                    .starts_with(".sace-encodings:2:")
            );
        }
        assert!(SourceEncodings::parse("latin-1 x\nlatin-1 x").is_err());
    }
}
