//! Pure in-memory SemVer comparison, JSON field extraction, Atom feed, and release notes formatting.

use super::FALLBACK_RELEASE_URL;

const MAX_NOTES_CHARS: usize = 520;
const MAX_NOTES_LINES: usize = 12;

fn parse_semver(tag: &str) -> Option<(u32, u32, u32)> {
    let clean = tag.trim().trim_start_matches(['v', 'V']);
    let core = clean.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = match parts.next() {
        Some(s) => s.parse::<u32>().ok()?,
        None => 0,
    };
    let patch = match parts.next() {
        Some(s) => s.parse::<u32>().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn prerelease_part(tag: &str) -> Option<&str> {
    let clean = tag.trim().trim_start_matches(['v', 'V']);
    let without_build = clean.split('+').next().unwrap_or(clean);
    let (_, pre) = without_build.split_once('-')?;
    if pre.is_empty() { None } else { Some(pre) }
}

fn compare_prerelease(a: Option<&str>, b: Option<&str>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater, // stable > prerelease
        (Some(_), None) => Ordering::Less,
        (Some(pa), Some(pb)) => {
            let mut ia = pa.split('.');
            let mut ib = pb.split('.');
            loop {
                match (ia.next(), ib.next()) {
                    (Some(sa), Some(sb)) => {
                        let ord = match (sa.parse::<u64>(), sb.parse::<u64>()) {
                            (Ok(na), Ok(nb)) => na.cmp(&nb),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => sa.cmp(sb),
                        };
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    (None, None) => return Ordering::Equal,
                    (None, Some(_)) => return Ordering::Less,
                    (Some(_), None) => return Ordering::Greater,
                }
            }
        }
    }
}

pub(super) fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(c), Some(l)) => {
            if l != c {
                l > c
            } else {
                compare_prerelease(prerelease_part(latest), prerelease_part(current))
                    == std::cmp::Ordering::Greater
            }
        }
        _ => false,
    }
}

pub(super) fn is_safe_release_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 32
        && parse_semver(tag).is_some()
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Minimal zero-dependency JSON string field extractor (sufficient for GitHub Release API).
/// Tracks JSON string boundaries and decodes `\uXXXX` Unicode escapes cleanly.
pub(super) fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let bytes = json.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let (parsed_str, next_i) = parse_json_quoted_string(json, i)?;
        i = next_i;
        let mut j = i;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b':' {
            j += 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if parsed_str == key && j < bytes.len() && bytes[j] == b'"' {
                let (val, _) = parse_json_quoted_string(json, j)?;
                return Some(val);
            }
        }
    }
    None
}

fn parse_json_quoted_string(s: &str, start_quote: usize) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut chars = s[start_quote + 1..].char_indices();
    while let Some((off, ch)) = chars.next() {
        match ch {
            '"' => return Some((out, start_quote + 1 + off + 1)),
            '\\' => {
                let (_, esc) = chars.next()?;
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let mut hex = String::with_capacity(4);
                        for _ in 0..4 {
                            hex.push(chars.next()?.1);
                        }
                        if let Ok(code) = u32::from_str_radix(&hex, 16) {
                            if (0xD800..=0xDBFF).contains(&code) {
                                // UTF-16 high surrogate: look ahead for `\uXXXX` low surrogate
                                let mut peek = chars.clone();
                                if matches!(peek.next(), Some((_, '\\')))
                                    && matches!(peek.next(), Some((_, 'u')))
                                {
                                    let mut hex2 = String::with_capacity(4);
                                    for _ in 0..4 {
                                        if let Some((_, ch2)) = peek.next() {
                                            hex2.push(ch2);
                                        }
                                    }
                                    if hex2.len() == 4 {
                                        if let Ok(low) = u32::from_str_radix(&hex2, 16) {
                                            if (0xDC00..=0xDFFF).contains(&low) {
                                                let scalar = 0x10000
                                                    + ((code - 0xD800) << 10)
                                                    + (low - 0xDC00);
                                                if let Some(c) = char::from_u32(scalar) {
                                                    out.push(c);
                                                    chars = peek;
                                                }
                                            }
                                        }
                                    }
                                }
                            } else if let Some(c) = char::from_u32(code) {
                                out.push(c);
                            }
                        }
                    }
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    None
}

pub(super) fn extract_tag_from_redirect_url(location: &str) -> Option<(String, String)> {
    let trimmed = location.trim();
    let idx = trimmed.find("/releases/tag/")?;
    let after = &trimmed[idx + "/releases/tag/".len()..];
    let tag = after.split(['/', '?', '#']).next()?.trim();
    if tag.is_empty() || parse_semver(tag).is_none() {
        return None;
    }
    let url = if trimmed.starts_with("https://github.com/") {
        trimmed.to_string()
    } else if trimmed.starts_with('/') {
        format!("https://github.com{}", trimmed)
    } else {
        FALLBACK_RELEASE_URL.to_string()
    };
    Some((tag.to_string(), url))
}

fn decode_xml_entities(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

pub(super) fn format_notes_summary(raw_lines: &str) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut total_chars = 0usize;
    let mut truncated = false;

    for raw in raw_lines.lines() {
        let mut line = raw.trim().to_string();
        if line.is_empty() {
            continue;
        }
        // Stop before boilerplate download/changelog footer so the dialog stays crisp
        if line.contains("下载与升级说明")
            || line.starts_with("完整变更记录")
            || line.starts_with("**完整变更记录**")
        {
            break;
        }
        // Strip lightweight markdown markers for clean Win32 MessageBox display
        if let Some(rest) = line.strip_prefix("### ") {
            line = format!("【{}】", rest.trim());
        } else if let Some(rest) = line.strip_prefix("## ") {
            line = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("- ") {
            line = format!("• {}", rest.trim());
        } else if let Some(rest) = line.strip_prefix("* ") {
            line = format!("• {}", rest.trim());
        }
        line = line.replace("**", "").replace('`', "");
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }

        let len = line.chars().count();
        if lines.len() >= MAX_NOTES_LINES {
            truncated = true;
            break;
        }
        if total_chars + len > MAX_NOTES_CHARS {
            if lines.is_empty() {
                let clipped: String = line.chars().take(MAX_NOTES_CHARS).collect();
                lines.push(clipped);
            }
            truncated = true;
            break;
        }
        total_chars += len + 1;
        lines.push(line);
    }

    if lines.is_empty() {
        return None;
    }
    if truncated {
        lines.push("……（完整说明请查看 GitHub 发布页）".to_string());
    }
    Some(lines.join("\r\n"))
}

fn html_to_plain_lines(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut chars = html.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '<' {
            let mut tag = String::new();
            for tc in chars.by_ref() {
                if tc == '>' {
                    break;
                }
                tag.push(tc);
            }
            let lower = tag.trim().to_ascii_lowercase();
            let name = lower.split_whitespace().next().unwrap_or("");
            match name {
                "li" => out.push_str("\n• "),
                "h2" | "h3" | "p" | "br" | "br/" | "/p" | "/h2" | "/h3" | "/li" | "/ul" => {
                    out.push('\n');
                }
                _ => {}
            }
        } else {
            out.push(ch);
        }
    }
    decode_xml_entities(&out)
}

fn has_exact_tag_href(header: &str, target_tag: &str) -> bool {
    let needle = format!("/releases/tag/{}", target_tag);
    let mut rest = header;
    while let Some(pos) = rest.find(&needle) {
        let after = &rest[pos + needle.len()..];
        match after.as_bytes().first().copied() {
            Some(b'"' | b'\'' | b'?' | b'#' | b'<') | None => return true,
            _ => rest = after,
        }
    }
    false
}

fn has_exact_title_tag(header: &str, target_tag: &str) -> bool {
    let mut rest = header;
    while let Some(start) = rest.find("<title") {
        let after = &rest[start + "<title".len()..];
        let Some(gt) = after.find('>') else {
            break;
        };
        let body = &after[gt + 1..];
        let Some(end) = body.find("</title>") else {
            break;
        };
        if body[..end].trim() == target_tag {
            return true;
        }
        rest = &body[end + "</title>".len()..];
    }
    false
}

/// Extracts concise plain-text release notes for `target_tag` from GitHub's `releases.atom` feed
/// (served from `github.com` frontend, unaffected by `api.github.com` anonymous rate limits).
pub(super) fn extract_notes_from_atom(atom_xml: &str, target_tag: &str) -> Option<String> {
    let mut matched_by_href: Option<&str> = None;
    let mut matched_by_title: Option<&str> = None;

    let mut rest = atom_xml;
    while let Some(start) = rest.find("<entry>") {
        let after_start = &rest[start + "<entry>".len()..];
        let Some(end) = after_start.find("</entry>") else {
            break;
        };
        let entry = &after_start[..end];
        let header = entry.split_once("<content").map(|(h, _)| h).unwrap_or(entry);
        if has_exact_tag_href(header, target_tag) {
            matched_by_href = Some(entry);
            break;
        }
        // Only fall back to `<title>` matching when an entry carries no conflicting tag link.
        if matched_by_title.is_none()
            && !header.contains("/releases/tag/")
            && has_exact_title_tag(header, target_tag)
        {
            matched_by_title = Some(entry);
        }
        rest = &after_start[end + "</entry>".len()..];
    }

    let entry = matched_by_href.or(matched_by_title)?;
    let c_start = entry.find("<content")?;
    let after_open = &entry[c_start..];
    let gt = after_open.find('>')?;
    let body_start = &after_open[gt + 1..];
    let c_end = body_start.find("</content>")?;
    let escaped_html = &body_start[..c_end];
    let html = decode_xml_entities(escaped_html);
    let plain = html_to_plain_lines(&html);
    format_notes_summary(&plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(parse_semver("v2.2.1"), Some((2, 2, 1)));
        assert_eq!(parse_semver("2.3.0-beta.1"), Some((2, 3, 0)));
        assert_eq!(parse_semver("invalid"), None);
        assert_eq!(parse_semver("1.abc"), None);
        assert_eq!(parse_semver("1.2.3.4"), None);

        assert!(is_newer_version("2.2.1", "v2.2.2"));
        assert!(is_newer_version("2.2.1", "v2.3.0"));
        assert!(is_newer_version("2.2.1", "v3.0.0"));
        assert!(is_newer_version("2.3.0-beta.1", "v2.3.0"));
        assert!(!is_newer_version("2.3.0", "v2.3.0-beta.1"));
        assert!(!is_newer_version("2.2.1", "v2.2.1"));
        assert!(!is_newer_version("2.2.1", "v2.2.0"));

        // SemVer prerelease ordering (rc.1 < rc.2 < rc.10 < stable)
        assert!(is_newer_version("2.4.0-rc.1", "2.4.0-rc.2"));
        assert!(is_newer_version("2.4.0-rc.2", "2.4.0-rc.10"));
        assert!(!is_newer_version("2.4.0-rc.2", "2.4.0-rc.1"));
        assert!(is_newer_version("2.4.0-rc.2", "2.4.0"));
        assert!(!is_newer_version("2.4.0", "2.4.0-rc.2"));

        assert!(is_safe_release_tag("v2.3.2"));
        assert!(is_safe_release_tag("v2.4.0-rc.1"));
        assert!(!is_safe_release_tag("../v2.3.2"));
        assert!(!is_safe_release_tag("v2.3.2?foo=1"));
        assert!(!is_safe_release_tag("not-a-tag"));
    }

    #[test]
    fn redirect_location_extracts_tag_and_url() {
        assert_eq!(
            extract_tag_from_redirect_url("https://github.com/Reeeabc/MiKVM/releases/tag/v2.2.1"),
            Some((
                "v2.2.1".to_string(),
                "https://github.com/Reeeabc/MiKVM/releases/tag/v2.2.1".to_string()
            ))
        );
        assert_eq!(
            extract_tag_from_redirect_url("/Reeeabc/MiKVM/releases/tag/v2.3.0?foo=1"),
            Some((
                "v2.3.0".to_string(),
                "https://github.com/Reeeabc/MiKVM/releases/tag/v2.3.0?foo=1".to_string()
            ))
        );
        assert_eq!(
            extract_tag_from_redirect_url("https://github.com/Reeeabc/MiKVM/releases"),
            None
        );
    }

    #[test]
    fn atom_feed_extracts_clean_notes_and_strips_download_footer() {
        let atom = r#"<feed><entry><link href="https://github.com/Reeeabc/MiKVM/releases/tag/v2.4.0"/><title>v2.4.0</title><content type="html">&lt;h2&gt;亮点更新&lt;/h2&gt;&lt;ul&gt;&lt;li&gt;&lt;strong&gt;托盘自愈&lt;/strong&gt;：自动找回图标&lt;/li&gt;&lt;li&gt;直连 ADB 5037&lt;/li&gt;&lt;/ul&gt;&lt;h3&gt;下载与升级说明&lt;/h3&gt;&lt;p&gt;忽略此处&lt;/p&gt;</content></entry></feed>"#;
        let notes = extract_notes_from_atom(atom, "v2.4.0").expect("notes");
        assert!(notes.contains("亮点更新"));
        assert!(notes.contains("• 托盘自愈：自动找回图标"));
        assert!(notes.contains("• 直连 ADB 5037"));
        assert!(!notes.contains("忽略此处"));

        // Must NOT fall back to an older release's notes if target tag is missing
        let old_atom = r#"<feed><entry><link href="https://github.com/Reeeabc/MiKVM/releases/tag/v2.3.0"/><content>old notes</content></entry></feed>"#;
        assert_eq!(extract_notes_from_atom(old_atom, "v2.4.0"), None);

        // Prefix-identical tags (v2.3.10 vs v2.3.1) must match exact tag regardless of order,
        // and decoy links inside <content> must never hijack matching.
        let newer_first = r#"<feed><entry><link href="https://github.com/Reeeabc/MiKVM/releases/tag/v2.3.10"/><title>v2.3.10</title><content type="html">&lt;p&gt;see /releases/tag/v2.3.1&lt;/p&gt;&lt;p&gt;notes-2.3.10&lt;/p&gt;</content></entry><entry><link href="https://github.com/Reeeabc/MiKVM/releases/tag/v2.3.1"/><title>v2.3.1</title><content type="html">&lt;p&gt;notes-2.3.1&lt;/p&gt;</content></entry></feed>"#;
        assert_eq!(
            extract_notes_from_atom(newer_first, "v2.3.1").as_deref(),
            Some("notes-2.3.1")
        );
        assert_eq!(
            extract_notes_from_atom(newer_first, "v2.3.10").as_deref(),
            Some("see /releases/tag/v2.3.1\r\nnotes-2.3.10")
        );

        let older_first = r#"<feed><entry><link href="https://github.com/Reeeabc/MiKVM/releases/tag/v2.3.1"/><title>v2.3.1</title><content type="html">&lt;p&gt;notes-2.3.1&lt;/p&gt;</content></entry><entry><link href="https://github.com/Reeeabc/MiKVM/releases/tag/v2.3.10"/><title>v2.3.10</title><content type="html">&lt;p&gt;notes-2.3.10&lt;/p&gt;</content></entry></feed>"#;
        assert_eq!(
            extract_notes_from_atom(older_first, "v2.3.1").as_deref(),
            Some("notes-2.3.1")
        );
        assert_eq!(
            extract_notes_from_atom(older_first, "v2.3.10").as_deref(),
            Some("notes-2.3.10")
        );

        // Another release whose <title> mimics target_tag must NOT beat the entry with exact tag href
        let title_hijack = r#"<feed><entry><link href="https://github.com/Reeeabc/MiKVM/releases/tag/v2.3.2"/><title>v2.3.1</title><content type="html">&lt;p&gt;wrong-2.3.2&lt;/p&gt;</content></entry><entry><link href="https://github.com/Reeeabc/MiKVM/releases/tag/v2.3.1"/><title>Release 2.3.1</title><content type="html">&lt;p&gt;right-2.3.1&lt;/p&gt;</content></entry></feed>"#;
        assert_eq!(
            extract_notes_from_atom(title_hijack, "v2.3.1").as_deref(),
            Some("right-2.3.1")
        );
        // Even if the real v2.3.1 entry is absent, an entry explicitly linked to v2.3.2 must not match v2.3.1
        let wrong_tag_only = r#"<feed><entry><link href="https://github.com/Reeeabc/MiKVM/releases/tag/v2.3.2"/><title>v2.3.1</title><content type="html">&lt;p&gt;wrong-2.3.2&lt;/p&gt;</content></entry></feed>"#;
        assert_eq!(extract_notes_from_atom(wrong_tag_only, "v2.3.1"), None);
    }

    #[test]
    fn markdown_notes_cleaner_formats_headings_and_bullets() {
        let md = "### 修复项\n- **托盘恢复**：支持 `TaskbarCreated`\n### 下载与升级说明\n- skip";
        let notes = format_notes_summary(md).expect("cleaned");
        assert!(notes.contains("【修复项】"));
        assert!(notes.contains("• 托盘恢复：支持 TaskbarCreated"));
        assert!(!notes.contains("skip"));

        // Even a single line exceeding MAX_NOTES_CHARS is bounded cleanly
        let huge = "A".repeat(MAX_NOTES_CHARS + 100);
        let clipped = format_notes_summary(&huge).unwrap();
        assert!(clipped.lines().next().unwrap().chars().count() == MAX_NOTES_CHARS);
        assert!(clipped.contains("……"));
    }

    #[test]
    fn json_string_extractor_parses_release_fields() {
        let sample = r#"{"url":"https://api.github.com/...", "tag_name": "v2.3.0", "html_url": "https:\/\/github.com\/Reeeabc\/MiKVM\/releases\/tag\/v2.3.0"}"#;
        assert_eq!(extract_json_string(sample, "tag_name").as_deref(), Some("v2.3.0"));
        assert_eq!(
            extract_json_string(sample, "html_url").as_deref(),
            Some("https://github.com/Reeeabc/MiKVM/releases/tag/v2.3.0")
        );
        assert_eq!(extract_json_string(sample, "missing"), None);

        // Decodes \uXXXX (including UTF-16 surrogate pairs / emoji) and ignores nested keys
        let json = r#"{"body":"fake \"tag_name\":\"v9.9.9\" \u003cok\u003e \uD83D\uDE80","tag_name":"v2.5.0"}"#;
        assert_eq!(extract_json_string(json, "tag_name").as_deref(), Some("v2.5.0"));
        assert_eq!(
            extract_json_string(json, "body").as_deref(),
            Some("fake \"tag_name\":\"v9.9.9\" <ok> 🚀")
        );
    }
}
