//! `iets prefetch`: the hash of what a URL serves, or of what a fixed-output
//! derivation produces, on stdout (docs/reference/commands.md). It replaces nurl,
//! nix-prefetch and nix-prefetch-url for the common cases. Nothing is written
//! to a store and no file is edited: the hash is the whole answer. The
//! operation is `plumbing fetch`; what is here is the `--json` choice, plus
//! `iets flake prefetch` and `iets flake lock`, which resolve sources and
//! write a local flake's lock file.

use std::slice;

use serde_json::Value;

use crate::api::build;
use crate::api::flake;
use crate::cli::classic;
use crate::cli::{Error, ErrorKind, Evaluator, Pos, help, plumbing, render, report};
use crate::config::Config;
use crate::env::Env;
use crate::log;
use crate::session::{Session, exit};

pub const HELP: &str = "\
usage: iets prefetch [FLAGS] URL
       iets prefetch [FLAGS] (-E EXPR | FILE -A ATTR | FLAKEREF#ATTR)

Print the SRI hash of what URL serves, or the hash a fixed-output
derivation produces, so nothing has to be edited and built to learn it
('iets help commands'). Nothing is added to the store.

  --unpack              hash the NAR of the unpacked tarball (fetchzip)
  --hash-type ALGO      md5, sha1, sha256 (default) or sha512
  --json                print {\"hash\", \"url\"} or {\"hash\", \"drvPath\"}
";

pub fn cmd_prefetch(argv: &[String]) -> i32 {
    let mut json = false;
    let argv: Vec<String> = (argv.iter())
        .filter(|s| {
            let is = s.as_str() == "--json";
            json |= is;
            !is
        })
        .cloned()
        .collect();
    let (unpack, algo, rest) = plumbing::fetch_flags(&argv);
    plumbing::fetch(unpack, algo, rest, json)
}

/// `nix flake lock` with only the flags that `iets flake lock` has.
pub(super) fn classic_lock(argv: &[String]) -> bool {
    argv.split_first().is_some_and(|(sub, rest)| {
        sub == "lock" && rest.iter().all(|s| !s.starts_with('-') || s == "--refresh")
    })
}

/// `nix flake prefetch` with the flags classic mode implements.
pub(super) fn classic_prefetch(argv: &[String]) -> bool {
    let Some((sub, rest)) = argv.split_first() else {
        return false;
    };
    if sub != "prefetch" {
        return false;
    }
    let (mut options, mut arg) = (true, false);
    for s in rest {
        if options && s == "--" {
            options = false;
            continue;
        }
        if options && matches!(s.as_str(), "--json" | "--refresh") {
            continue;
        }
        if (options && s.starts_with('-')) || arg {
            return false;
        }
        arg = true;
    }
    true
}

pub fn flake(argv: &[String]) -> i32 {
    match run_flake(argv) {
        Ok(()) => 0,
        Err(b) => report(&b.0, &b.1),
    }
}

struct FlakeArgs<'a> {
    prefetch: bool,
    json: bool,
    refresh: bool,
    arg: &'a str,
}

fn parse_flake(argv: &[String]) -> FlakeArgs<'_> {
    let prefetch = match argv.first().map(String::as_str) {
        Some("prefetch") => true,
        Some("lock") => false,
        word => help::unknown_subcommand(word, &["prefetch", "lock", "metadata", "archive"]),
    };
    let (mut json, mut refresh, mut arg) = (false, false, None);
    let mut options = true;
    for s in &argv[1..] {
        if options && s == "--" {
            options = false;
            continue;
        }
        match s.as_str() {
            "--json" if options && prefetch => json = true,
            "--refresh" if options => refresh = true,
            "--help" | "-h" if options => help::help(Some("flake")),
            _ if options && s.starts_with('-') => help::unknown_flag(s),
            _ if arg.is_some() => help::arg_error(format!("unexpected argument '{s}'")),
            _ => arg = Some(s.as_str()),
        }
    }
    FlakeArgs {
        prefetch,
        json,
        refresh,
        arg: arg.unwrap_or("."),
    }
}

fn flake_config(refresh: bool) -> Config {
    let mut cfg = match Config::read(&[]) {
        Ok(c) => c,
        Err(e) => exit(e.report()),
    };
    if refresh {
        cfg.set("tarball-ttl", "0");
    }
    tokens(&mut cfg, &Session::current().env);
    cfg.announce();
    cfg
}

/// `iets flake`; the evaluator of an error describes its position.
pub(super) fn run_flake(argv: &[String]) -> Result<(), Box<(Evaluator, Box<Error>)>> {
    let cmd = parse_flake(argv);
    let cfg = flake_config(cmd.refresh);
    let mut ev = flake::fetcher(&cfg);
    let done = if cmd.prefetch {
        flake::prefetch(&mut ev, cmd.arg).map(|v| {
            if cmd.json {
                render::line(&v.to_string());
            } else {
                render::line(v["hash"].as_str().unwrap_or_default());
            }
        })
    } else {
        flake::write_lock(&mut ev, cmd.arg)
    };
    done.map_err(|e| Box::new((ev, e)))
}

/// `nix flake prefetch`: the source goes to the real store as Nix 2.36 writes it.
pub(super) fn run_classic_prefetch(argv: &[String]) -> Result<(), Box<(Evaluator, Box<Error>)>> {
    let cmd = parse_flake(argv);
    let cfg = flake_config(cmd.refresh);
    let mut ev = flake::fetcher(&cfg);
    let done = classic_prefetch_run(&mut ev, &cfg, &cmd);
    done.map_err(|e| Box::new((ev, e)))
}

fn classic_prefetch_run(
    ev: &mut Evaluator,
    cfg: &Config,
    cmd: &FlakeArgs<'_>,
) -> Result<(), Box<Error>> {
    let mut info = flake::prefetch_info(ev, cmd.arg)?;
    if info.json["original"].get("name").is_some() {
        return Err(Error::boxed(
            ErrorKind::Unsupported,
            "'name' in a flake reference is not supported",
            Pos::NONE,
        ));
    }
    locked_as_nix_2_36(&mut info.json);
    let options = build::Options::try_from(cfg)
        .map_err(|e| Error::boxed(ErrorKind::Io, e.to_string(), Pos::NONE))?;
    build::register_sources(ev, slice::from_ref(&info.path), &classic::local(), &options)
        .map_err(|e| Error::boxed(ErrorKind::Io, e.to_string(), Pos::NONE))?;
    if cmd.json {
        render::line(&info.json.to_string());
    } else {
        let locked = &info.json["locked"];
        let url = flake::input_url(locked)
            .map_err(|e| Error::boxed(ErrorKind::Eval, e.to_string(), Pos::NONE))?;
        let hash = info.json["hash"].as_str().unwrap_or_default();
        let store_path = info.json["storePath"].as_str().unwrap_or_default();
        log::line(&format!(
            "Downloaded '{url}' to '{store_path}' (hash '{hash}')."
        ));
    }
    Ok(())
}

/// Nix 2.36 keeps `narHash` in `locked` only when the scheme adds it or the
/// input names it; path, git and forge inputs leave it in the top-level hash.
fn locked_as_nix_2_36(json: &mut Value) {
    let original_has = json["original"]
        .as_object()
        .is_some_and(|o| o.contains_key("narHash"));
    let ty = json["locked"]["type"].as_str().map(str::to_owned);
    if matches!(
        ty.as_deref(),
        Some("path" | "git" | "github" | "gitlab" | "sourcehut")
    ) && !original_has
        && let Some(locked) = json["locked"].as_object_mut()
    {
        locked.remove("narHash");
    }
}

/// Tokens from the environment, for the one host that issued them: a CI job
/// of a self-hosted forge names its server. A configured host or repository
/// token takes precedence.
fn tokens(cfg: &mut Config, env: &Env) {
    for (servers, default, names, prefix) in [
        (
            &["GITHUB_SERVER_URL"][..],
            "github.com",
            ["GH_TOKEN", "GITHUB_TOKEN"],
            "",
        ),
        (
            &["GITLAB_HOST", "CI_SERVER_HOST"],
            "gitlab.com",
            ["GITLAB_TOKEN", "GL_TOKEN"],
            "PAT:",
        ),
    ] {
        let server = servers.iter().find_map(|k| env.non_empty(k));
        let host = server.as_deref().unwrap_or(default);
        let host = host.split_once("://").map_or(host, |(_, h)| h);
        let host = host.split('/').next().unwrap_or(host);
        if let Some(t) = names.iter().find_map(|k| env.non_empty(k))
            && !t.contains(char::is_whitespace)
            && !host.contains(|c: char| c.is_whitespace() || c == '=')
            && !(cfg.list("access-tokens").iter()).any(|e| e.starts_with(&format!("{host}=")))
        {
            cfg.set("extra-access-tokens", &format!("{host}={prefix}{t}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn classic_prefetch_accepts_only_its_flags_and_one_ref() {
        assert!(classic_prefetch(&args(&["prefetch"])));
        assert!(classic_prefetch(&args(&[
            "prefetch",
            "--json",
            "--refresh",
            "--",
            "path:.",
        ])));
        assert!(classic_prefetch(&args(&[
            "prefetch",
            "--refresh",
            "github:a/b"
        ])));
        for bad in [
            &["lock", "--json"][..],
            &["prefetch", "--out-link", "result", "path:."][..],
            &["prefetch", "--help"][..],
            &["prefetch", "path:.", "path:."][..],
        ] {
            assert!(!classic_prefetch(&args(bad)), "{bad:?}");
        }
    }

    #[test]
    fn locked_matches_nix_2_36_without_nar_hash_for_path_and_forge_inputs() {
        let mut path = json!({
            "original": {"type": "path", "path": "/x"},
            "locked": {"type": "path", "path": "/x", "lastModified": 1, "narHash": "sha256-x"},
        });
        locked_as_nix_2_36(&mut path);
        assert!(path["locked"].get("narHash").is_none());
        assert_eq!(path["locked"]["lastModified"], 1);

        let mut github = json!({
            "original": {"type": "github", "owner": "o", "repo": "r", "rev": "a"},
            "locked": {"type": "github", "owner": "o", "repo": "r", "rev": "a", "lastModified": 2, "narHash": "sha256-x"},
        });
        locked_as_nix_2_36(&mut github);
        assert!(github["locked"].get("narHash").is_none());
        assert_eq!(github["locked"]["lastModified"], 2);

        let mut tarball = json!({
            "original": {"type": "tarball", "url": "https://x/a.tar.gz"},
            "locked": {"type": "tarball", "url": "https://x/a.tar.gz", "narHash": "sha256-x"},
        });
        locked_as_nix_2_36(&mut tarball);
        assert_eq!(tarball["locked"]["narHash"], "sha256-x");

        let mut pinned = json!({
            "original": {"type": "path", "path": "/x", "narHash": "sha256-x"},
            "locked": {"type": "path", "path": "/x", "narHash": "sha256-x"},
        });
        locked_as_nix_2_36(&mut pinned);
        assert_eq!(pinned["locked"]["narHash"], "sha256-x");
    }

    fn list(conf: &str, env: &[(&str, &str)]) -> Vec<String> {
        let mut cfg = Config::empty();
        if !conf.is_empty() {
            cfg.set("access-tokens", conf);
        }
        tokens(&mut cfg, &Env::isolated().with(env.iter().copied()));
        (cfg.list("access-tokens").iter())
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn environment_tokens_are_host_defaults() {
        let env = [("GITHUB_TOKEN", "gh"), ("GITLAB_TOKEN", "gl")];
        assert_eq!(list("", &env), ["github.com=gh", "gitlab.com=PAT:gl"]);
        assert_eq!(
            list("github.com=configured", &env),
            ["github.com=configured", "gitlab.com=PAT:gl"]
        );
        assert_eq!(
            list("", &[("GH_TOKEN", "a"), ("GITHUB_TOKEN", "b")]),
            ["github.com=a"]
        );
        assert!(list("", &[("GH_TOKEN", "a b=c")]).is_empty());
    }

    #[test]
    fn a_self_hosted_token_never_goes_to_the_public_host() {
        let env = [
            ("GITHUB_TOKEN", "gh"),
            ("GITHUB_SERVER_URL", "https://git.example.org/"),
            ("GITLAB_TOKEN", "gl"),
            ("CI_SERVER_HOST", "lab.example.org"),
        ];
        assert_eq!(
            list("", &env),
            ["git.example.org=gh", "lab.example.org=PAT:gl"]
        );
    }
}
