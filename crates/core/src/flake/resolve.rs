//! Resolve a source without calling its outputs. The lock writer and
//! prefetch must agree on both the tree and its fetcher attributes.

use super::*;
use crate::api::{abs_pathbuf, cwd, flake_ref};
use crate::eval::EvalConfig;
use crate::fetch::git::git as run_git;
use crate::fetch::http;
use crate::source::{Attrs, Tree, str_attr};
use crate::store::path::StorePath;
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs;
use std::io::Write;

const POS: Pos = Pos::NONE;

fn error(e: impl Display) -> Box<EvalError> {
    EvalError::boxed(ErrorKind::Eval, e.to_string(), POS)
}

/// What only Nix does, so that classic mode falls back.
fn unsupported(e: impl Display) -> Box<EvalError> {
    EvalError::boxed(ErrorKind::Unsupported, e.to_string(), POS)
}

/// A source on this machine belongs to this user, or is in the store, which
/// nobody can change.
fn owned(path: &Path) -> EvalResult<()> {
    // Resolve `..` and links first, so that a path spelled `/nix/store/../..`
    // cannot borrow the store's trust for a directory outside it.
    let path = fs::canonicalize(path).map_err(|e| error(format!("{}: {e}", path.display())))?;
    let m = fs::metadata(&path).map_err(|e| error(format!("{}: {e}", path.display())))?;
    if !sys::fs::owned_by_me(&m) && !path.starts_with("/nix/store") {
        return Err(unsupported(format!(
            "'{}' is not owned by the current user",
            path.display()
        )));
    }
    Ok(())
}

fn prefetch_tree(ev: &mut Evaluator, arg: &str) -> EvalResult<Prefetched> {
    let mut p = flakeref::parse(arg).map_err(|e| eval_error(e, POS))?;
    if !p.fragment.is_empty() {
        return Err(error("flake prefetch takes a source without a fragment"));
    }
    if let Some(path) = str_attr(&p.input, "path") {
        let path = if p.bare && (path == "~" || path.starts_with("~/")) {
            let home = ev
                .session()
                .env
                .non_empty("HOME")
                .ok_or_else(|| error("$HOME is not set"))?;
            format!("{home}{}", &path[1..])
        } else {
            path.to_string()
        };
        let path = sys::fs::canonicalize(&abs_pathbuf(&path, &cwd())).map_err(error)?;
        owned(&path)?;
        if p.bare
            && let Some((scm, root)) = source::scm::detect(&path)
        {
            if p.dir.is_empty() {
                p.dir = path
                    .strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
            }
            p.input.remove("path");
            p.input
                .insert("type".into(), AttrVal::Str(scm.name().into()));
            let url = url::Url::from_file_path(root).map_err(|_| error("invalid checkout path"))?;
            p.input.insert("url".into(), AttrVal::Str(url.into()));
            for (k, v) in &mut p.input {
                if flakeref::is_git_flag(k)
                    && let AttrVal::Str(s) = v
                {
                    *v = AttrVal::Bool(s == "1");
                }
            }
        } else {
            let path = String::from_utf8_lossy(&sys::path_to_internal(&path)).into_owned();
            p.input.insert("path".into(), AttrVal::Str(path));
        }
    }
    if !p.dir.is_empty() {
        p.input.insert("dir".into(), AttrVal::Str(p.dir));
    }
    let tree = resolve(ev, p.input.clone(), true)?;
    let hash = str_attr(&tree.attrs, "narHash").map(str::to_owned);
    let store_path = tree.path.to_full_string();
    let json = json!({
        "original": p.input, "locked": tree.attrs,
        "hash": hash, "storePath": store_path
    });
    Ok(Prefetched {
        json,
        path: tree.path,
    })
}

/// A prefetched tree: its JSON result and the store path it names.
pub struct Prefetched {
    pub json: Json,
    pub path: StorePath,
}

pub fn prefetch(ev: &mut Evaluator, arg: &str) -> EvalResult<Json> {
    Ok(prefetch_info(ev, arg)?.json)
}

pub fn prefetch_info(ev: &mut Evaluator, arg: &str) -> EvalResult<Prefetched> {
    prefetch_tree(ev, arg)
}

fn resolve(ev: &mut Evaluator, mut a: Attrs, local: bool) -> EvalResult<Tree> {
    source::check_input_uri(ev, &a, POS)?;
    let dir = a.remove("dir");
    let ty = str_attr(&a, "type").unwrap_or("");
    let url = str_attr(&a, "url").unwrap_or("");
    let path = match ty {
        "path" => str_attr(&a, "path").map(str::to_string),
        "git" => fetch_git::local_git_path(url),
        "tarball" | "file" => http::local_path(url),
        _ => None,
    };
    if let Some(path) = &path {
        if !local || !path.starts_with('/') {
            return Err(unsupported(
                "a dependency cannot fetch an external local path",
            ));
        }
        owned(&sys::path_from_internal(path.as_bytes()))?;
    }
    let mut tree = match ty {
        "path" => {
            let path = path.ok_or_else(|| error("missing path"))?;
            let dir = sys::path_from_internal(path.as_bytes());
            let mut t = source::tree(ev, &SourceRef::Path(dir), POS)?;
            for (k, v) in &a {
                t.attrs.entry(k.clone()).or_insert_with(|| v.clone());
            }
            t
        }
        "git" => {
            let mut t = fetch_git::unhashed(ev, a.clone(), false, POS)?;
            if let Some((scm, root)) = &t.counter
                && let Some(rev) = t.rev()
            {
                let count = source::scm::rev_count(ev.trace(), *scm, root, rev).map_err(error)?;
                t.attrs.insert("revCount".into(), AttrVal::Int(count));
            }
            if !t.attrs.contains_key("ref")
                && let Some(path) = path
            {
                let root = sys::path_from_internal(path.as_bytes());
                let (ok, name) = run_git(&root, &["symbolic-ref", "-q", "HEAD"]);
                if ok {
                    t.attrs.insert("ref".into(), AttrVal::Str(name));
                }
            }
            if !a.contains_key("submodules") {
                t.attrs.remove("submodules");
            }
            for (k, v) in &a {
                t.attrs.entry(k.clone()).or_insert_with(|| v.clone());
            }
            t
        }
        "tarball" | "file" if !a.contains_key("narHash") => source::unlocked_url(ev, &a, POS)?,
        "github" | "gitlab" | "tarball" | "file" => {
            if matches!(ty, "github" | "gitlab") && !a.contains_key("rev") {
                let rev = source::resolve_ref(ev, &a, POS)?;
                a.remove("ref");
                a.insert("rev".into(), AttrVal::Str(rev));
            }
            source::locked_unchecked(ev, &a, POS)?
        }
        _ => {
            return Err(unsupported(format!(
                "flake input type '{ty}' is not supported"
            )));
        }
    };
    if let Some(h) = str_attr(&a, "narHash") {
        let expected = source::parse_nar_hash(h).map_err(error)?.to_sri();
        if str_attr(&tree.attrs, "narHash") != Some(&expected) {
            return Err(error(format!("NAR hash mismatch, expected '{expected}'")));
        }
    }
    if let Some(AttrVal::Str(dir)) = dir {
        tree.subdir.clone_from(&dir);
        tree.attrs.insert("dir".into(), AttrVal::Str(dir));
    }
    Ok(tree)
}

/// flake.cc:FlakeInput.
#[derive(Clone)]
struct Input {
    original: Option<Json>,
    follows: Option<Vec<String>>,
    flake: bool,
    overrides: Inputs,
}

type Inputs = BTreeMap<String, Input>;

impl Input {
    fn new(original: Option<Json>, follows: Option<Vec<String>>) -> Input {
        Input {
            original,
            follows,
            flake: true,
            overrides: Inputs::new(),
        }
    }
}

fn join(at: &[String], name: &str) -> Vec<String> {
    let mut at = at.to_vec();
    at.push(name.to_string());
    at
}

fn declarations(
    ev: &mut Evaluator,
    value: Word,
    dir: &[u8],
    prefix: &[String],
    depth: usize,
) -> EvalResult<Inputs> {
    if depth > 64 {
        return Err(error("too many nested input overrides"));
    }
    let mut inputs = Inputs::new();
    for a in ev.force_attrs(value, POS, "while reading inputs")?.iter() {
        let name = String::from_utf8_lossy(ev.interner.name(a.sym)).into_owned();
        if name == "self" {
            if depth == 0 {
                continue;
            }
            return Err(error("'self' input attribute not allowed"));
        }
        let decl = ev.force_attrs(a.cell.get(), POS, "while reading a flake input")?;
        let (want, sub) = input_decl(ev, decl, &name, dir, POS)?;
        let mut input = Input::new(None, None);
        match want {
            Declared::Follows(path) => input.follows = Some([prefix, &path].concat()),
            Declared::Ref(_, attrs) => input.original = Some(Json::Object(attrs)),
            Declared::Unknown => {
                if let Some(a) = decl.get(ev.sym(b"url")) {
                    let Value::Path(p) = ev.force(a.cell.get())?.view() else {
                        return Err(unsupported(format!(
                            "unsupported reference for input '{name}'"
                        )));
                    };
                    let rel = p
                        .path
                        .strip_prefix(dir)
                        .and_then(|p| p.strip_prefix(b"/"))
                        .ok_or_else(|| error("path literal must be below its flake"))?;
                    input.original =
                        Some(json!({"type":"path","path":str::from_utf8(rel).map_err(error)?}));
                } else if decl.get(ev.sym(b"type")).is_some() {
                    return Err(unsupported(format!("unsupported input '{name}'")));
                }
            }
        }
        if let Some(a) = decl.get(ev.sym(b"flake")) {
            input.flake = ev.force_bool(a.cell.get(), POS, "while reading flake")?;
        }
        if let Some(v) = sub {
            input.overrides = declarations(ev, v, dir, prefix, depth + 1)?;
        }
        inputs.insert(name, input);
    }
    Ok(inputs)
}

/// The flake whose `flake.nix` declares some inputs.
#[derive(Clone)]
struct Base {
    /// Its path in the input graph, empty for the root.
    at: Vec<String>,
    /// Its source tree and its directory in that. `None` for a pin whose
    /// inputs come from the lock, which is not fetched.
    tree: Option<(Vec<u8>, Vec<u8>)>,
}

/// A node of a lock that pins are copied from.
#[derive(Clone, Copy)]
struct Old<'a> {
    lock: &'a lock::Lock,
    key: &'a str,
    /// Where the root of `lock` is in the new graph: its `follows` and
    /// `parent` paths start there.
    prefix: &'a [String],
}

impl<'a> Old<'a> {
    fn node(self) -> &'a Json {
        &self.lock.json["nodes"][self.key]
    }

    fn child(self, name: &str) -> Option<Old<'a>> {
        let key = self.lock.child(self.key, name)?;
        Some(Old { key, ..self })
    }

    /// An input path of the lock as one of the new graph.
    fn path(self, path: &Json) -> Option<Vec<String>> {
        let path = path.as_array()?.iter().filter_map(Json::as_str);
        Some(
            (self.prefix.iter().cloned())
                .chain(path.map(str::to_owned))
                .collect(),
        )
    }
}

/// flake.cc:computeLocks, without the command line's overrides and updates.
struct Graph<'a> {
    fetch: &'a mut Evaluator,
    // Only the fetcher may access the local sources the caller named.
    read: Evaluator,
    /// The root flake's tree. Only what is in it may name local sources.
    top: Vec<u8>,
    nodes: BTreeMap<String, Json>,
    /// By input path; the outermost flake that sets one wins.
    overrides: BTreeMap<Vec<String>, (Input, Base)>,
    /// The references being locked, to stop at a cycle.
    parents: Vec<Json>,
}

fn within(ev: &Evaluator, root: &[u8], dir: &[u8]) -> EvalResult<Vec<u8>> {
    let dir = store_hooks::resolve_links(ev, dir, store_hooks::Follow::Full, POS)?;
    if dir != root && !dir.strip_prefix(root).is_some_and(|r| r.starts_with(b"/")) {
        return Err(error("flake directory escapes its source tree"));
    }
    Ok(dir)
}

impl Graph<'_> {
    /// What the `flake.nix` in `dir` declares, and the Git options in its
    /// `inputs.self`.
    fn declared(&mut self, dir: &[u8], at: &[String]) -> EvalResult<(Inputs, Attrs)> {
        let ev = &mut self.read;
        let value = ev.eval_file(&[dir, b"/flake.nix"].concat(), POS)?;
        let attrs = ev.force_attrs(value, POS, "while reading flake.nix")?;
        check_schema(ev, attrs)?;
        let mut inputs = Inputs::new();
        let mut options = Attrs::new();
        if let Some(a) = attrs.get(ev.sym(b"inputs")) {
            inputs = declarations(ev, a.cell.get(), dir, at, 0)?;
            let all = ev.force_attrs(a.cell.get(), POS, "while reading inputs")?;
            if let Some(a) = all.get(ev.sym(b"self")) {
                let own = ev.force_attrs(a.cell.get(), POS, "while reading 'inputs.self'")?;
                for a in own.iter() {
                    let name = String::from_utf8_lossy(ev.interner.name(a.sym)).into_owned();
                    if !["submodules", "lfs"].contains(&name.as_str()) {
                        return Err(error(format!(
                            "flake 'self' attribute '{name}' is not supported"
                        )));
                    }
                    let on = ev.force_bool(a.cell.get(), POS, "while reading 'inputs.self'")?;
                    options.insert(name, AttrVal::Bool(on));
                }
            }
        }
        let outputs = attrs
            .get(ev.sym(b"outputs"))
            .ok_or_else(|| error("missing flake outputs"))?;
        let Value::Lambda(l) = ev.force(outputs.cell.get())?.view() else {
            return Err(error("flake outputs must be a function"));
        };
        if let ParamIr::Formals { formals, .. } = &l.lam.param {
            for f in formals.iter() {
                let name = String::from_utf8_lossy(ev.interner.name(f.sym));
                if name != "self" {
                    (inputs.entry(name.into_owned())).or_insert_with(|| Input::new(None, None));
                }
            }
        }
        Ok((inputs, options))
    }

    /// The lock a dependency brings along.
    fn own_lock(&self, dir: &[u8]) -> EvalResult<Option<lock::Lock>> {
        let path = [dir, b"/flake.lock"].concat();
        match store_hooks::stat(&self.read, &path, false) {
            Kind::Missing => Ok(None),
            Kind::Regular => {
                let bytes = store_hooks::resolve(&self.read, &path)
                    .read(&self.read, false)
                    .map_err(|(_, e)| error(e))?;
                lock::check(&bytes).map(Some).map_err(error)
            }
            _ => Err(error("expected a regular flake.lock")),
        }
    }

    fn add_overrides(&mut self, input: &Input, at: &[String], base: &Base) {
        for (name, over) in &input.overrides {
            let at = join(at, name);
            if over.original.is_some() || over.follows.is_some() {
                (self.overrides.entry(at.clone())).or_insert_with(|| (over.clone(), base.clone()));
            }
            self.add_overrides(over, &at, base);
        }
    }

    /// The inputs of the pin at `at` as the lock has them, so that it need not
    /// be fetched. `None` when its flake has to be read: a `follows` in the
    /// lock may come from an override that `flake.nix` no longer has.
    fn kept(&self, pin: Old, at: &[String], trusted: bool) -> Option<Inputs> {
        let mut inputs = Inputs::new();
        for (name, spec) in pin.node()["inputs"].as_object().into_iter().flatten() {
            let input = match pin.child(name) {
                Some(child) => Input {
                    flake: child.node()["flake"].as_bool().unwrap_or(true),
                    ..Input::new(Some(child.node()["original"].clone()), None)
                },
                None if !trusted && !self.overrides.contains_key(&join(at, name)) => return None,
                None => Input::new(None, pin.path(spec)),
            };
            inputs.insert(name.clone(), input);
        }
        Some(inputs)
    }

    /// Locks `inputs`, which `base` declares, and returns them as the
    /// `inputs` of its node.
    fn lock(&mut self, inputs: Inputs, base: &Base, old: Option<Old>) -> EvalResult<Json> {
        if base.at.len() > 64 {
            return Err(error("too many nested inputs"));
        }
        for (name, input) in &inputs {
            self.add_overrides(input, &join(&base.at, name), base);
        }
        let mut edges = json!({});
        for (name, own) in inputs {
            let at = join(&base.at, &name);
            // the flake an input is declared in says whether it is a flake
            let flake = own.flake;
            let (input, from) = match self.overrides.get(&at) {
                Some(over) => over.clone(),
                None => (own, base.clone()),
            };
            if let Some(path) = input.follows {
                edges[&name] = json!(path);
                continue;
            }
            let original = (input.original).unwrap_or_else(|| json!({"type":"indirect","id":name}));
            let relative = original["path"]
                .as_str()
                .filter(|p| original["type"] == "path" && !p.starts_with('/'));
            let parent = relative.map(|_| from.at.clone());
            let pin = old.and_then(|o| o.child(&name)).filter(|p| {
                let n = p.node();
                n["original"] == original
                    && n["flake"].as_bool().unwrap_or(true) == flake
                    && p.path(&n["parent"]) == parent
            });
            let id = (1..)
                .map(|i| match i {
                    1 => name.clone(),
                    i => format!("{name}_{i}"),
                })
                .find(|id| !self.nodes.contains_key(id))
                .expect("a free name");
            edges[&name] = json!(id);
            self.nodes.insert(id.clone(), Json::Null);

            let mut node = json!({"original": original});
            if !flake {
                node["flake"] = json!(false);
            }
            if let Some(parent) = &parent {
                node["parent"] = json!(parent);
            }
            let kept = pin.and_then(|p| Some((p, self.kept(p, &at, base.tree.is_none())?)));
            let children = if let Some((pin, inputs)) = kept {
                node["locked"] = pin.node()["locked"].clone();
                self.lock(inputs, &Base { at, tree: None }, Some(pin))?
            } else {
                let locked = pin.map(|p| &p.node()["locked"]);
                let mut fetched = None;
                let (root, dir) = if let Some(path) = relative {
                    node["locked"] = original.clone();
                    let Some((root, dir)) = &from.tree else {
                        return Err(error(format!("no source tree for input '{name}'")));
                    };
                    let sub = original["dir"].as_str().unwrap_or("");
                    let dir = [&dir[..], b"/", path.as_bytes(), b"/", sub.as_bytes()].concat();
                    (root.clone(), dir)
                } else {
                    let a: Attrs = serde_json::from_value(locked.unwrap_or(&original).clone())
                        .map_err(error)?;
                    let local = from
                        .tree
                        .as_ref()
                        .is_some_and(|(root, _)| *root == self.top);
                    let tree = resolve(self.fetch, a.clone(), local)?;
                    node["locked"] = locked.cloned().unwrap_or_else(|| json!(tree.attrs));
                    let at = store_dirs(&tree);
                    fetched = Some((a, tree, local));
                    at
                };
                let mut dir = within(&self.read, &root, &dir)?;
                if store_hooks::stat(&self.read, &dir, true) == Kind::Missing {
                    return Err(error(format!("missing relative input '{name}'")));
                }
                if !flake {
                    self.nodes.insert(id, node);
                    continue;
                }
                let (mut inputs, options) = self.declared(&dir, &at)?;
                let mut root = root;
                // flake.cc:applySelfAttrs
                if let Some((mut a, tree, local)) = fetched
                    && pin.is_none()
                    && str_attr(&a, "type") == Some("git")
                    && options.iter().any(|(k, v)| tree.attrs.get(k) != Some(v))
                {
                    a.extend(options);
                    if let Some(rev) = tree.rev() {
                        a.insert("rev".into(), AttrVal::Str(rev.to_string()));
                        if let Some(r) = tree.attrs.get("ref") {
                            a.insert("ref".into(), r.clone());
                        }
                    }
                    let tree = resolve(self.fetch, a, local)?;
                    node["locked"] = json!(tree.attrs);
                    (root, dir) = store_dirs(&tree);
                    dir = within(&self.read, &root, &dir)?;
                    inputs = self.declared(&dir, &at)?.0;
                }
                if relative.is_none() && self.parents.contains(&original) {
                    return Err(error(format!("circular import of flake input '{name}'")));
                }
                self.parents.push(original);
                let nested = match pin {
                    Some(_) => None,
                    None => self.own_lock(&dir)?,
                };
                let old = pin.or_else(|| {
                    let lock = nested.as_ref()?;
                    let key = lock.root.as_str();
                    Some(Old {
                        lock,
                        key,
                        prefix: &at,
                    })
                });
                let base = Base {
                    at: at.clone(),
                    tree: Some((root, dir)),
                };
                let children = self.lock(inputs, &base, old)?;
                self.parents.pop();
                children
            };
            if children != json!({}) {
                node["inputs"] = children;
            }
            self.nodes.insert(id, node);
        }
        Ok(edges)
    }
}

/// A tree's root and its flake's directory.
fn store_dirs(tree: &Tree) -> (Vec<u8>, Vec<u8>) {
    let store = tree.path.to_full_string();
    let root = sys::from_native(store.as_bytes()).into_owned();
    let dir = [&root[..], b"/", tree.subdir.as_bytes()].concat();
    (root, dir)
}

/// Write only after the new graph is complete and every follows path resolves.
pub fn write_lock(ev: &mut Evaluator, arg: &str) -> EvalResult<()> {
    let fr = flake_ref(arg, &cwd()).map_err(|e| eval_error(e, POS))?;
    if !fr.attr.is_empty() || matches!(fr.source, SourceRef::Commit { .. }) {
        return Err(error("flake lock needs a local working directory"));
    }
    owned(&fr.dir)?;
    owned(fr.source.local().unwrap())?;
    let path = fr.dir.join("flake.lock");
    let previous = match path.symlink_metadata() {
        Ok(m) if m.is_file() && sys::fs::owned_by_me(&m) => Some(fs::read(&path).map_err(error)?),
        Ok(_) => {
            return Err(error(
                "flake.lock must be a regular file owned by the current user",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(error(e)),
    };
    let old = previous
        .as_deref()
        .map(lock::check)
        .transpose()
        .map_err(error)?;
    let tree = source::tree(ev, &fr.source, POS)?;
    let (top, dir) = store_dirs(&tree);
    let mut read = EvalConfig::new()
        .pure(true)
        .restrict_eval(ev.restrict_eval())
        .allowed_uris(ev.allowed_uris().to_vec())
        .build();
    read.known = ev.known.clone();
    let mut graph = Graph {
        fetch: ev,
        read,
        top: top.clone(),
        nodes: BTreeMap::from([("root".into(), json!({}))]),
        overrides: BTreeMap::new(),
        parents: Vec::new(),
    };
    let dir = within(&graph.read, &top, &dir)?;
    let (inputs, _) = graph.declared(&dir, &[])?;
    let base = Base {
        at: Vec::new(),
        tree: Some((top, dir)),
    };
    let old_root = old.as_ref().map(|lock| Old {
        lock,
        key: &lock.root,
        prefix: &[],
    });
    let inputs = graph.lock(inputs, &base, old_root)?;
    if inputs != json!({}) {
        graph.nodes.get_mut("root").unwrap()["inputs"] = inputs;
    } else if old.is_none() {
        return Ok(());
    }
    // a Git working tree with changes has a hash, but nobody can fetch it
    for (name, node) in &graph.nodes {
        if node["locked"]["type"] == "git" && !node["locked"]["rev"].is_string() {
            return Err(error(format!(
                "not writing flake.lock: the Git tree of input '{name}' has uncommitted changes"
            )));
        }
    }
    let new = json!({"nodes":graph.nodes,"root":"root","version":7});
    if old.is_some_and(|l| l.json == new) {
        return Ok(());
    }
    let bytes = format!("{new:#}\n");
    lock::check(bytes.as_bytes()).map_err(error)?;
    let Some(previous) = previous else {
        // the umask gives a new file its mode
        return (fs::File::create_new(&path).map_err(error)?)
            .write_all(bytes.as_bytes())
            .map_err(error);
    };
    if fs::read(&path).map_err(error)? != previous {
        return Err(error("flake.lock changed while its inputs were resolved"));
    }
    let mode = fs::metadata(&path).map_err(error)?.permissions();
    sys::tmp::replace(&path, |f| {
        f.write_all(bytes.as_bytes())?;
        f.set_permissions(mode)
    })
    .map_err(error)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_store_path_cannot_climb_out_of_the_store() {
        if !Path::new("/nix/store").is_dir() || sys::fs::owned_by_me(&fs::metadata("/").unwrap()) {
            return;
        }
        let e = owned(Path::new("/nix/store/../../..")).unwrap_err();
        assert!(e.msg.contains("not owned by the current user"), "{}", e.msg);
    }
}
