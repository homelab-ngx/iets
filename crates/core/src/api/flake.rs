//! Flakes, as an operation. A reference is parsed, its lock is read, its
//! tree is resolved and its outputs are evaluated; `crate::flake` is private
//! and nothing above this line reaches into it (docs/explanation/plumbing-and-porcelain.md).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::builtins::{fetch, text};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::eval::{EvalConfig, EvalResult, Evaluator, Pos};
use crate::flake::flakeref;
use crate::flake::read_flake_tree;
use crate::source::{self, AttrVal, Attrs, Lock, SourceRef, lock};
use crate::store::path::StorePath;
use crate::sys;

pub use crate::flake::FlakeRef;
pub use crate::flake::flakeref::has_scheme;
pub use crate::source::Tree;

#[doc(inline)]
pub use crate::flake::{
    Prefetched, is_flake_ref, parse_attr_path, prefetch, prefetch_info, select, write_lock,
};

/// The URL form of an input attribute set, as `nix flake prefetch` prints it.
pub fn input_url(attrs: &Value) -> Result<String> {
    let obj = attrs
        .as_object()
        .ok_or_else(|| Error::Flake("input attributes are not an object".into()))?;
    let mut a = Attrs::new();
    for (k, v) in obj {
        let v = match v {
            Value::String(s) => AttrVal::Str(s.clone()),
            Value::Bool(b) => AttrVal::Bool(*b),
            Value::Number(n) => AttrVal::Int(n.as_u64().ok_or_else(|| {
                Error::Flake(format!(
                    "input attribute '{k}' is not a non-negative integer"
                ))
            })?),
            _ => {
                return Err(Error::Flake(format!(
                    "input attribute '{k}' has a bad type"
                )));
            }
        };
        a.insert(k.clone(), v);
    }
    flakeref::attrs_to_string(a)
}

/// The evaluator for [`prefetch`] and [`write_lock`]: impure, as a moving
/// reference has no hash yet, with the restrictions of `cfg`.
pub fn fetcher(cfg: &Config) -> Evaluator {
    EvalConfig::new()
        .pure(false)
        .restrict_eval(cfg.restrict_eval())
        .allowed_uris(cfg.allowed_uris())
        .build()
}

/// The flake's outputs, with the reference's attribute path selected from
/// them. The lock is read, the inputs are fetched and `call-flake.nix` runs.
#[doc(inline)]
pub use crate::flake::eval_flake as outputs;

/// A local path as a URL carries it: `/C:/x` for a Windows drive.
fn url_path(p: &Path) -> String {
    String::from_utf8_lossy(&sys::path_to_internal(p)).into_owned()
}

/// flakeref.cc:FlakeRef::to_string for the references iets parses: how a
/// local flake names itself in a message.
pub fn url(fr: &FlakeRef) -> String {
    match &fr.source {
        SourceRef::Tracked { scm, root, subdir } => {
            let dir = match subdir.as_str() {
                "" => String::new(),
                d => format!("?dir={d}"),
            };
            format!("{}+file://{}{dir}", scm.name(), url_path(root))
        }
        SourceRef::Submodules { root, subdir } => {
            let dir = match subdir.as_str() {
                "" => String::new(),
                d => format!("&dir={d}"),
            };
            format!("git+file://{}?submodules=1{dir}", url_path(root))
        }
        _ => format!("path:{}", fr.dir.display()),
    }
}

/// The tree a reference names, copied or fetched if it is not here yet.
pub fn tree(ev: &mut Evaluator, r: &SourceRef) -> EvalResult<Tree> {
    source::tree(ev, r, Pos::NONE)
}

/// What a flake names before anything is evaluated: the directory, where its
/// own tree comes from, and what its `flake.lock` locked.
pub struct Info {
    pub dir: PathBuf,
    pub source: SourceRef,
    pub lock: Lock,
}

/// Reads `FLAKEREF/flake.lock` and checks it. Nothing is fetched and
/// nothing is evaluated.
pub fn info(fr: &FlakeRef) -> Result<Info> {
    let lock = fs::read(fr.dir.join("flake.lock"))
        .map_err(|e| e.to_string())
        .and_then(|b| lock::check(&b).map_err(|e| e.to_string()))
        .map_err(|why| Error::Flake(format!("flake.lock: {why}")))?;
    Ok(Info {
        dir: fr.dir.clone(),
        source: fr.source.clone(),
        lock,
    })
}

impl Info {
    /// Every locked input the lock reaches, with the name the lock gives it.
    /// A `path` input is left out: it is read in place, and a relative one
    /// is the root's own tree.
    pub fn inputs(&self) -> Result<Vec<(String, SourceRef)>> {
        let mut out = Vec::new();
        for (name, locked) in self.lock.reached_inputs() {
            let mut attrs: Attrs = locked
                .iter()
                .filter_map(|(k, v)| {
                    let v = match v {
                        serde_json::Value::String(s) => AttrVal::Str(s.clone()),
                        serde_json::Value::Bool(b) => AttrVal::Bool(*b),
                        v => AttrVal::Int(v.as_u64()?),
                    };
                    Some((k.clone(), v))
                })
                .collect();
            match (locked["type"].as_str(), locked["narHash"].as_str()) {
                (Some("path"), _) => {}
                (Some("github" | "gitlab" | "sourcehut" | "tarball" | "file" | "git"), Some(h)) => {
                    let h = source::parse_nar_hash(h)
                        .map_err(|e| Error::Flake(format!("input '{name}': {e}")))?;
                    attrs.insert("narHash".into(), AttrVal::Str(h.to_sri()));
                    out.push((name.to_string(), SourceRef::Locked(attrs)));
                }
                (t, _) => return Err(Error::Flake(format!("input '{name}' of type {t:?}"))),
            }
        }
        Ok(out)
    }
}

/// Inspect a locked flake without calling its outputs or fetching its inputs.
pub fn metadata(ev: &mut Evaluator, fr: &FlakeRef) -> Result<Value> {
    let tree = tree(ev, &fr.source)?;
    let flake = read_flake_tree(ev, fr, tree, true, true)?;
    let mut locked = source::attrs_json(&flake.root.attrs);
    locked["__final"] = json!(true);
    if !flake.root.subdir.is_empty() {
        locked["dir"] = json!(flake.root.subdir);
    }
    let mut out = json!({
        "path": flake.root.path.to_full_string(),
        "lastModified": locked["lastModified"],
        "locked": locked,
        "locks": flake.lock.json,
    });
    if let Some(rev) = flake.root.rev() {
        out["revision"] = json!(rev);
    }
    if let Some(d) = flake.attrs.get(ev.sym(b"description")) {
        let s =
            ev.force_string_no_ctx(d.cell.get(), d.pos, "while reading the flake description")?;
        out["description"] = json!(String::from_utf8_lossy(s));
    }
    Ok(out)
}

/// Fetch the sources in the lock, retaining input names (not node IDs).
/// The caller registers the returned paths before printing the archive.
pub fn archive(ev: &mut Evaluator, fr: &FlakeRef) -> Result<(Value, Vec<StorePath>)> {
    let tree = tree(ev, &fr.source)?;
    let flake = read_flake_tree(ev, fr, tree, true, true)?;
    let mut paths = vec![flake.root.path];
    let mut active = HashSet::new();
    let mut memo = HashMap::new();
    let result = archive_node(
        ev,
        &flake.lock,
        &flake.lock.root,
        &mut paths,
        &mut active,
        &mut memo,
        0,
    )?;
    Ok((result, paths))
}

fn archive_node<'a>(
    ev: &mut Evaluator,
    lock: &'a Lock,
    key: &'a str,
    paths: &mut Vec<StorePath>,
    active: &mut HashSet<&'a str>,
    memo: &mut HashMap<&'a str, Value>,
    depth: usize,
) -> Result<Value> {
    if depth > 128 {
        return Err(Error::Flake(format!("deeply nested node '{key}'")));
    }
    if let Some(out) = memo.get(key) {
        return Ok(out.clone());
    }
    if !active.insert(key) {
        return Err(Error::Flake(format!("follow cycle at node '{key}'")));
    }
    let built = (|| -> Result<Value> {
        let node = &lock.json["nodes"][key];
        let mut out = json!({"inputs": {}});
        let locked = &node["locked"];
        if key == lock.root {
            out["path"] = json!(paths[0].to_full_string());
        } else if !(locked["type"] == "path"
            && locked["path"].as_str().is_some_and(|p| !p.starts_with('/')))
        {
            // As in call-flake.nix, dir selects a subdirectory after the fetch.
            let mut attrs = locked.clone();
            if let Some(m) = attrs.as_object_mut() {
                m.remove("dir");
            }
            let raw = ev.mk_string(attrs.to_string().as_bytes());
            let input = text::json::from_json(ev, &[raw], Pos::NONE)?;
            let tree = fetch::fetch_tree_source(ev, input, Pos::NONE)?;
            out["path"] = json!(tree.path.to_full_string());
            paths.push(tree.path);
        }
        if let Some(inputs) = node["inputs"].as_object() {
            for (name, spec) in inputs {
                // A follows array points to a source already archived elsewhere.
                if let Some(child) = spec.as_str() {
                    out["inputs"][name] =
                        archive_node(ev, lock, child, paths, active, memo, depth + 1)?;
                }
            }
        }
        Ok(out)
    })();
    active.remove(key);
    let out = built?;
    memo.insert(key, out.clone());
    Ok(out)
}
