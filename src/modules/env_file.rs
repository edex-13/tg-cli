//! Read service environment files without rewriting them.
use anyhow::{Context, Result};
use indexmap::IndexMap;
use std::path::Path;

pub fn load(path: &Path) -> Result<IndexMap<String, String>> {
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("no se pudo leer {}", path.display()))?;
    Ok(parse(&contents))
}

fn parse(contents: &str) -> IndexMap<String, String> {
    contents
        .lines()
        .filter_map(|line| {
            let line = line.trim().trim_start_matches('\u{feff}');
            if line.starts_with('#') {
                return None;
            }
            let (key, value) = line
                .strip_prefix("export ")
                .unwrap_or(line)
                .split_once('=')?;
            let key = key.trim();
            if key.is_empty() {
                return None;
            }
            let value = value.trim();
            let value = if value.len() >= 2
                && ((value.starts_with('"') && value.ends_with('"'))
                    || (value.starts_with('\'') && value.ends_with('\'')))
            {
                &value[1..value.len() - 1]
            } else {
                value
                    .split_once(" #")
                    .map(|(value, _)| value.trim_end())
                    .unwrap_or(value)
            };
            Some((key.to_string(), value.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_quotes_exports_comments_empty_values_and_duplicate_keys() {
        let variables = parse("# comment\nexport HOST = localhost\nPASSWORD='a#b=c'\nOPTIONS=\"-Xmx512m -Xms128m\"\nEMPTY=\nHOST=backend # override\n");
        assert_eq!(variables["HOST"], "backend");
        assert_eq!(variables["PASSWORD"], "a#b=c");
        assert_eq!(variables["OPTIONS"], "-Xmx512m -Xms128m");
        assert_eq!(variables["EMPTY"], "");
        assert_eq!(variables.len(), 4);
    }
}
