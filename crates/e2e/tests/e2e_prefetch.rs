//! `iets prefetch` (docs/reference/commands.md) against `nix store
//! prefetch-file` and `nix hash`.
#![cfg(unix)]

use iets_e2e::{e2e, store};

use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Output};

use e2e::{Store, code, json, ok, stderr, stdout};
use serde_json::Value;

fn prefetched(s: &Store, args: &[&str]) -> String {
    let j = json(
        s.nix("nix")
            .args(["store", "prefetch-file", "--json"])
            .args(args),
    );
    j["hash"].as_str().unwrap().to_string()
}

fn nix_hash(s: &Store, args: &[&str], path: &str) -> String {
    stdout(&ok(s.nix("nix").arg("hash").args(args).arg(path)))
}

fn prefetch(s: &Store, args: &[&str]) -> String {
    stdout(&ok(s.iets().arg("prefetch").args(args)))
}

/// `src.tar.gz` of a small tree, and its URL.
fn tarball(s: &Store) -> (String, String) {
    s.write("src/a.txt", "hello\n");
    s.write("src/sub/b.txt", "sub\n");
    let tar = s.dir().join("src.tar.gz");
    ok(Command::new("tar")
        .arg("-czf")
        .arg(&tar)
        .arg("-C")
        .arg(s.dir())
        .arg("src"));
    let tar = tar.to_str().unwrap().to_string();
    (format!("file://{tar}"), tar)
}

#[test]
fn a_url() {
    let s = store!();
    let (url, tar) = tarball(&s);

    let flat = prefetch(&s, &[&url]);
    assert_eq!(flat, prefetched(&s, &[&url]));
    assert_eq!(flat, nix_hash(&s, &["file", "--sri"], &tar));

    let unpacked = prefetch(&s, &["--unpack", &url]);
    assert_eq!(unpacked, prefetched(&s, &["--unpack", &url]));
    let j = json(s.iets().args(["prefetch", "--json", "--unpack", &url]));
    assert_eq!(j, serde_json::json!({ "hash": unpacked, "url": url }));

    let sha512 = prefetch(&s, &["--hash-type", "sha512", &url]);
    assert_eq!(
        sha512,
        nix_hash(&s, &["file", "--sri", "--type", "sha512"], &tar)
    );
}

/// A fixed-output derivation that copies the bytes of `msg.txt`, with a
/// hash that is not the one it produces. With `dep` the bytes come from
/// another derivation, so the daemon builds a resolved copy and reports the
/// mismatch in the log.
const FOD: &str = r#"let src = @FROM@; in
derivation {
  name = "prefetch-msg";
  system = "@SYSTEM@";
  builder = "@SHELL@";
  args = [ "-c" "while IFS= read -r l; do echo \"$l\"; done < ${src} > $out" ];
  outputHash = "sha256-BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBA=";
  outputHashAlgo = "sha256";
  outputHashMode = "@MODE@";
}
"#;

const DEP: &str = r#"(derivation {
    name = "prefetch-dep";
    system = "@SYSTEM@";
    builder = "@SHELL@";
    args = [ "-c" "echo hello prefetch > $out" ];
  })"#;

fn prefetch_expr(s: &Store, args: &[&str]) -> Output {
    let builder = format!("builder = \"unix://{}\"", s.socket().display());
    s.iets()
        .env("IETS_CONFIG", builder)
        .arg("prefetch")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn an_expression() {
    let s = store!();
    let msg = s.write("msg.txt", "hello prefetch\n");
    let msg = msg.to_str().unwrap();

    let fod = s.write(
        "fod.nix",
        &FOD.replace("@FROM@", DEP).replace("@MODE@", "flat"),
    );
    let r = prefetch_expr(&s, &[fod.to_str().unwrap()]);
    assert!(r.status.success(), "{}", stderr(&r));
    assert_eq!(stdout(&r), nix_hash(&s, &["file", "--sri"], msg));

    let from = format!("{}/msg.txt", s.dir().display());
    let fod = s.write(
        "fod.nix",
        &FOD.replace("@FROM@", &from).replace("@MODE@", "recursive"),
    );
    let r = prefetch_expr(&s, &["--json", fod.to_str().unwrap()]);
    assert!(r.status.success(), "{}", stderr(&r));
    let j = e2e::parse(&r);
    assert_eq!(j["hash"], nix_hash(&s, &["path", "--sri"], msg));
    assert!(j["drvPath"].as_str().unwrap().ends_with(".drv"), "{j}");
}

#[test]
fn sparse_members() {
    let s = store!();
    let forms: [(&str, &[&str]); 4] = [
        ("gnu", &["--format=gnu"]),
        ("pax0.0", &["--format=posix", "--sparse-version=0.0"]),
        ("pax0.1", &["--format=posix", "--sparse-version=0.1"]),
        ("pax1.0", &["--format=posix", "--sparse-version=1.0"]),
    ];
    let sp = s.dir().join("sp");
    fs::create_dir_all(sp.join("top")).unwrap();
    let hole = sp.join("top/hole");
    ok(Command::new("truncate").args(["-s", "4194304"]).arg(&hole));
    fs::OpenOptions::new()
        .append(true)
        .open(&hole)
        .and_then(|mut f| Write::write_all(&mut f, b"end\n"))
        .unwrap();
    for (tag, args) in forms {
        let tar = s.dir().join(format!("sp-{tag}.tar"));
        ok(Command::new("tar")
            .arg("-S")
            .args(args)
            .arg("-cf")
            .arg(&tar)
            .arg("-C")
            .arg(&sp)
            .arg("top"));
        let url = format!("file://{}", tar.display());
        let ours = prefetch(&s, &["--unpack", &url]);
        assert_eq!(ours, prefetched(&s, &["--unpack", &url]), "{tag}");
    }

    // the archive is 10 KiB and the file it names 4 MiB: the cap counts the
    // bytes the expansion writes
    let url = format!("file://{}/sp-gnu.tar", s.dir().display());
    let capped = s
        .iets()
        .args([
            "prefetch",
            "--unpack",
            "--iets-option",
            "fetch-max-size",
            "1048576",
            &url,
        ])
        .output()
        .unwrap();
    assert!(!capped.status.success());
    assert!(
        stderr(&capped).contains("fetch-max-size"),
        "{}",
        stderr(&capped)
    );
}

#[test]
fn errors() {
    let s = store!();
    let (url, _) = tarball(&s);
    let missing = format!("file://{}/nothing.tar.gz", s.dir().display());
    let codes = [
        code(s.iets().args(["prefetch", "--bogus"])),
        code(s.iets().args(["prefetch", "--hash-type", "sha7", &url])),
        code(s.iets().args(["prefetch", "--unpack", "-E", "1"])),
        code(s.iets().args(["prefetch", &missing])),
    ];
    assert_eq!(codes, [2, 2, 2, 1]);
}

#[test]
fn flake_prefetch_and_lock() {
    let s = store!();
    let (archive, _) = tarball(&s);
    let dep = s.dir().join("dep");
    s.write("dep/flake.nix", "{ outputs = { self }: { value = 42; }; }");
    e2e::git(&dep, &["init", "-q", "-b", "main"]);
    e2e::git(&dep, &["add", "."]);
    e2e::git(&dep, &["commit", "-qm", "first"]);
    let git = format!("git+file://{}?ref=main", dep.display());
    let file = format!("file+file://{}/src/a.txt", s.dir().display());
    let refs = [
        "path:./src",
        "./dep",
        "./dep?shallow=1",
        &git,
        &archive,
        &file,
    ];
    for r in refs {
        let args = ["flake", "prefetch", "--json", "--refresh", r];
        let ours = json(s.iets().args(args));
        let nix = json(s.nix("nix").args(args));
        for key in ["original", "hash", "storePath"] {
            assert_eq!(ours[key], nix[key], "{r} {key}");
        }
        assert_eq!(ours["locked"]["narHash"], ours["hash"]);
        for (k, v) in nix["locked"].as_object().unwrap() {
            assert_eq!(ours["locked"][k], *v, "{r} {k}");
        }
    }

    s.write(
        "root/sub/flake.nix",
        r#"{ inputs.lib.url = "github:unused/lib";
        outputs = { self, lib }: { inherit (lib) value; }; }"#,
    );
    s.write(
        "root/flake.nix",
        &format!(
            r#"{{
        inputs.dep.url = "{git}";
        inputs.tar = {{ url = "{archive}"; flake = false; }};
        inputs.sub.url = "path:./sub";
        inputs.sub.inputs.lib.follows = "dep";
        outputs = {{ self, sub, ... }}: {{ inherit (sub) value; }};
    }}"#
        ),
    );
    let path = s.dir().join("root/flake.lock");
    ok(s.iets().args(["flake", "lock", "./root"]));
    let bytes = fs::read(&path).unwrap();
    let lock: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(lock["version"], 7);
    assert_eq!(lock["nodes"]["sub"]["parent"], serde_json::json!([]));
    assert_eq!(
        lock["nodes"]["sub"]["inputs"]["lib"],
        serde_json::json!(["dep"])
    );
    assert_eq!(lock["nodes"]["tar"]["flake"], false);
    assert_eq!(
        stdout(&ok(s.nix("nix").args([
            "eval",
            "--no-update-lock-file",
            "./root#value"
        ]))),
        "42"
    );
    s.write("dep/extra", "next");
    e2e::git(&dep, &["add", "."]);
    e2e::git(&dep, &["commit", "-qm", "second"]);
    ok(s.iets()
        .args(["nix", "flake", "lock", "./root"])
        .env("IETS_NIX_FALLBACK", "never"));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    s.write(
        "root/flake.nix",
        r#"{ inputs.x.follows = "missing"; outputs = _: {}; }"#,
    );
    assert_ne!(code(s.iets().args(["flake", "lock", "./root"])), 0);
    assert_eq!(fs::read(path).unwrap(), bytes);
}

/// Leading Nix flags before `flake` do not send `nix flake lock` to real Nix.
#[test]
fn nix_flake_lock_takes_leading_experimental_features() {
    let s = store!();
    let here = s.dir().display().to_string();
    s.write("dep/flake.nix", "{ outputs = _: { }; }");
    s.write(
        "root/flake.nix",
        &format!(r#"{{ inputs.dep.url = "path:{here}/dep"; outputs = _: {{ }}; }}"#),
    );
    let root = format!("path:{here}/root");
    let lock = s.dir().join("root/flake.lock");
    ok(s.iets()
        .args(["nix", "flake", "lock", &root])
        .env("IETS_NIX_FALLBACK", "never"));
    let expected = fs::read(&lock).unwrap();
    for flag in ["--extra-experimental-features", "--experimental-features"] {
        fs::remove_file(&lock).unwrap();
        let out = s
            .iets()
            .args(["nix", flag, "nix-command flakes", "flake", "lock", &root])
            .env("IETS_NIX_FALLBACK", "never")
            .output()
            .unwrap();
        assert!(out.status.success(), "{flag}: {}", stderr(&out));
        assert!(
            !stderr(&out).contains("iets: falling back to"),
            "{flag}: {}",
            stderr(&out)
        );
        assert_eq!(fs::read(&lock).unwrap(), expected, "{flag}");
    }
}

/// Classic `nix flake prefetch` copies the source to the real store and
/// prints the JSON Nix 2.36 prints for the same reference.
#[test]
fn nix_flake_prefetch_copies_into_store_and_matches_nix_json() {
    let s = store!();
    let (archive, _) = tarball(&s);
    let here = s.dir().display().to_string();
    s.write("pf/flake.nix", "{ outputs = _: { }; }");
    s.write("pf/sub/a.txt", "hello\n");
    let dep = s.dir().join("dep");
    s.write("dep/flake.nix", "{ outputs = _: { }; }");
    e2e::git(&dep, &["init", "-q", "-b", "main"]);
    e2e::git(&dep, &["add", "."]);
    e2e::git(&dep, &["commit", "-qm", "first"]);
    let refs = [
        format!("path:{here}/pf"),
        format!("{here}/pf"),
        format!("{here}/dep"),
        format!("git+file://{here}/dep?ref=main"),
        archive.clone(),
        format!("file+file://{here}/pf/sub/a.txt"),
    ];
    for r in refs {
        let args = [
            "nix",
            "--extra-experimental-features",
            "nix-command flakes",
            "flake",
            "prefetch",
            "--json",
            "--refresh",
            "--",
            &r,
        ];
        let out = s
            .iets()
            .args(args)
            .env("IETS_NIX_FALLBACK", "never")
            .output()
            .unwrap();
        assert!(out.status.success(), "{r}: {}", stderr(&out));
        assert!(
            !stderr(&out).contains("iets: falling back to"),
            "{r}: {}",
            stderr(&out)
        );
        let ours: Value = serde_json::from_slice(&out.stdout).unwrap();
        let nix_out = ok(s.nix("nix").args(&args[1..]));
        let nix: Value = serde_json::from_slice(&nix_out.stdout).unwrap();
        assert_eq!(ours, nix, "{r}");
        assert_eq!(out.stdout, nix_out.stdout, "{r}");
        let sp = ours["storePath"].as_str().unwrap();
        assert!(Path::new(sp).exists(), "{r}: {sp}");
        let path_info = ok(s.nix("nix").args(["path-info", sp]));
        assert_eq!(stdout(&path_info).trim(), sp, "{r}");
    }
}

/// Leading Nix flags before `flake`, and `--`, keep prefetch in iets.
#[test]
fn nix_flake_prefetch_takes_leading_flags_and_double_dash() {
    let s = store!();
    let here = s.dir().display().to_string();
    s.write("pf/a.txt", "hello\n");
    let r = format!("path:{here}/pf");
    for flag in ["--extra-experimental-features", "--experimental-features"] {
        let out = s
            .iets()
            .args([
                "nix",
                flag,
                "nix-command flakes",
                "flake",
                "prefetch",
                "--json",
                "--",
                &r,
            ])
            .env("IETS_NIX_FALLBACK", "never")
            .output()
            .unwrap();
        assert!(out.status.success(), "{flag}: {}", stderr(&out));
        assert!(
            !stderr(&out).contains("iets: falling back to"),
            "{flag}: {}",
            stderr(&out)
        );
        let j: Value = serde_json::from_slice(&out.stdout).unwrap();
        let sp = j["storePath"].as_str().unwrap();
        assert!(sp.starts_with(s.store_dir().to_str().unwrap()), "{sp}");
        assert!(Path::new(sp).exists(), "{sp}");
    }
}

/// Native `iets flake prefetch` still leaves the tree in the input store only.
#[test]
fn native_flake_prefetch_does_not_copy_into_the_nix_store() {
    let s = store!();
    let here = s.dir().display().to_string();
    s.write("pf/a.txt", "hello\n");
    let r = format!("path:{here}/pf");
    let out = s
        .iets()
        .args(["flake", "prefetch", "--json", &r])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    let sp = j["storePath"].as_str().unwrap();
    assert!(!Path::new(sp).exists(), "{sp}");
}

/// Every lock iets writes is the one Nix writes for the same flake.
#[test]
fn flake_lock_agrees_with_nix() {
    let s = store!();
    let (archive, _) = tarball(&s);
    let here = s.dir().display().to_string();
    let repo = |name: &str, flake: &str| {
        let dir = s.dir().join(name);
        s.write(&format!("{name}/flake.nix"), flake);
        e2e::git(&dir, &["init", "-q", "-b", "main"]);
        e2e::git(&dir, &["add", "."]);
        e2e::git(&dir, &["commit", "-qm", "first"]);
    };
    s.write("plain.txt", "text");
    s.write("odd.tar.gz.patch", "not an archive");
    repo("leaf", "{ outputs = _: { v = 1; }; }");
    repo("other", "{ outputs = _: { v = 2; }; }");
    repo(
        "options",
        "{ inputs.self.submodules = true; outputs = _: { }; }",
    );
    s.write("mid/own/flake.nix", "{ outputs = _: { v = 3; }; }");
    repo(
        "mid",
        r#"{
        inputs.c.url = "github:unused/c";
        inputs.d.url = "github:unused/d";
        inputs.d.inputs.c.follows = "c";
        inputs.own.url = "path:./own";
        outputs = _: { };
    }"#,
    );
    s.write(
        "two/flake.nix",
        r#"{ inputs.c.url = "github:unused/c"; inputs.e.url = "github:unused/e"; outputs = _: { }; }"#,
    );
    s.write("root/sub/flake.nix", "{ outputs = _: { v = 4; }; }");
    let leaf = format!("git+file://{here}/leaf");
    let other = format!("git+file://{here}/other");
    let mid = format!("git+file://{here}/mid");
    let cases = [
        // files and archives
        format!(
            r#"f = {{ url = "file+file://{here}/plain.txt"; flake = false; }};
            g = {{ url = "file://{here}/odd.tar.gz.patch"; flake = false; }};
            h = {{ url = "{archive}"; flake = false; }};"#
        ),
        // references of every form
        format!(
            r#"a.url = "{leaf}?ref=main"; b = {{ type = "git"; url = "file://{here}/leaf"; }};
            p.url = "path:{here}/two"; p.inputs.c.follows = "a"; p.inputs.e.follows = "b";
            q.url = ./sub; r = {{ url = "path:./sub"; flake = false; }};
            o.url = "git+file://{here}/options";"#
        ),
        // the root's overrides: local, relative to the root, and merged with
        // those that the input itself declares
        format!(
            r#"mid.url = "{mid}";
            mid.inputs.c.url = "path:./sub";
            mid.inputs.d.url = "path:{here}/two";
            mid.inputs.d.inputs.e = {{ url = "{other}"; flake = false; }};"#
        ),
    ];
    let lock = s.dir().join("root/flake.lock");
    let read =
        || -> serde_json::Value { serde_json::from_slice(&fs::read(&lock).unwrap()).unwrap() };
    for inputs in &cases {
        let _ = fs::remove_file(&lock);
        s.write(
            "root/flake.nix",
            &format!("{{ inputs = {{ {inputs} }}; outputs = _: {{ }}; }}"),
        );
        ok(s.nix("nix").args(["flake", "lock", "./root"]));
        let nix = read();
        // a lock of Nix stays as it is
        let bytes = fs::read(&lock).unwrap();
        ok(s.iets().args(["flake", "lock", "./root"]));
        assert_eq!(fs::read(&lock).unwrap(), bytes, "{inputs}");
        fs::remove_file(&lock).unwrap();
        ok(s.iets().args(["flake", "lock", "./root"]));
        assert_eq!(read(), nix, "{inputs}");
        ok(s.nix("nix")
            .args(["flake", "metadata", "--no-update-lock-file", "./root"]));
    }
}

/// An input that did not change is not fetched, whatever became of its source.
#[test]
fn flake_lock_keeps_pins_without_their_source() {
    let s = store!();
    let here = s.dir().display().to_string();
    s.write("leaf/flake.nix", "{ outputs = _: { }; }");
    s.write(
        "dep/flake.nix",
        &format!(r#"{{ inputs.leaf.url = "path:{here}/leaf"; outputs = _: {{ }}; }}"#),
    );
    let root = |more: &str| {
        let text = format!(
            r#"{{ inputs.dep.url = "path:{here}/dep"; inputs.dep.inputs.leaf.url = "path:{here}/leaf";
            {more} outputs = _: {{ }}; }}"#
        );
        s.write("root/flake.nix", &text);
    };
    let lock = || ok(s.iets().args(["flake", "lock", "./root"]));
    let read = || -> serde_json::Value {
        serde_json::from_slice(&fs::read(s.dir().join("root/flake.lock")).unwrap()).unwrap()
    };
    root("");
    lock();
    let first = read();
    s.write("dep/extra", "changed");
    fs::remove_dir_all(s.dir().join("leaf")).unwrap();
    lock();
    assert_eq!(read(), first);
    s.write("new/flake.nix", "{ outputs = _: { }; }");
    root(&format!(r#"inputs.new.url = "path:{here}/new";"#));
    lock();
    let second = read();
    assert_eq!(second["nodes"]["dep"], first["nodes"]["dep"]);
    assert_eq!(second["nodes"]["leaf"], first["nodes"]["leaf"]);
    assert_eq!(second["nodes"]["new"]["locked"]["type"], "path");
}

#[test]
fn flake_lock_refuses() {
    let s = store!();
    let here = s.dir().display().to_string();
    let repo = s.dir().join("repo");
    s.write("repo/flake.nix", "{ outputs = _: { }; }");
    e2e::git(&repo, &["init", "-q", "-b", "main"]);
    e2e::git(&repo, &["add", "."]);
    e2e::git(&repo, &["commit", "-qm", "first"]);
    s.write("repo/flake.nix", "{ outputs = _: { dirty = 1; }; }");
    s.write(
        "reads/flake.nix",
        &format!(r#"{{ inputs.x.url = "path:{here}/repo"; outputs = _: {{ }}; }}"#),
    );
    s.write(
        "cycle/flake.nix",
        &format!(r#"{{ inputs.x.url = "path:{here}/cycle"; outputs = _: {{ }}; }}"#),
    );
    for (inputs, why) in [
        (
            format!(r#"x.url = "git+file://{here}/repo";"#),
            "uncommitted changes",
        ),
        (
            format!(r#"x.url = "path:{here}/reads";"#),
            "a dependency cannot fetch an external local path",
        ),
        (r#"x.url = "path:../reads";"#.into(), ""),
        (
            r#"x.url = "nixpkgs";"#.into(),
            "'indirect' is not supported",
        ),
    ] {
        s.write(
            "root/flake.nix",
            &format!("{{ inputs = {{ {inputs} }}; outputs = _: {{ }}; }}"),
        );
        let out = s.iets().args(["flake", "lock", "./root"]).output().unwrap();
        assert!(!out.status.success(), "{inputs}");
        assert!(stderr(&out).contains(why), "{inputs}: {}", stderr(&out));
        assert!(!s.dir().join("root/flake.lock").exists(), "{inputs}");
    }
    assert_ne!(code(s.iets().args(["flake", "lock", "./cycle"])), 0);
    // what only Nix can lock or prefetch, and flags it owns, go to Nix
    for args in [
        &["nix", "flake", "lock", "./root"][..],
        &["nix", "flake", "lock", "nixpkgs"][..],
        &["nix", "flake", "prefetch", "--json", "nixpkgs"][..],
        &[
            "nix",
            "flake",
            "prefetch",
            "--json",
            "--out-link",
            "result",
            "./repo",
        ][..],
    ] {
        let out = (s.iets().args(args).env("IETS_NIX_FALLBACK", "never"))
            .output()
            .unwrap();
        assert!(stderr(&out).contains("falling back to nix"), "{args:?}");
    }
}

/// A local source outside the store belongs to the current user.
#[test]
fn local_sources_must_belong_to_the_current_user() {
    let s = store!();
    let mine = fs::metadata(s.dir()).unwrap().uid();
    if !Path::new("/nix/store").is_dir() || fs::metadata("/").unwrap().uid() == mine {
        return;
    }
    let out = s
        .iets()
        .args(["flake", "prefetch", "--json", "path:/nix/store/../../.."])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("not owned by the current user"),
        "{}",
        stderr(&out)
    );
    s.write(
        "owned/flake.nix",
        r#"{ inputs.x.url = "path:/nix/store/../../.."; outputs = _: { }; }"#,
    );
    let out = s
        .iets()
        .args(["flake", "lock", "./owned"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("not owned by the current user"),
        "{}",
        stderr(&out)
    );
    assert!(!s.dir().join("owned/flake.lock").exists());
}

/// The mode of `flake.lock` is the user's, not a temporary file's.
#[cfg(unix)]
#[test]
fn flake_lock_keeps_the_mode() {
    let s = store!();
    s.write("dep/flake.nix", "{ outputs = _: { }; }");
    let flake = |name: &str| {
        let here = s.dir().display();
        let text = format!(r#"{{ inputs.{name}.url = "path:{here}/dep"; outputs = _: {{ }}; }}"#);
        s.write("root/flake.nix", &text);
    };
    let path = s.dir().join("root/flake.lock");
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    flake("a");
    ok(s.iets().args(["flake", "lock", "./root"]));
    assert_eq!(mode(&path), mode(&s.dir().join("root/flake.nix")));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
    flake("b");
    ok(s.iets().args(["flake", "lock", "./root"]));
    assert_eq!(mode(&path), 0o664);
}

#[test]
fn flake_prefetch_asks_the_forge_without_disclosing_credentials() {
    let bin = iets_e2e::hermetic::bin();
    for (r, endpoint) in [
        (
            "github:owner/repo/main",
            "api.github.com/repos/owner/repo/commits/main",
        ),
        (
            "gitlab:owner/repo",
            "gitlab.com/api/v4/projects/owner%2Frepo/repository/commits?ref_name=HEAD",
        ),
    ] {
        let out = bin
            .cmd()
            .args(["flake", "prefetch", "--json", "--refresh", r])
            .env("IETS_OFFLINE", "1")
            .env("GH_TOKEN", "dummy-secret")
            .env("GITLAB_TOKEN", "dummy-secret")
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(stderr(&out).contains(endpoint), "{}", stderr(&out));
        assert!(!stderr(&out).contains("dummy-secret"));
        assert!(out.stdout.is_empty());
    }
}
