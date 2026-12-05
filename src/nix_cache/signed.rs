use std::collections::BTreeSet;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

use url::Url;

use super::{
    BASE64_STANDARD, Closure, Engine, Limits, NarInfo, Signature, StorePath, VerifyingKey, store,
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
        let mut transport = None;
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
                Err(Error::Transport(message)) => transport = Some(message),
                Err(e) => return Err(e),
            }
        }
        Err(transport.map_or_else(|| Error::Missing(object.path.to_string()), Error::Transport))
    }

    pub fn realize(
        &self,
        object: &Object,
        origins: &[Origin],
        store_path: &Path,
        limits: Limits,
        budget: &mut u64,
    ) -> Result<(), Error> {
        if object.local(store_path).map_err(Error::Invalid)? {
            return Ok(());
        }
        let mut transport = None;
        for origin in origins {
            let info = match self.lookup(origin, object, limits) {
                Ok(Some(info)) => info,
                Ok(None) => continue,
                Err(Error::Transport(message)) => {
                    transport = Some(message);
                    continue;
                }
                Err(e) => return Err(e),
            };
            let maximum = limits.file_bytes.min(*budget);
            let expected = info.file_size.unwrap_or(maximum);
            if maximum == 0 || expected > maximum {
                return Err(Error::Invalid(
                    "compressed NAR exceeds transfer limit".into(),
                ));
            }
            let response = match self.get(origin, &info.url) {
                Ok(Some(response)) => response,
                Ok(None) => continue,
                Err(Error::Transport(message)) => {
                    transport = Some(message);
                    continue;
                }
                Err(e) => return Err(e),
            };
            let cell = std::cell::RefCell::new(Some(response));
            let mut object_limits = limits;
            object_limits.total_file_bytes = maximum;
            let closure = Closure {
                entries: vec![info],
                limits: object_limits,
            };
            store::realize(&closure, store_path, |_| {
                cell.borrow_mut()
                    .take()
                    .ok_or_else(|| "cache response already consumed".into())
            })
            .map_err(Error::Transport)?;
            *budget -= expected;
            return Ok(());
        }
        Err(transport.map_or_else(|| Error::Missing(object.path.to_string()), Error::Transport))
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
}
