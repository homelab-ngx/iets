//! Inspect or archive a locked flake without evaluating its outputs.

use crate::api::{build, flake};
use crate::cli::{self, EvalArgs, Input, Outcome, classic, help, prefetch, render};
use crate::error::Error;

pub const HELP: &str = "\
usage: iets flake metadata --json [FLAKEREF]
       iets flake archive --json [FLAKEREF]
       iets flake prefetch [--json] [--refresh] [FLAKEREF]
       iets flake lock [--refresh] [PATH]

Inspect or archive a locked local flake, prefetch a source into the iets
input store, or write a flake's inputs to flake.lock. See 'iets help flakes'.

  --json                metadata and archive require it; prefetch prints fields
  --impure              metadata/archive: allow inputs elsewhere on this machine
  --refresh             prefetch/lock: resolve moving references again
  --no-write-lock-file  metadata/archive: accepted; neither writes a lock
";

pub fn main(argv: &[String]) -> i32 {
    if matches!(
        argv.first().map(String::as_str),
        Some("metadata" | "archive")
    ) {
        return inspect(argv);
    }
    prefetch::flake(argv)
}

pub(crate) fn inspect(argv: &[String]) -> i32 {
    let archive = match argv.first().map(String::as_str) {
        Some("metadata") => false,
        Some("archive") => true,
        w => help::unknown_subcommand(w, &["metadata", "archive"]),
    };
    let mut args = EvalArgs::new();
    let mut reference = None;
    let mut options = true;
    for s in &argv[1..] {
        if options && s == "--" {
            options = false;
            continue;
        }
        if options
            && match s.as_str() {
                "--json" => {
                    args.json = true;
                    true
                }
                "--impure" => {
                    args.pure = Some(false);
                    true
                }
                "--no-write-lock-file" => true,
                "--help" | "-h" => help::help(Some("flake")),
                _ => false,
            }
        {
            continue;
        }
        if options && s.starts_with('-') {
            help::unknown_flag(s)
        }
        if reference.is_none() {
            reference = Some(s.as_str())
        } else {
            help::arg_error("expected a single flake reference")
        }
    }
    if !args.json {
        help::arg_error("expected --json")
    }
    let reference = reference.unwrap_or(".");
    if reference.contains('#') {
        help::arg_error("a flake reference cannot have a fragment here")
    }
    args.input = Some(Input::Flake(reference.into()));
    let fr = match cli::flake_ref(reference, &cli::cwd()) {
        Ok(fr) => fr,
        Err(e) => return e.report(),
    };
    match cli::run_reported(cli::run_for(&args), move |ev, _| {
        if !archive {
            return flake::metadata(ev, &fr);
        }
        let (out, paths) = flake::archive(ev, &fr)?;
        let options = build::Options::fields(&build::config())?;
        build::register_sources(ev, &paths, &classic::local(), &options)?;
        Ok(out)
    }) {
        Outcome::Ok(v) => {
            render::bytes(&render::json(&v, false));
            0
        }
        Outcome::Failed(code) => code,
        Outcome::Unsupported(why) => Error::Unsupported(why).report(),
    }
}

#[cfg(test)]
mod tests {
    use crate::cli::run::{Host, run};
    use serde_json::{Value, json};
    use std::fs;

    #[test]
    fn metadata_keeps_the_locked_revision_without_fetching() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::write(
            path.join("flake.nix"),
            "{ outputs = { self, nixpkgs }: throw \"unused\"; }",
        )
        .unwrap();
        let inspect = |op| {
            run(
                &["flake", op, "--json", "--", path.to_str().unwrap()],
                &Host::default(),
            )
        };
        for op in ["metadata", "archive"] {
            let r = inspect(op);
            assert_ne!(r.rc, 0);
            assert!(r.stdout.is_empty());
            assert!(r.stderr.contains("has no lock entry"), "{}", r.stderr);
        }
        let lock = json!({"root":"r", "version":7, "nodes":{
            "r":{"inputs":{"nixpkgs":"nixpkgs_2"}},
            "nixpkgs_2":{"locked":{"type":"github","owner":"NixOS","repo":"nixpkgs",
                "rev":"0123456789012345678901234567890123456789",
                "narHash":"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}
        }});
        fs::write(path.join("flake.lock"), lock.to_string()).unwrap();
        let r = inspect("metadata");
        assert_eq!(r.rc, 0, "{}", r.stderr);
        let got: Value = serde_json::from_str(&r.stdout).unwrap();
        assert_eq!(got["locks"], lock);
        let r = run(
            &[
                "--extra-experimental-features",
                "nix-command flakes",
                "flake",
                "metadata",
                "--json",
                "--no-write-lock-file",
                "--",
                path.to_str().unwrap(),
            ],
            &Host::default(),
        );
        assert_eq!(r.rc, 0, "{}", r.stderr);
        let global: Value = serde_json::from_str(&r.stdout).unwrap();
        assert_eq!(global, got);
    }
}
