use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use oxc_sourcemap::Token;
use url::Url;

pub struct SourceMap {
    map: oxc_sourcemap::SourceMap,
    /// For each generated line, the index one past its last token.
    line_ends: Vec<u32>,
    /// The [`source_key`] of each source.
    keys: Vec<Arc<str>>,
    /// For each source, the first source with the same key.
    sources_first: Vec<u32>,
    vendors: Vec<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Original<'a> {
    pub source: &'a Arc<str>,
    pub source_index: u32,
    /// 1-based line in the source.
    pub line: u32,
    pub vendor: bool,
}

fn after_scheme(source: &str) -> Option<&str> {
    let (scheme, rest) = source.split_once(':')?;
    let mut bytes = scheme.bytes();
    let is_scheme = bytes.next()?.is_ascii_alphabetic()
        && bytes
            .all(|byte| byte.is_ascii_alphanumeric() || b"+-.".contains(&byte));
    is_scheme.then_some(rest)
}

/// The part of a source's path that doesn't depend on the bundler or on where
/// the bundle was written. The scheme and authority (`webpack://app/`,
/// `file://`) are removed, and so are leading `/`, `./` and `../`. A key never
/// starts with `/`, unlike the path of a script's URL.
pub fn source_key(source: &str) -> &str {
    let mut key = source;
    loop {
        let rest = key.trim_start_matches('/');
        let rest = rest
            .strip_prefix("./")
            .or_else(|| rest.strip_prefix("../"))
            .or_else(|| strip_scheme_and_authority(rest))
            .unwrap_or(rest);
        if rest.len() == key.len() {
            return key;
        }
        key = rest;
    }
}

fn strip_scheme_and_authority(source: &str) -> Option<&str> {
    let rest = after_scheme(source)?.strip_prefix("//")?;
    Some(rest.find('/').map_or("", |slash| &rest[slash..]))
}

impl SourceMap {
    pub fn parse(json: &str) -> Result<Self> {
        let map = oxc_sourcemap::SourceMap::from_json_string(json)
            .context("source map does not parse")?;

        let mut line_ends = Vec::new();
        let mut tokens_count = 0;
        for token in map.get_tokens() {
            line_ends.resize(token.get_dst_line() as usize, tokens_count);
            tokens_count += 1;
        }
        line_ends.push(tokens_count);

        let mut firsts: HashMap<Arc<str>, u32> = HashMap::new();
        let mut sources_first = Vec::new();
        let mut keys = Vec::new();
        for (index, source) in map.get_sources().enumerate() {
            let key: Arc<str> = source_key(source).into();
            sources_first
                .push(*firsts.entry(key.clone()).or_insert(index as u32));
            keys.push(key);
        }
        let mut vendors = vec![false; keys.len()];
        for &index in map.get_x_google_ignore_list().unwrap_or_default() {
            vendors[index as usize] = true;
        }
        Ok(Self {
            map,
            line_ends,
            keys,
            sources_first,
            vendors,
        })
    }

    /// The last token at or before `column` (0-based, UTF-16 units) of the
    /// generated `line` (1-based).
    fn token(&self, line: u32, column: u32) -> Option<Token> {
        let line = line.checked_sub(1)? as usize;
        let end = *self.line_ends.get(line)?;
        let start = match line.checked_sub(1) {
            Some(previous) => self.line_ends[previous],
            None => 0,
        };
        let (mut low, mut high) = (start, end);
        while low < high {
            let middle = low + (high - low) / 2;
            if self.map.get_token(middle)?.get_dst_col() <= column {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        if low == start {
            return None;
        }
        self.map.get_token(low - 1)
    }

    pub fn lookup(&self, line: u32, column: u32) -> Option<Original<'_>> {
        let token = self.token(line, column)?;
        let source = token.get_source_id()? as usize;
        Some(Original {
            source: &self.keys[source],
            source_index: self.sources_first[source],
            line: token.get_src_line().checked_add(1)?,
            vendor: self.vendors[source],
        })
    }

    /// The original name of the identifier that starts at this position.
    pub fn name(&self, line: u32, column: u32) -> Option<&str> {
        let token = self.token(line, column)?;
        if token.get_dst_col() != column {
            return None;
        }
        let name = self.map.get_name(token.get_name_id()?)?;
        (!name.is_empty()).then_some(name)
    }

    pub fn sources_count(&self) -> usize {
        self.keys.len()
    }

    pub fn has_names(&self) -> bool {
        self.map.get_names().next().is_some()
    }
}

/// The `//# sourceMappingURL=` comment among the comment lines at the end of a
/// script. If there are several, the last one wins, as in browsers.
pub fn source_mapping_url(source_text: &str) -> Option<&str> {
    for line in source_text.rsplit('\n') {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let comment = line.strip_prefix("//")?;
        if let Some(url) = comment.strip_prefix("# sourceMappingURL=") {
            let url = url.trim_start();
            return (!url.is_empty()).then_some(url);
        }
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
pub enum Location {
    Inline(String),
    Remote(Url),
}

pub fn locate(script_url: &Url, map_url: &str) -> Result<Location> {
    let Some(data) = map_url.strip_prefix("data:") else {
        return Ok(Location::Remote(script_url.join(map_url)?));
    };
    let Some((header, payload)) = data.split_once(',') else {
        bail!("malformed data URL");
    };
    let is_base64 = header
        .len()
        .checked_sub(";base64".len())
        .and_then(|at| header.as_bytes().get(at..))
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b";base64"));
    if !is_base64 {
        bail!("data URL is not base64");
    }
    Ok(Location::Inline(String::from_utf8(
        BASE64_STANDARD.decode(payload)?,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::{
        TestCase,
        generators::{
            booleans, integers, optional, sampled_from, text, tuples2, vecs,
        },
    };
    use insta::assert_snapshot;
    use std::fmt::Write;

    #[hegel::test]
    fn lookup_finds_the_last_token_at_or_before_a_position(tc: TestCase) {
        let mut positions: Vec<(u32, u32)> = tc.draw(vecs(tuples2(
            integers::<u32>().max_value(4),
            integers::<u32>(),
        )));
        positions.sort_unstable();
        positions.dedup();
        let mut builder = oxc_sourcemap::SourceMapBuilder::default();
        let source = builder.add_source_and_content("a.js", "");
        let mut tokens = Vec::new();
        for (line, column) in positions {
            let line_original =
                tc.draw(optional(integers::<u32>().max_value(100)));
            builder.add_token(
                line,
                column,
                line_original.unwrap_or_default(),
                0,
                line_original.map(|_| source),
                None,
            );
            tokens.push((line + 1, column, line_original.map(|line| line + 1)));
        }
        let json = builder.into_sourcemap().to_json_string();
        let map = SourceMap::parse(&json).unwrap();

        let (line, column) = if tokens.is_empty() || tc.draw(booleans()) {
            let line = tc.draw(integers::<u32>().max_value(6));
            (line, tc.draw(integers::<u32>()))
        } else {
            let (line, column, _) = tc.draw(sampled_from(tokens.clone()));
            let after = tc.draw(integers::<u32>().max_value(1));
            (line, column.saturating_add(after))
        };
        let expected = tokens
            .iter()
            .rfind(|(token_line, token_column, _)| {
                *token_line == line && *token_column <= column
            })
            .and_then(|(_, _, line_original)| *line_original);
        let found = map.lookup(line, column).map(|original| original.line);
        assert_eq!(found, expected);
    }

    #[hegel::test]
    fn maps_that_are_not_maps_are_errors_not_panics(tc: TestCase) {
        let mappings = if tc.draw(booleans()) {
            tc.draw(text())
        } else {
            // Almost valid, so parsing gets past the first character.
            tc.draw(text().alphabet("ACDgkpz+/,;"))
        };
        let json = serde_json::json!({
            "version": 3,
            "sources": ["a.ts"],
            "names": ["a"],
            "mappings": mappings,
            "ignoreList": tc.draw(vecs(integers::<u32>()).max_size(2)),
        })
        .to_string();
        if let Ok(map) = SourceMap::parse(&json) {
            let line = tc.draw(integers::<u32>());
            let column = tc.draw(integers::<u32>());
            if let Some(original) = map.lookup(line, column) {
                assert_eq!(&**original.source, "a.ts");
            }
            if let Some(name) = map.name(line, column) {
                assert_eq!(name, "a");
            }
        }
    }

    #[test]
    fn test_source_keys() {
        let mut keys = String::new();
        for source in [
            "src/app.ts",
            "./src/app.ts",
            "../../src/app.ts",
            "/src/app.ts",
            "webpack://app/./src/app.ts",
            "webpack:///src/app.ts",
            "webpack://_N_E/../src/app.ts",
            "webpack://my app/src/app.ts",
            "file:///home/user/app/src/app.ts",
            "https://example.com/static/app.ts",
            "node_modules/a:b/index.js",
            "webpack://app",
            "",
        ] {
            writeln!(keys, "{source:?} => {:?}", source_key(source)).unwrap();
        }
        assert_snapshot!(keys);
    }

    #[hegel::test]
    fn source_keys_are_what_is_left_when_nothing_leads(tc: TestCase) {
        let source = if tc.draw(booleans()) {
            tc.draw(text())
        } else {
            tc.draw(text().alphabet("ab:/."))
        };
        let key = source_key(&source);
        assert!(source.ends_with(key));
        for prefix in ["/", "./", "../"] {
            assert!(!key.starts_with(prefix), "{key:?}");
        }
        assert_eq!(source_key(key), key);
    }

    #[test]
    fn test_source_mapping_urls() {
        let mut urls = String::new();
        for script in [
            "x();\n//# sourceMappingURL=app.js.map",
            "x();\r\n//# sourceMappingURL=app.js.map\r\n\r\n",
            "//# sourceMappingURL=a.map\n//# sourceMappingURL=b.map\n",
            "//# sourceMappingURL=a.map\n// a comment\n \t\n",
            "//# sourceMappingURL=a.map\nx();\n",
            "x(); //# sourceMappingURL=a.map",
            "//# sourceMappingURL=\n",
            "// sourceMappingURL=a.map",
            "",
        ] {
            writeln!(urls, "{script:?} => {:?}", source_mapping_url(script))
                .unwrap();
        }
        assert_snapshot!(urls);
    }

    #[hegel::test]
    fn base64_data_urls_locate_the_map_inline(tc: TestCase) {
        let json = tc.draw(text());
        let script_url = Url::parse("https://example.com/app.js").unwrap();
        let media_type = tc.draw(sampled_from(vec![
            "",
            "application/json",
            "application/json;charset=utf-8",
        ]));
        let base64 = tc.draw(sampled_from(vec![";base64", ";BASE64"]));
        let map_url = format!(
            "data:{media_type}{base64},{}",
            BASE64_STANDARD.encode(&json)
        );
        assert_eq!(
            locate(&script_url, &map_url).unwrap(),
            Location::Inline(json)
        );
    }

    #[test]
    fn test_locate() {
        let script_url =
            Url::parse("https://example.com/static/app.js?v=1").unwrap();
        let mut located = String::new();
        for map_url in [
            "app.js.map",
            "/maps/app.map",
            "https://maps.example.com/app.map",
            "data:application/json;base64,e30=",
            "data:application/json,%7B%7D",
            "data:application/json;base64",
            "data:application/json;base64,e30",
        ] {
            let location = match locate(&script_url, map_url) {
                Ok(Location::Remote(url)) => format!("remote {url}"),
                Ok(Location::Inline(json)) => format!("inline {json}"),
                Err(error) => format!("error: {error}"),
            };
            writeln!(located, "{map_url:?} => {location}").unwrap();
        }
        assert_snapshot!(located);
    }
}
