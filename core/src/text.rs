use std::{fs::File, io::Read, path::Path};

const MAXIMUM_LINES: usize = 6;
const MAXIMUM_LINE_LENGTH: usize = 120;

/// The start of a file if it is human-readable text, whatever its extension. Otherwise None.
pub fn first_lines(path: &Path) -> Option<String> {
    let mut data = Vec::new();
    File::open(path).ok()?.take(4096).read_to_end(&mut data).ok()?;
    let text = decode(&data)?.replace("\r\n", "\n").replace('\r', "\n");
    let excerpt: Vec<String> = text
        .split('\n')
        .take(MAXIMUM_LINES)
        .map(|line| {
            let mut short: String = line.chars().take(MAXIMUM_LINE_LENGTH).collect();
            if short.len() < line.len() {
                short.push('…');
            }
            short.replace('\t', "    ")
        })
        .collect();
    let excerpt = excerpt.join("\n");
    (!excerpt.trim().is_empty()).then_some(excerpt)
}

fn decode(data: &[u8]) -> Option<String> {
    let utf16 = |unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = data[2..].as_chunks().0.iter().map(|pair| unit(*pair)).collect();
        Some(String::from_utf16_lossy(&units))
    };
    match data {
        [0xFF, 0xFE, ..] => return utf16(u16::from_le_bytes),
        [0xFE, 0xFF, ..] => return utf16(u16::from_be_bytes),
        _ => {}
    }
    let text = match std::str::from_utf8(data) {
        Ok(text) => text,
        // The read can end in the middle of a character.
        Err(error) if error.error_len().is_none() => std::str::from_utf8(&data[..error.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    let is_binary = text.chars().any(|c| (c as u32) < 32 && !"\t\n\r\u{0C}\u{1B}".contains(c));
    (!is_binary).then(|| text.trim_start_matches('\u{FEFF}').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(data: &[u8]) -> Option<String> {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("file");
        std::fs::write(&path, data).unwrap();
        first_lines(&path)
    }

    #[test]
    fn shows_the_first_lines_of_text() {
        let text: Vec<String> = (1..=20).map(|n| format!("line {n}")).collect();
        let expected = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6";
        assert_eq!(lines(text.join("\n").as_bytes()).as_deref(), Some(expected));
        assert_eq!(lines(text.join("\r\n").as_bytes()).as_deref(), Some(expected));
        let utf16: Vec<u8> = "\u{FEFF}hé".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(lines(&utf16).as_deref(), Some("hé"));
    }

    #[test]
    fn handles_a_character_cut_in_half() {
        // 4096 is not a multiple of 3, so the read ends inside a character.
        assert!(lines("あ".repeat(3000).as_bytes()).unwrap().starts_with("ああ"));
    }

    #[test]
    fn ignores_binary_and_blank_files() {
        assert_eq!(lines(&[0, 1, 2, 0xFF, 0xFE, 0]), None);
        assert_eq!(lines(b""), None);
        assert_eq!(lines(b" \n\n"), None);
    }
}
