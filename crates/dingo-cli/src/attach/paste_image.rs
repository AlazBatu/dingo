//! Clipboard image paste support: reads PNG/JPEG from the OS clipboard, saves it
//! under `data_dir/attachments/<run-id>/` and returns the path for the prompt.

use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Hard cap on a pasted image; anything larger is rejected before writing.
pub(crate) const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// Clipboard helpers may never block the TUI for longer than this.
pub(crate) const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageFormat {
    Png,
    Jpeg,
}

impl ImageFormat {
    pub(crate) fn extension(self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpg",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClipboardImage {
    pub(crate) bytes: Vec<u8>,
    pub(crate) format: ImageFormat,
}

/// A persisted attachment: absolute path plus the prompt reference text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SavedImage {
    pub(crate) path: PathBuf,
    /// `[image: <absolute path>] `, ready to splice into a prompt.
    pub(crate) reference: String,
    pub(crate) format: ImageFormat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PasteImageError {
    /// The clipboard holds no image (or no clipboard tool produced one).
    Empty,
    /// The clipboard image exceeds [`MAX_IMAGE_BYTES`].
    TooLarge { bytes: usize },
    /// The clipboard payload is neither PNG nor JPEG.
    Unsupported(String),
    /// Writing the attachment under the data directory failed.
    Save(String),
}

impl std::fmt::Display for PasteImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PasteImageError::Empty => write!(f, "no image on clipboard"),
            PasteImageError::TooLarge { bytes } => write!(
                f,
                "clipboard image is {bytes} bytes; limit is {MAX_IMAGE_BYTES}"
            ),
            PasteImageError::Unsupported(msg) => write!(f, "{msg}"),
            PasteImageError::Save(msg) => write!(f, "{msg}"),
        }
    }
}

/// Runs a clipboard helper and returns its stdout.
///
/// Injectable so tests never touch a real clipboard.
pub(crate) trait ClipboardCommandRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<Vec<u8>, String>;
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SystemCommandRunner;

impl ClipboardCommandRunner for SystemCommandRunner {
    fn run(&self, program: &str, args: &[&str]) -> Result<Vec<u8>, String> {
        run_command_with_timeout(program, args, CLIPBOARD_TIMEOUT, MAX_IMAGE_BYTES)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// Variants are selected by `cfg`, so a given build only constructs one of them.
#[allow(dead_code)]
pub(crate) enum Platform {
    MacOs,
    Linux,
    Windows,
    Other,
}

fn current_platform() -> Platform {
    #[cfg(target_os = "macos")]
    {
        Platform::MacOs
    }
    #[cfg(target_os = "linux")]
    {
        Platform::Linux
    }
    #[cfg(windows)]
    {
        Platform::Windows
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        Platform::Other
    }
}

/// Reads an image from the real clipboard (2 s timeout, 10 MB cap).
pub(crate) fn read_clipboard_image() -> Result<ClipboardImage, PasteImageError> {
    paste_image_with(&SystemCommandRunner)
}

/// Reads an image from the clipboard through `runner` on the current platform.
pub(crate) fn paste_image_with(
    runner: &dyn ClipboardCommandRunner,
) -> Result<ClipboardImage, PasteImageError> {
    paste_image_for(current_platform(), runner)
}

fn paste_image_for(
    platform: Platform,
    runner: &dyn ClipboardCommandRunner,
) -> Result<ClipboardImage, PasteImageError> {
    let raw = match platform {
        Platform::MacOs => read_macos(runner)?,
        Platform::Linux => read_linux(runner)?,
        Platform::Windows => read_windows(runner)?,
        Platform::Other => {
            return Err(PasteImageError::Unsupported(
                "clipboard image paste is not supported on this platform".to_owned(),
            ))
        }
    };
    decode_image(raw)
}

fn read_windows(runner: &dyn ClipboardCommandRunner) -> Result<Vec<u8>, PasteImageError> {
    const SCRIPT: &str = "Add-Type -AssemblyName System.Windows.Forms; Add-Type -AssemblyName System.Drawing; $img = [System.Windows.Forms.Clipboard]::GetImage(); if ($img -ne $null) { $ms = New-Object System.IO.MemoryStream; $img.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); $bytes = $ms.ToArray(); $out = [Console]::OpenStandardOutput(); $out.Write($bytes, 0, $bytes.Length); $out.Flush() }";
    if let Ok(out) = runner.run(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-STA", "-Command", SCRIPT],
    ) {
        if !out.is_empty() {
            return Ok(out);
        }
    }
    Err(PasteImageError::Empty)
}

fn read_macos(runner: &dyn ClipboardCommandRunner) -> Result<Vec<u8>, PasteImageError> {
    if let Ok(out) = runner.run("pngpaste", &["-"]) {
        if !out.is_empty() {
            return Ok(out);
        }
    }
    if let Ok(out) = runner.run("osascript", &["-e", "the clipboard as «class PNGf»"]) {
        if !out.is_empty() {
            return decode_osascript_output(&out);
        }
    }
    Err(PasteImageError::Empty)
}

fn read_linux(runner: &dyn ClipboardCommandRunner) -> Result<Vec<u8>, PasteImageError> {
    const ATTEMPTS: [(&str, &[&str]); 2] = [
        ("wl-paste", &["--type", "image/png", "--no-newline"]),
        (
            "xclip",
            &["-selection", "clipboard", "-t", "image/png", "-o"],
        ),
    ];
    for (program, args) in ATTEMPTS {
        if let Ok(out) = runner.run(program, args) {
            if !out.is_empty() {
                return Ok(out);
            }
        }
    }
    Err(PasteImageError::Empty)
}

/// Accepts raw PNG bytes or the `«data PNGf<hex>»` form `osascript` prints.
fn decode_osascript_output(output: &[u8]) -> Result<Vec<u8>, PasteImageError> {
    if is_png(output) {
        return Ok(output.to_vec());
    }
    let text = String::from_utf8_lossy(output);
    let trimmed = text.trim();
    let hex = trimmed
        .strip_prefix("«data PNGf")
        .and_then(|rest| rest.strip_suffix('»'))
        .map(str::trim)
        .ok_or_else(|| PasteImageError::Unsupported("osascript returned no PNG data".to_owned()))?;
    hex_decode(hex).ok_or_else(|| {
        PasteImageError::Unsupported("osascript returned invalid hex data".to_owned())
    })
}

fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    let cleaned: Vec<u8> = hex.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(cleaned.len() / 2);
    for pair in cleaned.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)? as u8;
        let lo = (pair[1] as char).to_digit(16)? as u8;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn is_png(data: &[u8]) -> bool {
    data.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
}

fn is_jpeg(data: &[u8]) -> bool {
    data.starts_with(&[0xFF, 0xD8, 0xFF])
}

fn detect_format(data: &[u8]) -> Option<ImageFormat> {
    if is_png(data) {
        Some(ImageFormat::Png)
    } else if is_jpeg(data) {
        Some(ImageFormat::Jpeg)
    } else {
        None
    }
}

fn decode_image(raw: Vec<u8>) -> Result<ClipboardImage, PasteImageError> {
    let format = validate_image(&raw)?;
    Ok(ClipboardImage { bytes: raw, format })
}

/// Validates non-empty, size-capped, PNG-or-JPEG bytes.
fn validate_image(raw: &[u8]) -> Result<ImageFormat, PasteImageError> {
    if raw.is_empty() {
        return Err(PasteImageError::Empty);
    }
    if raw.len() > MAX_IMAGE_BYTES {
        return Err(PasteImageError::TooLarge { bytes: raw.len() });
    }
    detect_format(raw)
        .ok_or_else(|| PasteImageError::Unsupported("image is not PNG or JPEG".to_owned()))
}

/// Reads the clipboard and persists the image for `run_id`.
pub(crate) fn attach_clipboard_image(
    data_dir: &Path,
    run_id: &str,
) -> Result<PathBuf, PasteImageError> {
    let image = read_clipboard_image()?;
    save_clipboard_image(data_dir, run_id, &image)
}

/// Writes `image` to `data_dir/attachments/<run_id>/<sha256-first-16>.<ext>`.
///
/// The attachment directory is created `0700` and the file `0600`.
pub(crate) fn save_clipboard_image(
    data_dir: &Path,
    run_id: &str,
    image: &ClipboardImage,
) -> Result<PathBuf, PasteImageError> {
    Ok(save_image_bytes(data_dir, run_id, &image.bytes)?.path)
}

/// Validates raw PNG/JPEG bytes and persists them for `run_id`.
///
/// Shared by the clipboard paste path and the web upload endpoint. Detects the
/// format from magic bytes, enforces [`MAX_IMAGE_BYTES`], sanitizes the run id
/// and writes a hashed, permission-restricted file.
pub(crate) fn save_image_bytes(
    data_dir: &Path,
    run_id: &str,
    bytes: &[u8],
) -> Result<SavedImage, PasteImageError> {
    let format = validate_image(bytes)?;
    let path = save_attachment(data_dir, run_id, bytes, format.extension())?;
    let reference = format!("[image: {}] ", path.display());
    Ok(SavedImage {
        path,
        reference,
        format,
    })
}

/// Keeps `bytes` where the agent of `run_id` can read them, and only this user. The name comes
/// from the content, so the same bytes are kept once. Returns the absolute path.
pub(crate) fn save_attachment(
    data_dir: &Path,
    run_id: &str,
    bytes: &[u8],
    extension: &str,
) -> Result<PathBuf, PasteImageError> {
    let dir = data_dir.join("attachments").join(sanitize_run_id(run_id));
    fs::create_dir_all(&dir)
        .map_err(|e| PasteImageError::Save(format!("cannot create {}: {e}", dir.display())))?;
    set_dir_permissions(&dir)?;

    let stem = sha256_hex(bytes);
    let path = dir.join(format!("{}.{extension}", &stem[..16]));
    if !path.exists() {
        fs::write(&path, bytes)
            .map_err(|e| PasteImageError::Save(format!("cannot write {}: {e}", path.display())))?;
        set_file_permissions(&path)?;
    }

    Ok(absolute_path(&path))
}

/// Promotes a relative path to an absolute one without resolving symlinks.
fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Removes a run's saved clipboard images (`attachments/<run-id>/`).
///
/// A missing directory is not an error; `gc` calls this after deleting rows.
pub(crate) fn remove_run_attachments(data_dir: &Path, run_id: &str) -> std::io::Result<()> {
    let dir = data_dir.join("attachments").join(sanitize_run_id(run_id));
    match fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Draft images older than this are orphans: a draft reference is only used by
/// the first message of a new session, which is sent within minutes.
pub(crate) const DRAFT_ATTACHMENT_MAX_AGE: std::time::Duration =
    std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// Lists the files of messages that never became a session, last modified more than `max_age` ago:
/// the images in `attachments/draft/`, and the parts of a meeting in a folder for which
/// `is_draft` is true. They are not tied to a run, so run deletion never reaches them.
pub(crate) fn stale_draft_attachments(
    data_dir: &Path,
    max_age: std::time::Duration,
    is_draft: impl Fn(&str) -> bool,
) -> Vec<PathBuf> {
    let folders = fs::read_dir(data_dir.join("attachments"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            let name = e.file_name();
            name.to_str().is_some_and(|n| n == "draft" || is_draft(n))
        });
    let entries = folders
        .filter_map(|e| fs::read_dir(e.path()).ok())
        .flatten();
    let now = std::time::SystemTime::now();
    let mut stale: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .filter(|e| {
            e.metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > max_age)
        })
        .map(|e| e.path())
        .collect();
    stale.sort();
    stale
}

/// Deletes the given draft files, and the folder of a meeting when its last part is gone. Returns
/// how many files were removed.
pub(crate) fn remove_draft_files(paths: &[PathBuf]) -> usize {
    let removed = paths.iter().filter(|p| fs::remove_file(p).is_ok()).count();
    for folder in paths.iter().filter_map(|p| p.parent()) {
        if !folder.ends_with("draft") {
            // It fails while something is left inside, and then the folder has to stay.
            let _ = fs::remove_dir(folder);
        }
    }
    removed
}

/// Keeps run ids from escaping the attachment directory.
pub(crate) fn sanitize_run_id(run_id: &str) -> String {
    let cleaned: String = run_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "draft".to_owned()
    } else {
        cleaned
    }
}

#[cfg(unix)]
fn set_dir_permissions(dir: &Path) -> Result<(), PasteImageError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| PasteImageError::Save(format!("cannot chmod {}: {e}", dir.display())))
}

#[cfg(not(unix))]
fn set_dir_permissions(_dir: &Path) -> Result<(), PasteImageError> {
    Ok(())
}

#[cfg(unix)]
fn set_file_permissions(path: &Path) -> Result<(), PasteImageError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|e| PasteImageError::Save(format!("cannot chmod {}: {e}", path.display())))
}

#[cfg(not(unix))]
fn set_file_permissions(_path: &Path) -> Result<(), PasteImageError> {
    Ok(())
}

/// Runs `program` with a hard timeout, draining stdout but keeping at most
/// `max_bytes + 1` so an oversized clipboard cannot balloon memory.
fn run_command_with_timeout(
    program: &str,
    args: &[&str],
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        return Err(format!("{program}: no stdout"));
    };

    let reader = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) => return Ok(buf),
                Ok(n) => {
                    let room = (max_bytes + 1).saturating_sub(buf.len());
                    if room > 0 {
                        buf.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err(format!(
                        "{program}: timed out after {}ms",
                        timeout.as_millis()
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = reader.join();
                return Err(format!("{program}: {err}"));
            }
        }
    };

    let data = reader
        .join()
        .map_err(|_| format!("{program}: reader panicked"))?
        .map_err(|e| format!("{program}: {e}"))?;
    if !status.success() {
        return Err(format!("{program}: exited with {status}"));
    }
    Ok(data)
}

// ---------------------------------------------------------------------------
// Pure-Rust SHA-256 (FIPS 180-4) for deterministic attachment names
// ---------------------------------------------------------------------------

pub(crate) fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(input.len() + 72);
    padded.extend_from_slice(input);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R',
    ];
    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];

    /// Answers only the named programs; everything else looks "not installed".
    struct FakeRunner {
        answers: Vec<(&'static str, Result<Vec<u8>, String>)>,
    }

    impl FakeRunner {
        fn new(answers: Vec<(&'static str, Result<Vec<u8>, String>)>) -> Self {
            Self { answers }
        }

        fn failing() -> Self {
            Self::new(Vec::new())
        }
    }

    impl ClipboardCommandRunner for FakeRunner {
        fn run(&self, program: &str, _args: &[&str]) -> Result<Vec<u8>, String> {
            self.answers
                .iter()
                .find(|(name, _)| *name == program)
                .map(|(_, out)| out.clone())
                .unwrap_or_else(|| Err(format!("{program}: not found")))
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let unique = format!(
                "dingo-paste-image-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            let dir = std::env::temp_dir().join(unique);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn paste_reads_png_from_macos_clipboard() {
        let runner = FakeRunner::new(vec![("pngpaste", Ok(PNG.to_vec()))]);
        let image = paste_image_for(Platform::MacOs, &runner).expect("png paste");
        assert_eq!(image.format, ImageFormat::Png);
        assert_eq!(image.bytes, PNG);
    }

    #[test]
    fn paste_reads_png_from_linux_clipboard() {
        let runner = FakeRunner::new(vec![("wl-paste", Ok(PNG.to_vec()))]);
        let image = paste_image_for(Platform::Linux, &runner).expect("wl-paste png");
        assert_eq!(image.format, ImageFormat::Png);
    }

    #[test]
    fn paste_reads_png_from_windows_clipboard() {
        let runner = FakeRunner::new(vec![("powershell", Ok(PNG.to_vec()))]);
        let image = paste_image_for(Platform::Windows, &runner).expect("powershell png");
        assert_eq!(image.format, ImageFormat::Png);
        assert_eq!(image.bytes, PNG);
    }

    #[test]
    fn paste_decodes_osascript_hex_payload() {
        let hex: String = PNG.iter().map(|b| format!("{b:02X}")).collect();
        let payload = format!("«data PNGf{hex}»").into_bytes();
        let runner = FakeRunner::new(vec![("osascript", Ok(payload))]);
        let image = paste_image_for(Platform::MacOs, &runner).expect("osascript png");
        assert_eq!(image.bytes, PNG);
    }

    #[test]
    fn empty_clipboard_is_a_silent_miss() {
        let runner = FakeRunner::new(vec![
            ("pngpaste", Ok(Vec::new())),
            ("osascript", Ok(Vec::new())),
        ]);
        assert_eq!(
            paste_image_for(Platform::MacOs, &runner),
            Err(PasteImageError::Empty)
        );
        let runner = FakeRunner::failing();
        assert_eq!(
            paste_image_for(Platform::Linux, &runner),
            Err(PasteImageError::Empty)
        );
    }

    #[test]
    fn oversized_clipboard_image_is_rejected() {
        let mut big = PNG.to_vec();
        big.resize(MAX_IMAGE_BYTES + 1, 0xAB);
        let runner = FakeRunner::new(vec![("wl-paste", Ok(big))]);
        assert_eq!(
            paste_image_for(Platform::Linux, &runner),
            Err(PasteImageError::TooLarge {
                bytes: MAX_IMAGE_BYTES + 1
            })
        );
    }

    #[test]
    fn unknown_platform_is_unsupported() {
        let runner = FakeRunner::new(vec![("pngpaste", Ok(PNG.to_vec()))]);
        let err = paste_image_for(Platform::Other, &runner).expect_err("unsupported platform");
        assert!(matches!(err, PasteImageError::Unsupported(_)));
    }

    #[test]
    fn non_image_payload_is_rejected() {
        let runner = FakeRunner::new(vec![("pngpaste", Ok(b"not an image".to_vec()))]);
        let err = paste_image_for(Platform::MacOs, &runner).expect_err("non image");
        assert!(matches!(err, PasteImageError::Unsupported(_)));
    }

    #[test]
    fn saves_png_with_sha_prefix_extension_and_permissions() {
        let tmp = TempDir::new();
        let image = ClipboardImage {
            bytes: PNG.to_vec(),
            format: ImageFormat::Png,
        };
        let path = save_clipboard_image(tmp.path(), "run-123/../../evil", &image).expect("save");
        let expected_name = format!("{}.png", &sha256_hex(PNG)[..16]);
        assert_eq!(path.file_name().unwrap().to_str().unwrap(), expected_name);
        assert_eq!(
            path.parent().unwrap(),
            tmp.path().join("attachments").join("run-123-------evil")
        );
        assert_eq!(fs::read(&path).unwrap(), PNG);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn saves_jpeg_with_jpg_extension() {
        let tmp = TempDir::new();
        let image = ClipboardImage {
            bytes: JPEG.to_vec(),
            format: ImageFormat::Jpeg,
        };
        let path = save_clipboard_image(tmp.path(), "draft", &image).expect("save jpeg");
        assert_eq!(path.extension().unwrap(), "jpg");
    }

    #[test]
    fn remove_run_attachments_cleans_saved_images_and_tolerates_missing() {
        let tmp = TempDir::new();
        let image = ClipboardImage {
            bytes: PNG.to_vec(),
            format: ImageFormat::Png,
        };
        let path = save_clipboard_image(tmp.path(), "run-clean", &image).expect("save");
        assert!(path.exists());
        remove_run_attachments(tmp.path(), "run-clean").expect("remove");
        assert!(!path.parent().unwrap().exists());
        remove_run_attachments(tmp.path(), "run-clean").expect("missing dir is fine");
    }

    #[test]
    fn sanitize_run_id_keeps_safe_names_and_defaults() {
        assert_eq!(sanitize_run_id("run_abc-1"), "run_abc-1");
        assert_eq!(sanitize_run_id("../../etc/passwd"), "------etc-passwd");
        assert_eq!(sanitize_run_id(""), "draft");
    }

    #[test]
    fn stale_draft_attachments_finds_only_old_draft_files() {
        let tmp = TempDir::new();
        let draft = save_image_bytes(tmp.path(), "draft", PNG).expect("draft");
        let run = save_image_bytes(tmp.path(), "run-a", PNG).expect("run");

        // Fresh files are kept.
        assert!(
            stale_draft_attachments(tmp.path(), DRAFT_ATTACHMENT_MAX_AGE, |_| false).is_empty()
        );

        // Age zero: every draft file is stale, run files are never listed.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let stale =
            stale_draft_attachments(tmp.path(), std::time::Duration::from_millis(1), |_| false);
        assert_eq!(stale, vec![draft.path.clone()]);
        assert_eq!(remove_draft_files(&stale), 1);
        assert!(!draft.path.exists());
        assert!(run.path.exists());
    }

    #[test]
    fn stale_draft_attachments_missing_dir_is_empty() {
        let tmp = TempDir::new();
        assert!(
            stale_draft_attachments(tmp.path(), DRAFT_ATTACHMENT_MAX_AGE, |_| false).is_empty()
        );
    }

    #[test]
    fn save_image_bytes_accepts_png_and_jpeg() {
        let tmp = TempDir::new();
        let png = save_image_bytes(tmp.path(), "run-a", PNG).expect("png bytes");
        assert_eq!(png.format, ImageFormat::Png);
        assert_eq!(png.path.extension().unwrap(), "png");
        assert!(png.path.is_absolute());
        assert_eq!(png.reference, format!("[image: {}] ", png.path.display()));
        assert_eq!(fs::read(&png.path).unwrap(), PNG);

        let jpeg = save_image_bytes(tmp.path(), "run-a", JPEG).expect("jpeg bytes");
        assert_eq!(jpeg.format, ImageFormat::Jpeg);
        assert_eq!(jpeg.path.extension().unwrap(), "jpg");
        assert_eq!(fs::read(&jpeg.path).unwrap(), JPEG);
    }

    #[test]
    fn save_image_bytes_rejects_empty_and_arbitrary_bytes() {
        let tmp = TempDir::new();
        assert_eq!(
            save_image_bytes(tmp.path(), "run-a", b""),
            Err(PasteImageError::Empty)
        );
        assert!(matches!(
            save_image_bytes(tmp.path(), "run-a", b"not an image"),
            Err(PasteImageError::Unsupported(_))
        ));
    }

    #[test]
    fn save_image_bytes_rejects_oversized_images() {
        let tmp = TempDir::new();
        let mut big = PNG.to_vec();
        big.resize(MAX_IMAGE_BYTES + 1, 0xAB);
        assert_eq!(
            save_image_bytes(tmp.path(), "run-a", &big),
            Err(PasteImageError::TooLarge {
                bytes: MAX_IMAGE_BYTES + 1
            })
        );
    }

    #[test]
    fn save_image_bytes_sanitizes_path_traversal_run_id() {
        let tmp = TempDir::new();
        let saved = save_image_bytes(tmp.path(), "../../etc/passwd", PNG).expect("save");
        assert_eq!(
            saved.path.parent().unwrap(),
            tmp.path().join("attachments").join("------etc-passwd")
        );
        assert!(saved.path.starts_with(tmp.path()));
    }

    #[test]
    fn save_image_bytes_is_deterministic() {
        let tmp = TempDir::new();
        let first = save_image_bytes(tmp.path(), "run-a", PNG).expect("first");
        let second = save_image_bytes(tmp.path(), "run-a", PNG).expect("second");
        assert_eq!(first.path, second.path);
        assert_eq!(
            first.path.file_name().unwrap().to_str().unwrap(),
            format!("{}.png", &sha256_hex(PNG)[..16])
        );
    }

    #[test]
    fn sha256_matches_standard_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
