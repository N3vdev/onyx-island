//! Onyx Drop on this PC: a small HTTP server on the local network that an
//! iPhone's Onyx Drop shortcut talks to (see [`islet_core::onyx_drop`] for
//! the protocol), the "Send to iPhone" entry in File Explorer's right-click
//! menu, and handing files from that entry to the running island.
//!
//! It runs only while Onyx Drop is on. Waiting, it is one thread blocked in
//! `accept`; each request gets a short-lived thread of its own.

use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{unbounded, Receiver, Sender};
use islet_core::onyx_drop::{self as protocol, Outbox, Refusal, Route};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::Registry::{
    RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE,
    REG_SZ,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, PostMessageW, SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_APP, WM_COPYDATA,
};

/// Posted to the island when there is news in [`OnyxDrop::events`].
pub const WM_APP_DROP: u32 = WM_APP + 62;
/// Marks a `WM_COPYDATA` as files for the phone ("ODRP").
pub const COPYDATA_FILES: usize = 0x4F44_5250;
/// The command-line switch the right-click entry starts Onyx with.
pub const ARG: &str = "--drop";

/// Requests served at once; more wait for the next accept.
const MAX_CONNECTIONS: usize = 8;
const IO_TIMEOUT: Duration = Duration::from_secs(60);
/// Where File Explorer's right-click entry lives (for every file type).
const MENU_KEY: &str = r"Software\Classes\*\shell\OnyxDrop";

#[derive(Debug)]
pub enum Event {
    /// A file from the phone, saved here.
    Received(PathBuf),
    /// The phone took a file; `waiting` are left.
    Sent { name: String, waiting: usize },
}

struct Shared {
    stop: AtomicBool,
    /// Where the pairing key is kept: read for each request, so a new one
    /// made in Settings applies at once.
    config_dir: PathBuf,
    folder: PathBuf,
    outbox: Mutex<Outbox>,
    clock: Instant,
    events: Sender<Event>,
    island: isize,
    connections: AtomicUsize,
}

impl Shared {
    fn now(&self) -> f64 {
        self.clock.elapsed().as_secs_f64()
    }

    fn tell(&self, event: Event) {
        let _ = self.events.send(event);
        // SAFETY: a non-blocking post to the island window.
        unsafe {
            let _ = PostMessageW(Some(HWND(self.island as *mut _)), WM_APP_DROP, WPARAM(0), LPARAM(0));
        }
    }
}

pub struct OnyxDrop {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub events: Receiver<Event>,
}

impl OnyxDrop {
    /// Starts listening. Fails if the port is taken or the key cannot be
    /// made.
    pub fn start(island: HWND, config_dir: &Path) -> io::Result<Self> {
        Self::start_in(island, config_dir, received_folder())
    }

    /// Starts listening, saving what the phone sends in `folder`.
    fn start_in(island: HWND, config_dir: &Path, folder: PathBuf) -> io::Result<Self> {
        protocol::load_or_create_key(config_dir)?;
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, protocol::PORT))?;
        let (events_tx, events) = unbounded();
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            config_dir: config_dir.to_path_buf(),
            folder,
            outbox: Mutex::new(Outbox::default()),
            clock: Instant::now(),
            events: events_tx,
            island: island.0 as isize,
            connections: AtomicUsize::new(0),
        });
        let worker = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("onyx-drop".to_owned())
            .spawn(move || accept(&listener, &worker))?;
        tracing::info!(port = protocol::PORT, "Onyx Drop listening");
        Ok(Self { shared, thread: Some(thread), events })
    }

    /// Puts files where the phone can take them. Folders and missing files
    /// are skipped; how many were added.
    pub fn offer(&self, paths: &[PathBuf]) -> usize {
        let now = self.shared.now();
        let Ok(mut outbox) = self.shared.outbox.lock() else { return 0 };
        outbox.expire(now);
        let mut added = 0;
        for path in paths {
            if let Ok(meta) = std::fs::metadata(path) {
                if meta.is_file() {
                    outbox.add(path.clone(), meta.len(), now);
                    added += 1;
                }
            }
        }
        added
    }

    /// Files still waiting for the phone.
    pub fn waiting(&self) -> usize {
        let now = self.shared.now();
        self.shared.outbox.lock().map(|mut outbox| {
            outbox.expire(now);
            outbox.len()
        }).unwrap_or(0)
    }

    pub fn folder(&self) -> &Path {
        &self.shared.folder
    }
}

impl Drop for OnyxDrop {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // Wake the accept so the thread sees it should stop.
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, protocol::PORT)),
            Duration::from_millis(300),
        );
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        tracing::info!("Onyx Drop stopped");
    }
}

fn accept(listener: &TcpListener, shared: &Arc<Shared>) {
    for stream in listener.incoming() {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = stream else { continue };
        if shared.connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            shared.connections.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let worker = Arc::clone(shared);
        let spawned = std::thread::Builder::new().name("onyx-drop-request".to_owned()).spawn(move || {
            if let Err(error) = serve(&worker, stream) {
                tracing::info!(%error, "Onyx Drop request ended early");
            }
            worker.connections.fetch_sub(1, Ordering::SeqCst);
        });
        if spawned.is_err() {
            shared.connections.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn serve(shared: &Shared, stream: TcpStream) -> io::Result<()> {
    // Only phones on this network; anything else is dropped unanswered.
    if !protocol::is_local(stream.peer_addr()?.ip()) {
        return Ok(());
    }
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::with_capacity(64 * 1024, stream);
    let answered = answer(shared, &mut reader, &mut writer);
    // Close gently: closing with unread input resets the connection, and
    // the reset can overtake the answer (a refusal mid-upload). So stop
    // writing, then let a little of what is still coming arrive, within
    // bounds.
    let _ = writer.shutdown(std::net::Shutdown::Write);
    let _ = reader.get_ref().set_read_timeout(Some(Duration::from_secs(1)));
    let _ = io::copy(&mut reader.by_ref().take(256 * 1024), &mut io::sink());
    answered
}

/// Reads one request and answers it.
fn answer(shared: &Shared, reader: &mut BufReader<TcpStream>, writer: &mut TcpStream) -> io::Result<()> {
    let (mut reader, mut writer) = (reader, writer);
    let Some(head) = read_head(reader)? else {
        return respond(&mut writer, 400, "Bad Request", "text/plain", b"Bad request");
    };
    let key = protocol::load_or_create_key(&shared.config_dir)?;
    match protocol::route(&head.method, &head.target, &key) {
        Err(Refusal::Forbidden) => respond(&mut writer, 403, "Forbidden", "text/plain", b"Not paired with this PC"),
        Err(Refusal::NotFound) => respond(&mut writer, 404, "Not Found", "text/plain", b"Not found"),
        Err(Refusal::BadMethod) => respond(&mut writer, 405, "Method Not Allowed", "text/plain", b"Not allowed"),
        Ok(Route::Welcome) => respond(
            &mut writer,
            200,
            "OK",
            "text/plain; charset=utf-8",
            "Onyx Drop is on. Share files to Onyx Drop on your iPhone to send them to this PC.".as_bytes(),
        ),
        Ok(Route::Inbox) => {
            let now = shared.now();
            let json = shared
                .outbox
                .lock()
                .map(|mut outbox| {
                    outbox.expire(now);
                    outbox.json()
                })
                .unwrap_or_else(|_| r#"{"files":[]}"#.to_owned());
            respond(&mut writer, 200, "OK", "application/json", json.as_bytes())
        }
        Ok(Route::File { id }) => send_file(shared, &mut writer, &id),
        Ok(Route::Send { name }) => {
            if head.expect_continue {
                writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            }
            match receive(shared, &mut reader, &head, &name) {
                Ok(path) => {
                    respond(&mut writer, 200, "OK", "text/plain", b"Saved")?;
                    shared.tell(Event::Received(path));
                    Ok(())
                }
                Err(Upload::TooLarge) => respond(&mut writer, 413, "Payload Too Large", "text/plain", b"Too large"),
                Err(Upload::NoLength) => respond(&mut writer, 411, "Length Required", "text/plain", b"Length required"),
                Err(Upload::Io(error)) => {
                    let _ = respond(&mut writer, 500, "Internal Server Error", "text/plain", b"Could not save");
                    Err(error)
                }
            }
        }
    }
}

/// The request head, up to the blank line (16 KB at most).
fn read_head(reader: &mut BufReader<TcpStream>) -> io::Result<Option<protocol::Head>> {
    const LIMIT: usize = 16 * 1024;
    let mut head = String::new();
    loop {
        let Some(line) = bounded_line(reader, LIMIT.saturating_sub(head.len()))? else {
            return Ok(None);
        };
        if line == "\r\n" || line == "\n" {
            break;
        }
        head.push_str(&line);
    }
    Ok(protocol::parse_head(head.trim_end().replace("\r\n", "\n").replace('\n', "\r\n").as_str()))
}

/// One line, newline included, of at most `limit` bytes. None when the
/// stream ends first or the line runs past the limit: nothing is read
/// without bound, whatever is sent.
fn bounded_line(reader: &mut BufReader<TcpStream>, limit: usize) -> io::Result<Option<String>> {
    let mut line = String::new();
    let read = reader.by_ref().take(limit as u64 + 1).read_line(&mut line)?;
    Ok((read > 0 && read <= limit && line.ends_with('\n')).then_some(line))
}

fn malformed(what: &str) -> Upload {
    Upload::Io(io::Error::new(io::ErrorKind::InvalidData, what.to_owned()))
}

enum Upload {
    TooLarge,
    NoLength,
    Io(io::Error),
}

impl From<io::Error> for Upload {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Saves the request body as `name` in the Onyx Drop folder: into a part
/// file first, renamed once it has all arrived.
fn receive(shared: &Shared, reader: &mut BufReader<TcpStream>, head: &protocol::Head, name: &str) -> Result<PathBuf, Upload> {
    if head.content_length.is_some_and(|length| length > protocol::MAX_UPLOAD) {
        return Err(Upload::TooLarge);
    }
    if head.content_length.is_none() && !head.chunked {
        return Err(Upload::NoLength);
    }
    std::fs::create_dir_all(&shared.folder)?;
    let mut suffix = [0u8; 4];
    let _ = getrandom::fill(&mut suffix);
    let part = shared.folder.join(format!(
        ".{name}.{:02x}{:02x}{:02x}{:02x}.part",
        suffix[0], suffix[1], suffix[2], suffix[3]
    ));
    let result = (|| -> Result<(), Upload> {
        let mut file = BufWriter::with_capacity(256 * 1024, std::fs::File::create(&part)?);
        if head.chunked {
            copy_chunked(reader, &mut file)?;
        } else {
            let length = head.content_length.unwrap_or(0);
            let copied = io::copy(&mut reader.take(length), &mut file)?;
            if copied != length {
                return Err(Upload::Io(io::Error::new(io::ErrorKind::UnexpectedEof, "upload cut short")));
            }
        }
        file.flush()?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&part);
        return Err(error);
    }
    // "IMG_1234" from Photos: the extension its first bytes show.
    let mut name = name.to_owned();
    if !protocol::has_extension(&name) {
        let mut start = [0u8; 16];
        let read = std::fs::File::open(&part).and_then(|mut file| file.read(&mut start)).unwrap_or(0);
        if let Some(extension) = protocol::sniff_extension(&start[..read]) {
            name = format!("{name}.{extension}");
        }
    }
    // Marked as from another computer, like a browser download, so Windows
    // warns before running it.
    let mut zone = part.clone().into_os_string();
    zone.push(":Zone.Identifier");
    let _ = std::fs::write(&zone, "[ZoneTransfer]\r\nZoneId=3\r\n");
    let placed = place(&part, &shared.folder, &name);
    if placed.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    Ok(placed?)
}

/// Gives the finished part file its name, never over an existing file: a
/// hard link claims the name atomically (it fails if the name is taken, and
/// the next number is tried), then the part name goes. Where hard links are
/// not supported (a FAT drive), a checked rename.
fn place(part: &Path, folder: &Path, name: &str) -> io::Result<PathBuf> {
    for n in 1..10_000 {
        let path = folder.join(protocol::numbered(name, n));
        match std::fs::hard_link(part, &path) {
            Ok(()) => {
                let _ = std::fs::remove_file(part);
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => {
                let path = protocol::unique_path(folder, name);
                std::fs::rename(part, &path)?;
                return Ok(path);
            }
        }
    }
    Err(io::Error::other("no free name"))
}

/// A chunked body ("Transfer-Encoding: chunked"), up to the size limit.
fn copy_chunked(reader: &mut BufReader<TcpStream>, out: &mut impl Write) -> Result<(), Upload> {
    let mut total = 0u64;
    loop {
        let Some(line) = bounded_line(reader, 256)? else {
            return Err(malformed("bad chunk header"));
        };
        let size_text = line.trim().split(';').next().unwrap_or_default();
        let size = u64::from_str_radix(size_text, 16).map_err(|_| malformed("bad chunk size"))?;
        if size == 0 {
            // A few trailers at most, then the blank line.
            for _ in 0..64 {
                let Some(trailer) = bounded_line(reader, 8 * 1024)? else {
                    return Err(malformed("bad trailer"));
                };
                if trailer.trim().is_empty() {
                    return Ok(());
                }
            }
            return Err(malformed("too many trailers"));
        }
        total = total
            .checked_add(size)
            .filter(|&total| total <= protocol::MAX_UPLOAD)
            .ok_or(Upload::TooLarge)?;
        let copied = io::copy(&mut reader.take(size), out)?;
        if copied != size {
            return Err(Upload::Io(io::Error::new(io::ErrorKind::UnexpectedEof, "chunk cut short")));
        }
        let mut end = [0u8; 2];
        reader.read_exact(&mut end)?;
    }
}

/// Sends a waiting file to the phone; once it has all gone, it leaves the
/// outbox.
fn send_file(shared: &Shared, writer: &mut TcpStream, id: &str) -> io::Result<()> {
    let offer = shared.outbox.lock().ok().and_then(|outbox| outbox.get(id).cloned());
    let Some(offer) = offer else {
        return respond(writer, 404, "Not Found", "text/plain", b"No such file");
    };
    let file = match std::fs::File::open(&offer.path) {
        Ok(file) => file,
        Err(_) => {
            if let Ok(mut outbox) = shared.outbox.lock() {
                outbox.remove(id);
            }
            return respond(writer, 410, "Gone", "text/plain", b"The file is no longer there");
        }
    };
    let length = file.metadata()?.len();
    write!(
        writer,
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {length}\r\nContent-Disposition: {}\r\nConnection: close\r\n\r\n",
        protocol::disposition(&offer.name)
    )?;
    let sent = io::copy(&mut file.take(length), &mut BufWriter::with_capacity(256 * 1024, &mut *writer))?;
    writer.flush()?;
    if sent == length {
        let waiting = shared
            .outbox
            .lock()
            .map(|mut outbox| {
                outbox.remove(id);
                outbox.len()
            })
            .unwrap_or(0);
        shared.tell(Event::Sent { name: offer.name, waiting });
    }
    Ok(())
}

fn respond(writer: &mut TcpStream, status: u16, reason: &str, content_type: &str, body: &[u8]) -> io::Result<()> {
    write!(
        writer,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    writer.write_all(body)?;
    writer.flush()
}

/// The user's Downloads folder (where they moved it, if they did).
fn downloads_folder() -> PathBuf {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    // SAFETY: the returned string is copied, then freed with CoTaskMemFree.
    unsafe {
        if let Ok(path) = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None) {
            let folder = path.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(path.0 as *const _));
            if let Some(folder) = folder {
                return folder;
            }
        }
    }
    std::env::var_os("USERPROFILE").map_or_else(|| PathBuf::from("."), |home| PathBuf::from(home).join("Downloads"))
}

/// Where received files go, without starting the server.
pub fn received_folder() -> PathBuf {
    downloads_folder().join(protocol::FOLDER)
}

/// Adds or removes "Send to iPhone (Onyx Drop)" in File Explorer's
/// right-click menu (under "Show more options" on Windows 11). Each chosen
/// file starts Onyx with `--drop <file>`, which hands it to the running
/// island.
pub fn set_context_menu(on: bool) {
    let key_path = HSTRING::from(MENU_KEY);
    // SAFETY: registry calls on the current user's own classes, with
    // owned wide strings that outlive each call.
    unsafe {
        if !on {
            let _ = RegDeleteTreeW(HKEY_CURRENT_USER, &key_path);
            return;
        }
        let Ok(exe) = std::env::current_exe() else { return };
        let exe = exe.display().to_string();
        let set = |key: HKEY, name: Option<&str>, value: &str| {
            let wide: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
            let bytes = std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2);
            let name = name.map(HSTRING::from);
            let name = name.as_ref().map_or(PCWSTR::null(), |name| PCWSTR(name.as_ptr()));
            let _ = RegSetValueExW(key, name, None, REG_SZ, Some(bytes));
        };
        let mut menu = HKEY::default();
        if RegCreateKeyExW(HKEY_CURRENT_USER, &key_path, None, None, REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut menu, None)
            .is_err()
        {
            return;
        }
        set(menu, None, protocol::MENU_LABEL);
        set(menu, Some("Icon"), &format!("\"{exe}\",0"));
        let mut command = HKEY::default();
        if RegCreateKeyExW(menu, &HSTRING::from("command"), None, None, REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut command, None)
            .is_ok()
        {
            set(command, None, &format!("\"{exe}\" {ARG} \"%1\""));
            let _ = windows::Win32::System::Registry::RegCloseKey(command);
        }
        let _ = windows::Win32::System::Registry::RegCloseKey(menu);
    }
}

/// The files after `--drop` on the command line.
pub fn paths_from_args() -> Vec<PathBuf> {
    let mut args = std::env::args_os().skip(1).skip_while(|arg| arg != ARG);
    if args.next().is_none() {
        return Vec::new();
    }
    args.map(PathBuf::from).collect()
}

/// Hands files to the running island, waiting up to `patience` for it to
/// appear (it may be starting). Whether it took them.
pub fn hand_to_island(paths: &[PathBuf], patience: Duration) -> bool {
    let text: Vec<u16> = paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join("\0")
        .encode_utf16()
        .collect();
    let deadline = Instant::now() + patience;
    loop {
        // SAFETY: finds the island's window by its class and sends it a
        // copy of the paths; `text` outlives the call.
        unsafe {
            if let Ok(island) = FindWindowW(windows::core::w!("IsletIslandWindow"), PCWSTR::null()) {
                let data = COPYDATASTRUCT {
                    dwData: COPYDATA_FILES,
                    cbData: u32::try_from(text.len() * 2).unwrap_or(0),
                    lpData: text.as_ptr() as *mut _,
                };
                let mut result = 0usize;
                let sent = SendMessageTimeoutW(
                    island,
                    WM_COPYDATA,
                    WPARAM(0),
                    LPARAM(&raw const data as isize),
                    SMTO_ABORTIFHUNG,
                    5_000,
                    Some(&mut result),
                );
                if sent.0 != 0 && result != 0 {
                    return true;
                }
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The paths in a `WM_COPYDATA` from [`hand_to_island`], if it is one.
///
/// # Safety
/// `lparam` must be the `COPYDATASTRUCT` pointer of a `WM_COPYDATA` being
/// handled.
pub unsafe fn paths_from_copydata(lparam: LPARAM) -> Option<Vec<PathBuf>> {
    let data = (lparam.0 as *const COPYDATASTRUCT).as_ref()?;
    if data.dwData != COPYDATA_FILES || data.lpData.is_null() {
        return None;
    }
    let units = std::slice::from_raw_parts(data.lpData.cast::<u16>(), data.cbData as usize / 2);
    let text = String::from_utf16_lossy(units);
    Some(text.split('\0').filter(|part| !part.is_empty()).map(PathBuf::from).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(raw: &[u8]) -> String {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, protocol::PORT)).unwrap();
        stream.write_all(raw).unwrap();
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).unwrap();
        String::from_utf8_lossy(&reply).into_owned()
    }

    /// The whole round trip over real sockets: files from the phone (sized
    /// and chunked), a wrong key, and a file waiting for the phone.
    #[test]
    #[ignore = "listens on Onyx Drop's port; run with Onyx Drop off"]
    fn files_go_both_ways() {
        let root = std::env::temp_dir().join(format!("onyx-drop-app-{}", std::process::id()));
        let (config, folder) = (root.join("config"), root.join("received"));
        let server = OnyxDrop::start_in(HWND::default(), &config, folder.clone()).unwrap();
        let key = protocol::load_or_create_key(&config).unwrap();

        let reply = request(format!("POST /{key}/send?name=hello%20there.txt HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello").as_bytes());
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        assert_eq!(std::fs::read_to_string(folder.join("hello there.txt")).unwrap(), "hello");
        let zone = std::fs::read_to_string(folder.join("hello there.txt:Zone.Identifier")).unwrap();
        assert!(zone.contains("ZoneId=3"), "{zone}");

        let reply = request(
            format!("POST /{key}/send?name=hello%20there.txt HTTP/1.1\r\nTransfer-Encoding: chunked\r\nExpect: 100-continue\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n")
                .as_bytes(),
        );
        assert!(reply.contains("200 OK"), "{reply}");
        assert_eq!(std::fs::read_to_string(folder.join("hello there (2).txt")).unwrap(), "abcde");

        let reply = request(format!("POST /{key}/send?name=IMG_0001 HTTP/1.1\r\nContent-Length: 4\r\n\r\n%PDF").as_bytes());
        assert!(reply.contains("200 OK"), "{reply}");
        assert!(folder.join("IMG_0001.pdf").exists());

        // A chunk size past the limit (one that would overflow a sum), and
        // a header line with no end: refused, not read on and on.
        let reply = request(
            format!("POST /{key}/send?name=big HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\nffffffffffffffff\r\n").as_bytes(),
        );
        assert!(reply.starts_with("HTTP/1.1 413"), "{reply}");
        let mut endless = b"GET /".to_vec();
        endless.extend(std::iter::repeat_n(b'a', 64 * 1024));
        let reply = request(&endless);
        assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 3, "no part files left behind");

        let reply = request(b"POST /0000/send?name=x HTTP/1.1\r\nContent-Length: 1\r\n\r\nx");
        assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");
        let reply = request(format!("POST /{key}/send?name=x HTTP/1.1\r\n\r\n").as_bytes());
        assert!(reply.starts_with("HTTP/1.1 411"), "{reply}");

        let outgoing = root.join("for the phone.pdf");
        std::fs::write(&outgoing, b"%PDF-1.7 test").unwrap();
        assert_eq!(server.offer(&[outgoing, root.clone()]), 1);
        let inbox = request(format!("GET /{key}/inbox HTTP/1.1\r\n\r\n").as_bytes());
        assert!(inbox.ends_with(r#"{"files":[{"id":"1","name":"for the phone.pdf","size":13,"kind":"file"}]}"#), "{inbox}");
        let file = request(format!("GET /{key}/file/1 HTTP/1.1\r\n\r\n").as_bytes());
        assert!(file.contains("filename=\"for the phone.pdf\""), "{file}");
        assert!(file.ends_with("%PDF-1.7 test"), "{file}");
        assert_eq!(server.waiting(), 0);
        let again = request(format!("GET /{key}/file/1 HTTP/1.1\r\n\r\n").as_bytes());
        assert!(again.starts_with("HTTP/1.1 404"), "{again}");

        let names: Vec<_> = server.events.try_iter().map(|event| format!("{event:?}")).collect();
        assert_eq!(names.len(), 4, "{names:?}");
        drop(server);
        assert!(TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, protocol::PORT)), Duration::from_millis(300)).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
