//! `iets prefetch`: the hash of what a URL serves, or of what a fixed-output
//! derivation produces, on stdout (docs/reference/commands.md). It replaces nurl,
//! nix-prefetch and nix-prefetch-url for the common cases. Nothing is written
//! to a store and no file is edited: the hash is the whole answer. The
//! operation is `plumbing fetch`; what is here is the `--json` choice.

use crate::cli::plumbing;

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

pub const FLAKE_HELP: &str = "\
usage: iets flake prefetch [--json] [--refresh] [FLAKEREF]
       iets flake lock [--refresh] [PATH]

Prefetch a source into the iets input store or write the inputs of a local
flake to flake.lock. Both commands default to the current directory.

  --refresh             resolve moving references again
  --json                print hash, storePath, original and locked
";

/// Leave other Nix flags to classic mode's fallback.
pub(super) fn supports(argv: &[String]) -> bool {
    matches!(argv.first().map(String::as_str), Some("lock" | "prefetch"))
        && argv.iter().all(|s| {
            !s.starts_with('-') || s == "--refresh" || (s == "--json" && argv[0] == "prefetch")
        })
}

pub fn flake(argv: &[String]) -> i32 {
    use crate::api::flake;
    use crate::cli::{help, render, report};
    use crate::eval::EvalConfig;
    use crate::{config::Config, session::Session};

    let prefetch = match argv.first().map(String::as_str) {
        Some("prefetch") => true,
        Some("lock") => false,
        word => help::unknown_subcommand(word, &["prefetch", "lock"]),
    };
    let mut json = false;
    let mut refresh = false;
    let mut arg = None;
    for s in &argv[1..] {
        match s.as_str() {
            "--json" if prefetch => json = true,
            "--refresh" => refresh = true,
            "--help" | "-h" => help::help(Some("flake")),
            _ if s.starts_with('-') => help::unknown_flag(s),
            _ if arg.is_some() => help::arg_error(format!("unexpected argument '{s}'")),
            _ => arg = Some(s.as_str()),
        }
    }
    let mut cfg = match Config::read(&[]) {
        Ok(c) => c,
        Err(e) => return e.report(),
    };
    if refresh {
        cfg.set("tarball-ttl", "0");
    }
    tokens(&mut cfg, &Session::current().env);
    cfg.announce();
    let mut ev = EvalConfig::new()
        .pure(false)
        .restrict_eval(cfg.restrict_eval())
        .allowed_uris(cfg.allowed_uris())
        .build();
    let arg = arg.unwrap_or(".");
    let result = if prefetch {
        flake::prefetch(&mut ev, arg).map(|v| {
            if json {
                render::line(&v.to_string());
            } else {
                render::line(v["hash"].as_str().unwrap());
            }
        })
    } else {
        flake::write_lock(&mut ev, arg)
    };
    match result {
        Ok(()) => 0,
        Err(e) => report(&ev, &e),
    }
}

/// A configured host or repository token takes precedence over the environment.
fn tokens(cfg: &mut crate::config::Config, env: &crate::env::Env) {
    for (host, names, prefix) in [
        ("github.com", ["GH_TOKEN", "GITHUB_TOKEN"], ""),
        ("gitlab.com", ["GITLAB_TOKEN", "GL_TOKEN"], "PAT:"),
    ] {
        if let Some(t) = names.iter().find_map(|k| env.non_empty(k))
            && !t.contains(char::is_whitespace)
            && !cfg
                .list("access-tokens")
                .iter()
                .any(|e| e.starts_with(&format!("{host}=")))
        {
            cfg.set("extra-access-tokens", &format!("{host}={prefix}{t}"));
        }
    }
}

#[test]
fn environment_tokens_are_host_defaults() {
    let mut cfg = crate::config::Config::empty();
    let env = crate::env::Env::isolated().with([("GITHUB_TOKEN", "gh"), ("GITLAB_TOKEN", "gl")]);
    tokens(&mut cfg, &env);
    assert_eq!(
        cfg.list("access-tokens"),
        ["github.com=gh", "gitlab.com=PAT:gl"]
    );
    cfg.set("access-tokens", "github.com=configured");
    tokens(&mut cfg, &env);
    assert_eq!(
        cfg.list("access-tokens"),
        ["github.com=configured", "gitlab.com=PAT:gl"]
    );
}
