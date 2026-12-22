//! Model manifest and a resumable, checksum-verified downloader.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
// Not covered by ureq's semver promises; Cargo.lock pins the version we build with.
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport,
};

pub struct ModelFile {
    pub name: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

pub struct ModelSpec {
    /// Directory name under the models folder.
    pub id: &'static str,
    pub base_url: &'static str,
    /// Where the same files are kept in case `base_url` fails.
    pub mirror_url: Option<&'static str>,
    pub files: &'static [ModelFile],
}

/// Parakeet TDT 0.6B v3 (25 European languages, punctuation + capitalisation): int8 encoder
/// paired with the full-precision FP32 decoder/joint for noticeably lower WER on spontaneous
/// and accented speech. Pinned to an exact repository revision so checksums never drift; a
/// revision can disappear when the repository's history is rewritten, so CI checks that every URL
/// still resolves (`manifest_urls_resolve`), and there is a copy among this project's releases.
pub const PARAKEET_TDT_V3_INT8: ModelSpec = ModelSpec {
    id: "parakeet-tdt-0.6b-v3-int8",
    base_url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/676e7dfc730a954fba4463b3c03611ab513fa273",
    mirror_url: Some("https://github.com/HayGrouve/dictum/releases/download/models-parakeet-tdt-0.6b-v3"),
    files: &[
        ModelFile {
            name: "vocab.txt",
            size: 93_939,
            sha256: "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
        },
        ModelFile {
            name: "decoder_joint-model.onnx",
            size: 72_520_893,
            sha256: "e978ddf6688527182c10fde2eb4b83068421648985ef23f7a86be732be8706c1",
        },
        ModelFile {
            name: "encoder-model.int8.onnx",
            size: 652_183_999,
            sha256: "6139d2fa7e1b086097b277c7149725edbab89cc7c7ae64b23c741be4055aff09",
        },
    ],
};

/// Parakeet TDT 0.6B v2 (English-only, punctuation + capitalisation): int8 encoder paired with
/// the FP32 decoder/joint. Lower English WER and smaller decoder than v3 for English-only users.
pub const PARAKEET_TDT_V2_INT8: ModelSpec = ModelSpec {
    id: "parakeet-tdt-0.6b-v2-int8",
    base_url: "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v2-onnx/resolve/5ac8d5d6b28c87dea37b33896e08e89bf2d352cb",
    mirror_url: None,
    files: &[
        ModelFile {
            name: "vocab.txt",
            size: 9_384,
            sha256: "ec182b70dd42113aff6c5372c75cac58c952443eb22322f57bbd7f53977d497d",
        },
        ModelFile {
            name: "decoder_joint-model.onnx",
            size: 35_792_059,
            sha256: "cbb52a07bd70ab5b67f8439d4b3cd8704b18467b4430bcacb5adabe154b8d191",
        },
        ModelFile {
            name: "encoder-model.int8.onnx",
            size: 652_184_014,
            sha256: "3e0581fda6ab843888b51e56d7ee78b6d5bc3237ec113af1f732d1d5286aa155",
        },
    ],
};

impl ModelSpec {
    pub fn dir_in(&self, models_root: &Path) -> PathBuf {
        models_root.join(self.id)
    }

    pub fn total_size(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// Where to get `file`, the first choice first.
    fn urls(&self, file: &ModelFile) -> Vec<String> {
        let bases = [Some(self.base_url), self.mirror_url];
        bases.into_iter().flatten().map(|base| format!("{base}/{}", file.name)).collect()
    }

    /// Cheap presence check (sizes only); content was verified when it was downloaded.
    pub fn is_installed(&self, dir: &Path) -> bool {
        self.files
            .iter()
            .all(|f| fs::metadata(dir.join(f.name)).is_ok_and(|m| m.is_file() && m.len() == f.size))
    }

    /// Downloads every missing file into `dir`. Interrupted downloads resume from their
    /// `.part` file. `progress(done, total)` is called with byte counts across all files.
    pub fn download(
        &self,
        dir: &Path,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<()> {
        fs::create_dir_all(dir)
            .map_err(disk)
            .with_context(|| format!("failed to create {}", dir.display()))?;
        let agent = agent();
        let total = self.total_size();
        let mut done = 0;
        for file in self.files {
            let target = dir.join(file.name);
            if fs::metadata(&target).is_ok_and(|m| m.len() == file.size) {
                done += file.size;
                progress(done, total);
                continue;
            }
            download_from(&agent, &self.urls(file), &target, file, cancel, |n| progress(done + n, total))
                .with_context(|| format!("failed to download {}", file.name))?;
            done += file.size;
        }
        Ok(())
    }
}

/// What kept a download from finishing, in words for the user. It is part of the error
/// (`error.downcast_ref::<DownloadProblem>()`); the rest of the chain has the details.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadProblem {
    /// The server wasn't found or didn't answer.
    Unreachable,
    /// The connection broke off or stalled; what arrived is kept.
    Interrupted,
    /// The server answered with this HTTP status.
    Server(u16),
    /// Any other trouble with the connection, such as its encryption.
    Connection,
    DiskFull,
    /// The files can't be written, or read back.
    Disk,
    /// All of it arrived, but it isn't what it should be.
    Damaged,
}

impl DownloadProblem {
    /// One of each.
    pub const ALL: [Self; 7] = [
        Self::Unreachable,
        Self::Interrupted,
        Self::Server(503),
        Self::Connection,
        Self::DiskFull,
        Self::Disk,
        Self::Damaged,
    ];
}

impl fmt::Display for DownloadProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unreachable => "the server can't be reached; check your internet connection",
            Self::Interrupted => "the connection broke off; the download will continue where it stopped",
            Self::Server(status) => return write!(f, "the server answered with an error ({status})"),
            Self::Connection => "no secure connection to the server",
            Self::DiskFull => "the disk is full",
            Self::Disk => "its folder can't be written to",
            Self::Damaged => "the downloaded file was damaged, so it has to start over",
        })
    }
}

impl DownloadProblem {
    /// In two or three words, for the tray's tooltip.
    pub fn short(self) -> &'static str {
        match self {
            Self::Unreachable => "no connection",
            Self::Interrupted => "connection broke off",
            Self::Server(_) => "server error",
            Self::Connection => "no secure connection",
            Self::DiskFull => "disk full",
            Self::Disk => "folder not writable",
            Self::Damaged => "damaged download",
        }
    }

    fn of_request(error: &ureq::Error) -> Self {
        use io::ErrorKind::*;
        match error {
            ureq::Error::StatusCode(status) => Self::Server(*status),
            ureq::Error::HostNotFound
            | ureq::Error::ConnectionFailed
            | ureq::Error::Timeout(ureq::Timeout::Resolve | ureq::Timeout::Connect) => Self::Unreachable,
            ureq::Error::Timeout(_) => Self::Interrupted,
            ureq::Error::Io(e) => match e.kind() {
                ConnectionReset | ConnectionAborted | BrokenPipe | UnexpectedEof => Self::Interrupted,
                InvalidData | InvalidInput => Self::Connection,
                // Also what the system says when it can't look up the name.
                _ => Self::Unreachable,
            },
            _ => Self::Connection,
        }
    }

    fn of_disk(error: &io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::DiskFull,
            _ => Self::Disk,
        }
    }
}

fn disk(error: io::Error) -> anyhow::Error {
    let problem = DownloadProblem::of_disk(&error);
    anyhow::Error::new(error).context(problem)
}

/// Downloads `file` from the first of `urls` that delivers it. The content is the same everywhere
/// (its hash is checked), so what arrived from one is continued from the next.
fn download_from(
    agent: &ureq::Agent,
    urls: &[String],
    target: &Path,
    file: &ModelFile,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<()> {
    let mut urls = urls.iter().peekable();
    while let Some(url) = urls.next() {
        let Err(error) = download_file(agent, url, target, file, cancel, &mut progress) else {
            return Ok(());
        };
        // Another source is no help if it was cancelled or the disk is the problem.
        let elsewhere = match error.downcast_ref() {
            None | Some(DownloadProblem::DiskFull | DownloadProblem::Disk) => false,
            Some(_) => true,
        };
        match urls.peek() {
            Some(next) if elsewhere => log::warn!("{url}: {error:#}; trying {next}"),
            _ => return Err(error.context(format!("from {url}"))),
        }
    }
    bail!("{} has no source", file.name)
}

fn download_file(
    agent: &ureq::Agent,
    url: &str,
    target: &Path,
    file: &ModelFile,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<()> {
    let part = target.with_file_name(format!("{}.part", file.name));
    let mut hasher = Sha256::new();
    let mut have = 0u64;
    if let Ok(mut existing) = File::open(&part) {
        have = io::copy(&mut existing, &mut HashWriter(&mut hasher)).map_err(disk)?;
    }
    if have >= file.size {
        // Everything is there already (the last run ended before the file was moved into place):
        // there is nothing left to ask the server for, which would answer 416 for ever.
        if have == file.size && hex(&hasher.finalize_reset()) == file.sha256 {
            progress(have);
            return move_into_place(&part, target);
        }
        log::warn!("the partial download of {} is damaged; starting it over", file.name);
        fs::remove_file(&part)
            .map_err(disk)
            .with_context(|| format!("failed to remove {}", part.display()))?;
        have = 0;
        hasher = Sha256::new();
    }

    let mut request = agent.get(url);
    if have > 0 {
        request = request.header("Range", format!("bytes={have}-"));
    }
    let mut response = request.call().map_err(|e| {
        let problem = DownloadProblem::of_request(&e);
        anyhow::Error::new(e).context(problem)
    })?;
    let resumed = response.status() == 206;
    if !resumed && have > 0 {
        // Server ignored the range request: start over.
        have = 0;
        hasher = Sha256::new();
    }
    let mut out = OpenOptions::new()
        .create(true)
        .write(true)
        .append(resumed)
        .truncate(!resumed)
        .open(&part)
        .map_err(disk)
        .with_context(|| format!("failed to open {}", part.display()))?;

    let mut reader = response.body_mut().as_reader();
    let mut buf = vec![0u8; 1 << 20];
    progress(have);
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("download cancelled");
        }
        let n = reader.read(&mut buf).context(DownloadProblem::Interrupted)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(disk)?;
        hasher.update(&buf[..n]);
        have += n as u64;
        progress(have);
    }
    out.sync_all().map_err(disk)?;
    drop(out);

    let digest = hex(&hasher.finalize());
    if have != file.size || digest != file.sha256 {
        let _ = fs::remove_file(&part);
        let error = anyhow!(
            "verification failed (got {have} bytes, sha256 {digest}; expected {} bytes, sha256 {})",
            file.size,
            file.sha256
        );
        return Err(error.context(DownloadProblem::Damaged));
    }
    move_into_place(&part, target)
}

fn move_into_place(part: &Path, target: &Path) -> Result<()> {
    fs::rename(part, target).map_err(disk).with_context(|| format!("failed to move {}", part.display()))
}

/// Fetches a small resource (at most `limit` bytes) over HTTPS with the OS certificate store.
pub fn http_get(url: &str, accept: &str, limit: u64) -> Result<Vec<u8>> {
    let mut response = agent()
        .get(url)
        .header("Accept", accept)
        .header("User-Agent", concat!("Dictum/", env!("CARGO_PKG_VERSION")))
        .call()
        .with_context(|| format!("request to {url} failed"))?;
    Ok(response.body_mut().with_config().limit(limit).read_to_vec()?)
}

/// Finding the server, and then connecting to it (TLS handshake included), may each take this long.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// A connection on which nothing arrives (or can be sent) for this long is dead. There is no
/// limit on the whole transfer: a slow download goes on as long as it makes progress.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// An HTTP agent using the OS TLS stack and certificate store on Windows and macOS. Every request
/// fails once its connection stalls, see [`IDLE_TIMEOUT`].
pub fn agent() -> ureq::Agent {
    agent_with(IDLE_TIMEOUT)
}

fn agent_with(idle: Duration) -> ureq::Agent {
    #[cfg(any(windows, target_os = "macos"))]
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    #[cfg(not(any(windows, target_os = "macos")))]
    let tls = ureq::tls::TlsConfig::default();
    let config = ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_resolve(Some(CONNECT_TIMEOUT))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .build();
    ureq::Agent::with_parts(
        config,
        DefaultConnector::new().chain(IdleLimit(idle)),
        DefaultResolver::default(),
    )
}

/// Limits how long a connection may stay silent. ureq's own timeouts are for a whole phase of a
/// request ("receive the body"), which would cut off slow downloads.
#[derive(Debug)]
struct IdleLimit(Duration);

impl<In: Transport> Connector<In> for IdleLimit {
    type Out = IdleLimited<In>;

    fn connect(
        &self,
        _details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(|inner| IdleLimited { inner, idle: self.0 }))
    }
}

#[derive(Debug)]
struct IdleLimited<T> {
    inner: T,
    idle: Duration,
}

impl<T> IdleLimited<T> {
    /// The request's own timeout if it comes first, else the idle one.
    fn limit(&self, mut timeout: NextTimeout) -> NextTimeout {
        timeout.after = timeout.after.min(self.idle.into());
        timeout
    }
}

impl<T: Transport> Transport for IdleLimited<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let timeout = self.limit(timeout);
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let timeout = self.limit(timeout);
        self.inner.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

struct HashWriter<'a>(&'a mut Sha256);

impl Write for HashWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_is_consistent() {
        for spec in [&PARAKEET_TDT_V3_INT8, &PARAKEET_TDT_V2_INT8] {
            assert!(spec.total_size() > 600_000_000);
            let vocab = spec.urls(&spec.files[0]);
            assert!(vocab.iter().all(|url| url.starts_with("https://") && url.ends_with("/vocab.txt")));
            assert!(vocab[0].starts_with("https://huggingface.co/"), "the mirror is only a fallback");
            for f in spec.files {
                assert_eq!(f.sha256.len(), 64, "{}", f.name);
                assert!(f.sha256.chars().all(|c| c.is_ascii_hexdigit()));
            }
        }
    }

    #[test]
    fn missing_dir_is_not_installed() {
        assert!(!PARAKEET_TDT_V3_INT8.is_installed(Path::new("/definitely/not/here")));
    }

    #[test]
    fn hex_encodes() {
        assert_eq!(hex(&[0x00, 0xab, 0xff]), "00abff");
    }

    /// Every file can still be downloaded, with the size the manifest says (and on Hugging Face,
    /// for the big ones, the SHA-256). CI caches the model, so nothing else there would notice.
    /// A dead URL is only a warning while the file has another one that works.
    #[test]
    #[ignore = "asks Hugging Face about every model file"]
    fn manifest_urls_resolve() {
        let mut missing = Vec::new();
        for spec in [&PARAKEET_TDT_V3_INT8, &PARAKEET_TDT_V2_INT8] {
            for file in spec.files {
                let mut works = false;
                for url in spec.urls(file) {
                    let check = if url.starts_with(spec.base_url) { check_hugging_face } else { check_size };
                    let mut result = check(&url, file);
                    for attempt in 1..3 {
                        if result.is_err() {
                            std::thread::sleep(Duration::from_secs(5 * attempt));
                            result = check(&url, file);
                        }
                    }
                    match &result {
                        Ok(()) => println!("ok: {url} ({} bytes)", file.size),
                        // GitHub shows such a line as a warning on the run.
                        Err(e) => println!("\n::warning title=Dead model link::{url}: {e}"),
                    }
                    works |= result.is_ok();
                }
                if !works {
                    missing.push(format!("{} of {}", file.name, spec.id));
                }
            }
        }
        assert!(missing.is_empty(), "nowhere to get {}", missing.join(", "));
    }

    fn check_hugging_face(url: &str, file: &ModelFile) -> Result<(), String> {
        // The first answer (a redirect to the storage) names the size and the content's hash.
        let response = agent()
            .head(url)
            .config()
            .max_redirects(0)
            .max_redirects_will_error(false)
            .build()
            .call()
            .map_err(|e| e.to_string())?;
        let header = |name: &str| {
            response.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string()
        };
        if header("x-linked-size") != file.size.to_string() {
            return Err(format!("size {:?}, expected {}", header("x-linked-size"), file.size));
        }
        // Small files are plain git blobs, whose tag is not a SHA-256.
        let etag = header("x-linked-etag").trim_matches('"').to_string();
        if etag.len() == 64 && etag != file.sha256 {
            return Err(format!("sha256 {etag}, expected {}", file.sha256));
        }
        // And the storage has it.
        check_size(url, file)
    }

    fn check_size(url: &str, file: &ModelFile) -> Result<(), String> {
        let response = agent().head(url).call().map_err(|e| e.to_string())?;
        let length = response.headers().get("content-length").and_then(|v| v.to_str().ok());
        if length != Some(file.size.to_string().as_str()) {
            return Err(format!("the storage says {length:?} bytes, expected {}", file.size));
        }
        Ok(())
    }

    const CONTENT: &[u8] = b"0123456789";

    fn sample() -> ModelFile {
        let sha256 = hex(&Sha256::digest(CONTENT)).leak();
        ModelFile { name: "sample.bin", size: CONTENT.len() as u64, sha256 }
    }

    /// Serves one canned answer per connection and hands back the requests it got.
    fn server(answers: Vec<Vec<u8>>, hold_open: Duration) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/sample.bin", listener.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
                    request.push(byte[0]);
                }
                requests.push(String::from_utf8(request).unwrap().to_lowercase());
                stream.write_all(&answer).unwrap();
                std::thread::sleep(hold_open);
            }
            requests
        });
        (url, thread)
    }

    fn answer(status: &str, length: usize, body: &[u8]) -> Vec<u8> {
        let mut answer =
            format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n")
                .into_bytes();
        answer.extend_from_slice(body);
        answer
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("dictum-model-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fetch(url: &str, dir: &TempDir, idle: Duration) -> Result<Vec<u8>> {
        let target = dir.0.join("sample.bin");
        download_file(&agent_with(idle), url, &target, &sample(), &AtomicBool::new(false), |_| {})?;
        assert!(!dir.0.join("sample.bin.part").exists());
        Ok(fs::read(&target)?)
    }

    #[test]
    fn a_complete_partial_file_needs_no_request() {
        let dir = TempDir::new("complete");
        fs::write(dir.0.join("sample.bin.part"), CONTENT).unwrap();
        // Nothing listens on port 9: a request would fail.
        let got = fetch("http://127.0.0.1:9/sample.bin", &dir, Duration::from_secs(5)).unwrap();
        assert_eq!(got, CONTENT);
    }

    #[test]
    fn a_damaged_full_size_partial_file_starts_over() {
        for damaged in [&b"012345678X"[..], b"0123456789 and more"] {
            let dir = TempDir::new("damaged");
            fs::write(dir.0.join("sample.bin.part"), damaged).unwrap();
            let (url, server) = server(vec![answer("200 OK", 10, CONTENT)], Duration::ZERO);
            assert_eq!(fetch(&url, &dir, Duration::from_secs(5)).unwrap(), CONTENT);
            assert!(!server.join().unwrap()[0].contains("range:"), "from the beginning");
        }
    }

    #[test]
    fn an_interrupted_download_resumes() {
        let dir = TempDir::new("resume");
        fs::write(dir.0.join("sample.bin.part"), &CONTENT[..4]).unwrap();
        let (url, server) = server(vec![answer("206 Partial Content", 6, &CONTENT[4..])], Duration::ZERO);
        assert_eq!(fetch(&url, &dir, Duration::from_secs(5)).unwrap(), CONTENT);
        assert!(server.join().unwrap()[0].contains("range: bytes=4-"));
    }

    #[test]
    fn a_stalled_download_fails_and_keeps_what_arrived() {
        let dir = TempDir::new("stall");
        // Four of ten bytes, then silence on an open connection.
        let (url, server) = server(vec![answer("200 OK", 10, &CONTENT[..4])], Duration::from_millis(1500));
        let started = std::time::Instant::now();
        let error = fetch(&url, &dir, Duration::from_millis(300)).unwrap_err();
        assert!(started.elapsed() < Duration::from_millis(1400), "gave up before the server did: {error:#}");
        assert!(format!("{error:#}").contains("timeout"), "{error:#}");
        assert_eq!(error.downcast_ref(), Some(&DownloadProblem::Interrupted));
        assert_eq!(fs::read(dir.0.join("sample.bin.part")).unwrap(), &CONTENT[..4], "resumable");
        server.join().unwrap();
    }

    fn fetch_from(urls: &[String], dir: &TempDir) -> Result<Vec<u8>> {
        let target = dir.0.join("sample.bin");
        let agent = agent_with(Duration::from_millis(300));
        download_from(&agent, urls, &target, &sample(), &AtomicBool::new(false), |_| {})?;
        Ok(fs::read(&target)?)
    }

    #[test]
    fn the_mirror_takes_over_when_the_first_source_fails() {
        let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let gone = format!("http://{gone}/sample.bin");
        let whole = || vec![answer("200 OK", 10, CONTENT)];
        for (name, first) in [
            ("404", answer("404 Not Found", 0, b"")),
            ("503", answer("503 Service Unavailable", 0, b"")),
            ("damaged", answer("200 OK", 10, b"9876543210")),
        ] {
            let dir = TempDir::new(&format!("mirror-{name}"));
            let (url, first) = server(vec![first], Duration::ZERO);
            let (mirror, second) = server(whole(), Duration::ZERO);
            assert_eq!(fetch_from(&[url, mirror], &dir).unwrap(), CONTENT, "{name}");
            first.join().unwrap();
            assert!(!second.join().unwrap()[0].contains("range:"), "{name}: from the beginning");
        }
        let dir = TempDir::new("mirror-unreachable");
        let (mirror, second) = server(whole(), Duration::ZERO);
        assert_eq!(fetch_from(&[gone.clone(), mirror], &dir).unwrap(), CONTENT);
        second.join().unwrap();

        // A stall: the mirror sends only the rest.
        let dir = TempDir::new("mirror-stall");
        let (url, first) = server(vec![answer("200 OK", 10, &CONTENT[..4])], Duration::from_millis(900));
        let (mirror, second) = server(vec![answer("206 Partial Content", 6, &CONTENT[4..])], Duration::ZERO);
        assert_eq!(fetch_from(&[url, mirror], &dir).unwrap(), CONTENT);
        first.join().unwrap();
        assert!(second.join().unwrap()[0].contains("range: bytes=4-"));

        // Not asked while the first works, nor when the disk is the problem.
        let dir = TempDir::new("mirror-unused");
        let (url, first) = server(whole(), Duration::ZERO);
        assert_eq!(fetch_from(&[url, gone.clone()], &dir).unwrap(), CONTENT);
        first.join().unwrap();
        let (url, first) = server(whole(), Duration::ZERO);
        fs::remove_dir_all(&dir.0).unwrap();
        let error = fetch_from(&[url, gone.clone()], &dir).unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&DownloadProblem::Disk));
        first.join().unwrap();
        // Both fail: the error still says why.
        let dir = TempDir::new("mirror-both");
        let error = fetch_from(&[gone.clone(), gone], &dir).unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&DownloadProblem::Unreachable));
    }

    #[test]
    fn errors_say_what_went_wrong() {
        let dir = TempDir::new("problems");
        let problem = |url: &str, dir: &TempDir| {
            let error = fetch(url, dir, Duration::from_secs(5)).context("on top").unwrap_err();
            *error.downcast_ref::<DownloadProblem>().unwrap_or_else(|| panic!("{error:#}"))
        };
        for (status, expected) in [
            ("503 Service Unavailable", DownloadProblem::Server(503)),
            ("404 Not Found", DownloadProblem::Server(404)),
        ] {
            let (url, server) = server(vec![answer(status, 0, b"")], Duration::ZERO);
            assert_eq!(problem(&url, &dir), expected);
            server.join().unwrap();
        }
        let (url, server_thread) = server(vec![answer("200 OK", 10, b"9876543210")], Duration::ZERO);
        assert_eq!(problem(&url, &dir), DownloadProblem::Damaged);
        server_thread.join().unwrap();
        // The server hangs up halfway.
        let (url, server_thread) = server(vec![answer("200 OK", 10, &CONTENT[..4])], Duration::ZERO);
        assert_eq!(problem(&url, &dir), DownloadProblem::Interrupted);
        server_thread.join().unwrap();
        assert_eq!(fs::read(dir.0.join("sample.bin.part")).unwrap(), &CONTENT[..4], "resumable");

        // Nobody listens there any more, or there is no such host.
        let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        assert_eq!(problem(&format!("http://{gone}/sample.bin"), &dir), DownloadProblem::Unreachable);
        assert_eq!(DownloadProblem::of_request(&ureq::Error::HostNotFound), DownloadProblem::Unreachable);

        // The folder is gone.
        let (url, server_thread) = server(vec![answer("200 OK", 10, CONTENT)], Duration::ZERO);
        fs::remove_dir_all(&dir.0).unwrap();
        assert_eq!(problem(&url, &dir), DownloadProblem::Disk);
        server_thread.join().unwrap();
        let full = disk(io::Error::from(io::ErrorKind::StorageFull));
        assert_eq!(full.downcast_ref(), Some(&DownloadProblem::DiskFull));
    }

    #[test]
    fn a_slow_download_that_keeps_going_is_not_cut_off() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/sample.bin", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 4096]).unwrap();
            stream.write_all(&answer("200 OK", 10, b"")).unwrap();
            for byte in CONTENT {
                std::thread::sleep(Duration::from_millis(100));
                stream.write_all(&[*byte]).unwrap();
            }
        });
        // A second in all, more than the idle limit, but never silent that long.
        let dir = TempDir::new("slow");
        assert_eq!(fetch(&url, &dir, Duration::from_millis(500)).unwrap(), CONTENT);
        server.join().unwrap();
    }
}
