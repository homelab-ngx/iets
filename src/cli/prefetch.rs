//! `iets prefetch`: the hash of what a URL serves, or of what a fixed-output
//! derivation produces, on stdout (docs/reference/commands.md). It replaces nurl,
//! nix-prefetch and nix-prefetch-url for the common cases. Nothing is written
//! to a store and no file is edited: the hash is the whole answer. The
//! operation is `plumbing fetch`; what is here is the `--json` choice, plus
//! `iets flake prefetch` and `iets flake lock`, which resolve sources and
//! write a local flake's lock file.

use crate::api::flake;
use crate::cli::{Error, Evaluator, help, plumbing, render};
use crate::config::Config;
use crate::env::Env;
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

pub const FLAKE_HELP: &str = "\
usage: iets flake prefetch [--json] [--refresh] [FLAKEREF]
       iets flake lock [--refresh] [PATH]

Prefetch a source into the iets input store or write the inputs of a local
flake to flake.lock. Both commands default to the current directory.

  --refresh             resolve moving references again
  --json                print hash, storePath, original and locked
";

/// `nix flake lock` with only the flags that `iets flake lock` has.
/// `nix flake prefetch` stays with Nix: it adds the tree to /nix/store.
pub(super) fn classic_lock(argv: &[String]) -> bool {
    argv.split_first().is_some_and(|(sub, rest)| {
        sub == "lock" && rest.iter().all(|s| !s.starts_with('-') || s == "--refresh")
    })
}

pub fn flake(argv: &[String]) -> i32 {
    match run_flake(argv) {
        Ok(()) => 0,
        Err(b) => crate::cli::report(&b.0, &b.1),
    }
}

/// `iets flake`; the evaluator of an error describes its position.
pub(super) fn run_flake(argv: &[String]) -> Result<(), Box<(Evaluator, Box<Error>)>> {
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
        Err(e) => exit(e.report()),
    };
    if refresh {
        cfg.set("tarball-ttl", "0");
    }
    tokens(&mut cfg, &Session::current().env);
    cfg.announce();
    let mut ev = flake::fetcher(&cfg);
    let arg = arg.unwrap_or(".");
    let done = if prefetch {
        flake::prefetch(&mut ev, arg).map(|v| {
            if json {
                render::line(&v.to_string());
            } else {
                render::line(v["hash"].as_str().unwrap_or_default());
            }
        })
    } else {
        flake::write_lock(&mut ev, arg)
    };
    done.map_err(|e| Box::new((ev, e)))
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
