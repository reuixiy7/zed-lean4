//! Local source links understood by Zed's Markdown preview.

use crate::infoview::SourcePosition;
use std::path::Path;

/// A Markdown link to a local Lean source position.
///
/// Zed's path links count Unicode scalars, whereas Lean uses UTF-16 columns.
/// Without the source line, preserve the line and omit the uncertain column.
pub fn source_link(
    label: &str,
    uri: &str,
    position: &SourcePosition,
    markdown_file: &Path,
    source_line: Option<&str>,
) -> Option<String> {
    let destination = destination(uri, position, markdown_file, source_line)?;
    let mut escaped = String::with_capacity(label.len());
    for ch in label.chars() {
        if ch.is_control() {
            escaped.push(' ');
        } else {
            if matches!(ch, '\\' | '[' | ']' | '`' | '*' | '_' | '<' | '>') {
                escaped.push('\\');
            }
            escaped.push(ch);
        }
    }
    Some(format!("[{escaped}]({destination})"))
}

/// An encoded native path with a one-based `#LlineCcolumn` position.
///
/// Use native paths rather than `file://` links: Zed processes source positions
/// on native path links before opening the editor. Relative paths are resolved
/// from the Markdown file's parent, not from the workspace root.
pub fn destination(
    uri: &str,
    position: &SourcePosition,
    markdown_file: &Path,
    source_line: Option<&str>,
) -> Option<String> {
    let target = local_path(uri)?;
    let path = markdown_file
        .to_str()
        .and_then(LexicalPath::parse)
        .map(|mut markdown| {
            markdown.parts.pop();
            target.relative_to(&markdown)
        })
        .unwrap_or_else(|| target.absolute());
    // The Zed fragment parser accepts u32 coordinates.
    let row = u32::try_from(position.line.checked_add(1)?).ok()?;
    let mut out = encode_path(&path);
    out.push_str(&format!("#L{row}"));
    if let Some(line) = source_line {
        let mut units = 0u64;
        let mut column = 1u32;
        for ch in line.chars().take_while(|ch| !matches!(ch, '\r' | '\n')) {
            let next = units + ch.len_utf16() as u64;
            if next > position.character {
                break;
            }
            units = next;
            column = column.checked_add(1)?;
        }
        out.push_str(&format!("C{column}"));
    }
    Some(out)
}

fn local_path(uri: &str) -> Option<LexicalPath> {
    let (scheme, rest) = uri.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let rest = rest.strip_prefix("//")?;
    let slash = rest.find('/')?;
    let authority = &rest[..slash];
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let encoded = &rest[slash..];
    if encoded.contains(['?', '#', '\\']) {
        return None;
    }
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut bytes = encoded.bytes();
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let hi = (bytes.next()? as char).to_digit(16)?;
            let lo = (bytes.next()? as char).to_digit(16)?;
            (hi * 16 + lo) as u8
        } else {
            byte
        });
    }
    let path = String::from_utf8(decoded).ok()?;
    if path.chars().any(char::is_control) || path.contains('\\') {
        return None;
    }
    let path = if path.as_bytes().get(2) == Some(&b':') {
        path.strip_prefix('/')?
    } else {
        &path
    };
    LexicalPath::parse(path)
}

struct LexicalPath {
    root: String,
    parts: Vec<String>,
}

impl LexicalPath {
    fn parse(path: &str) -> Option<Self> {
        let path = path.replace('\\', "/");
        if path.starts_with("//") || path.chars().any(char::is_control) {
            return None;
        }
        let (root, suffix) = if path.as_bytes().first()?.is_ascii_alphabetic()
            && path.as_bytes().get(1..3) == Some(b":/")
        {
            (path[..2].to_owned(), &path[3..])
        } else {
            (String::new(), path.strip_prefix('/')?)
        };
        let mut parts = Vec::new();
        for part in suffix.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                _ => parts.push(part.to_owned()),
            }
        }
        Some(Self { root, parts })
    }

    fn absolute(&self) -> String {
        format!("{}/{}", self.root, self.parts.join("/"))
    }

    fn relative_to(&self, base: &Self) -> String {
        if !self.root.eq_ignore_ascii_case(&base.root) {
            return self.absolute();
        }
        let common = self
            .parts
            .iter()
            .zip(&base.parts)
            .take_while(|(a, b)| {
                if self.root.is_empty() {
                    a == b
                } else {
                    a.eq_ignore_ascii_case(b)
                }
            })
            .count();
        let parts: Vec<_> = std::iter::repeat_n("..", base.parts.len() - common)
            .chain(self.parts[common..].iter().map(String::as_str))
            .collect();
        if parts.is_empty() {
            ".".into()
        } else {
            parts.join("/")
        }
    }
}

fn encode_path(path: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        // A literal drive colon makes Zed treat the path as a URI scheme,
        // bypassing its source-position fragment parser. It decodes the path
        // after parsing the fragment, so percent-encode the colon as well.
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 15) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pos(line: u64, character: u64) -> SourcePosition {
        SourcePosition { line, character }
    }

    #[test]
    fn windows_relative_to_infoview_directory() {
        let link = source_link(
            "Nat.add",
            "file:///C:/Work/Project/Main.lean",
            &pos(8, 6),
            Path::new("C:\\Work\\Project\\.lake\\InfoView.md"),
            Some("α 😀 def"),
        );
        assert_eq!(link.as_deref(), Some("[Nat.add](../Main.lean#L9C6)"));
    }

    #[test]
    fn encoded_filename_and_label_cannot_change_markdown_structure() {
        let link = source_link(
            "[定义]*`<x>\\\n",
            "file:///tmp/project/%E4%B8%AD%20%28x%29%23%25.lean",
            &pos(0, 0),
            Path::new("/tmp/project/.lake/InfoView.md"),
            Some(""),
        );
        assert_eq!(
            link.as_deref(),
            Some("[\\[定义\\]\\*\\`\\<x\\>\\\\ ](../%E4%B8%AD%20%28x%29%23%25.lean#L1C1)")
        );
    }

    #[test]
    fn preserves_absolute_path_across_drives_or_without_absolute_base() {
        let uri = "file:///D:/Mathlib/Foo.lean";
        for base in ["C:/project/.lake/InfoView.md", ".lake/InfoView.md"] {
            assert_eq!(
                destination(uri, &pos(1, 4), Path::new(base), None).as_deref(),
                Some("D%3A/Mathlib/Foo.lean#L2")
            );
        }
    }

    #[test]
    fn unix_relative_paths_are_case_sensitive_but_windows_are_not() {
        assert_eq!(
            destination(
                "file:///tmp/A/F.lean",
                &pos(0, 0),
                Path::new("/tmp/a/.lake/InfoView.md"),
                None
            )
            .as_deref(),
            Some("../../A/F.lean#L1")
        );
        assert_eq!(
            destination(
                "file:///c:/PROJECT/F.lean",
                &pos(0, 0),
                Path::new("C:/project/.lake/InfoView.md"),
                None
            )
            .as_deref(),
            Some("../F.lean#L1")
        );
    }

    #[test]
    fn converts_utf16_to_scalar_column_and_clips_to_line() {
        let uri = "file:///tmp/F.lean";
        let base = Path::new("/tmp/.lake/InfoView.md");
        for (utf16, scalar) in [(0, 1), (1, 2), (2, 2), (3, 3), (4, 4), (99, 4)] {
            let actual = destination(uri, &pos(0, utf16), base, Some("α😀x\r\n"));
            assert_eq!(actual, Some(format!("../F.lean#L1C{scalar}")));
        }
        assert_eq!(
            destination(uri, &pos(0, 99), base, None).as_deref(),
            Some("../F.lean#L1")
        );
    }

    #[test]
    fn only_accepts_well_formed_local_file_uris() {
        let base = Path::new("/tmp/.lake/InfoView.md");
        for uri in [
            "https://example.org/F.lean",
            "command:run",
            "file://server/F.lean",
            "file://localhost:9/F.lean",
            "file:relative.lean",
            "file://relative.lean",
            "file:///F.lean#L5",
            "file:///F.lean?x",
            "file:///F%00.lean",
            "file:///F%0A.lean",
            "file:///F%FF.lean",
            "file:///F%.lean",
            "file:///F%2.lean",
            "file:///F%xx.lean",
            "file:////server/F.lean",
            "file:///%5C%5Cserver/F.lean",
        ] {
            assert!(destination(uri, &pos(0, 0), base, None).is_none(), "{uri}");
        }
        assert_eq!(
            destination("FILE://LOCALHOST/tmp/F.lean", &pos(0, 0), base, None).as_deref(),
            Some("../F.lean#L1")
        );
    }

    #[test]
    fn rejects_unrepresentable_coordinates() {
        for line in [u64::MAX, u32::MAX as u64] {
            assert!(
                destination(
                    "file:///tmp/F.lean",
                    &pos(line, 0),
                    Path::new("/tmp/.lake/InfoView.md"),
                    None
                )
                .is_none()
            );
        }
    }
}
