//! Resolve a source without calling its outputs. The lock writer and
//! prefetch must agree on both the tree and its fetcher attributes.

use super::*;
use crate::eval::EvalConfig;
use crate::source::{Attrs, Tree, str_attr};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;

const POS: Pos = Pos::NONE;

fn error(e: impl std::fmt::Display) -> Box<EvalError> {
    EvalError::boxed(ErrorKind::Eval, e.to_string(), POS)
}

fn owned(path: &Path) -> EvalResult<()> {
    let m = fs::metadata(path).map_err(|e| error(format!("{}: {e}", path.display())))?;
    if !sys::fs::owned_by_me(&m) {
        return Err(error(format!(
            "'{}' is not owned by the current user",
            path.display()
        )));
    }
    Ok(())
}

pub fn prefetch(ev: &mut Evaluator, arg: &str) -> EvalResult<Json> {
    let mut p = flakeref::parse(arg).map_err(error)?;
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
        let path = sys::fs::canonicalize(&crate::api::abs_pathbuf(&path, &crate::api::cwd()))
            .map_err(error)?;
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
            if p.input.get("submodules") == Some(&AttrVal::Str("1".into())) {
                p.input.insert("submodules".into(), AttrVal::Bool(true));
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
    Ok(json!({
        "original": p.input, "locked": tree.attrs,
        "hash": str_attr(&tree.attrs, "narHash"), "storePath": tree.path.to_full_string()
    }))
}

fn resolve(ev: &mut Evaluator, mut a: Attrs, local: bool) -> EvalResult<Tree> {
    source::check_input_uri(ev, &a, POS)?;
    let dir = a.remove("dir");
    let ty = str_attr(&a, "type").unwrap_or("");
    let url = str_attr(&a, "url").unwrap_or("");
    let path = match ty {
        "path" => str_attr(&a, "path").map(str::to_string),
        "git" => fetch_git::local_git_path(url),
        "tarball" | "file" => crate::fetch::http::local_path(url),
        _ => None,
    };
    if let Some(path) = &path {
        if !local || !path.starts_with('/') {
            return Err(error("a dependency cannot fetch an external local path"));
        }
        owned(&sys::path_from_internal(path.as_bytes()))?;
    }
    let mut tree = match ty {
        "path" => {
            let path = path.ok_or_else(|| error("missing path"))?;
            let dir = sys::path_from_internal(path.as_bytes());
            source::tree(ev, &SourceRef::Path(dir), POS)?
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
                let (ok, name) = crate::fetch::git::git(&root, &["symbolic-ref", "-q", "HEAD"]);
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
        "github" | "gitlab" | "tarball" | "file" => {
            if matches!(ty, "github" | "gitlab") && !a.contains_key("rev") {
                let rev = source::resolve_ref(ev, &a, POS)?;
                a.remove("ref");
                a.insert("rev".into(), AttrVal::Str(rev));
            }
            source::locked_unchecked(ev, &a, POS)?
        }
        _ => return Err(error(format!("unsupported flake input type '{ty}'"))),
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

#[derive(Default)]
struct Input {
    original: Option<Json>,
    follows: Option<Vec<String>>,
    flake: Option<bool>,
    overrides: Inputs,
}

type Inputs = BTreeMap<String, Input>;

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
            continue;
        }
        let decl = ev.force_attrs(a.cell.get(), POS, "while reading a flake input")?;
        let (want, sub) = input_decl(ev, decl, &name, POS)?;
        let mut input = Input::default();
        match want {
            Declared::Follows(path) => input.follows = Some([prefix, &path].concat()),
            Declared::Ref(_, attrs) => input.original = Some(Json::Object(attrs)),
            Declared::Unknown => {
                if let Some(a) = decl.get(ev.sym(b"url")) {
                    let Value::Path(p) = ev.force(a.cell.get())?.view() else {
                        return Err(error(format!("unsupported reference for input '{name}'")));
                    };
                    let rel = p
                        .path
                        .strip_prefix(dir)
                        .and_then(|p| p.strip_prefix(b"/"))
                        .ok_or_else(|| error("path literal must be below its flake"))?;
                    input.original =
                        Some(json!({"type":"path","path":str::from_utf8(rel).map_err(error)?}));
                } else if decl.get(ev.sym(b"type")).is_some() {
                    return Err(error(format!("invalid input '{name}'")));
                }
            }
        }
        if let Some(a) = decl.get(ev.sym(b"flake")) {
            input.flake = Some(ev.force_bool(a.cell.get(), POS, "while reading flake")?);
        }
        if let Some(v) = sub {
            input.overrides = declarations(ev, v, dir, prefix, depth + 1)?;
        }
        inputs.insert(name, input);
    }
    Ok(inputs)
}

struct Graph<'a> {
    fetch: &'a mut Evaluator,
    // Only the fetcher may access the local sources the caller named.
    read: Evaluator,
    nodes: BTreeMap<String, Json>,
}

fn within(ev: &Evaluator, root: &[u8], dir: &[u8]) -> EvalResult<Vec<u8>> {
    let dir = store_hooks::resolve_links(ev, dir, store_hooks::Follow::Full, POS)?;
    if dir != root && !dir.strip_prefix(root).is_some_and(|r| r.starts_with(b"/")) {
        return Err(error("flake directory escapes its source tree"));
    }
    Ok(dir)
}

impl Graph<'_> {
    fn inputs(
        &mut self,
        root: &[u8],
        dir: &[u8],
        prefix: &[String],
        old: Option<(&lock::Lock, &str)>,
        mut overrides: Inputs,
    ) -> EvalResult<Json> {
        if prefix.len() > 64 {
            return Err(error("flake input cycle or too many nested inputs"));
        }
        let ev = &mut self.read;
        let dir = within(ev, root, dir)?;
        let value = ev.eval_file(&[&dir[..], b"/flake.nix"].concat(), POS)?;
        let attrs = ev.force_attrs(value, POS, "while reading flake.nix")?;
        check_schema(ev, attrs)?;
        let mut inputs = match attrs.get(ev.sym(b"inputs")) {
            Some(a) => declarations(ev, a.cell.get(), &dir, prefix, 0)?,
            None => Inputs::new(),
        };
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
                    inputs.entry(name.into_owned()).or_default();
                }
            }
        }

        // A newly added dependency may already have pinned its own inputs.
        let nested;
        let old = if old.is_none() && !prefix.is_empty() {
            let path = [&dir[..], b"/flake.lock"].concat();
            match store_hooks::stat(ev, &path, false) {
                Kind::Missing => None,
                Kind::Regular => {
                    let bytes = store_hooks::resolve(ev, &path)
                        .read(ev, false)
                        .map_err(|(_, e)| error(e))?;
                    nested = lock::check(&bytes).map_err(error)?;
                    Some((&nested, nested.root.as_str()))
                }
                _ => return Err(error("expected a regular flake.lock")),
            }
        } else {
            old
        };

        let mut edges = json!({});
        for (name, mut input) in inputs {
            if let Some(mut over) = overrides.remove(&name) {
                if over.original.is_some() || over.follows.is_some() {
                    input.original = over.original;
                    input.follows = over.follows;
                }
                input.flake = over.flake.or(input.flake);
                input.overrides.append(&mut over.overrides);
            }
            if let Some(path) = input.follows {
                edges[&name] = json!(path);
                continue;
            }
            let original = input
                .original
                .unwrap_or_else(|| json!({"type":"indirect","id":name}));
            let flake = input.flake.unwrap_or(true);
            let pin = old
                .and_then(|(l, k)| Some((l, l.child(k, &name)?)))
                .filter(|(l, k)| {
                    let n = &l.json["nodes"][k];
                    n["original"] == original && n["flake"].as_bool().unwrap_or(true) == flake
                });
            let mut id = name.clone();
            for i in 2.. {
                if !self.nodes.contains_key(&id) {
                    break;
                }
                id = format!("{name}_{i}");
            }
            edges[&name] = json!(id);
            // An unchanged locked leaf needs no network access, even if its
            // tree has since been collected from the input store.
            if let Some((l, k)) = pin
                && input.overrides.is_empty()
                && l.json["nodes"][k]["inputs"].is_null()
                && l.json["nodes"][k]["parent"].is_null()
                && l.json["nodes"][k]["locked"]["narHash"].is_string()
            {
                self.nodes.insert(id, l.json["nodes"][k].clone());
                continue;
            }
            self.nodes.insert(id.clone(), Json::Null);
            let mut node = json!({"original": original});
            let path = original["path"]
                .as_str()
                .filter(|p| original["type"] == "path" && !p.starts_with('/'));
            let prefix_child = [prefix, std::slice::from_ref(&name)].concat();
            let children = if let Some(path) = path {
                node["parent"] = json!(prefix);
                node["locked"] = original.clone();
                let sub = original["dir"].as_str().unwrap_or("");
                let child = [&dir[..], b"/", path.as_bytes(), b"/", sub.as_bytes()].concat();
                let child = within(&self.read, root, &child)?;
                if store_hooks::stat(&self.read, &child, true) == Kind::Missing {
                    return Err(error(format!("missing relative input '{name}'")));
                }
                if flake {
                    self.inputs(root, &child, &prefix_child, pin, input.overrides)?
                } else {
                    json!({})
                }
            } else {
                let locked = pin.map(|(l, k)| &l.json["nodes"][k]["locked"]);
                let a =
                    serde_json::from_value(locked.unwrap_or(&original).clone()).map_err(error)?;
                let tree = resolve(self.fetch, a, prefix.is_empty())?;
                node["locked"] = locked.cloned().unwrap_or_else(|| json!(tree.attrs));
                if flake {
                    let store = tree.path.to_full_string();
                    let base = sys::from_native(store.as_bytes());
                    let child = [base.as_ref(), b"/", tree.subdir.as_bytes()].concat();
                    self.inputs(&base, &child, &prefix_child, pin, input.overrides)?
                } else {
                    json!({})
                }
            };
            if !flake {
                node["flake"] = json!(false);
            }
            if children != json!({}) {
                node["inputs"] = children;
            }
            self.nodes.insert(id, node);
        }
        Ok(edges)
    }
}

/// Write only after the new graph is complete and every follows path resolves.
pub fn write_lock(ev: &mut Evaluator, arg: &str) -> EvalResult<()> {
    let fr = crate::api::flake_ref(arg, &crate::api::cwd()).map_err(error)?;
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
    let store = tree.path.to_full_string();
    let base = sys::from_native(store.as_bytes());
    let dir = [base.as_ref(), b"/", tree.subdir.as_bytes()].concat();
    let mut read = EvalConfig::new().pure(true).build();
    read.known = ev.known.clone();
    let mut graph = Graph {
        fetch: ev,
        read,
        nodes: BTreeMap::from([("root".into(), json!({}))]),
    };
    let inputs = graph.inputs(
        &base,
        &dir,
        &[],
        old.as_ref().map(|l| (l, l.root.as_str())),
        Inputs::new(),
    )?;
    if inputs != json!({}) {
        graph.nodes.get_mut("root").unwrap()["inputs"] = inputs;
    } else if old.is_none() {
        return Ok(());
    }
    let new = json!({"nodes":graph.nodes,"root":"root","version":7});
    if old.is_some_and(|l| l.json == new) {
        return Ok(());
    }
    let bytes = format!("{new:#}\n");
    lock::check(bytes.as_bytes()).map_err(error)?;
    sys::tmp::replace(&path, |f| f.write_all(bytes.as_bytes())).map_err(error)
}
