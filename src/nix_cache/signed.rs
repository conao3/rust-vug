use std::collections::BTreeSet;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

use url::Url;

use super::{
    BASE64_STANDARD, Closure, Engine, FetchError, Limits, NarInfo, Signature, StorePath,
    VerifyingKey, store,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
    pub path: StorePath,
    pub references: BTreeSet<StorePath>,
    pub nar_hash: String,
    pub nar_size: u64,
}

impl Object {
    fn to_info(&self) -> NarInfo {
        NarInfo {
            store_path: self.path.clone(),
            references: self.references.clone(),
            nar_hash: self.nar_hash.clone(),
            nar_size: self.nar_size,
            url: String::new(),
            compression: super::Compression::None,
            file_hash: None,
            file_size: None,
        }
    }

    pub fn verify_signature(&self, key: &VerifyingKey, encoded: &str) -> Result<(), String> {
        verify(key, encoded, self.to_info().fingerprint().as_bytes())
    }

    fn matches(&self, info: &NarInfo) -> bool {
        info.store_path == self.path
            && info.references == self.references
            && info.nar_hash == self.nar_hash
            && info.nar_size == self.nar_size
    }

    pub fn local(&self, store: &Path) -> Result<bool, String> {
        let path = store.join(self.path.basename());
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                store::verify(&path, &self.to_info())?;
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.to_string()),
        }
    }
}

pub fn key(encoded: &str) -> Result<VerifyingKey, String> {
    let bytes: [u8; 32] = BASE64_STANDARD
        .decode(encoded)
        .map_err(|_| "invalid public key encoding")?
        .try_into()
        .map_err(|_| "invalid public key size")?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| "invalid Ed25519 public key".into())
}

pub fn verify(key: &VerifyingKey, encoded: &str, message: &[u8]) -> Result<(), String> {
    let bytes = BASE64_STANDARD
        .decode(encoded)
        .map_err(|_| "invalid signature encoding")?;
    let signature = Signature::from_slice(&bytes).map_err(|_| "invalid signature size")?;
    key.verify_strict(message, &signature)
        .map_err(|_| "invalid Ed25519 signature".into())
}

/// A narinfo verified against one trusted key: the object, the key's name and
/// the base64 signature that verified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signed {
    pub object: Object,
    pub key_name: String,
    pub signature: String,
}

/// Parse `text` as the narinfo of `path` and verify it against `keys` in order.
pub fn describe(
    text: &str,
    path: &StorePath,
    keys: &[(String, VerifyingKey)],
) -> Result<Signed, String> {
    keys.iter()
        .find_map(|(name, key)| {
            NarInfo::parse_signed(text, path, name, key)
                .ok()
                .map(|(info, signature)| Signed {
                    object: Object {
                        path: info.store_path,
                        references: info.references,
                        nar_hash: info.nar_hash,
                        nar_size: info.nar_size,
                    },
                    key_name: name.clone(),
                    signature,
                })
        })
        .ok_or_else(|| format!("invalid narinfo or untrusted signature: {path}"))
}

#[derive(Clone, Debug)]
pub struct Origin {
    base: Url,
    keys: Vec<(String, VerifyingKey)>,
    authorization: Option<String>,
}

impl Origin {
    pub fn new(
        base: Url,
        keys: Vec<(String, VerifyingKey)>,
        authorization: Option<String>,
    ) -> Self {
        Self {
            base,
            keys,
            authorization,
        }
    }

    pub fn keys(&self) -> &[(String, VerifyingKey)] {
        &self.keys
    }

    fn url(&self, object: &str) -> String {
        format!("{}/{}", self.base.as_str().trim_end_matches('/'), object)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Missing(String),
    Transport(String),
    Invalid(String),
}

struct CountingReader<R> {
    inner: R,
    count: std::rc::Rc<std::cell::Cell<u64>>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.set(self.count.get().saturating_add(n as u64));
        Ok(n)
    }
}

#[derive(Default)]
pub struct Cache(super::Cache);

impl Cache {
    fn get(&self, origin: &Origin, path: &str) -> Result<Option<impl Read + use<>>, Error> {
        let mut req = self
            .0
            .agent
            .get(origin.url(path))
            .header("Accept-Encoding", "identity");
        if let Some(authorization) = &origin.authorization {
            req = req.header("Authorization", authorization);
        }
        let response = req
            .call()
            .map_err(|_| Error::Transport("cache request failed".into()))?;
        match response.status().as_u16() {
            404 | 410 => return Ok(None),
            200 => (),
            300..=399 => return Err(Error::Invalid("cache redirects are not allowed".into())),
            status => return Err(Error::Transport(format!("cache HTTP status {status}"))),
        }
        if response.headers().contains_key("Content-Encoding") {
            return Err(Error::Invalid("unexpected cache Content-Encoding".into()));
        }
        Ok(Some(response.into_body().into_reader()))
    }

    /// Fetch the narinfo text of `path` from `origin`, or `None` when the
    /// origin does not have it.
    pub fn narinfo(
        &self,
        origin: &Origin,
        path: &StorePath,
        limits: Limits,
    ) -> Result<Option<String>, Error> {
        let Some(result) = self.get(origin, &path.narinfo_path())? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        result
            .take((limits.narinfo_bytes as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|_| Error::Transport("cannot read narinfo".into()))?;
        if bytes.len() > limits.narinfo_bytes {
            return Err(Error::Invalid("narinfo exceeds size limit".into()));
        }
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| Error::Invalid("narinfo is not UTF-8".into()))
    }

    fn lookup(
        &self,
        origin: &Origin,
        object: &Object,
        limits: Limits,
    ) -> Result<Option<NarInfo>, Error> {
        let Some(text) = self.narinfo(origin, &object.path, limits)? else {
            return Ok(None);
        };
        let info = origin
            .keys
            .iter()
            .find_map(|(name, key)| NarInfo::parse_keyed(&text, &object.path, name, key).ok())
            .ok_or_else(|| Error::Invalid("invalid narinfo or untrusted signature".into()))?;
        if !object.matches(&info) {
            return Err(Error::Invalid(
                "narinfo differs from the signed lock".into(),
            ));
        }
        Ok(Some(info))
    }

    pub fn available(
        &self,
        object: &Object,
        origins: &[Origin],
        limits: Limits,
    ) -> Result<(), Error> {
        self.probe(object, origins, limits, false)
    }

    pub fn archive_available(
        &self,
        object: &Object,
        origins: &[Origin],
        limits: Limits,
    ) -> Result<(), Error> {
        self.probe(object, origins, limits, true)
    }

    fn probe(
        &self,
        object: &Object,
        origins: &[Origin],
        limits: Limits,
        archive: bool,
    ) -> Result<(), Error> {
        let mut failures = Failures::default();
        for origin in origins {
            let available = self
                .lookup(origin, object, limits)
                .and_then(|info| match info {
                    Some(info) if archive => self.get(origin, &info.url).map(|body| body.is_some()),
                    Some(_) => Ok(true),
                    None => Ok(false),
                });
            match available {
                Ok(true) => return Ok(()),
                Ok(false) => (),
                Err(error) => failures.note(error),
            }
        }
        Err(failures.conclude(object))
    }

    /// Installs `object` into `store_path` from the first origin that serves it
    /// intact. An installed path that vug owns but that no longer matches the
    /// signed NarHash is replaced; any other mismatching path is an error.
    pub fn realize(
        &self,
        object: &Object,
        origins: &[Origin],
        store_path: &Path,
        limits: Limits,
        budget: &mut u64,
    ) -> Result<(), Error> {
        match object.local(store_path) {
            Ok(true) => return Ok(()),
            Ok(false) => (),
            Err(_) if store::is_owned(store_path, &object.path) => (),
            Err(message) => return Err(Error::Invalid(message)),
        }
        let mut failures = Failures::default();
        for origin in origins {
            match self.realize_from(origin, object, store_path, limits, budget) {
                Ok(true) => return Ok(()),
                Ok(false) => (),
                Err(error) => failures.note(error),
            }
        }
        Err(failures.conclude(object))
    }

    /// Whether `origin` has the object, after installing it.
    fn realize_from(
        &self,
        origin: &Origin,
        object: &Object,
        store_path: &Path,
        limits: Limits,
        budget: &mut u64,
    ) -> Result<bool, Error> {
        let Some(info) = self.lookup(origin, object, limits)? else {
            return Ok(false);
        };
        let maximum = limits.file_bytes.min(*budget);
        if maximum == 0 || info.file_size.unwrap_or(maximum) > maximum {
            return Err(Error::Invalid(
                "compressed NAR exceeds transfer limit".into(),
            ));
        }
        let Some(response) = self.get(origin, &info.url)? else {
            return Ok(false);
        };
        let transferred = std::rc::Rc::new(std::cell::Cell::new(0u64));
        let reader = CountingReader {
            inner: response,
            count: std::rc::Rc::clone(&transferred),
        };
        let cell = std::cell::RefCell::new(Some(reader));
        let mut object_limits = limits;
        object_limits.total_file_bytes = maximum;
        let closure = Closure {
            entries: vec![info],
            limits: object_limits,
        };
        let result = store::realize_typed(&closure, store_path, |_| {
            cell.borrow_mut()
                .take()
                .ok_or_else(|| "cache response already consumed".into())
        });
        // A failed transfer counts against the budget as well.
        *budget = budget.saturating_sub(transferred.get());
        result.map(|()| true).map_err(|error| match error {
            FetchError::Invalid(message) => Error::Invalid(message),
            FetchError::Transport(message) => Error::Transport(message),
        })
    }
}

/// What kept each origin from serving an object. Corrupt data outranks an
/// unreachable origin, which outranks an origin without the object.
#[derive(Default)]
struct Failures {
    invalid: Option<String>,
    transport: Option<String>,
}

impl Failures {
    fn note(&mut self, error: Error) {
        match error {
            Error::Invalid(message) => self.invalid = Some(message),
            Error::Transport(message) => self.transport = Some(message),
            Error::Missing(_) => (),
        }
    }

    fn conclude(self, object: &Object) -> Error {
        self.invalid
            .map(Error::Invalid)
            .or(self.transport.map(Error::Transport))
            .unwrap_or_else(|| Error::Missing(object.path.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::TcpListener;

    use super::*;

    fn response(status: &str) -> (Origin, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let reply = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut request = std::io::BufReader::new(&stream);
            use std::io::BufRead as _;
            while let Ok(size) = request.read_line(&mut String::new()) {
                if size <= 2 {
                    break;
                }
            }
            stream.write_all(reply.as_bytes()).unwrap();
        });
        (
            Origin::new(
                Url::parse(&format!("http://{address}")).unwrap(),
                vec![],
                None,
            ),
            thread,
        )
    }

    #[test]
    fn all_origins_missing_is_distinct_from_any_unknown_origin() {
        let cache = Cache(super::super::Cache {
            agent: ureq::Agent::config_builder()
                .proxy(None)
                .http_status_as_error(false)
                .timeout_global(Some(std::time::Duration::from_secs(10)))
                .build()
                .into(),
        });
        let path = "/nix/store/11111111111111111111111111111111-demo";
        let object = Object {
            path: path.parse().unwrap(),
            references: BTreeSet::new(),
            nar_hash: String::new(),
            nar_size: 1,
        };
        for (first_status, expected) in [
            ("404 Not Found", Error::Missing(path.into())),
            (
                "503 Unavailable",
                Error::Transport("cache HTTP status 503".into()),
            ),
        ] {
            let (first, a) = response(first_status);
            let (second, b) = response("404 Not Found");
            assert_eq!(
                cache.available(&object, &[first, second], Limits::default()),
                Err(expected)
            );
            a.join().unwrap();
            b.join().unwrap();
        }
    }

    fn serve_map(
        routes: std::collections::BTreeMap<String, Vec<u8>>,
    ) -> (Url, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut reader = std::io::BufReader::new(&stream);
                use std::io::BufRead as _;
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let path = line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .trim_start_matches('/');
                while let Ok(n) = reader.read_line(&mut String::new()) {
                    if n <= 2 {
                        break;
                    }
                }
                if path == "__stop" {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    break;
                }
                match routes.get(path) {
                    Some(body) => {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(body);
                    }
                    None => {
                        let _ = stream.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                }
            }
        });
        (Url::parse(&format!("http://{address}")).unwrap(), thread)
    }

    fn make_nar_regular(contents: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for tok in [
            b"nix-archive-1".as_slice(),
            b"(",
            b"type",
            b"regular",
            b"contents",
            contents,
            b")",
        ] {
            out.extend((tok.len() as u64).to_le_bytes());
            out.extend(tok);
            out.resize(out.len().next_multiple_of(8), 0);
        }
        out
    }

    fn sign_narinfo_no_filesize(
        key: &ed25519_dalek::SigningKey,
        key_name: &str,
        path: &StorePath,
        url: &str,
        nar: &[u8],
    ) -> String {
        use ed25519_dalek::Signer as _;
        use sha2::{Digest as _, Sha256};
        let hash = super::super::nix_hash(&Sha256::digest(nar).into());
        let size = nar.len();
        let fingerprint = format!("1;{path};{hash};{size};");
        let sig = BASE64_STANDARD.encode(key.sign(fingerprint.as_bytes()).to_bytes());
        format!(
            "StorePath: {path}\nURL: {url}\nCompression: zstd\nNarHash: {hash}\nNarSize: {size}\nSig: {key_name}:{sig}\n"
        )
    }

    #[test]
    fn omitted_file_size_deducts_actual_transferred_bytes_and_hash_mismatch_is_invalid() {
        use sha2::{Digest as _, Sha256};

        let signing = ed25519_dalek::SigningKey::from_bytes(&[0x55; 32]);
        let key_name = "test-1";
        let mut routes = std::collections::BTreeMap::new();
        let mut objects = Vec::new();
        let mut total_compressed = 0u64;

        for i in 0..5u8 {
            let hash_part = format!("{i:0>32}");
            let path: StorePath = format!("/nix/store/{hash_part}-item{i}").parse().unwrap();
            let nar = make_nar_regular(&[b'a' + i; 16]);
            let compressed = zstd::encode_all(nar.as_slice(), 1).unwrap();
            total_compressed += compressed.len() as u64;
            let url = format!("nar/item{i}.nar.zst");
            let info = sign_narinfo_no_filesize(&signing, key_name, &path, &url, &nar);
            routes.insert(path.narinfo_path(), info.into_bytes());
            routes.insert(url, compressed);
            objects.push(Object {
                path,
                references: BTreeSet::new(),
                nar_hash: super::super::nix_hash(&Sha256::digest(&nar).into()),
                nar_size: nar.len() as u64,
            });
        }

        // Add one entry whose archive body is corrupted to verify Error::Invalid.
        let bad_path: StorePath = "/nix/store/99999999999999999999999999999999-bad"
            .parse()
            .unwrap();
        let bad_nar = make_nar_regular(b"expected");
        let wrong_nar = make_nar_regular(b"corrupted");
        let bad_compressed = zstd::encode_all(wrong_nar.as_slice(), 1).unwrap();
        let bad_url = "nar/bad.nar.zst".to_owned();
        let bad_info = sign_narinfo_no_filesize(&signing, key_name, &bad_path, &bad_url, &bad_nar);
        routes.insert(bad_path.narinfo_path(), bad_info.into_bytes());
        routes.insert(bad_url, bad_compressed);
        let bad_object = Object {
            path: bad_path,
            references: BTreeSet::new(),
            nar_hash: super::super::nix_hash(&Sha256::digest(&bad_nar).into()),
            nar_size: bad_nar.len() as u64,
        };

        let (base, thread) = serve_map(routes);
        let origin = Origin::new(
            base.clone(),
            vec![(key_name.into(), signing.verifying_key())],
            None,
        );
        let cache = Cache(super::super::Cache {
            agent: ureq::Agent::config_builder()
                .proxy(None)
                .http_status_as_error(false)
                .timeout_global(Some(std::time::Duration::from_secs(10)))
                .build()
                .into(),
        });
        let dir = tempfile::tempdir().unwrap();
        let store_path = dir.path().join("store");
        let limits = Limits {
            file_bytes: 1024,
            total_file_bytes: 1024,
            ..Limits::default()
        };
        let mut budget = total_compressed + 128;
        for object in &objects {
            cache
                .realize(
                    object,
                    std::slice::from_ref(&origin),
                    &store_path,
                    limits,
                    &mut budget,
                )
                .unwrap();
        }
        assert_eq!(budget, 128);

        let err = cache
            .realize(
                &bad_object,
                std::slice::from_ref(&origin),
                &store_path,
                limits,
                &mut budget,
            )
            .unwrap_err();
        assert!(
            matches!(err, Error::Invalid(_)),
            "expected Error::Invalid, got {err:?}"
        );

        let _ = cache.get(&origin, "__stop");
        thread.join().unwrap();
    }

    #[test]
    fn a_corrupt_mirror_falls_through_to_the_next_origin() {
        use sha2::{Digest as _, Sha256};

        let signing = ed25519_dalek::SigningKey::from_bytes(&[0x56; 32]);
        let path: StorePath = "/nix/store/11111111111111111111111111111111-demo"
            .parse()
            .unwrap();
        let nar = make_nar_regular(b"expected");
        let object = Object {
            path: path.clone(),
            references: BTreeSet::new(),
            nar_hash: super::super::nix_hash(&Sha256::digest(&nar).into()),
            nar_size: nar.len() as u64,
        };
        let archive = |body: &[u8]| zstd::encode_all(make_nar_regular(body).as_slice(), 1).unwrap();
        let info = sign_narinfo_no_filesize(&signing, "test-1", &path, "nar/a.nar.zst", &nar);
        let serve = |info: &str, body: Vec<u8>| {
            let (base, thread) = serve_map(std::collections::BTreeMap::from([
                (path.narinfo_path(), info.as_bytes().to_vec()),
                ("nar/a.nar.zst".to_owned(), body),
            ]));
            let keys = vec![("test-1".to_owned(), signing.verifying_key())];
            (Origin::new(base, keys, None), thread)
        };
        let (bad_nar, a) = serve(&info, archive(b"corrupt!"));
        let (bad_info, b) = serve("StorePath: nonsense\n", vec![]);
        let (good, c) = serve(&info, archive(b"expected"));
        let origins = [bad_nar, bad_info, good];
        let cache = Cache(super::super::Cache {
            agent: ureq::Agent::config_builder()
                .proxy(None)
                .http_status_as_error(false)
                .timeout_global(Some(std::time::Duration::from_secs(10)))
                .build()
                .into(),
        });
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let limits = Limits::default();

        assert_eq!(cache.available(&object, &origins[1..], limits), Ok(()));
        let mut budget = limits.total_file_bytes;
        let failed = cache.realize(&object, &origins[..2], &store, limits, &mut budget);
        assert!(matches!(failed, Err(Error::Invalid(_))), "{failed:?}");
        assert!(budget < limits.total_file_bytes);
        cache
            .realize(&object, &origins, &store, limits, &mut budget)
            .unwrap();
        assert_eq!(object.local(&store), Ok(true));

        // An owned path that no longer matches is fetched again.
        use std::os::unix::fs::PermissionsExt as _;
        let installed = store.join(path.basename());
        std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&installed, "damaged").unwrap();
        assert!(object.local(&store).is_err());
        cache
            .realize(&object, &origins, &store, limits, &mut budget)
            .unwrap();
        assert_eq!(std::fs::read(&installed).unwrap(), b"expected");

        for origin in &origins {
            let _ = cache.get(origin, "__stop");
        }
        for thread in [a, b, c] {
            thread.join().unwrap();
        }
    }
}
