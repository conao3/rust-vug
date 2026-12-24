//! Fetching a source file into a cache keyed by its SHA-256.

use sha2::{Digest, Sha256, Sha512};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// The largest response body `fetch`, `fetch_sha512`, `get` and `get_reader`
/// accept, in bytes (4 GiB).
pub const BODY_LIMIT: u64 = 4 << 30;

#[derive(Debug)]
pub enum FetchError {
    /// The request failed or the status was not 200. Holds a message.
    Http(String),
    /// The downloaded bytes do not have the expected SHA-256.
    HashMismatch {
        expected: String,
        actual: String,
    },
    Io(io::Error),
}

/// SHA-256 of a file as 64 lowercase hex characters. Reads in chunks.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    sha256_reader(File::open(path)?)
}

pub fn sha256_reader(reader: impl Read) -> io::Result<String> {
    digest_reader::<Sha256>(reader)
}

fn digest_reader<D: Digest>(mut reader: impl Read) -> io::Result<String> {
    let mut hasher = D::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(digest_hex(hasher))
}

fn digest_hex<D: Digest>(hasher: D) -> String {
    let mut hex = String::with_capacity(2 * <D as Digest>::output_size());
    for b in hasher.finalize().iter() {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Returns the path `cache_dir/<sha256>` holding the bytes of `url`.
///
/// - `sha256` is 64 lowercase hex characters.
/// - `cache_dir` is created when missing.
/// - When `cache_dir/<sha256>` exists and its SHA-256 equals `sha256`, it is
///   returned without any network access.
/// - When its content differs, a verified download replaces it atomically.
/// - Otherwise the body of a GET to `url` is streamed to
///   `cache_dir/<sha256>.<process id>.partial` (so that two processes fetching
///   the same file do not write to one file), hashed, and renamed to
///   `cache_dir/<sha256>` when the hash matches.
/// - On a hash mismatch the partial file is removed and
///   `FetchError::HashMismatch` is returned with both hex values.
/// - A status other than 200 or a transport error is `FetchError::Http`, and
///   no partial download is left in `cache_dir`.
/// - A body larger than `BODY_LIMIT` is `FetchError::Http`.
pub fn fetch(url: &str, sha256: &str, cache_dir: &Path) -> Result<PathBuf, FetchError> {
    fetch_digest::<Sha256>(url, sha256, cache_dir, BODY_LIMIT)
}

/// `fetch` with a SHA-512 checksum of 128 lowercase hex characters.
pub fn fetch_sha512(url: &str, checksum: &str, cache_dir: &Path) -> Result<PathBuf, FetchError> {
    fetch_digest::<Sha512>(url, checksum, cache_dir, BODY_LIMIT)
}

fn fetch_digest<D: Digest>(
    url: &str,
    checksum: &str,
    cache_dir: &Path,
    limit: u64,
) -> Result<PathBuf, FetchError> {
    let expected_len = 2 * <D as Digest>::output_size();
    if !crate::starlark::lowercase_hex(checksum, expected_len) {
        return Err(FetchError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("expected a {expected_len}-character lowercase hex checksum"),
        )));
    }
    let target = cache_dir.join(checksum);
    match File::open(&target) {
        Ok(file) => {
            if digest_reader::<D>(file).map_err(FetchError::Io)? == checksum {
                return Ok(target);
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(FetchError::Io(e)),
    }
    fs::create_dir_all(cache_dir).map_err(FetchError::Io)?;

    let mut res = ureq::get(url)
        .call()
        .map_err(|e| FetchError::Http(e.to_string()))?;
    if res.status().as_u16() != 200 {
        return Err(FetchError::Http(format!("status {}", res.status())));
    }

    let mut partial = tempfile::NamedTempFile::new_in(cache_dir).map_err(FetchError::Io)?;
    let mut reader = res.body_mut().with_config().limit(limit).reader();
    let mut hasher = D::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return Err(FetchError::Http(e.to_string())),
        };
        partial.write_all(&buf[..n]).map_err(FetchError::Io)?;
        hasher.update(&buf[..n]);
    }
    let actual = digest_hex(hasher);
    if actual != checksum {
        return Err(FetchError::HashMismatch {
            expected: checksum.to_string(),
            actual,
        });
    }
    partial.as_file().sync_all().map_err(FetchError::Io)?;
    partial
        .persist(&target)
        .map_err(|e| FetchError::Io(e.error))?;
    if let Ok(dir) = File::open(cache_dir) {
        let _ = dir.sync_all();
    }
    Ok(target)
}

/// The body of a GET to `url`, or `None` when the status is 401 or 404. A body
/// larger than `BODY_LIMIT` is an error.
pub fn get(url: &str) -> Result<Option<Vec<u8>>, String> {
    let Some(mut reader) = get_reader(url)? else {
        return Ok(None);
    };
    let mut body = Vec::new();
    reader.read_to_end(&mut body).map_err(|e| e.to_string())?;
    Ok(Some(body))
}

/// Opens a GET response body without buffering it, or returns None on 401 or
/// 404. Reading past `BODY_LIMIT` is an error.
pub fn get_reader(url: &str) -> Result<Option<impl Read>, String> {
    let res = match ureq::get(url).call() {
        Ok(res) => res,
        Err(ureq::Error::StatusCode(401 | 404)) => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    match res.status().as_u16() {
        200 => {}
        401 | 404 => return Ok(None),
        status => return Err(format!("status {status}")),
    }
    Ok(Some(
        res.into_body()
            .into_with_config()
            .limit(BODY_LIMIT)
            .reader(),
    ))
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn a_body_is_accepted_up_to_the_limit() {
        const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        for (limit, accepted) in [(3, true), (2, false)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/abc", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0; 1024];
                let _ = stream.read(&mut request).unwrap();
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nabc");
            });
            let dir = tempfile::tempdir().unwrap();
            let result = fetch_digest::<Sha256>(&url, ABC, dir.path(), limit);
            server.join().unwrap();
            assert_eq!(result.is_ok(), accepted, "{result:?}");
            assert_eq!(
                fs::read_dir(dir.path()).unwrap().count(),
                usize::from(accepted)
            );
        }
    }
}
