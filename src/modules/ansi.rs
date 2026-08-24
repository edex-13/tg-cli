//! Cleaning child-process output before it reaches the log buffer.
//!
//! Maven and Spring Boot colour their output with ANSI escape sequences. Those are
//! meaningful on a terminal, but the TUI renders log lines as plain text through
//! ratatui, so the raw bytes show up as garbage like `←[0;39m` all over the screen.
//! Colour is also disabled at the source (see `supervisor::env_for`); this is the
//! defensive half, because not every logger honours those switches.

/// Tab stop used when expanding tabs. Java stack traces and Maven output are full of
/// them.
const TAB_WIDTH: usize = 4;

/// Remove ANSI escape sequences and normalise the text so it can be drawn safely in a
/// cell grid.
///
/// Two things beyond escapes will corrupt the *whole screen*, borders included:
///
///   * **Tabs.** A TUI writes the tab into one cell, but the terminal then advances the
///     cursor to the next tab stop. Everything after it shifts and the frame no longer
///     matches what the renderer thinks it drew.
///   * **Zero-width characters.** The renderer reserves a cell, the terminal advances
///     nothing, and the line drifts the other way.
///
/// So tabs are expanded to spaces and zero-width characters are dropped. Width-1 and
/// width-2 characters are kept: `unicode-width` here is the same version ratatui uses,
/// so both agree on how much room they take.
pub fn strip(input: &str) -> String {
    use unicode_width::UnicodeWidthChar;

    let mut out = String::with_capacity(input.len());
    // Column tracking so a tab lands on a real tab stop instead of a fixed run.
    let mut col = 0usize;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            // ESC — start of an escape sequence.
            '\u{1B}' => {
                match chars.peek() {
                    // CSI: ESC [ … final byte in @-~
                    Some('[') => {
                        chars.next();
                        for c in chars.by_ref() {
                            if ('\u{40}'..='\u{7E}').contains(&c) {
                                break;
                            }
                        }
                    }
                    // OSC: ESC ] … terminated by BEL or ESC \
                    Some(']') => {
                        chars.next();
                        while let Some(c) = chars.next() {
                            if c == '\u{07}' {
                                break;
                            }
                            if c == '\u{1B}' {
                                if chars.peek() == Some(&'\\') {
                                    chars.next();
                                }
                                break;
                            }
                        }
                    }
                    // Two-character sequences such as ESC ( B.
                    Some(_) => {
                        chars.next();
                    }
                    None => {}
                }
            }
            // Expand to the next tab stop: a raw tab desyncs the whole cell grid.
            '\t' => {
                let spaces = TAB_WIDTH - (col % TAB_WIDTH);
                for _ in 0..spaces {
                    out.push(' ');
                }
                col += spaces;
            }
            // Every other control character (CR, BEL, backspace…) goes.
            c if (c as u32) < 0x20 || c == '\u{7F}' => {}
            c => match c.width() {
                // Zero-width (BOM, ZWJ, combining marks, variation selectors) makes the
                // renderer and the terminal disagree on the cursor position.
                Some(0) | None => {}
                Some(w) => {
                    out.push(c);
                    col += w;
                }
            },
        }
    }
    out
}

/// Decode a raw line of child output into text.
///
/// Child processes on a Spanish Windows do not necessarily speak UTF-8: Maven writes
/// accented messages in the console code page (CP1252). Decoding those bytes as UTF-8
/// fails, and `BufRead::lines()` turns that failure into an error — which used to kill
/// the reader thread and silently stop a service's logs forever. So: try UTF-8, and
/// fall back to CP1252 instead of giving up.
pub fn decode_line(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => strip(s),
        Err(_) => strip(&cp1252_to_string(bytes)),
    }
}

/// The 0x80–0x9F range is where CP1252 differs from Latin-1; everything else maps
/// straight to the same code point.
fn cp1252_to_string(bytes: &[u8]) -> String {
    const HIGH: [char; 32] = [
        '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{FFFD}',
        '\u{017D}', '\u{FFFD}', '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}',
        '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}',
        '\u{0153}', '\u{FFFD}', '\u{017E}', '\u{0178}',
    ];
    bytes
        .iter()
        .map(|b| match b {
            0x80..=0x9F => HIGH[(*b - 0x80) as usize],
            b => *b as char,
        })
        .collect()
}

/// Environment that asks the usual JVM tooling not to colour its output at all, so
/// stripping is a safety net rather than the main defence.
pub fn no_colour_env() -> Vec<(String, String)> {
    vec![
        // Maven's own styling.
        ("MAVEN_OPTS_COLOR".into(), "never".into()),
        // Spring Boot's Banner/logging ANSI output.
        ("SPRING_OUTPUT_ANSI_ENABLED".into(), "NEVER".into()),
        // Node / npm and most CLIs honour these.
        ("NO_COLOR".into(), "1".into()),
        ("FORCE_COLOR".into(), "0".into()),
        ("TERM".into(), "dumb".into()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_colour_codes() {
        assert_eq!(strip("\u{1B}[32mINFO\u{1B}[0m arrancó"), "INFO arrancó");
        assert_eq!(strip("\u{1B}[0;39mhola"), "hola");
    }

    #[test]
    fn strips_the_maven_progress_sequences() {
        // Maven emits cursor moves and line erases while downloading.
        assert_eq!(strip("\u{1B}[1A\u{1B}[Kdescargando"), "descargando");
    }

    #[test]
    fn strips_osc_titles() {
        assert_eq!(strip("\u{1B}]0;titulo\u{07}resto"), "resto");
        assert_eq!(strip("\u{1B}]0;titulo\u{1B}\\resto"), "resto");
    }

    #[test]
    fn drops_control_characters() {
        assert_eq!(strip("a\rb"), "ab");
        assert_eq!(strip("a\u{07}b"), "ab");
    }

    #[test]
    fn expands_tabs_to_the_next_tab_stop() {
        // A raw tab desyncs the cell grid: the renderer writes one cell, the terminal
        // jumps eight columns, and every border to the right of it breaks.
        assert!(!strip("a\tb").contains('\t'));
        assert_eq!(strip("a\tb"), "a   b"); // col 1 → next stop at 4
        assert_eq!(strip("\tx"), "    x"); // col 0 → full tab
        assert_eq!(strip("abcd\tx"), "abcd    x"); // already at a stop
    }

    #[test]
    fn expands_the_tabs_java_stack_traces_are_full_of() {
        let trace = "\tat com.techgrow.Servicio.metodo(Servicio.java:42)";
        let clean = strip(trace);
        assert!(!clean.contains('\t'));
        assert!(clean.starts_with("    at com.techgrow"));
    }

    #[test]
    fn drops_zero_width_characters() {
        // These make the renderer reserve a cell the terminal never advances over.
        assert_eq!(strip("\u{FEFF}!! no pude lanzar"), "!! no pude lanzar");
        assert_eq!(strip("a\u{200B}b"), "ab"); // zero-width space
        assert_eq!(strip("a\u{200D}b"), "ab"); // zero-width joiner
        assert_eq!(strip("a\u{FE0F}b"), "ab"); // variation selector
    }

    #[test]
    fn keeps_wide_characters_intact() {
        // Width 2 is fine: ratatui accounts for it with the same width table.
        assert_eq!(strip("日本"), "日本");
    }

    #[test]
    fn output_never_contains_grid_breaking_characters() {
        // The invariant that matters for the whole screen staying aligned.
        let nasty = "col\tumna\u{200B}\u{1B}[31mrojo\u{1B}[0m\r\u{FEFF}fin";
        let clean = strip(nasty);
        assert!(!clean.contains('\t'));
        assert!(!clean.chars().any(|c| (c as u32) < 0x20));
        assert!(!clean.contains('\u{200B}'));
        assert!(!clean.contains('\u{FEFF}'));
        assert!(clean.contains("rojo") && clean.contains("fin"));
    }

    #[test]
    fn leaves_normal_text_untouched() {
        let s = "2026-08-06 06:20:42 INFO  Started PosApplication in 38.4 s · año ñ";
        assert_eq!(strip(s), s);
    }

    #[test]
    fn handles_truncated_escape_at_end() {
        // A pipe can split a sequence across reads; must not panic or hang.
        assert_eq!(strip("texto\u{1B}"), "texto");
        assert_eq!(strip("texto\u{1B}["), "texto");
    }

    #[test]
    fn decodes_utf8_normally() {
        assert_eq!(decode_line("configuración".as_bytes()), "configuración");
    }

    #[test]
    fn decodes_cp1252_instead_of_failing() {
        // "año" in CP1252: 0x61 0xF1 0x6F. Invalid UTF-8 — this used to kill the reader.
        assert_eq!(decode_line(&[0x61, 0xF1, 0x6F]), "año");
        // Accented E in CP1252.
        assert_eq!(decode_line(&[0xC9, 0x78, 0x69, 0x74, 0x6F]), "Éxito");
    }

    #[test]
    fn decodes_cp1252_smart_quotes() {
        // 0x93/0x94 are the curly quotes Maven sometimes emits.
        assert_eq!(decode_line(&[0x93, 0x61, 0x94]), "\u{201C}a\u{201D}");
    }

    #[test]
    fn decoding_also_strips_escapes() {
        let mut bytes = b"\x1B[32m".to_vec();
        bytes.extend_from_slice(&[0x61, 0xF1, 0x6F]); // "año" in CP1252
        assert_eq!(decode_line(&bytes), "año");
    }

    #[test]
    fn never_panics_on_arbitrary_bytes() {
        // Whatever a child writes, the reader must survive it.
        for chunk in [
            vec![0xFF, 0xFE, 0x00, 0x01],
            vec![0x80, 0x81, 0x9D],
            (0u8..=255).collect::<Vec<u8>>(),
        ] {
            let _ = decode_line(&chunk);
        }
    }

    #[test]
    fn no_colour_env_disables_the_usual_suspects() {
        let env = no_colour_env();
        for key in ["SPRING_OUTPUT_ANSI_ENABLED", "NO_COLOR", "FORCE_COLOR"] {
            assert!(env.iter().any(|(k, _)| k == key), "falta {}", key);
        }
    }
}
