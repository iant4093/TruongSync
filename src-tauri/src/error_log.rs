//! Errors only, kept small: `logs/errors.log` in the app's data folder (`data_home.rs`).
//!
//! - What goes in: `tracing::error!` events, panics, and front-end crashes sent with
//!   `log_error` (`appShell.ts` sends uncaught errors and `ErrorBoundary.tsx` render crashes).
//!   Info and warnings stay out.
//! - Size: when the file passes 512 KB it becomes `errors.old.log` (replacing the older one),
//!   so the two never take more than about 1 MB. At most 120 lines a minute are written; a flood
//!   of the same error can't fill the disk or wear the drive.
//! - Privacy: sign-in values (`token=`, `password:`, `Bearer …`, `"refresh_token": "…"`), web
//!   address queries, email addresses, the user's home folder and user name are replaced
//!   before anything is written.
//!
//! ```rust,ignore
//! let log = error_log::ErrorLog::open(home.logs());
//! error_log::install_panic_hook(log.clone());
//! tracing_subscriber::registry()
//!     .with(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
//!     .with(tracing_subscriber::fmt::layer())
//!     .with(error_log::layer(log.clone()))
//!     .try_init()
//!     .ok();
//! app.manage(log);
//! ```
//!
//! Register `error_log::log_error` and `error_log::recent_errors`, add both to `build.rs` and
//! allow them in every window's capability. Settings › About's "Copy details" adds the latest
//! errors from `recent_errors`.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tauri::State;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

const FILE: &str = "errors.log";
const OLD_FILE: &str = "errors.old.log";
const ROTATE_AT: u64 = 512 * 1024;
const MAX_LINE: usize = 2000;
const MAX_PER_MINUTE: u32 = 120;

pub struct ErrorLog {
    dir: PathBuf,
    state: Mutex<WriterState>,
}

struct WriterState {
    file: Option<File>,
    size: u64,
    window_start: Instant,
    in_window: u32,
    skipped: u32,
}

impl ErrorLog {
    pub fn open(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            dir,
            state: Mutex::new(WriterState {
                file: None,
                size: 0,
                window_start: Instant::now(),
                in_window: 0,
                skipped: 0,
            }),
        })
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(FILE)
    }

    /// Writes one line (after removing private values). Never panics and never blocks for long.
    pub fn write(&self, source: &str, message: &str) {
        let line = format!(
            "{} {}: {}\n",
            utc_now(),
            clean_source(source),
            redact(&one_line(message))
        );
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        if st.window_start.elapsed().as_secs() >= 60 {
            st.window_start = Instant::now();
            st.in_window = 0;
        }
        if st.in_window >= MAX_PER_MINUTE {
            st.skipped += 1;
            return;
        }
        st.in_window += 1;
        let mut text = String::new();
        if st.skipped > 0 {
            text.push_str(&format!(
                "{} log: {} more errors were skipped\n",
                utc_now(),
                st.skipped
            ));
            st.skipped = 0;
        }
        text.push_str(&line);
        self.append(&mut st, text.as_bytes());
    }

    fn append(&self, st: &mut WriterState, bytes: &[u8]) {
        if st.file.is_none() {
            if std::fs::create_dir_all(&self.dir).is_err() {
                return;
            }
            let path = self.path();
            match OpenOptions::new().create(true).append(true).open(&path) {
                Ok(f) => {
                    st.size = f.metadata().map(|m| m.len()).unwrap_or(0);
                    st.file = Some(f);
                }
                Err(_) => return,
            }
        }
        if st.size + bytes.len() as u64 > ROTATE_AT {
            st.file = None;
            let _ = std::fs::rename(self.path(), self.dir.join(OLD_FILE));
            match OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.path())
            {
                Ok(f) => {
                    st.size = 0;
                    st.file = Some(f);
                }
                Err(_) => return,
            }
        }
        if let Some(f) = st.file.as_mut() {
            if f.write_all(bytes).is_ok() {
                st.size += bytes.len() as u64;
            }
        }
    }

    /// The newest `limit` lines, oldest first.
    pub fn recent(&self, limit: usize) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        for name in [OLD_FILE, FILE] {
            if let Ok(text) = std::fs::read_to_string(self.dir.join(name)) {
                lines.extend(text.lines().map(str::to_string));
            }
        }
        let start = lines.len().saturating_sub(limit);
        lines.split_off(start)
    }
}

fn clean_source(source: &str) -> String {
    let s: String = source
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '-' | '.'))
        .take(60)
        .collect();
    if s.is_empty() {
        "app".into()
    } else {
        s
    }
}

fn one_line(message: &str) -> String {
    let mut s: String = message
        .trim()
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .filter(|c| !c.is_control())
        .take(MAX_LINE)
        .collect();
    if message.chars().count() > MAX_LINE {
        s.push('…');
    }
    s
}

/// `2026-12-19 19:40:12Z`, without a date crate.
fn utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

const SECRET_WORDS: &[&str] = &[
    "access_token",
    "refresh_token",
    "id_token",
    "token",
    "password",
    "passwd",
    "secret",
    "client_secret",
    "api_key",
    "apikey",
    "authorization",
    "cookie",
];

/// Replaces sign-in values, web address queries, email addresses, the home folder and the user
/// name. Errors keep their meaning ("token expired", "wrong password") without the values.
pub fn redact(text: &str) -> String {
    // Bearer first: `Authorization: Bearer x` must not leave `x` behind.
    let mut out = hide_bearer(text);
    out = hide_secret_values(&out);
    out = hide_url_queries(&out);
    out = hide_emails(&out);
    for var in ["HOME", "USERPROFILE"] {
        if let Some(home) = std::env::var_os(var) {
            let home = home.to_string_lossy().to_string();
            if home.len() > 3 {
                out = out.replace(&home, "~");
                out = out.replace(&home.replace('\\', "/"), "~");
            }
        }
    }
    for var in ["USER", "USERNAME"] {
        if let Ok(user) = std::env::var(var) {
            if user.len() >= 3 {
                out = replace_word(&out, &user, "<user>");
            }
        }
    }
    out
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn replace_word(text: &str, word: &str, with: &str) -> String {
    let (bytes, wl) = (text.as_bytes(), word.len());
    let lower = text.to_ascii_lowercase();
    let needle = word.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(pos) = lower[i..].find(&needle) {
        let at = i + pos;
        let before_ok = at == 0 || !is_word_byte(bytes[at - 1]);
        let after_ok = at + wl >= bytes.len() || !is_word_byte(bytes[at + wl]);
        out.push_str(&text[i..at]);
        if before_ok && after_ok {
            out.push_str(with);
        } else {
            out.push_str(&text[at..at + wl]);
        }
        i = at + wl;
    }
    out.push_str(&text[i..]);
    out
}

/// `token=abc`, `"password": "abc"`, `Secret: abc` → the value becomes `[hidden]`.
fn hide_secret_values(text: &str) -> String {
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let lb = lower.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut copied = 0;
    while i < bytes.len() {
        let word = SECRET_WORDS.iter().find(|w| {
            lb[i..].starts_with(w.as_bytes())
                && (i == 0 || !is_word_byte(bytes[i - 1]))
                && !bytes
                    .get(i + w.len())
                    .is_some_and(|b| b.is_ascii_alphanumeric())
        });
        let Some(word) = word else {
            i += 1;
            continue;
        };
        // After the word: an optional closing quote, spaces, then `=` or `:`.
        let mut j = i + word.len();
        // `refresh-token`, `api_key_v2`: skip the rest of the name.
        while j < bytes.len() && is_word_byte(bytes[j]) {
            j += 1;
        }
        if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
            j += 1;
        }
        while j < bytes.len() && bytes[j] == b' ' {
            j += 1;
        }
        if j >= bytes.len() || !(bytes[j] == b'=' || bytes[j] == b':') {
            i += 1;
            continue;
        }
        j += 1;
        while j < bytes.len() && bytes[j] == b' ' {
            j += 1;
        }
        let quote = bytes.get(j).copied().filter(|b| *b == b'"' || *b == b'\'');
        if quote.is_some() {
            j += 1;
        }
        let start = j;
        while j < bytes.len() {
            let b = bytes[j];
            let end = match quote {
                Some(q) => b == q,
                None => b.is_ascii_whitespace() || matches!(b, b'&' | b',' | b';' | b'}' | b')'),
            };
            if end {
                break;
            }
            j += 1;
        }
        if j > start {
            out.push_str(&text[copied..start]);
            out.push_str("[hidden]");
            copied = j;
        }
        i = j.max(i + 1);
    }
    out.push_str(&text[copied..]);
    out
}

fn hide_bearer(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(pos) = lower.find("bearer ") else {
            out.push_str(rest);
            return out;
        };
        let start = pos + "bearer ".len();
        let end = rest[start..]
            .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
            .map_or(rest.len(), |e| start + e);
        out.push_str(&rest[..start]);
        if end > start {
            out.push_str("[hidden]");
        }
        rest = &rest[end..];
    }
}

fn hide_url_queries(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("://") {
        let end = rest[pos..]
            .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '>')
            .map_or(rest.len(), |e| pos + e);
        let url = &rest[..end];
        match url[pos..].find('?') {
            Some(q) => {
                out.push_str(&url[..pos + q]);
                out.push_str("?[hidden]");
            }
            None => out.push_str(url),
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn hide_emails(text: &str) -> String {
    text.split_inclusive(|c: char| c.is_whitespace())
        .map(|piece| {
            let word = piece.trim_end();
            let core = word.trim_matches(|c: char| "\"'<>(),;[]".contains(c));
            let at = core.find('@');
            let looks_like_email =
                at.is_some_and(|a| a > 0 && core[a + 1..].contains('.') && !core.contains("://"));
            if looks_like_email {
                piece.replacen(core, "[email]", 1)
            } else {
                piece.to_string()
            }
        })
        .collect()
}

/// The tracing layer that writes `error!` events to the log.
pub fn layer(log: Arc<ErrorLog>) -> ErrorLayer {
    ErrorLayer { log }
}

pub struct ErrorLayer {
    log: Arc<ErrorLog>,
}

struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        if field.name() == "message" {
            self.0.push_str(&format!("{value:?}"));
        } else {
            self.0.push_str(&format!("{}={value:?}", field.name()));
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            self.0.push_str(value);
        } else {
            self.record_debug(field, &value);
        }
    }
}

impl<S: Subscriber> Layer<S> for ErrorLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        if *event.metadata().level() != Level::ERROR {
            return;
        }
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.log.write(event.metadata().target(), &visitor.0);
    }
}

/// Writes panics to the log too, then runs the previous hook (stderr output, crash reporters).
pub fn install_panic_hook(log: Arc<ErrorLog>) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let place = info
            .location()
            .map(|l| format!(" at {}:{}", short_path(Path::new(l.file())), l.line()))
            .unwrap_or_default();
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic".into());
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        log.write("panic", &format!("{message}{place} (thread {thread})"));
        previous(info);
    }));
}

fn short_path(path: &Path) -> String {
    let parts: Vec<_> = path.iter().collect();
    let start = parts.len().saturating_sub(3);
    parts[start..]
        .iter()
        .map(|p| p.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// A front-end error: an uncaught exception, a failed promise or a render crash.
#[tauri::command]
pub fn log_error(log: State<'_, Arc<ErrorLog>>, source: String, message: String) {
    log.write(&format!("ui:{source}"), &message);
}

/// The newest errors (up to 50), oldest first, for Settings › About's "Copy details".
#[tauri::command]
pub fn recent_errors(log: State<'_, Arc<ErrorLog>>, limit: Option<usize>) -> Vec<String> {
    log.recent(limit.unwrap_or(20).min(50))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_private_values() {
        let text = redact(
            r#"refresh failed: {"access_token": "ya29.abc", "expires": 3600} token=xyz&x=1 Authorization: Bearer abc.def password = hunter2 https://a.example/cb?code=123&state=9 mail ian@example.com"#,
        );
        for secret in [
            "ya29.abc",
            "xyz",
            "abc.def",
            "hunter2",
            "code=123",
            "ian@example.com",
        ] {
            assert!(!text.contains(secret), "{secret} left in: {text}");
        }
        assert!(text.contains("refresh failed"));
        assert!(text.contains("\"expires\": 3600"));
        assert!(text.contains("https://a.example/cb?[hidden]"));
        assert!(text.contains("[email]"));
        // Words alone keep their meaning.
        assert_eq!(redact("token expired"), "token expired");
        assert_eq!(redact("wrong password"), "wrong password");
    }

    #[test]
    fn caps_size_and_rate() {
        let dir = std::env::temp_dir().join(format!("truong-errlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = ErrorLog::open(dir.clone());
        let long = "x".repeat(5000);
        for _ in 0..1000 {
            log.write("test", &long);
        }
        // 120 a minute: the rest are counted, not written.
        let size = std::fs::metadata(log.path()).unwrap().len()
            + std::fs::metadata(dir.join(OLD_FILE)).map_or(0, |m| m.len());
        assert!(size <= 2 * ROTATE_AT, "{size}");
        let recent = log.recent(5);
        assert_eq!(recent.len(), 5);
        assert!(recent[4].contains("test: xxx"));
        assert!(recent[4].len() < MAX_LINE + 64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_at_half_a_megabyte() {
        let dir = std::env::temp_dir().join(format!("truong-errlog-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let log = ErrorLog::open(dir.clone());
        let line = "y".repeat(1900);
        for _ in 0..119 {
            log.write("a", &line);
        }
        std::fs::write(log.path(), vec![b'z'; ROTATE_AT as usize - 10]).unwrap();
        // The open handle still points at the old length; a fresh log sees the new size.
        let log = ErrorLog::open(dir.clone());
        log.write("b", "after");
        assert!(dir.join(OLD_FILE).is_file());
        assert!(std::fs::metadata(log.path()).unwrap().len() < 200);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn utc_dates_are_right() {
        let s = utc_now();
        assert_eq!(s.len(), 20);
        assert!(s.starts_with("20"));
    }
}
