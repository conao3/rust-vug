use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use rustix::fs::{Mode, OFlags, open, openat};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use starlark::environment::{FrozenModule, Globals, Module};
use starlark::eval::{Evaluator, ReturnFileLoader};
use starlark::syntax::{AstModule, Dialect};
use starlark::values::{Value as StarValue, dict::DictRef, list::ListRef, structs::AllocStruct};

const FILE_BYTES: usize = 256 * 1024;
const MAX_MODULES: usize = 64;
const MAX_LOAD_DEPTH: usize = 16;
const MAX_CALL_DEPTH: usize = 64;
const MAX_HEAP: usize = 16 * 1024 * 1024;
const TOTAL_TICKS: u64 = 200_000;
const MAX_RESULT_DEPTH: usize = 48;
const MAX_RESULT_BYTES: usize = 4 * 1024 * 1024;
const DECLARATION_RESULT_BYTES: usize = 20 * 1024 * 1024;
const DECLARATION_HEAP: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Context {
    pub host: String,
    pub user: String,
    pub system: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Evaluation {
    pub value: Value,
    /// Root-relative paths and SHA-256 of the bytes read.
    pub modules: BTreeMap<PathBuf, String>,
}

pub fn digest(value: &impl Serialize) -> Result<String, String> {
    serde_json_canonicalizer::to_vec(value)
        .map(|bytes| sha256(&bytes))
        .map_err(|e| e.to_string())
}

pub fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn relative(value: &str) -> bool {
    !value.starts_with('/')
        && !value.contains([':', '\\', '\0', '\n', '\r'])
        && value
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

pub fn lowercase_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

pub fn identifier(value: &str) -> bool {
    value.len() <= 64
        && value.starts_with(|ch: char| ch.is_ascii_lowercase())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

pub fn read_beneath(root: &Path, path: &Path, limit: usize) -> Result<Vec<u8>, String> {
    let display = path.display();
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut dir =
        open(root, flags, Mode::empty()).map_err(|e| format!("{}: {e}", root.display()))?;
    let path = path
        .to_str()
        .filter(|s| relative(s))
        .ok_or_else(|| format!("invalid path: {display}"))?;
    let mut components = path.split('/').peekable();
    while let Some(component) = components.next() {
        if components.peek().is_some() {
            dir = openat(&dir, component, flags | OFlags::NOFOLLOW, Mode::empty())
                .map_err(|e| format!("{display}: {e}"))?;
        } else {
            let fd = openat(
                &dir,
                component,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(|e| format!("{display}: {e}"))?;
            let file = File::from(fd);
            if !file.metadata().map_err(|e| e.to_string())?.is_file() {
                return Err(format!("{display}: expected a regular file"));
            }
            let mut bytes = Vec::new();
            file.take((limit + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|e| format!("{display}: {e}"))?;
            return if bytes.len() <= limit {
                Ok(bytes)
            } else {
                Err(format!("{display}: size limit exceeded"))
            };
        }
    }
    unreachable!()
}

pub fn declaration(path: &Path, context: &Context) -> Result<Evaluation, String> {
    let root = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let entry = path.file_name().ok_or("missing declaration filename")?;
    Session::new(root, None).evaluate(Path::new(entry), Entry::Configure(context))
}

pub fn record(
    root: &Path,
    package: &Path,
    path: &Path,
    symbol: &str,
) -> Result<Evaluation, String> {
    if !path.starts_with(package)
        || !package.starts_with("packages")
        || package.components().count() != 3
    {
        return Err("record must be under its package directory".into());
    }
    Session::new(root, Some(package)).evaluate(path, Entry::Export(symbol))
}

enum Entry<'a> {
    Configure(&'a Context),
    Export(&'a str),
    Helper,
}

struct Session<'a> {
    root: &'a Path,
    package: Option<&'a Path>,
    globals: Globals,
    sources: BTreeMap<PathBuf, String>,
    modules: BTreeMap<PathBuf, FrozenModule>,
    loading: BTreeSet<PathBuf>,
    ticks: u64,
}

impl<'a> Session<'a> {
    fn new(root: &'a Path, package: Option<&'a Path>) -> Self {
        Self {
            root,
            package,
            globals: Globals::standard(),
            sources: BTreeMap::new(),
            modules: BTreeMap::new(),
            loading: BTreeSet::new(),
            ticks: TOTAL_TICKS,
        }
    }

    fn evaluate(mut self, path: &Path, entry: Entry<'_>) -> Result<Evaluation, String> {
        let value = self.eval(path, entry)?.ok_or("missing evaluation result")?;
        Ok(Evaluation {
            value,
            modules: self.sources,
        })
    }

    fn load_path(&self, importer: &Path, name: &str) -> Result<PathBuf, String> {
        let invalid = || format!("{}: forbidden Starlark load: {name:?}", importer.display());
        if let Some(name) = name.strip_prefix("//lib/") {
            if self.package.is_none()
                || !relative(name)
                || name.contains('/')
                || !name.ends_with(".star")
            {
                return Err(invalid());
            }
            return Ok(Path::new("lib").join(name));
        }
        let name = name.strip_prefix("./").unwrap_or(name);
        if !relative(name) || !name.ends_with(".star") {
            return Err(invalid());
        }
        let path = importer.parent().unwrap().join(name);
        if let Some(package) = self.package {
            if importer.starts_with("lib") {
                if path.parent() != Some(Path::new("lib")) {
                    return Err(invalid());
                }
            } else if !path.starts_with(package) {
                return Err(invalid());
            }
        }
        Ok(path)
    }

    fn eval(&mut self, path: &Path, entry: Entry<'_>) -> Result<Option<Value>, String> {
        let name = path
            .to_str()
            .filter(|s| s.ends_with(".star"))
            .ok_or("expected a .star path")?;
        if self.sources.len() >= MAX_MODULES || self.loading.len() >= MAX_LOAD_DEPTH {
            return Err("Starlark module limit exceeded".into());
        }
        if !self.loading.insert(path.to_owned()) {
            return Err(format!("cyclic Starlark load: {name}"));
        }
        let bytes = read_beneath(self.root, path, FILE_BYTES)?;
        self.sources.insert(path.to_owned(), sha256(&bytes));
        let source = String::from_utf8(bytes).map_err(|e| format!("{name}: {e}"))?;
        let ast = AstModule::parse(name, source, &Dialect::Standard).map_err(|e| e.to_string())?;
        let loads: Vec<_> = ast
            .loads()
            .iter()
            .map(|load| {
                Ok((
                    load.module_id.to_owned(),
                    self.load_path(path, load.module_id)?,
                ))
            })
            .collect::<Result<_, String>>()?;
        for (_, dependency) in &loads {
            if !self.modules.contains_key(dependency) {
                self.eval(dependency, Entry::Helper)?;
            }
        }

        let configure = matches!(entry, Entry::Configure(_));
        let max_heap = if self.package.is_none() {
            DECLARATION_HEAP
        } else {
            MAX_HEAP
        };
        let table: HashMap<_, _> = loads
            .iter()
            .map(|(id, path)| (id.as_str(), &self.modules[path]))
            .collect();
        let loader = ReturnFileLoader { modules: &table };
        let (ticks, frozen, result) = Module::with_temp_heap(|module| {
            let mut eval = Evaluator::new(&module);
            eval.set_loader(&loader);
            eval.set_max_callstack_size(MAX_CALL_DEPTH)
                .map_err(|e| e.to_string())?;
            eval.set_max_heap_size(max_heap)
                .map_err(|e| e.to_string())?;
            eval.set_max_tick_count(self.ticks.max(1))
                .map_err(|e| e.to_string())?;
            eval.eval_module(ast, &self.globals)
                .map_err(|e| e.to_string())?;
            let data = match entry {
                Entry::Configure(context) => {
                    let function = module.get("configure").ok_or("missing configure(ctx)")?;
                    let context = module.heap().alloc(AllocStruct([
                        ("host", context.host.as_str()),
                        ("user", context.user.as_str()),
                        ("system", context.system.as_str()),
                    ]));
                    Some(
                        eval.eval_function(function, &[context], &[])
                            .map_err(|e| e.to_string())?,
                    )
                }
                Entry::Export(symbol) => Some(
                    module
                        .get(symbol)
                        .ok_or_else(|| format!("missing {symbol} dictionary"))?,
                ),
                Entry::Helper => None,
            };
            let ticks = eval.get_total_tick_count();
            if ticks > self.ticks || module.heap().allocated_bytes() > max_heap {
                return Err("Starlark evaluation resource limit exceeded".into());
            }
            let result = data
                .map(|value| {
                    if DictRef::from_value(value).is_none() {
                        return Err("expected a Starlark dictionary".into());
                    }
                    let (scope, mut remaining) = if configure {
                        (ResultScope::Declaration, DECLARATION_RESULT_BYTES)
                    } else {
                        (ResultScope::Strict, MAX_RESULT_BYTES)
                    };
                    pure_value(value, 0, &mut remaining, scope)
                })
                .transpose()?;
            drop(eval);
            let frozen = if matches!(entry, Entry::Helper) {
                Some(module.freeze().map_err(|e| format!("{e:?}"))?)
            } else {
                None
            };
            Ok::<_, String>((ticks, frozen, result))
        })?;
        self.ticks -= ticks;
        if let Some(module) = frozen {
            self.modules.insert(path.to_owned(), module);
        }
        self.loading.remove(path);
        Ok(result)
    }
}

#[derive(Clone, Copy)]
enum ResultScope {
    Strict,
    Declaration,
    Dotfiles,
    Dotfile,
    Data,
    Text,
}

impl ResultScope {
    fn child(self, key: &str) -> Self {
        match (self, key) {
            (Self::Declaration, "dotfiles") => Self::Dotfiles,
            (Self::Dotfiles, _) => Self::Dotfile,
            (Self::Dotfile, "data") | (Self::Data, _) => Self::Data,
            (Self::Dotfile, "text") => Self::Text,
            _ => Self::Strict,
        }
    }
}

fn pure_value(
    value: StarValue<'_>,
    depth: usize,
    remaining: &mut usize,
    scope: ResultScope,
) -> Result<Value, String> {
    fn charge(remaining: &mut usize, size: usize) -> Result<(), String> {
        *remaining = remaining
            .checked_sub(size)
            .ok_or("Starlark result size limit exceeded")?;
        Ok(())
    }
    fn string(s: &str, remaining: &mut usize, multiline: bool) -> Result<String, String> {
        if !multiline && s.contains(['\0', '\n', '\r']) {
            return Err("Starlark output strings may not contain NUL or newlines".into());
        }
        charge(remaining, s.len())?;
        Ok(s.to_owned())
    }
    if depth > MAX_RESULT_DEPTH {
        return Err("Starlark result depth limit exceeded".into());
    }
    charge(remaining, 32)?;
    let data = matches!(scope, ResultScope::Data);
    if let Some(s) = value.unpack_str() {
        Ok(Value::String(string(
            s,
            remaining,
            data || matches!(scope, ResultScope::Text),
        )?))
    } else if data && value.is_none() {
        Ok(Value::Null)
    } else if data && value.get_type() == "float" {
        value
            .to_str()
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .ok_or_else(|| "dotfile float must be finite".into())
    } else if let Some(b) = value.unpack_bool() {
        Ok(Value::Bool(b))
    } else if value.get_type() == "int" {
        let i = value
            .to_str()
            .parse::<i64>()
            .ok()
            .filter(|n| n.unsigned_abs() < (1 << 53))
            .ok_or("Starlark result integer must have absolute value below 2^53")?;
        Ok(Value::from(i))
    } else if let Some(list) = ListRef::from_value(value) {
        list.content()
            .iter()
            .map(|v| pure_value(*v, depth + 1, remaining, scope.child("")))
            .collect()
    } else if let Some(dict) = DictRef::from_value(value) {
        dict.iter()
            .map(|(k, v)| {
                let k = k
                    .unpack_str()
                    .ok_or("Starlark result dictionary keys must be strings")?;
                Ok((
                    string(k, remaining, data)?,
                    pure_value(v, depth + 1, remaining, scope.child(k))?,
                ))
            })
            .collect::<Result<Map<String, Value>, _>>()
            .map(Value::Object)
    } else {
        Err(format!(
            "unsupported Starlark result type: {}",
            value.get_type()
        ))
    }
}
