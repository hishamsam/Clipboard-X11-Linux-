use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::models::{CapturedTarget, ContentKind, FileUriItem};

/// X11 selection atoms that describe metadata rather than clipboard content.
const IGNORED_X11_TARGETS: &[&str] = &[
    "TARGETS",
    "TIMESTAMP",
    "MULTIPLE",
    "SAVE_TARGETS",
    "DELETE",
    "INSERT_SELECTION",
    "INSERT_PROPERTY",
];

/// Ordered MIME preference for primary classification (F1.2 / F4).
const PRIORITY_MIMES: &[&str] = &[
    "text/uri-list",
    "x-special/gnome-copied-files",
    "image/png",
    "image/jpeg",
    "image/jpg",
    "text/html",
    "text/rtf",
    "application/rtf",
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
    "TEXT",
];

/// Checks whether a target atom name represents X11 selection protocol metadata.
pub fn is_internal_x11_target(mime: &str) -> bool {
    IGNORED_X11_TARGETS
        .iter()
        .any(|ignored| ignored.eq_ignore_ascii_case(mime.trim()))
}

/// Normalizes X11 string MIME names to canonical MIME labels while preserving custom types.
pub fn canonicalize_mime(mime: &str) -> String {
    let trimmed = mime.trim();
    if trimmed.eq_ignore_ascii_case("UTF8_STRING")
        || trimmed.eq_ignore_ascii_case("TEXT")
        || trimmed.eq_ignore_ascii_case("STRING")
        || trimmed.eq_ignore_ascii_case("text/plain;charset=utf-8")
    {
        "text/plain".to_string()
    } else if trimmed.eq_ignore_ascii_case("image/jpg") {
        "image/jpeg".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Selects which MIME targets to capture from the available X11 `TARGETS` list.
/// Returns ordered `(original_atom_name, is_primary)` pairs.
pub fn select_targets_to_capture(available_targets: &[String]) -> Vec<(String, bool)> {
    let candidates: Vec<String> = available_targets
        .iter()
        .filter(|m| !m.trim().is_empty() && !is_internal_x11_target(m))
        .cloned()
        .collect();

    if candidates.is_empty() {
        return Vec::new();
    }

    let mut primary: Option<String> = None;
    for preferred in PRIORITY_MIMES {
        if let Some(found) = candidates
            .iter()
            .find(|c| c.eq_ignore_ascii_case(preferred))
        {
            primary = Some(found.clone());
            break;
        }
    }

    // Fallback to the first supported/custom target if none of the priority MIMEs matched.
    let primary_target = primary.unwrap_or_else(|| candidates[0].clone());

    let mut selected = vec![(primary_target.clone(), true)];
    // Also capture companion targets for faithful multi-MIME restore (F4.4) and FTS indexing.
    for candidate in &candidates {
        if candidate == &primary_target {
            continue;
        }
        let lower = candidate.to_ascii_lowercase();
        if lower == "text/html"
            || lower == "text/plain"
            || lower == "text/plain;charset=utf-8"
            || lower == "utf8_string"
            || lower == "text/uri-list"
            || lower == "text/rtf"
            || lower == "application/rtf"
            || lower == "image/png"
            || lower == "image/jpeg"
            || (!lower.contains("x-kde-onlyreplace") && lower.contains('/'))
        {
            selected.push((candidate.clone(), false));
        }
        if selected.len() >= 8 {
            break;
        }
    }
    selected
}

/// Computes SHA-256 hex digest for a single byte slice.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
}

/// Computes a deterministic hash across all captured targets of an entry.
pub fn compute_entry_hash(targets: &[CapturedTarget]) -> String {
    let mut sorted: Vec<(&str, &[u8])> = targets
        .iter()
        .map(|t| (t.mime_type.as_str(), t.payload_bytes.as_slice()))
        .collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));

    let mut hasher = Sha256::new();
    for (mime, bytes) in sorted {
        hasher.update(mime.as_bytes());
        hasher.update([0u8]);
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    hex_encode(&hasher.finalize())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Formats first N bytes as compact hex dump for generic custom MIME previews.
pub fn hex_preview(bytes: &[u8], max_bytes: usize) -> String {
    let slice = &bytes[..bytes.len().min(max_bytes)];
    let mut out = String::new();
    for (i, b) in slice.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&format!("{b:02x}"));
    }
    if bytes.len() > max_bytes {
        out.push_str(" ...");
    }
    out
}

/// Classifies primary MIME and optional text payload into `ContentKind`.
pub fn classify_content(primary_mime: &str, text_sample: Option<&str>) -> ContentKind {
    let lower = primary_mime.to_ascii_lowercase();
    if lower == "text/uri-list" || lower == "x-special/gnome-copied-files" {
        ContentKind::FileUri
    } else if lower == "image/png" {
        ContentKind::ImagePng
    } else if lower == "image/jpeg" || lower == "image/jpg" {
        ContentKind::ImageJpeg
    } else if lower == "text/html" {
        ContentKind::Html
    } else if lower.starts_with("text/plain")
        || lower == "utf8_string"
        || lower == "string"
        || lower == "text"
    {
        if text_sample.is_some_and(is_code_or_path) {
            ContentKind::CodeOrPath
        } else {
            ContentKind::PlainText
        }
    } else {
        ContentKind::CustomMime
    }
}

/// Heuristic to detect code snippets, terminal commands, or file paths for monospace preview (F4.1).
/// Never modifies the stored text.
pub fn is_code_or_path(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }

    // Unix or file path pattern.
    if !trimmed.contains('\n')
        && (trimmed.starts_with('/')
            || trimmed.starts_with("~/")
            || trimmed.starts_with("./")
            || trimmed.starts_with("../"))
        && !trimmed.contains(' ')
    {
        return true;
    }

    let code_markers = [
        "fn ",
        "pub fn ",
        "let ",
        "const ",
        "def ",
        "class ",
        "import ",
        "function ",
        "SELECT ",
        "INSERT ",
        "UPDATE ",
        "#!/",
        "sudo ",
        "cargo ",
        "git ",
        "systemctl ",
        "docker ",
        "=>",
        "->",
        "&&",
        "||",
        "{\n",
        ";\n",
    ];

    code_markers.iter().any(|marker| trimmed.contains(marker))
}

/// Simplifies HTML safely into readable plain text while stripping `<script>`, `<style>`,
/// `<iframe>`, and event handlers (F2.4 / F4.4).
pub fn simplify_html(html: &str) -> (String, bool) {
    let mut stripped_scripts = false;
    let cleaned = strip_tag_block(html, "script", &mut stripped_scripts);
    let mut dummy = false;
    let cleaned = strip_tag_block(&cleaned, "style", &mut dummy);
    let cleaned = strip_tag_block(&cleaned, "iframe", &mut stripped_scripts);

    // Check for inline event handlers like onclick= in original HTML.
    let lower = html.to_ascii_lowercase();
    if lower.contains("onerror=")
        || lower.contains("onload=")
        || lower.contains("onclick=")
        || lower.contains("javascript:")
    {
        stripped_scripts = true;
    }

    // Convert tags to readable line breaks / text without executing anything.
    let mut out = String::with_capacity(cleaned.len());
    let mut in_tag = false;
    let mut tag_buf = String::new();
    for ch in cleaned.chars() {
        match ch {
            '<' => {
                in_tag = true;
                tag_buf.clear();
            }
            '>' if in_tag => {
                in_tag = false;
                let tag_lower = tag_buf.trim().to_ascii_lowercase();
                if tag_lower.starts_with("br")
                    || tag_lower.starts_with("/p")
                    || tag_lower.starts_with("/div")
                    || tag_lower.starts_with("/li")
                    || tag_lower.starts_with("/h")
                    || tag_lower.starts_with("/tr")
                {
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                } else if tag_lower.starts_with("li") {
                    if !out.ends_with('\n') && !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str("• ");
                }
            }
            _ if in_tag => {
                tag_buf.push(ch);
            }
            _ => out.push(ch),
        }
    }

    let decoded = decode_basic_html_entities(&out);
    let normalized = decoded
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();

    (normalized, stripped_scripts)
}

fn strip_tag_block(input: &str, tag: &str, flagged: &mut bool) -> String {
    let lower = input.to_ascii_lowercase();
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}>");
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0usize;

    while let Some(rel_start) = lower[cursor..].find(&open_pat) {
        let start = cursor + rel_start;
        result.push_str(&input[cursor..start]);
        *flagged = true;
        if let Some(rel_end) = lower[start..].find(&close_pat) {
            cursor = start + rel_end + close_pat.len();
        } else {
            // Unclosed dangerous tag: drop the remainder.
            cursor = input.len();
            break;
        }
    }
    if cursor < input.len() {
        result.push_str(&input[cursor..]);
    }
    result
}

fn decode_basic_html_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

/// Parses `text/uri-list` or `x-special/gnome-copied-files` payload into structured file items.
pub fn parse_file_uris(raw: &str) -> Vec<FileUriItem> {
    let mut items = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.eq_ignore_ascii_case("copy")
            || trimmed.eq_ignore_ascii_case("cut")
        {
            continue;
        }
        let path_opt = trimmed
            .strip_prefix("file://")
            .map(percent_decode)
            .or_else(|| {
                if trimmed.starts_with('/') {
                    Some(trimmed.to_string())
                } else {
                    None
                }
            });

        let (file_name, byte_size, exists) = if let Some(ref p) = path_opt {
            let path = Path::new(p);
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.clone());
            match fs::metadata(path) {
                Ok(meta) => (name, if meta.is_file() { Some(meta.len()) } else { None }, true),
                Err(_) => (name, None, false),
            }
        } else {
            (trimmed.to_string(), None, false)
        };

        items.push(FileUriItem {
            uri: trimmed.to_string(),
            path: path_opt,
            file_name,
            byte_size,
            exists,
        });
    }
    items
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Validates basic magic bytes for PNG or JPEG payloads (F4.3).
pub fn is_valid_image_bytes(mime: &str, bytes: &[u8]) -> bool {
    let lower = mime.to_ascii_lowercase();
    if lower == "image/png" {
        bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
    } else if lower == "image/jpeg" || lower == "image/jpg" {
        bytes.starts_with(&[0xFF, 0xD8, 0xFF])
    } else {
        false
    }
}

/// Truncates a string cleanly on char boundary for compact list previews.
pub fn truncate_preview(text: &str, max_chars: usize) -> String {
    let collapsed = text.replace('\r', "");
    let mut lines = collapsed.lines().map(str::trim).filter(|l| !l.is_empty());
    let single_line = lines.by_ref().take(3).collect::<Vec<_>>().join(" ↵ ");
    let mut out = String::new();
    for (idx, ch) in single_line.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}
