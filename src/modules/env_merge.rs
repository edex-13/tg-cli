use anyhow::{Context, Result};
use indexmap::IndexMap;
use std::fs;
use std::path::Path;

/// One logical line of a `.env` file. Comments and blanks are kept verbatim so that
/// the original ordering and formatting survive a round-trip.
#[derive(Debug, Clone)]
pub enum EnvLine {
    /// `KEY=VALUE` — value may be empty.
    Pair { key: String, value: String, raw: String },
    /// Comment or blank line — kept as-is.
    Passthrough(String),
}

#[derive(Debug, Clone, Default)]
pub struct EnvFile {
    pub lines: Vec<EnvLine>,
}

impl EnvFile {
    pub fn parse(text: &str) -> Self {
        let mut lines = Vec::new();
        for raw in text.lines() {
            let trimmed = raw.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                lines.push(EnvLine::Passthrough(raw.to_string()));
                continue;
            }
            if let Some(eq) = trimmed.find('=') {
                let key = trimmed[..eq].trim().to_string();
                let value = trimmed[eq + 1..].to_string();
                lines.push(EnvLine::Pair {
                    key,
                    value,
                    raw: raw.to_string(),
                });
            } else {
                // Not a comment, not a pair — keep as passthrough rather than mangle it.
                lines.push(EnvLine::Passthrough(raw.to_string()));
            }
        }
        Self { lines }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("Reading {}", path.display()))?;
        Ok(Self::parse(&raw))
    }

    /// Build an ordered map { key -> value } for pairs only.
    pub fn as_map(&self) -> IndexMap<String, String> {
        let mut m = IndexMap::new();
        for l in &self.lines {
            if let EnvLine::Pair { key, value, .. } = l {
                m.insert(key.clone(), value.clone());
            }
        }
        m
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        for (i, l) in self.lines.iter().enumerate() {
            match l {
                EnvLine::Pair { key, value, .. } => {
                    out.push_str(&format!("{}={}", key, value));
                }
                EnvLine::Passthrough(s) => out.push_str(s),
            }
            if i + 1 < self.lines.len() {
                out.push('\n');
            }
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct MergeReport {
    /// Keys that adopted a public value from the example.
    pub replaced: Vec<(String, String)>,
    /// Keys present in example but with no value — base value preserved.
    pub preserved_empty: Vec<String>,
    /// Keys appearing in example for the first time (added with their value).
    pub added: Vec<(String, String)>,
    /// Keys present in base but absent in example (left untouched).
    pub untouched: Vec<String>,
    pub merged: EnvFile,
}

/// Merge an example `.env` into a base `.env`.
///
/// Rules:
///   * If the example assigns a non-empty value → overwrite the base value (or add it).
///   * If the example assigns an empty value (e.g. `DB_PASSWORD=`) → preserve the base value.
///   * Keys present only in base are left untouched.
///   * The base's ordering, comments and blank lines are preserved; new keys from the
///     example are appended at the end in their example order.
pub fn merge(base: &EnvFile, example: &EnvFile) -> MergeReport {
    let example_map = example.as_map();
    let base_map = base.as_map();

    let mut replaced = Vec::new();
    let mut preserved_empty = Vec::new();
    let mut untouched = Vec::new();
    let mut added = Vec::new();

    // First pass: rewrite the base in-place so order and comments survive.
    let mut merged = base.clone();
    for line in &mut merged.lines {
        if let EnvLine::Pair { key, value, raw } = line {
            if let Some(ex_value) = example_map.get(key) {
                if ex_value.trim().is_empty() {
                    preserved_empty.push(key.clone());
                } else if value != ex_value {
                    replaced.push((key.clone(), ex_value.clone()));
                    *value = ex_value.clone();
                    *raw = format!("{}={}", key, ex_value);
                }
            } else {
                untouched.push(key.clone());
            }
        }
    }

    // Second pass: append keys from example that didn't exist in base.
    for (k, v) in &example_map {
        if base_map.contains_key(k) {
            continue;
        }
        if v.trim().is_empty() {
            // Empty in example AND absent in base — skip; we have nothing safe to write.
            preserved_empty.push(k.clone());
            continue;
        }
        added.push((k.clone(), v.clone()));
        merged.lines.push(EnvLine::Pair {
            key: k.clone(),
            value: v.clone(),
            raw: format!("{}={}", k, v),
        });
    }

    MergeReport {
        replaced,
        preserved_empty,
        added,
        untouched,
        merged,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_example_value_preserves_base() {
        let base = EnvFile::parse("DB_PASSWORD=secret\nAPI_URL=old");
        let example = EnvFile::parse("DB_PASSWORD=\nAPI_URL=https://prod");
        let r = merge(&base, &example);
        let map = r.merged.as_map();
        assert_eq!(map.get("DB_PASSWORD").unwrap(), "secret");
        assert_eq!(map.get("API_URL").unwrap(), "https://prod");
        assert!(r.preserved_empty.contains(&"DB_PASSWORD".to_string()));
        assert!(r.replaced.iter().any(|(k, _)| k == "API_URL"));
    }

    #[test]
    fn keys_only_in_base_are_kept() {
        let base = EnvFile::parse("ONLY_BASE=keep\nCOMMON=old");
        let example = EnvFile::parse("COMMON=new");
        let r = merge(&base, &example);
        let m = r.merged.as_map();
        assert_eq!(m.get("ONLY_BASE").unwrap(), "keep");
        assert_eq!(m.get("COMMON").unwrap(), "new");
        assert!(r.untouched.contains(&"ONLY_BASE".to_string()));
    }

    #[test]
    fn new_keys_with_values_are_appended() {
        let base = EnvFile::parse("A=1");
        let example = EnvFile::parse("A=2\nB=3");
        let r = merge(&base, &example);
        let m = r.merged.as_map();
        assert_eq!(m.get("B").unwrap(), "3");
        assert!(r.added.iter().any(|(k, _)| k == "B"));
    }

    #[test]
    fn comments_and_order_survive_round_trip() {
        let base = "# header\nA=1\n\nB=2";
        let parsed = EnvFile::parse(base);
        assert_eq!(parsed.render(), base);
    }
}
