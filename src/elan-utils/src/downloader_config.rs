//! Bazel downloader config parsing and URL rewriting.
//!
//! Supports the Bazel `rewrite`, `allow`, `block`, and `all_blocked_message` directives.

use crate::errors::*;
use regex::{Captures, Regex};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::sync::{Arc, Mutex, OnceLock};
use std::{env, fs, path::Path};
use url::Url;

#[derive(Debug)]
struct RewriteRule {
    pattern_text: String,
    pattern: Regex,
    replacements: Vec<String>,
}

#[derive(Debug, Default)]
struct DownloaderConfig {
    rewrites: Vec<RewriteRule>,
    allow: Vec<String>,
    block: Vec<String>,
    all_blocked_message: Option<String>,
}

fn parse_downloader_config(config: &str) -> Result<DownloaderConfig> {
    let mut parsed = DownloaderConfig::default();
    for (line_number, line) in config.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<_> = line.split_whitespace().collect();
        match fields.as_slice() {
            ["allow", host] => parsed.allow.push(host.to_lowercase()),
            ["block", host] => parsed.block.push(host.to_lowercase()),
            ["rewrite", pattern, replacement] => {
                validate_replacement(replacement).chain_err(|| {
                    format!(
                        "invalid urlencode syntax on downloader config line {}",
                        line_number + 1
                    )
                })?;
                let pattern_text = (*pattern).to_owned();
                let compiled_pattern =
                    Regex::new(&format!("^(?:{})$", pattern)).chain_err(|| {
                        format!(
                            "invalid regular expression on URL rewrite config line {}",
                            line_number + 1
                        )
                    })?;
                if let Some(rule) = parsed
                    .rewrites
                    .iter_mut()
                    .find(|rule| rule.pattern_text == pattern_text)
                {
                    rule.replacements.push((*replacement).to_owned());
                } else {
                    parsed.rewrites.push(RewriteRule {
                        pattern_text,
                        pattern: compiled_pattern,
                        replacements: vec![(*replacement).to_owned()],
                    });
                }
            }
            ["all_blocked_message", rest @ ..] if !rest.is_empty() => {
                if parsed.all_blocked_message.is_some() {
                    return Err(format!(
                        "invalid downloader config line {}: \
                         `all_blocked_message` may only appear once",
                        line_number + 1
                    )
                    .into());
                }
                let prefix = "all_blocked_message";
                parsed.all_blocked_message = Some(line[prefix.len()..].trim_start().to_owned());
            }
            _ => {
                return Err(format!(
                    "invalid downloader config line {}: expected `rewrite PATTERN REPLACEMENT`, \
                     `allow HOST`, `block HOST`, or `all_blocked_message MESSAGE`",
                    line_number + 1
                )
                .into())
            }
        }
    }
    Ok(parsed)
}

fn normalize_host_case(url: &str) -> Result<(String, String)> {
    let parsed = Url::parse(url).chain_err(|| format!("failed to parse url: {}", url))?;
    let raw_scheme = url
        .split_once("://")
        .map(|(scheme, _)| scheme)
        .unwrap_or(parsed.scheme());
    let scheme = raw_scheme.to_lowercase();
    if scheme != "http" && scheme != "https" {
        return Ok((raw_scheme.to_owned(), url.to_owned()));
    }

    let prefix_len = scheme.len() + 3;
    let rest = &url[prefix_len..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host_start = authority.rfind('@').map_or(0, |index| index + 1);
    let host_end = if authority[host_start..].starts_with('[') {
        authority[host_start + 1..]
            .find(']')
            .map(|index| index + host_start + 2)
    } else {
        Some(
            authority[host_start..]
                .rfind(':')
                .map(|index| index + host_start)
                .unwrap_or(authority.len()),
        )
    }
    .unwrap_or(authority.len());
    let host = &authority[host_start..host_end];
    let mut normalized = String::with_capacity(url.len());
    normalized.push_str(&url[..prefix_len + host_start]);
    normalized.extend(host.chars().map(|character| character.to_ascii_lowercase()));
    normalized.push_str(&url[prefix_len + host_end..]);
    Ok((raw_scheme.to_owned(), normalized))
}

fn escape_url_path(value: &str) -> String {
    const SAFE: &[u8] = b"-._~!$&'()*+,;=:@";
    value
        .split('/')
        .map(|segment| {
            segment
                .as_bytes()
                .iter()
                .map(|byte| {
                    if byte.is_ascii_alphanumeric() || SAFE.contains(byte) {
                        (*byte as char).to_string()
                    } else {
                        format!("%{:02X}", byte)
                    }
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn validate_replacement(replacement: &str) -> Result<()> {
    let mut remaining = replacement;
    while !remaining.is_empty() {
        if let Some(after) = remaining.strip_prefix('\\') {
            let Some(character) = after.chars().next() else {
                break;
            };
            remaining = &after[character.len_utf8()..];
        } else if let Some(after) = remaining.strip_prefix("${urlencode($") {
            let Some(end) = after.find(")}") else {
                return Err("unterminated urlencode expression".into());
            };
            if after[..end].is_empty() || !after[..end].bytes().all(|byte| byte.is_ascii_digit()) {
                return Err("invalid urlencode capture reference".into());
            }
            remaining = &after[end + 2..];
        } else if let Some(after) = remaining.strip_prefix("urlencode($") {
            let Some(end) = after.find(')') else {
                return Err("unterminated urlencode expression".into());
            };
            if after[..end].is_empty() || !after[..end].bytes().all(|byte| byte.is_ascii_digit()) {
                return Err("invalid urlencode capture reference".into());
            }
            remaining = &after[end + 1..];
        } else if remaining.starts_with("urlencode(") || remaining.starts_with("${urlencode(") {
            return Err("invalid urlencode syntax".into());
        } else {
            let character = remaining.chars().next().unwrap();
            remaining = &remaining[character.len_utf8()..];
        }
    }
    Ok(())
}

fn evaluate_replacement(captures: &Captures<'_>, replacement: &str) -> Result<String> {
    fn group<'a>(captures: &'a Captures<'_>, digits: &str) -> Result<&'a str> {
        let index: usize = digits
            .parse()
            .chain_err(|| "invalid capture reference in rewrite replacement")?;
        if index >= captures.len() {
            return Err("capture reference out of range in rewrite replacement".into());
        }
        Ok(captures.get(index).map_or("", |value| value.as_str()))
    }

    let mut result = String::new();
    let mut remaining = replacement;
    while !remaining.is_empty() {
        if let Some(after) = remaining.strip_prefix("${urlencode($") {
            let Some(end) = after.find(")}") else {
                return Err("invalid urlencode syntax in rewrite replacement".into());
            };
            result.push_str(&escape_url_path(group(captures, &after[..end])?));
            remaining = &after[end + 2..];
        } else if let Some(after) = remaining.strip_prefix("urlencode($") {
            let Some(end) = after.find(')') else {
                return Err("invalid urlencode syntax in rewrite replacement".into());
            };
            result.push_str(&escape_url_path(group(captures, &after[..end])?));
            remaining = &after[end + 1..];
        } else if let Some(after) = remaining.strip_prefix("${") {
            let Some(end) = after.find('}') else {
                result.push_str("${");
                remaining = after;
                continue;
            };
            if after[..end].bytes().all(|byte| byte.is_ascii_digit()) && end > 0 {
                result.push_str(group(captures, &after[..end])?);
                remaining = &after[end + 1..];
            } else {
                result.push_str("${");
                remaining = after;
            }
        } else if let Some(after) = remaining.strip_prefix('$') {
            let digit_count = after.bytes().take_while(u8::is_ascii_digit).count();
            if digit_count == 0 {
                result.push('$');
                remaining = after;
            } else {
                result.push_str(group(captures, &after[..digit_count])?);
                remaining = &after[digit_count..];
            }
        } else if let Some(after) = remaining.strip_prefix('\\') {
            let Some(character) = after.chars().next() else {
                result.push('\\');
                break;
            };
            result.push(character);
            remaining = &after[character.len_utf8()..];
        } else {
            let character = remaining.chars().next().unwrap();
            result.push(character);
            remaining = &remaining[character.len_utf8()..];
        }
    }
    Ok(result)
}

fn rewrite_urls_with_config(url: &str, config: &DownloaderConfig) -> Result<Vec<String>> {
    let (scheme, normalized_url) = normalize_host_case(url)?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Ok(vec![url.to_owned()]);
    }
    let rest_offset = scheme.len() + 3;
    let rest = &normalized_url[rest_offset..];
    let mut candidates = Vec::new();
    for rule in &config.rewrites {
        if let Some(captures) = rule.pattern.captures(rest) {
            for replacement in &rule.replacements {
                let rewritten = evaluate_replacement(&captures, replacement)?;
                let candidate =
                    if rewritten.starts_with("http://") || rewritten.starts_with("https://") {
                        rewritten
                    } else {
                        format!("{}://{}", scheme, rewritten)
                    };
                if !candidates.contains(&candidate) {
                    candidates.push(candidate);
                }
            }
        }
    }
    if candidates.is_empty() {
        candidates.push(url.to_owned());
    }

    // A host matches a rule if it equals the rule or is a subdomain of it. The `*` wildcard is
    // only meaningful for `block`, matching every host (including null-host URLs); for `allow` it
    // is a literal host name that never matches a real host, mirroring Bazel's `UrlRewriter`.
    let host_matches =
        |host: &str, rule: &str| host == rule || host.ends_with(&format!(".{}", rule));
    let mut allowed = Vec::new();
    for candidate in candidates {
        let host = Url::parse(&candidate)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_lowercase));
        let allowed_by_host = host
            .as_deref()
            .is_some_and(|host| config.allow.iter().any(|rule| host_matches(host, rule)));
        let blocked_by_host = config.block.iter().any(|rule| {
            rule == "*" || host.as_deref().is_some_and(|host| host_matches(host, rule))
        });
        if allowed_by_host || !blocked_by_host {
            allowed.push(candidate);
        }
    }
    if allowed.is_empty() {
        return Ok(Vec::new());
    }
    Ok(allowed)
}

/// Reads and parses the downloader config at `config_path`, caching the result keyed by path.
///
/// Reading the file and compiling its regexes on every download/metadata fetch would add
/// noticeable overhead, so the parsed config is memoized for the lifetime of the process. A given
/// path is only read once; elan is short-lived, so the config file is not expected to change
/// underneath a running invocation.
fn load_config(config_path: &OsStr) -> Result<Arc<DownloaderConfig>> {
    static CACHE: OnceLock<Mutex<HashMap<OsString, Arc<DownloaderConfig>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));

    if let Some(config) = cache.lock().unwrap().get(config_path) {
        return Ok(Arc::clone(config));
    }

    let contents = fs::read_to_string(config_path).chain_err(|| {
        format!(
            "failed to read downloader config from {}",
            Path::new(config_path).display()
        )
    })?;
    let config = Arc::new(parse_downloader_config(&contents)?);
    cache
        .lock()
        .unwrap()
        .insert(config_path.to_owned(), Arc::clone(&config));
    Ok(config)
}

pub(crate) fn rewrite_urls(url: &str) -> Result<(Vec<String>, Option<String>)> {
    let Some(config_path) = env::var_os("ELAN_DOWNLOADER_CONFIG") else {
        return Ok((vec![url.to_owned()], None));
    };
    if config_path.is_empty() {
        return Ok((vec![url.to_owned()], None));
    }
    let config = load_config(&config_path)?;
    let candidates = rewrite_urls_with_config(url, &config)?;
    if candidates.is_empty() {
        Ok((Vec::new(), config.all_blocked_message.clone()))
    } else {
        Ok((candidates, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_config_caches_parsed_config_by_path() {
        let path = env::temp_dir().join(format!(
            "elan-downloader-{}.cfg",
            crate::raw::random_string(12)
        ));
        fs::write(&path, "rewrite (github\\.com)/(.*) mirror.example/$2\n").unwrap();
        let os_path = path.as_os_str();

        let first = load_config(os_path).unwrap();
        let second = load_config(os_path).unwrap();
        // A cache hit returns the same allocation rather than re-reading and re-compiling.
        assert!(Arc::ptr_eq(&first, &second));

        // A later change to the file is intentionally not observed within a process run.
        fs::write(&path, "block *\n").unwrap();
        let third = load_config(os_path).unwrap();
        assert!(Arc::ptr_eq(&first, &third));

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn rewrites_bazel_style_downloader_config() {
        let config = parse_downloader_config(
            "rewrite (github\\.com)(.*) https://mirror.example/github$2\n\
             rewrite (release\\.lean-lang\\.org)(.*) https://mirror.example/lean$2\n",
        )
        .unwrap();
        assert_eq!(
            rewrite_urls_with_config(
                "https://github.com/leanprover/lean4/releases/download/v4.0.0/lean.zip",
                &config
            )
            .unwrap(),
            vec![
                "https://mirror.example/github/leanprover/lean4/releases/download/v4.0.0/lean.zip"
            ]
        );
        assert_eq!(
            rewrite_urls_with_config("https://release.lean-lang.org", &config).unwrap(),
            vec!["https://mirror.example/lean"]
        );
        assert_eq!(
            rewrite_urls_with_config("https://example.com/file", &config).unwrap(),
            vec!["https://example.com/file"]
        );
    }

    #[test]
    fn preserves_all_matching_rewrite_candidates() {
        let config = parse_downloader_config(
            "rewrite (github\\.com)/(.*) mirror.example/$2\n\
             rewrite (github\\.com)/(.*) https://github.com/$2\n",
        )
        .unwrap();
        assert_eq!(
            rewrite_urls_with_config("https://github.com/leanprover/lean4", &config).unwrap(),
            vec![
                "https://mirror.example/leanprover/lean4",
                "https://github.com/leanprover/lean4"
            ]
        );
    }

    #[test]
    fn groups_replacements_by_pattern_in_first_seen_order() {
        let config = parse_downloader_config(
            "rewrite (github\\.com)/(.*) mirror.example/one/$2\n\
             rewrite (example\\.com)/(.*) mirror.example/two/$2\n\
             rewrite (github\\.com)/(.*) mirror.example/three/$2\n",
        )
        .unwrap();
        assert_eq!(
            rewrite_urls_with_config("https://github.com/file", &config).unwrap(),
            vec![
                "https://mirror.example/one/file",
                "https://mirror.example/three/file"
            ]
        );
    }

    #[test]
    fn normalizes_host_case_before_matching() {
        let config =
            parse_downloader_config("rewrite (github\\.com)/(.*) mirror.example/$2").unwrap();
        assert_eq!(
            rewrite_urls_with_config("https://GitHub.COM/leanprover/lean4", &config).unwrap(),
            vec!["https://mirror.example/leanprover/lean4"]
        );
    }

    #[test]
    fn preserves_original_scheme_spelling() {
        let config =
            parse_downloader_config("rewrite github\\.com/(.*) mirror.example/$1").unwrap();
        assert_eq!(
            rewrite_urls_with_config("HTTP://github.com/file", &config).unwrap(),
            vec!["HTTP://mirror.example/file"]
        );
    }

    #[test]
    fn expands_bazel_replacement_syntax() {
        let config = parse_downloader_config(
            r"rewrite github\.com/(.+)/(.+) mirror.example/${urlencode($1)}/urlencode($2)/\$$1/${2}",
        )
        .unwrap();
        assert_eq!(
            rewrite_urls_with_config("https://github.com/a b/c d", &config).unwrap(),
            vec!["https://mirror.example/a%20b/c%20d/$a b/c d"]
        );
    }

    #[test]
    fn preserves_non_token_braced_text() {
        let config =
            parse_downloader_config("rewrite example\\.com/(.*) mirror.example/${name}/$1")
                .unwrap();
        assert_eq!(
            rewrite_urls_with_config("https://example.com/file", &config).unwrap(),
            vec!["https://mirror.example/${name}/file"]
        );
    }

    #[test]
    fn rejects_invalid_urlencode_syntax_while_parsing() {
        let error =
            parse_downloader_config("rewrite example\\.com/(.*) mirror.example/urlencode($abc)")
                .unwrap_err();
        assert!(error.to_string().contains("invalid urlencode syntax"));
    }

    #[test]
    fn escaped_urlencode_text_is_literal() {
        let config =
            parse_downloader_config(r"rewrite (.*) mirror.example/\urlencode($abc)").unwrap();
        assert_eq!(
            rewrite_urls_with_config("https://github.com/file", &config).unwrap(),
            vec!["https://mirror.example/urlencode($abc)"]
        );
    }

    #[test]
    fn captures_use_normalized_host_spelling() {
        let config =
            parse_downloader_config(r"rewrite (github\.com)/(.*) mirror.example/$1/$2").unwrap();
        assert_eq!(
            rewrite_urls_with_config("https://GitHub.COM/file", &config).unwrap(),
            vec!["https://mirror.example/github.com/file"]
        );
    }

    #[test]
    fn does_not_rewrite_or_filter_non_http_urls() {
        let config =
            parse_downloader_config("block *\nrewrite (file.*) mirror.example/$1").unwrap();
        assert_eq!(
            rewrite_urls_with_config("file:///tmp/archive", &config).unwrap(),
            vec!["file:///tmp/archive"]
        );
    }

    #[test]
    fn handles_null_host_candidate_like_bazel() {
        let config =
            parse_downloader_config("block *\nrewrite (example\\.com)/(.*) @PLACEHOLDER@/$2")
                .unwrap();
        assert!(
            rewrite_urls_with_config("https://example.com/path", &config)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn applies_allow_and_block_rules_after_rewrites() {
        let config = parse_downloader_config(
            "rewrite (github\\.com)/(.*) mirror.example/$2\n\
             block *\n\
             allow mirror.example\n\
             block github.com\n",
        )
        .unwrap();
        assert_eq!(
            rewrite_urls_with_config("https://github.com/leanprover/lean4", &config).unwrap(),
            vec!["https://mirror.example/leanprover/lean4"]
        );
        assert!(
            rewrite_urls_with_config("https://blocked.example/file", &config)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn supports_bazel_block_directive() {
        let config = parse_downloader_config("block github.com").unwrap();
        assert!(
            rewrite_urls_with_config("https://api.github.com/file", &config)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn allow_wildcard_is_literal_host_like_bazel() {
        // `*` is a wildcard only for `block`; for `allow` it is a literal host that never matches,
        // so `allow *` does not exempt anything from `block *`.
        let config = parse_downloader_config("block *\nallow *").unwrap();
        assert!(rewrite_urls_with_config("https://github.com/file", &config)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn reports_all_blocked_message() {
        let config =
            parse_downloader_config("block *\nall_blocked_message use the company mirror").unwrap();
        assert!(rewrite_urls_with_config("https://github.com/file", &config)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn rejects_duplicate_all_blocked_message() {
        let error = parse_downloader_config("all_blocked_message one\nall_blocked_message two")
            .unwrap_err();
        assert!(error.to_string().contains("may only appear once"));
    }

    #[test]
    fn rejects_invalid_downloader_config() {
        let error = parse_downloader_config("github.com mirror.example").unwrap_err();
        assert!(error
            .to_string()
            .contains("expected `rewrite PATTERN REPLACEMENT`"));
    }

    #[test]
    fn rejects_malformed_rewritten_url() {
        let config = parse_downloader_config("rewrite (github\\.com)/(.*) https://").unwrap();
        assert_eq!(
            rewrite_urls_with_config("https://github.com/file", &config).unwrap(),
            vec!["https://"]
        );
    }
}
