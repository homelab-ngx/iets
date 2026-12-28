//! `iets store query`: what a store knows about a path
//! (docs/reference/commands.md).

use crate::api::store::{Store, StorePath};
use crate::cli::{help, render};
use crate::error::{Error, Result};
use crate::log;

pub const HELP: &str = "\
usage: iets store query --deriver PATH...
       iets store query --requisites [--include-outputs] PATH...

Ask the store about each PATH, a /nix/store/HASH-NAME, and print store paths,
one per line ('iets help commands').

  --deriver             the derivation that built each PATH
  --requisites          each PATH and everything it refers to, sorted
  --include-outputs     with --requisites: also the outputs in the store of
                        each derivation among them, and what those refer to
  --builder URL         the store to ask: daemon (default), unix:///path or
                        ssh-ng://[user@]host
  --log-format F        internal-json: stderr as Nix JSON records
";

#[derive(Clone, Copy, PartialEq)]
enum Query {
    Deriver,
    Requisites,
}

pub fn main(argv: &[String]) -> i32 {
    match argv.first().map(String::as_str) {
        Some("query") => {}
        w => help::unknown_subcommand(w, &["query"]),
    }
    let mut query = None;
    let mut include_outputs = false;
    let mut url = "daemon".to_string();
    let mut paths = Vec::new();
    let mut ask = |q| {
        if query.replace(q).is_some_and(|old| old != q) {
            help::arg_error("--deriver and --requisites cannot be combined")
        }
    };
    help::each_arg(&argv[1..], |s, next| match s {
        "--deriver" => ask(Query::Deriver),
        "--requisites" => ask(Query::Requisites),
        "--include-outputs" => include_outputs = true,
        "--builder" => url = next(),
        "--log-format" => log::set_format(&next()).unwrap_or_else(|e| help::arg_error(e)),
        _ if s.starts_with('-') => help::unknown_flag(s),
        _ => match StorePath::parse(s.trim_end_matches('/')) {
            Ok(p) => paths.push(p),
            Err(e) => help::arg_error(e.0),
        },
    });
    let Some(query) = query else {
        help::arg_error("store query needs --deriver or --requisites")
    };
    if include_outputs && query != Query::Requisites {
        help::arg_error("--include-outputs needs --requisites")
    }
    if paths.is_empty() {
        help::arg_error("store query needs a store PATH")
    }
    match run(query, include_outputs, &url, paths) {
        Ok(out) => {
            render::bytes(out.as_bytes());
            0
        }
        Err(e) => e.report(),
    }
}

/// Every answer, or an error and no answer.
fn run(query: Query, include_outputs: bool, url: &str, paths: Vec<StorePath>) -> Result<String> {
    let mut store = Store::open(url)?;
    let mut out = String::new();
    match query {
        Query::Deriver => {
            for p in &paths {
                let Some(drv) = store.deriver(p)? else {
                    return Err(Error::Store(format!("the store has no deriver for '{p}'")));
                };
                out.push_str(&format!("{drv}\n"));
            }
        }
        Query::Requisites => {
            for p in store.requisites(paths, include_outputs)? {
                out.push_str(&format!("{p}\n"));
            }
        }
    }
    Ok(out)
}
