use crate::updater::VERSION;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Default proxy endpoint from `tools/report-proxy` (Cloudflare Worker).
/// The GitHub token lives only in the Worker secret, never in the app.
pub const REPORT_ENDPOINT: &str = "https://afterplay-reports.report-proxy.workers.dev/report";
/// Shared client header so the proxy drops unrelated traffic (not a secret).
pub const APP_KEY: &str = "afterplay-report-v1";

const MAX_EVENTS: usize = 150;
const MAX_TRACE: usize = 4000;
const MAX_REPORT: usize = 48 * 1024;
const MAX_DESCRIPTION: usize = 4000;
const TAIL_BYTES: u64 = 2 * 1024 * 1024;
const JOURNAL_ROTATE_BYTES: u64 = 2 * 1024 * 1024;

const HIDDEN_KEYS: &[&str] = &[
    "metadata",
    "name",
    "note",
    "tags",
    "title",
    "clip_name",
    "description",
    "text",
    "profile",
    "profile_name",
];

static JOURNAL_LOCK: Mutex<()> = Mutex::new(());

/// Appends a structured JSONL event to `data/journal.jsonl`, rotating at 2 MB.
pub fn append_journal(data_dir: &Path, event: &str, fields: Value) {
    let _guard = JOURNAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = data_dir.join("journal.jsonl");
    if let Ok(meta) = fs::metadata(&path)
        && meta.len() >= JOURNAL_ROTATE_BYTES
    {
        let prev = data_dir.join("journal.previous.jsonl");
        let _ = fs::remove_file(&prev);
        let _ = fs::rename(&path, &prev);
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut entry = Map::new();
    entry.insert("ts".to_string(), json!((ts * 1000.0).round() / 1000.0));
    entry.insert("event".to_string(), json!(event));
    if let Value::Object(extra) = fields {
        for (k, v) in extra {
            if k != "ts" && k != "event" {
                entry.insert(k, v);
            }
        }
    }
    if let Ok(line) = serde_json::to_string(&Value::Object(entry))
        && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path)
    {
        let _ = writeln!(f, "{line}");
    }
}

/// Resolves the report proxy endpoint (env -> settings -> default), enforcing HTTPS without creds.
pub fn resolve_endpoint(settings: &Value) -> Option<String> {
    let env_val = std::env::var("AFTERPLAY_REPORT_ENDPOINT").unwrap_or_default();
    let raw = if !env_val.trim().is_empty() {
        env_val
    } else if let Some(cfg_val) = settings
        .get("bug_report")
        .and_then(|b| b.get("endpoint"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        cfg_val.to_string()
    } else {
        REPORT_ENDPOINT.to_string()
    };

    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix("https://")?;
    let authority = rest.split('/').next()?;
    if authority.is_empty() || authority.contains('@') || authority.contains(' ') {
        return None;
    }
    Some(trimmed.to_string())
}

pub struct Redactor {
    pairs: Vec<(String, String)>,
    words: Vec<String>,
}

impl Redactor {
    pub fn new(install_root: &Path, data_dir: &Path, settings: &Value) -> Self {
        let mut raw_pairs: Vec<(String, String)> = Vec::new();
        let mut add = |val: &str, label: &str| {
            let trimmed = val.trim().trim_end_matches(['\\', '/']);
            if trimmed.len() >= 3 {
                raw_pairs.push((trimmed.to_string(), label.to_string()));
            }
        };

        add(&install_root.to_string_lossy(), "<AFTERPLAY>");
        add(&data_dir.to_string_lossy(), "<AFTERPLAY>\\data");
        if let Some(rec) = settings.get("recordings_dir").and_then(Value::as_str) {
            add(rec, "<videos>");
        }
        if let Some(roots) = settings.get("video_roots").and_then(Value::as_array) {
            for r in roots {
                if let Some(s) = r.as_str() {
                    add(s, "<videos>");
                }
            }
        }
        for (env_name, label) in [
            ("USERPROFILE", "<home>"),
            ("HOME", "<home>"),
            ("OneDrive", "<home>"),
            ("LOCALAPPDATA", "<home>\\AppData\\Local"),
            ("APPDATA", "<home>\\AppData\\Roaming"),
            ("TEMP", "<temp>"),
        ] {
            if let Ok(v) = std::env::var(env_name) {
                add(&v, label);
            }
        }

        // Deduplicate & sort longest-first so nested folders keep their specific label.
        let mut seen: HashSet<String> = HashSet::new();
        raw_pairs.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
        let pairs: Vec<(String, String)> = raw_pairs
            .into_iter()
            .filter(|(k, _)| seen.insert(k.to_lowercase()))
            .collect();

        let mut word_set: Vec<String> = Vec::new();
        for env_name in ["USERNAME", "COMPUTERNAME"] {
            if let Ok(w) = std::env::var(env_name)
                && w.len() >= 3
                && !word_set.iter().any(|x| x.eq_ignore_ascii_case(&w))
            {
                word_set.push(w);
            }
        }
        word_set.sort_by_key(|a| std::cmp::Reverse(a.len()));

        Self {
            pairs,
            words: word_set,
        }
    }

    pub fn text(&self, raw: &str) -> String {
        let mut out = raw.to_string();

        // Replace known base directories (both backslash and forward-slash variants, case-insensitive).
        for (prefix, label) in &self.pairs {
            out = replace_case_insensitive(&out, prefix, label);
            let fwd = prefix.replace('\\', "/");
            if fwd != *prefix {
                out = replace_case_insensitive(&out, &fwd, label);
            }
        }

        // Redact remaining Windows drive paths (`C:\...`) and labeled subpaths (`<videos>\...`).
        out = redact_paths(&out);
        // Redact emails.
        out = redact_emails(&out);
        // Redact ephemeral local session tokens (`127.0.0.1:<port>/<token>`).
        out = redact_local_tokens(&out);
        // Redact GitHub tokens (`ghp_`, `github_pat_`, etc.).
        out = redact_github_secrets(&out);
        // Redact standalone USERNAME / COMPUTERNAME words.
        for word in &self.words {
            out = replace_word_case_insensitive(&out, word, "<user>");
        }
        out
    }

    pub fn value(&self, val: &Value, key: &str) -> Value {
        let is_hidden = HIDDEN_KEYS.contains(&key) || key.ends_with("_title");
        if is_hidden {
            let empty = match val {
                Value::Null => true,
                Value::String(s) => s.is_empty(),
                Value::Array(a) => a.is_empty(),
                Value::Object(m) => m.is_empty(),
                _ => false,
            };
            if !empty {
                return json!("<hidden>");
            }
        }
        match val {
            Value::Object(map) => {
                let mut out = Map::new();
                for (k, v) in map {
                    out.insert(k.clone(), self.value(v, k));
                }
                Value::Object(out)
            }
            Value::Array(arr) => Value::Array(arr.iter().map(|v| self.value(v, "")).collect()),
            Value::String(s) => Value::String(self.text(s)),
            other => other.clone(),
        }
    }
}

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_string();
    }
    let hay_low = haystack.to_lowercase();
    let nee_low = needle.to_lowercase();
    if hay_low.len() != haystack.len() {
        // Fallback for non-ASCII case-length shifts: direct case-sensitive replace.
        return haystack.replace(needle, replacement);
    }
    let mut out = String::with_capacity(haystack.len());
    let mut i = 0;
    while let Some(pos) = hay_low[i..].find(&nee_low) {
        out.push_str(&haystack[i..i + pos]);
        out.push_str(replacement);
        i += pos + needle.len();
    }
    out.push_str(&haystack[i..]);
    out
}

fn replace_word_case_insensitive(haystack: &str, word: &str, replacement: &str) -> String {
    if word.is_empty() {
        return haystack.to_string();
    }
    let hay_low = haystack.to_lowercase();
    let w_low = word.to_lowercase();
    if hay_low.len() != haystack.len() {
        return haystack.replace(word, replacement);
    }
    let bytes = haystack.as_bytes();
    let mut out = String::with_capacity(haystack.len());
    let mut i = 0;
    while let Some(pos) = hay_low[i..].find(&w_low) {
        let start = i + pos;
        let end = start + word.len();
        let before_ok = start == 0 || !is_word_byte(bytes[start - 1]);
        let after_ok = end == bytes.len() || !is_word_byte(bytes[end]);
        if before_ok && after_ok {
            out.push_str(&haystack[i..start]);
            out.push_str(replacement);
        } else {
            out.push_str(&haystack[i..end]);
        }
        i = end;
    }
    out.push_str(&haystack[i..]);
    out
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn hide_path_suffix(path_tail: &str) -> String {
    let trimmed = path_tail.trim_end_matches(['\\', '/']);
    let last_seg = trimmed.rsplit(['\\', '/']).next().unwrap_or("");
    if let Some((_, ext)) = last_seg.rsplit_once('.') {
        let ext_low = ext.to_ascii_lowercase();
        if matches!(ext_low.as_str(), "rs" | "py" | "pyw" | "pyd" | "dll") {
            return format!("\\{last_seg}");
        }
        if !ext.is_empty() && ext.len() <= 5 && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return format!("\\<file>.{ext}");
        }
    }
    String::new()
}

fn redact_paths(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Check labeled prefixes: `<videos>\...`, `<home>\...`, `<temp>\...`, `<AFTERPLAY>\data\...`
        let matched_label = ["<videos>", "<home>", "<temp>", "<AFTERPLAY>\\data"]
            .into_iter()
            .find(|lbl| {
                input[i..].starts_with(lbl)
                    && bytes
                        .get(i + lbl.len())
                        .is_some_and(|&b| b == b'\\' || b == b'/')
            });
        if let Some(lbl) = matched_label {
            let mut j = i + lbl.len();
            while j < bytes.len()
                && !matches!(
                    bytes[j],
                    b'\r' | b'\n' | b'"' | b'\'' | b',' | b';' | b')' | b'>' | b' ' | b'\t'
                )
            {
                j += 1;
            }
            let tail = &input[i + lbl.len()..j];
            out.push_str(lbl);
            out.push_str(&hide_path_suffix(tail));
            i = j;
            continue;
        }

        // Check Windows drive letter paths: `C:\...` or `D:/...`
        let is_drive = i + 2 < bytes.len()
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
            && (i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'<'));
        if is_drive {
            let mut j = i + 2;
            while j < bytes.len()
                && !matches!(
                    bytes[j],
                    b'\r' | b'\n' | b'"' | b'\'' | b',' | b';' | b'>' | b'|' | b'*' | b'?'
                )
            {
                if bytes[j] == b' ' || bytes[j] == b')' {
                    // Allow spaces and `)` inside intermediate folder names like `Program Files (x86)\...`,
                    // or spaces inside a filename if the word before a space continues into a subpath/extension.
                    let rest = &input[j + 1..];
                    let has_sep_before_break = rest
                        .find(['\\', '/', '\r', '\n', '"', '\''])
                        .is_some_and(|idx| {
                            let c = rest.as_bytes()[idx];
                            c == b'\\' || c == b'/'
                        });
                    if !has_sep_before_break {
                        break;
                    }
                }
                j += 1;
            }
            let seg = &input[i..j];
            out.push_str("<path>");
            out.push_str(&hide_path_suffix(seg));
            i = j;
            continue;
        }

        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_emails(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let bytes = input.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'@' {
            // Walk back in `out` for local-part.
            let mut local_start = out.len();
            while local_start > 0 {
                let b = out.as_bytes()[local_start - 1];
                if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-') {
                    local_start -= 1;
                } else {
                    break;
                }
            }
            let mut dom_end = i + 1;
            let mut has_dot = false;
            while dom_end < bytes.len() {
                let b = bytes[dom_end];
                if b.is_ascii_alphanumeric() || b == b'-' || b == b'.' {
                    if b == b'.' {
                        has_dot = true;
                    }
                    dom_end += 1;
                } else {
                    break;
                }
            }
            if local_start < out.len() && dom_end > i + 3 && has_dot {
                out.truncate(local_start);
                out.push_str("<email>");
                i = dom_end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_local_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("127.0.0.1:") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + "127.0.0.1:".len()..];
        let port_len = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if port_len > 0 && after.as_bytes().get(port_len) == Some(&b'/') {
            let tok_slice = &after[port_len + 1..];
            let tok_len = tok_slice
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
                .count();
            if tok_len >= 16 {
                out.push_str("127.0.0.1:");
                out.push_str(&after[..port_len + 1]);
                out.push_str("<token>");
                rest = &tok_slice[tok_len..];
                continue;
            }
        }
        out.push_str("127.0.0.1:");
        rest = after;
    }
    out.push_str(rest);
    out
}

fn redact_github_secrets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let prefixes = ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"];
    let mut i = 0;
    let bytes = input.as_bytes();
    while i < bytes.len() {
        let matched = prefixes.iter().find(|p| input[i..].starts_with(*p));
        if let Some(pref) = matched
            && (i == 0 || !is_word_byte(bytes[i - 1]))
        {
            let tail = &input[i + pref.len()..];
            let tlen = tail
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count();
            if tlen >= 16 {
                out.push_str("<secret>");
                i += pref.len() + tlen;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn tail_lines(path: &Path, limit: u64) -> Vec<String> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(size) = file.seek(SeekFrom::End(0)) else {
        return Vec::new();
    };
    let start = size.saturating_sub(limit);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    if size > limit && !lines.is_empty() {
        lines.remove(0);
    }
    lines
}

fn is_error_entry(entry: &Value) -> bool {
    let event = entry.get("event").and_then(Value::as_str).unwrap_or("");
    if entry.get("job").and_then(Value::as_str) == Some("Отправка отчёта")
        || event.starts_with("bug_report_")
    {
        return false;
    }
    let has_trace = entry
        .get("trace")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let has_err = entry
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    has_trace || has_err || event.contains("error") || event.contains("failed")
}

fn read_journal(data_dir: &Path, count: usize, errors_only: bool) -> Vec<Value> {
    let mut entries = Vec::new();
    for name in ["journal.previous.jsonl", "journal.jsonl"] {
        for line in tail_lines(&data_dir.join(name), TAIL_BYTES) {
            if let Ok(val @ Value::Object(_)) = serde_json::from_str::<Value>(&line) {
                entries.push(val);
            }
        }
    }
    if errors_only {
        entries.retain(is_error_entry);
    }
    if entries.len() > count {
        let drop = entries.len() - count;
        entries.drain(0..drop);
    }
    entries
}

/// Pure-Rust SHA-1 (RFC 3174) for 12-hex issue deduplication fingerprints matching `bug_report.py`.
fn sha1_hex(data: &[u8]) -> String {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let off = i * 4;
            *word =
                u32::from_be_bytes([chunk[off], chunk[off + 1], chunk[off + 2], chunk[off + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}

fn compute_fingerprint(entries: &[Value]) -> (String, String) {
    for entry in entries.iter().rev() {
        if !is_error_entry(entry) {
            continue;
        }
        let event = entry.get("event").and_then(Value::as_str).unwrap_or("");
        let err = entry.get("error").and_then(Value::as_str).unwrap_or("");
        let trace = entry.get("trace").and_then(Value::as_str).unwrap_or("");
        let source = if !trace.is_empty() { trace } else { err };
        if source.is_empty() {
            continue;
        }
        let kind = source
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or(event)
            .split(':')
            .next()
            .unwrap_or("")
            .trim();
        let seed = format!("rust|{event}|{kind}");
        let fp = sha1_hex(seed.as_bytes())[..12].to_string();
        let summary = format!("{event}: {kind}").trim().to_string();
        return (fp, summary);
    }
    (String::new(), String::new())
}

pub fn build_report(
    install_root: &Path,
    data_dir: &Path,
    settings: &Value,
    replay_state: &Value,
    errors_only: bool,
) -> Value {
    let redactor = Redactor::new(install_root, data_dir, settings);
    let mut entries: Vec<Value> = read_journal(data_dir, MAX_EVENTS, errors_only)
        .into_iter()
        .map(|e| redactor.value(&e, ""))
        .collect();

    for entry in &mut entries {
        if let Some(trace) = entry.get("trace").and_then(Value::as_str)
            && trace.len() > MAX_TRACE
        {
            let tail: String = trace
                .chars()
                .rev()
                .take(MAX_TRACE)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            entry["trace"] = json!(format!("…{tail}"));
        }
    }

    let (fp, summary) = compute_fingerprint(&entries);
    let mut error_count = entries.iter().filter(|e| is_error_entry(e)).count();
    let mut last_error = entries
        .iter()
        .rev()
        .find(|e| is_error_entry(e))
        .and_then(|e| {
            e.get("error")
                .or_else(|| e.get("event"))
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .to_string();

    if last_error.is_empty()
        && let Some(err) = replay_state.get("last_error").and_then(Value::as_str)
        && !err.is_empty()
    {
        last_error = redactor.text(err);
        error_count = error_count.max(1);
    }

    let win_build = crate::win_system::windows_build_number();
    let lang = settings
        .get("language")
        .and_then(Value::as_str)
        .unwrap_or("ru");
    let phase = replay_state
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("idle");
    let backend = replay_state
        .get("backend")
        .and_then(Value::as_str)
        .unwrap_or("");
    let encoder = replay_state
        .get("encoder")
        .and_then(Value::as_str)
        .unwrap_or("");

    let system = json!({
        "AFTERPLAY": format!("{VERSION} (Rust)"),
        "Windows": format!("Build {win_build}"),
        "Движок": "Rust native",
        "Язык": lang,
        "Захват": format!("{phase} / {backend} / {encoder}"),
    });

    let mut head = vec![
        "AFTERPLAY — отчёт о проблеме".to_string(),
        format!("AFTERPLAY: {VERSION} (Rust)"),
        format!("Windows: Build {win_build}"),
        "Движок: Rust native (monolithic)".to_string(),
        format!("Язык: {lang}"),
        format!("Захват: phase={phase}, backend={backend}, encoder={encoder}"),
        format!("Событий: {}, из них ошибок: {error_count}", entries.len()),
    ];
    if !fp.is_empty() {
        head.push(format!("Отпечаток: {fp} ({summary})"));
    }

    let mut body: Vec<String> = entries
        .iter()
        .filter_map(|e| serde_json::to_string(e).ok())
        .collect();

    let mut log_sections: Vec<(String, String)> = Vec::new();
    for name in ["startup-error.log", "host.log", "ui-startup.json"] {
        let lines = tail_lines(&data_dir.join("logs").join(name), 3000);
        if !lines.is_empty() {
            log_sections.push((name.to_string(), redactor.text(&lines.join("\n"))));
        }
    }

    // If host.log has errors and journal is empty, count them accurately for the summary line.
    if entries.is_empty()
        && let Some((_, host_txt)) = log_sections.iter().find(|(n, _)| n == "host.log")
    {
        for line in host_txt.lines() {
            let low = line.to_lowercase();
            if low.contains("panic") || low.contains("failed") || low.contains("error") {
                error_count += 1;
                if last_error.is_empty() {
                    last_error = line.to_string();
                }
            }
        }
    }

    let mut text = format!("{}\n\n--- Журнал ---\n{}", head.join("\n"), body.join("\n"));
    for (name, content) in &log_sections {
        text.push_str(&format!("\n\n--- {name} ---\n{content}"));
    }

    if text.len() > MAX_REPORT {
        let head_str = head.join("\n");
        while !body.is_empty()
            && head_str.len() + body.iter().map(|l| l.len() + 1).sum::<usize>() > MAX_REPORT - 2000
        {
            body.remove(0);
        }
        text = format!(
            "{head_str}\n\n--- Журнал (начало обрезано) ---\n{}",
            body.join("\n")
        );
    }

    let total_events = if entries.is_empty() {
        log_sections
            .iter()
            .find(|(n, _)| n == "host.log")
            .map(|(_, c)| c.lines().count())
            .unwrap_or(0)
    } else {
        entries.len()
    };

    let last_err_short: String = last_error.chars().take(200).collect();

    json!({
        "text": text,
        "fingerprint": fp,
        "summary": summary,
        "events": total_events,
        "errors": error_count,
        "last_error": last_err_short,
        "system": system,
        "can_send": resolve_endpoint(settings).is_some(),
    })
}

pub fn title_for(report: &Value, description: &str) -> String {
    let first = description
        .trim()
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(80)
        .collect::<String>();
    if !first.is_empty() {
        return first;
    }
    let last_err = report
        .get("last_error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !last_err.is_empty() {
        return last_err.chars().take(80).collect();
    }
    "Отчёт без ошибки (Rust)".to_string()
}

pub fn send_report(
    install_root: &Path,
    data_dir: &Path,
    settings: &Value,
    replay_state: &Value,
    description: &str,
) -> Result<Value, String> {
    let url = resolve_endpoint(settings).ok_or_else(|| {
        "Отправка отчётов ещё не настроена. Скопируйте отчёт и пришлите его разработчику."
            .to_string()
    })?;

    let report = build_report(install_root, data_dir, settings, replay_state, false);
    let redactor = Redactor::new(install_root, data_dir, settings);
    let clipped_desc: String = description.chars().take(MAX_DESCRIPTION).collect();
    let clean_desc = redactor.text(&clipped_desc);

    let payload = json!({
        "version": VERSION,
        "fingerprint": report.get("fingerprint").and_then(Value::as_str).unwrap_or(""),
        "summary": report.get("summary").and_then(Value::as_str).unwrap_or(""),
        "title": title_for(&report, &clean_desc),
        "description": clean_desc,
        "report": report.get("text").and_then(Value::as_str).unwrap_or(""),
    });

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .build(),
        )
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into();

    // Exact User-Agent format required by `tools/report-proxy/worker.js`: /^AFTERPLAY\/\d+\.\d+\.\d+$/
    let ua = format!("AFTERPLAY/{VERSION}");
    let body_bytes =
        serde_json::to_vec(&payload).map_err(|e| format!("Ошибка сериализации отчёта: {e}"))?;

    let mut resp = agent
        .post(&url)
        .header("Content-Type", "application/json; charset=utf-8")
        .header("User-Agent", &ua)
        .header("X-AfterPlay-Key", APP_KEY)
        .send(&body_bytes[..])
        .map_err(|_| {
            "Не удалось связаться с сервером отчётов. Проверьте интернет или скопируйте отчёт."
                .to_string()
        })?;

    let status = resp.status().as_u16();
    let raw_body = resp.body_mut().read_to_string().unwrap_or_default();
    let parsed: Value = serde_json::from_str(&raw_body).unwrap_or_else(|_| json!({}));

    if status == 429 {
        return Err("Слишком много отчётов подряд. Попробуйте через минуту.".to_string());
    }
    if !(200..300).contains(&status) {
        let msg = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(300)
            .collect::<String>();
        append_journal(
            data_dir,
            "bug_report_failed",
            json!({"status": status, "error": msg}),
        );
        return Err(format!("Сервер отчётов ответил ошибкой {status}"));
    }

    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Сервер отчётов не принял отчёт");
        return Err(err.to_string());
    }

    let number = parsed.get("number").cloned().unwrap_or(Value::Null);
    let duplicate = parsed
        .get("duplicate")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let issue_url = parsed
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    append_journal(
        data_dir,
        "bug_report_sent",
        json!({
            "issue": number,
            "fingerprint": report.get("fingerprint").and_then(Value::as_str).unwrap_or(""),
            "duplicate": duplicate,
        }),
    );

    Ok(json!({
        "url": issue_url,
        "number": number,
        "duplicate": duplicate,
    }))
}

#[cfg(test)]
mod tests {
    use super::{Redactor, build_report, resolve_endpoint, sha1_hex, title_for};
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn redacts_paths_emails_tokens_and_hidden_fields() {
        let r = Redactor::new(
            Path::new(r"C:\Apps\AFTERPLAY"),
            Path::new(r"C:\Apps\AFTERPLAY\data"),
            &json!({"recordings_dir": r"D:\MyClips"}),
        );
        let text = r.text(
            r"Error in D:\MyClips\secret_game.mp4 for alice@example.com at http://127.0.0.1:51234/abcdef0123456789abcdef0123456789/ with ghp_1234567890abcdef1234567890",
        );
        assert!(text.contains(r"<videos>\<file>.mp4"), "got: {text}");
        assert!(text.contains("<email>"), "got: {text}");
        assert!(text.contains("127.0.0.1:51234/<token>"), "got: {text}");
        assert!(text.contains("<secret>"), "got: {text}");

        let obj = r.value(
            &json!({"window_title": "Private DM", "clip_name": "MyClip", "ok": true}),
            "",
        );
        assert_eq!(obj["window_title"], json!("<hidden>"));
        assert_eq!(obj["clip_name"], json!("<hidden>"));
        assert_eq!(obj["ok"], json!(true));

        let game_log = r.text(
            r"Auto-record matched C:\Program Files (x86)\Steam\steamapps\common\Gloria Victis\gv.exe (hwnd=67620)",
        );
        assert_eq!(
            game_log,
            r"Auto-record matched <path>\<file>.exe (hwnd=67620)"
        );
    }

    #[test]
    fn sha1_matches_rfc3174_vector() {
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn resolves_default_https_endpoint_and_rejects_http() {
        assert!(resolve_endpoint(&json!({})).is_some());
        assert!(
            resolve_endpoint(&json!({"bug_report": {"endpoint": "http://insecure.local/r"}}))
                .is_none()
        );
    }

    #[test]
    fn builds_report_with_can_send_and_title() {
        let tmp = std::env::temp_dir().join(format!("ap-report-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(tmp.join("logs")).unwrap();
        super::append_journal(
            &tmp,
            "replay_save_failed",
            json!({"error": "FFmpeg exited with code 1"}),
        );
        let rep = build_report(
            &tmp,
            &tmp,
            &json!({"language": "ru"}),
            &json!({"phase": "idle"}),
            false,
        );
        assert_eq!(rep["can_send"], json!(true));
        assert_eq!(rep["errors"], json!(1));
        assert_eq!(rep["fingerprint"].as_str().unwrap().len(), 12);
        assert_eq!(title_for(&rep, "Нажал F10"), "Нажал F10");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
