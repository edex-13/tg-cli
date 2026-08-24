//! Copying text to the Windows clipboard without pulling in a dependency.
//!
//! `clip.exe` ships with Windows and reads from stdin. The catch is encoding: piping
//! UTF-8 makes it interpret the bytes in the console code page, so accents and box
//! characters come out mangled. UTF-16LE with a BOM is what it understands natively.

use anyhow::{Context, Result};
use std::io::Write;
use std::process::{Command, Stdio};

/// Put `text` on the clipboard. Returns how many lines were copied.
pub fn copy(text: &str) -> Result<usize> {
    let mut child = Command::new("clip")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("no encontré `clip` para copiar al portapapeles")?;

    {
        let stdin = child
            .stdin
            .as_mut()
            .context("no pude escribir en la entrada de `clip`")?;
        stdin.write_all(&to_utf16le_with_bom(text))?;
    }
    let status = child.wait().context("`clip` no terminó correctamente")?;
    if !status.success() {
        anyhow::bail!("`clip` terminó con {}", status);
    }
    Ok(text.lines().count())
}

/// UTF-16LE plus the byte-order mark that tells `clip.exe` it is Unicode.
fn to_utf16le_with_bom(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 2 + 2);
    out.extend_from_slice(&[0xFF, 0xFE]); // BOM
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_bom_then_little_endian_units() {
        let bytes = to_utf16le_with_bom("Ab");
        assert_eq!(bytes, vec![0xFF, 0xFE, b'A', 0x00, b'b', 0x00]);
    }

    #[test]
    fn encodes_accents_and_box_drawing() {
        // The characters that came out wrong when piping UTF-8.
        let bytes = to_utf16le_with_bom("ó");
        assert_eq!(bytes, vec![0xFF, 0xFE, 0xF3, 0x00]);
        let bytes = to_utf16le_with_bom("─");
        assert_eq!(bytes, vec![0xFF, 0xFE, 0x00, 0x25]);
    }

    #[test]
    fn handles_empty_text() {
        assert_eq!(to_utf16le_with_bom(""), vec![0xFF, 0xFE]);
    }

    #[test]
    fn counts_lines_not_bytes() {
        // `copy` reports lines; verify the counting rule it uses.
        assert_eq!("a\nb\nc".lines().count(), 3);
        assert_eq!("solo una".lines().count(), 1);
    }
}
