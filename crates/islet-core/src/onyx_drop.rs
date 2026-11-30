//! Onyx Drop: files between an iPhone and this PC over the local network,
//! through a shortcut in the iPhone's own Shortcuts app (no app to install).
//!
//! While Onyx Drop is on, the PC listens on [`PORT`]. The phone learns where
//! the PC is, and a secret key, once: its shortcut scans the pairing code,
//! which is the URL `http://<pc>:<port>/<key>/`. Every request carries the
//! key as the first part of its path; anything else is refused.
//!
//! - `POST <base>send?name=<file name>`: a file from the phone; the body is
//!   the file.
//! - `GET <base>inbox`: the files waiting for the phone, as JSON.
//! - `GET <base>file/<id>`: one of them; it leaves the outbox once sent.
//!
//! The phone cannot be reached without an app, so files for it wait here
//! until its shortcut asks for them.

use std::fs;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

/// The port Onyx Drop listens on. Fixed, so a paired phone keeps working
/// after a restart.
pub const PORT: u16 = 47_821;
/// The pairing key's file, in Onyx's config folder.
pub const KEY_FILE: &str = "onyx-drop.key";
/// The folder in Downloads that received files go to.
pub const FOLDER: &str = "Onyx Drop";
/// The iCloud link that adds the Onyx Drop shortcut on an iPhone. iPhones
/// only add a shortcut from such a link, made by sharing it from an iPhone;
/// empty until it is published.
pub const SHORTCUT_LINK: &str = "";
/// The largest file accepted from the phone.
pub const MAX_UPLOAD: u64 = 16 * 1024 * 1024 * 1024;
/// How long a file waits for the phone before it is let go.
pub const OFFER_SECONDS: f64 = 15.0 * 60.0;
/// The right-click entry's name, in File Explorer.
pub const MENU_LABEL: &str = "Send to iPhone (Onyx Drop)";

/// The pairing key, made the first time it is needed.
pub fn load_or_create_key(config_dir: &Path) -> io::Result<String> {
    let path = config_dir.join(KEY_FILE);
    if let Ok(text) = fs::read_to_string(&path) {
        let key = text.trim();
        if valid_key(key) {
            return Ok(key.to_owned());
        }
    }
    new_key(config_dir)
}

/// A new pairing key: phones paired with the old one must scan again.
pub fn new_key(config_dir: &Path) -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    let key: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    fs::create_dir_all(config_dir)?;
    let path = config_dir.join(KEY_FILE);
    let temporary = path.with_extension("key.tmp");
    fs::write(&temporary, &key)?;
    fs::rename(&temporary, &path)?;
    Ok(key)
}

fn valid_key(key: &str) -> bool {
    key.len() == 32 && key.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// What the pairing code holds: where the phone sends its requests.
#[must_use]
pub fn pairing_url(address: IpAddr, key: &str) -> String {
    match address {
        IpAddr::V4(v4) => format!("http://{v4}:{PORT}/{key}/"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{PORT}/{key}/"),
    }
}

/// Only phones on the local network: loopback, private, link-local and
/// shared (carrier-grade NAT, as some mesh VPNs use) addresses.
#[must_use]
pub fn is_local(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_local(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            v6.is_loopback() || (first & 0xffc0) == 0xfe80 || (first & 0xfe00) == 0xfc00
        }
    }
}

/// A request the phone may make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// The pairing address opened in a browser: a short note.
    Welcome,
    /// A file from the phone, with the name it should get here.
    Send { name: String },
    /// The files waiting for the phone.
    Inbox,
    /// One of them.
    File { id: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No key, or the wrong one.
    Forbidden,
    NotFound,
    BadMethod,
}

/// What `method target` asks for, given the pairing key.
pub fn route(method: &str, target: &str, key: &str) -> Result<Route, Refusal> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let path = path.strip_prefix('/').ok_or(Refusal::NotFound)?;
    let (given, rest) = path.split_once('/').unwrap_or((path, ""));
    if !same_key(given, key) {
        return Err(Refusal::Forbidden);
    }
    let expect = |wanted: &str| if method == wanted { Ok(()) } else { Err(Refusal::BadMethod) };
    match rest {
        "" => expect("GET").map(|()| Route::Welcome),
        "inbox" => expect("GET").map(|()| Route::Inbox),
        "send" => {
            expect("POST")?;
            let name = query
                .split('&')
                .find_map(|pair| pair.strip_prefix("name="))
                .map(percent_decode)
                .unwrap_or_default();
            Ok(Route::Send { name: safe_name(&name) })
        }
        _ => match rest.strip_prefix("file/") {
            Some(id) if !id.is_empty() && id.len() <= 16 && id.bytes().all(|b| b.is_ascii_hexdigit()) => {
                expect("GET").map(|()| Route::File { id: id.to_owned() })
            }
            _ => Err(Refusal::NotFound),
        },
    }
}

/// Compares every byte, so how long it takes says nothing about the key.
fn same_key(given: &str, key: &str) -> bool {
    given.len() == key.len() && given.bytes().zip(key.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// `%20` and the like back to what they stand for.
#[must_use]
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|&b| (b as char).to_digit(16));
        if bytes[index] == b'%' {
            if let (Some(high), Some(low)) = (hex(index + 1), hex(index + 2)) {
                out.push((high * 16 + low) as u8);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A name that is safe as a file name here, whatever the phone sent: no
/// folders, no characters Windows refuses, no device names, not too long.
#[must_use]
pub fn safe_name(raw: &str) -> String {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = last
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        .collect();
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']).trim_start_matches('.');
    if trimmed.is_empty() {
        return "file".to_owned();
    }
    let (stem, extension) = match trimmed.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && extension.len() <= 10 => (stem, Some(extension)),
        _ => (trimmed, None),
    };
    let reserved = {
        let upper = stem.to_ascii_uppercase();
        matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || ((upper.starts_with("COM") || upper.starts_with("LPT"))
                && upper.len() == 4
                && upper.as_bytes()[3].is_ascii_digit())
    };
    let mut stem: String = stem.chars().take(120).collect();
    if reserved {
        stem.insert(0, '_');
    }
    match extension {
        Some(extension) => format!("{stem}.{extension}"),
        None => stem,
    }
}

/// The `n`-th choice of name: `name` itself, then "name (2).ext" and on.
#[must_use]
pub fn numbered(name: &str, n: u32) -> String {
    if n <= 1 {
        return name.to_owned();
    }
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => format!("{stem} ({n}).{extension}"),
        _ => format!("{name} ({n})"),
    }
}

/// `name` in `dir`, or "name (2).ext" and so on if that is taken.
#[must_use]
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    (1..10_000)
        .map(|n| dir.join(numbered(name, n)))
        .find(|path| !path.exists())
        .unwrap_or_else(|| dir.join(name))
}

/// Where the phone keeps it: photos and videos go to Photos, the rest to
/// Files.
#[must_use]
pub fn kind(name: &str) -> &'static str {
    let extension = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match extension.as_str() {
        "jpg" | "jpeg" | "png" | "heic" | "heif" | "gif" | "webp" | "tif" | "tiff" | "bmp" => "photo",
        "mov" | "mp4" | "m4v" => "video",
        _ => "file",
    }
}

/// Whether `name` ends in an extension ("IMG_1234" from Photos does not).
#[must_use]
pub fn has_extension(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(stem, extension)| {
        !stem.is_empty() && (1..=5).contains(&extension.len()) && extension.chars().all(|c| c.is_ascii_alphanumeric())
    })
}

/// The extension a file's first bytes show it to be, for a name from the
/// phone that has none.
#[must_use]
pub fn sniff_extension(start: &[u8]) -> Option<&'static str> {
    let brand = start.get(4..12).filter(|bytes| bytes.starts_with(b"ftyp")).map(|bytes| &bytes[4..8]);
    match (start, brand) {
        ([0xFF, 0xD8, 0xFF, ..], _) => Some("jpg"),
        ([0x89, b'P', b'N', b'G', ..], _) => Some("png"),
        ([b'G', b'I', b'F', b'8', ..], _) => Some("gif"),
        ([b'%', b'P', b'D', b'F', ..], _) => Some("pdf"),
        ([b'P', b'K', 3, 4, ..], _) => Some("zip"),
        (_, Some(b"heic" | b"heix" | b"mif1" | b"msf1" | b"hevc")) => Some("heic"),
        (_, Some(b"qt  ")) => Some("mov"),
        (_, Some(b"M4V " | b"M4VH")) => Some("m4v"),
        (_, Some(b"isom" | b"iso2" | b"mp41" | b"mp42" | b"avc1")) => Some("mp4"),
        (_, Some(b"M4A ")) => Some("m4a"),
        _ if start.starts_with(b"RIFF") && start.get(8..12) == Some(b"WEBP") => Some("webp"),
        _ => None,
    }
}

/// A file waiting for the phone.
#[derive(Clone, Debug, PartialEq)]
pub struct Offer {
    pub id: String,
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    added: f64,
}

/// The files waiting for the phone, until it takes them or they expire.
#[derive(Debug, Default)]
pub struct Outbox {
    offers: Vec<Offer>,
    next: u64,
}

impl Outbox {
    /// Adds a file (offered again, it moves to the end and waits afresh).
    pub fn add(&mut self, path: PathBuf, size: u64, now: f64) {
        self.offers.retain(|offer| offer.path != path);
        self.next += 1;
        let name = safe_name(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        self.offers.push(Offer { id: format!("{:x}", self.next), path, name, size, added: now });
    }

    /// Lets go of files that waited too long.
    pub fn expire(&mut self, now: f64) {
        self.offers.retain(|offer| now - offer.added < OFFER_SECONDS);
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Offer> {
        self.offers.iter().find(|offer| offer.id == id)
    }

    pub fn remove(&mut self, id: &str) -> Option<Offer> {
        let at = self.offers.iter().position(|offer| offer.id == id)?;
        Some(self.offers.remove(at))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.offers.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.offers.is_empty()
    }

    /// The inbox as the shortcut reads it:
    /// `{"files":[{"id":"1","name":"a.pdf","size":10,"kind":"file"}]}`.
    #[must_use]
    pub fn json(&self) -> String {
        let files: Vec<String> = self
            .offers
            .iter()
            .map(|offer| {
                format!(
                    r#"{{"id":"{}","name":"{}","size":{},"kind":"{}"}}"#,
                    offer.id,
                    json_escape(&offer.name),
                    offer.size,
                    kind(&offer.name)
                )
            })
            .collect();
        format!(r#"{{"files":[{}]}}"#, files.join(","))
    }
}

fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// The start of an HTTP request: its method, target and the headers this
/// needs, lower-cased.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Head {
    pub method: String,
    pub target: String,
    pub content_length: Option<u64>,
    pub chunked: bool,
    pub expect_continue: bool,
}

/// Reads a request head (everything before the blank line). None when it
/// is not one.
#[must_use]
pub fn parse_head(text: &str) -> Option<Head> {
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, target, version) = (first.next()?, first.next()?, first.next()?);
    if !version.starts_with("HTTP/1.") || method.is_empty() || !target.starts_with('/') {
        return None;
    }
    let mut head = Head { method: method.to_owned(), target: target.to_owned(), ..Head::default() };
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => head.content_length = Some(value.parse().ok()?),
            "transfer-encoding" => head.chunked = value.to_ascii_lowercase().contains("chunked"),
            "expect" => head.expect_continue = value.eq_ignore_ascii_case("100-continue"),
            _ => {}
        }
    }
    Some(head)
}

/// "Content-Disposition" for a file sent to the phone, so it keeps its name.
#[must_use]
pub fn disposition(name: &str) -> String {
    let ascii: String = name.chars().map(|c| if c.is_ascii() && c != '"' && c != '\\' { c } else { '_' }).collect();
    let encoded: String = name
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    const KEY: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn requests_need_the_key_and_the_right_method() {
        let base = format!("/{KEY}/");
        assert_eq!(route("GET", &base, KEY), Ok(Route::Welcome));
        assert_eq!(route("GET", &format!("{base}inbox"), KEY), Ok(Route::Inbox));
        assert_eq!(route("GET", &format!("{base}file/1a"), KEY), Ok(Route::File { id: "1a".into() }));
        assert_eq!(
            route("POST", &format!("{base}send?name=IMG%200001.HEIC"), KEY),
            Ok(Route::Send { name: "IMG 0001.HEIC".into() })
        );
        assert_eq!(route("GET", "/wrongkey/inbox", KEY), Err(Refusal::Forbidden));
        assert_eq!(route("GET", "/", KEY), Err(Refusal::Forbidden));
        assert_eq!(route("GET", &format!("{base}send?name=a"), KEY), Err(Refusal::BadMethod));
        assert_eq!(route("GET", &format!("{base}file/../../x"), KEY), Err(Refusal::NotFound));
        assert_eq!(route("GET", &format!("{base}other"), KEY), Err(Refusal::NotFound));
    }

    #[test]
    fn names_from_the_phone_cannot_leave_the_folder_or_upset_windows() {
        assert_eq!(safe_name("..%2F..%2Fwindows"), "%2F..%2Fwindows");
        assert_eq!(safe_name(&percent_decode("..%2F..%2Fwin.ini")), "win.ini");
        assert_eq!(safe_name("C:\\Users\\x\\a.txt"), "a.txt");
        assert_eq!(safe_name("re:port?.pdf"), "report.pdf");
        assert_eq!(safe_name("CON.txt"), "_CON.txt");
        assert_eq!(safe_name("com1"), "_com1");
        assert_eq!(safe_name("...  "), "file");
        assert_eq!(safe_name(""), "file");
        assert_eq!(safe_name(".hidden"), "hidden");
        assert_eq!(safe_name("photo.jpg. "), "photo.jpg");
        assert_eq!(safe_name(&"a".repeat(300)).len(), 120);
    }

    #[test]
    fn a_taken_name_gets_a_number() {
        let dir = std::env::temp_dir().join(format!("onyx-drop-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), "x").unwrap();
        fs::write(dir.join("a (2).txt"), "x").unwrap();
        assert_eq!(unique_path(&dir, "a.txt"), dir.join("a (3).txt"));
        assert_eq!(unique_path(&dir, "b.txt"), dir.join("b.txt"));
        assert_eq!(numbered("notes", 3), "notes (3)");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_the_local_network_is_let_in() {
        for local in ["192.168.1.20", "10.0.0.5", "172.16.3.4", "169.254.1.1", "127.0.0.1", "100.100.1.1"] {
            assert!(is_local(local.parse().unwrap()), "{local}");
        }
        for public in ["8.8.8.8", "172.32.0.1", "100.128.0.1"] {
            assert!(!is_local(public.parse().unwrap()), "{public}");
        }
        assert!(is_local(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_local("fe80::1".parse().unwrap()));
        assert!(!is_local("2001:db8::1".parse().unwrap()));
        assert!(is_local(IpAddr::V6(Ipv4Addr::new(192, 168, 0, 2).to_ipv6_mapped())));
    }

    #[test]
    fn the_outbox_lists_files_and_lets_old_ones_go() {
        let mut outbox = Outbox::default();
        outbox.add(PathBuf::from(r#"C:\x\Report "Q3".pdf"#), 10, 0.0);
        outbox.add(PathBuf::from(r"C:\x\holiday.HEIC"), 20, 100.0);
        assert_eq!(
            outbox.json(),
            r#"{"files":[{"id":"1","name":"Report Q3.pdf","size":10,"kind":"file"},{"id":"2","name":"holiday.HEIC","size":20,"kind":"photo"}]}"#
        );
        outbox.expire(OFFER_SECONDS + 1.0);
        assert_eq!(outbox.len(), 1);
        assert_eq!(outbox.remove("2").map(|offer| offer.size), Some(20));
        assert!(outbox.is_empty());
    }

    #[test]
    fn request_heads_are_read() {
        let head = parse_head("POST /k/send?name=a HTTP/1.1\r\nHost: pc\r\nContent-Length: 12\r\nExpect: 100-continue").unwrap();
        assert_eq!((head.method.as_str(), head.content_length, head.expect_continue), ("POST", Some(12), true));
        let head = parse_head("POST /k/send HTTP/1.1\r\nTransfer-Encoding: chunked").unwrap();
        assert!(head.chunked);
        assert_eq!(parse_head("garbage"), None);
        assert_eq!(parse_head("POST /k HTTP/1.1\r\nContent-Length: lots"), None);
    }

    #[test]
    fn keys_are_made_once_and_kept() {
        let dir = std::env::temp_dir().join(format!("onyx-drop-key-{}", std::process::id()));
        let first = load_or_create_key(&dir).unwrap();
        assert!(valid_key(&first));
        assert_eq!(load_or_create_key(&dir).unwrap(), first);
        assert_ne!(new_key(&dir).unwrap(), first);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(pairing_url("192.168.1.5".parse().unwrap(), KEY), format!("http://192.168.1.5:47821/{KEY}/"));
    }

    #[test]
    fn a_name_without_an_extension_gets_one_from_the_bytes() {
        assert!(has_extension("IMG_1234.HEIC"));
        assert!(!has_extension("IMG_1234"));
        assert!(!has_extension("Meeting notes v2.final draft"));
        assert_eq!(sniff_extension(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]), Some("jpg"));
        assert_eq!(sniff_extension(b"   ftypheic  "), Some("heic"));
        assert_eq!(sniff_extension(b"   ftypqt    "), Some("mov"));
        assert_eq!(sniff_extension(b"%PDF-1.7"), Some("pdf"));
        assert_eq!(sniff_extension(b"hello"), None);
    }

    #[test]
    fn sent_files_keep_their_names() {
        assert_eq!(disposition("a b.pdf"), "attachment; filename=\"a b.pdf\"; filename*=UTF-8''a%20b.pdf");
        assert_eq!(disposition("é.txt"), "attachment; filename=\"_.txt\"; filename*=UTF-8''%C3%A9.txt");
    }
}
