//! The release scripts (DESIGN 11.4) against fixtures: both dry runs and publications to the fake
//! `gh` and `npm`, running `scripts/release.sh` for real. A throwaway ed25519 key in a temporary
//! `~/.config/cataly-release`, one stamped binary per target (linux-x64 executes
//! `tests/support/fake-cataly`), a graphical Windows Setup, a release run whose build jobs
//! report their digests, and earlier releases to upgrade from and roll back to. Checked:
//! signed assets, registry availability before GitHub publication, interrupted and stale releases,
//! and refusal to replace a published artifact. Nothing contacts GitHub or npm; every process runs
//! with a temporary HOME and XDG_* folders.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;
use support::TempRoot;
use support::release::{copy_tree, hex, sha256};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");
const V: &str = "9.9.9";
const PREV: &str = "9.9.8";
const TAG: &str = "v9.9.9";
const WINDOWS_SETUP: &str = "cataly-windows-x64-setup.exe";
const ALL: [&str; 4] = ["linux-x64", "linux-arm64", "darwin-arm64", "windows-x64"];
const RUN: u64 = 42;
const RUN_URL: &str = "https://github.com/vntrevx/Cataly/actions/runs/42";
const API: &str = "repos_vntrevx_Cataly";

/// A minimal static x86-64 (or, with `machine` 0xb7, aarch64) ELF executable: it executes `script`
/// with its own arguments and environment (the kernel runs the script's `#!` interpreter), followed
/// by `stamp`, which it never reads.
fn elf(machine: u16, script: &Path, stamp: &str) -> Vec<u8> {
    const BASE: u64 = 0x40_0000;
    const CODE: u64 = 64 + 56;
    // mov rdi, [rsp] (argc); lea rsi, [rsp + 8] (argv); lea rdx, [rsi + rdi * 8 + 8] (envp)
    let mut code = vec![
        0x48, 0x8b, 0x3c, 0x24, 0x48, 0x8d, 0x74, 0x24, 0x08, 0x48, 0x8d, 0x54, 0xfe, 0x08,
    ];
    // lea rdi, [rip + path]; mov eax, 59 (execve); syscall; mov edi, 127; mov eax, 60 (exit); syscall
    let tail = [
        0xb8, 0x3b, 0, 0, 0, 0x0f, 0x05, 0xbf, 0x7f, 0, 0, 0, 0xb8, 0x3c, 0, 0, 0, 0x0f, 0x05,
    ];
    code.extend([0x48, 0x8d, 0x3d]);
    code.extend(i32::try_from(tail.len()).unwrap().to_le_bytes());
    code.extend(tail);
    code.extend(script.as_os_str().as_encoded_bytes());
    code.push(0);
    code.extend(stamp.as_bytes());
    let size = CODE + code.len() as u64;
    let mut out = b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0".to_vec();
    out.extend(2u16.to_le_bytes()); // executable
    out.extend(machine.to_le_bytes());
    out.extend(1u32.to_le_bytes());
    out.extend((BASE + CODE).to_le_bytes()); // entry
    out.extend(64u64.to_le_bytes()); // program headers
    out.extend(0u64.to_le_bytes()); // no section headers
    out.extend(0u32.to_le_bytes());
    for half in [64u16, 56, 1, 0, 0, 0] {
        out.extend(half.to_le_bytes());
    }
    out.extend(1u32.to_le_bytes()); // PT_LOAD
    out.extend(5u32.to_le_bytes()); // read, execute
    for word in [0, BASE, BASE, size, size, 0x1000] {
        out.extend(word.to_le_bytes());
    }
    out.extend(code);
    out
}

/// A Mach-O 64-bit executable header for arm64, followed by `stamp`.
fn macho(stamp: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for word in [0xfeed_facf, 0x0100_000c, 0, 2, 0, 0, 0, 0] {
        out.extend(u32::to_le_bytes(word));
    }
    out.extend(stamp.as_bytes());
    out
}

/// A PE32+ executable header for x64; the publisher checks but never runs it.
fn pe(stamp: &str, subsystem: u8) -> Vec<u8> {
    let mut out = vec![0; 0x80 + 24 + 240 + 40];
    out[..2].copy_from_slice(b"MZ");
    out[0x3c] = 0x80;
    out[0x80..0x88].copy_from_slice(b"PE\0\0\x64\x86\x01\0");
    out[0x94..0x98].copy_from_slice(b"\xf0\0\x22\0");
    out[0x98..0x9a].copy_from_slice(b"\x0b\x02");
    out[0xdc] = subsystem;
    out.extend(stamp.as_bytes());
    out
}

fn sh(script: &str, dir: &Path) -> String {
    let out = Command::new("sh")
        .args(["-c", script])
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{script}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn write_mode(path: &Path, bytes: &[u8], mode: u32) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A checkout of v9.9.9 with the release scripts, the committed notes and install.sh holding a
/// throwaway key, whose pair is in `home/.config/cataly-release`: the repository, the key, the
/// install.sh text and the commit.
fn checkout(root: &Path) -> (PathBuf, String, String, String) {
    let repo = root.join("repo");
    for script in ["release.sh", "publish.sh", "npm-pack.sh"] {
        let from = format!("{ROOT}/scripts/{script}");
        write_mode(
            &repo.join("scripts").join(script),
            &std::fs::read(from).unwrap(),
            0o755,
        );
    }
    copy_tree(&Path::new(ROOT).join("npm"), &repo.join("npm"));
    for file in ["README.md", "LICENSE"] {
        std::fs::copy(format!("{ROOT}/{file}"), repo.join(file)).unwrap();
    }
    std::fs::write(
        repo.join("Cargo.toml"),
        format!("[package]\nname = \"cataly\"\nversion = \"{V}\"\n"),
    )
    .unwrap();
    write_mode(
        &repo.join(format!("release-notes/{TAG}.md")),
        b"The notes.\n",
        0o644,
    );
    let keys = root.join("home/.config/cataly-release");
    std::fs::create_dir_all(&keys).unwrap();
    sh("openssl genpkey -algorithm ed25519 -out release.pem", &keys);
    let key = sh(
        "openssl pkey -in release.pem -pubout -outform DER | tail -c 32 | od -An -v -tx1 | tr -d ' \\n'",
        &keys,
    );
    std::fs::write(keys.join("release.pub"), format!("{key}\n")).unwrap();
    let install = std::fs::read_to_string(format!("{ROOT}/install.sh")).unwrap();
    let line = install
        .lines()
        .find(|l| l.starts_with("RELEASE_KEY=\""))
        .unwrap();
    let install = install.replacen(line, &format!("RELEASE_KEY=\"{key}\""), 1);
    write_mode(&repo.join("install.sh"), install.as_bytes(), 0o755);
    let powershell = std::fs::read_to_string(format!("{ROOT}/install.ps1")).unwrap();
    let line = powershell
        .lines()
        .find(|l| l.starts_with("$ReleaseKey = '"))
        .unwrap();
    let powershell = powershell.replacen(line, &format!("$ReleaseKey = '{key}'"), 1);
    write_mode(&repo.join("install.ps1"), powershell.as_bytes(), 0o644);
    sh(
        "git init -q && git add -A && git -c user.name=t -c user.email=t@t commit -q -m release \
         && git tag v9.9.9",
        &repo,
    );
    let commit = sh("git rev-parse HEAD", &repo);
    (repo, key, install, commit)
}

/// The fake `gh` and `npm` in `bin`, their `npm pack` passed to the real npm.
fn fakes(root: &Path) {
    let bin = root.join("bin");
    for (fake, data) in [("fake-gh", "gh-data"), ("fake-npm", "npm-data")] {
        let name = fake.trim_start_matches("fake-");
        write_mode(
            &bin.join(name),
            &std::fs::read(format!("{ROOT}/tests/support/{fake}")).unwrap(),
            0o755,
        );
        std::fs::create_dir_all(bin.join(data)).unwrap();
        std::fs::write(bin.join(data).join("calls.log"), "").unwrap();
    }
    let npm = sh("command -v npm", root);
    std::fs::write(bin.join("npm-data/real-npm"), npm).unwrap();
}

fn fake_cataly(root: &Path, version: &str, commit: &str, suffix: &str, field: &str) -> PathBuf {
    let script = root.join(format!("fakes/cataly-{version}{suffix}"));
    let text = include_str!("support/fake-cataly")
        .replace("@VERSION@", version)
        .replace("@COMMIT@", commit)
        .replace("@SUFFIX@", suffix)
        .replace("@EDITION_FIELD@", field);
    write_mode(&script, text.as_bytes(), 0o755);
    script
}

/// The release workflow artifacts: each target's binary and notices, and Windows Setup.
/// One digest per target in `ALL` order, plus the Setup digest.
fn artifacts(root: &Path, commit: &str, key: &str) -> ([String; ALL.len()], String) {
    let script = fake_cataly(root, V, commit, "", "");
    let stamp = format!("cataly-build:{V}:{commit}:{key}");
    let digests = ALL.map(|target| {
        let dir = root.join(format!("bin/gh-data/artifacts/binary-{target}"));
        let (bytes, triple) = match target {
            "linux-x64" => (elf(0x3e, &script, &stamp), "x86_64-unknown-linux-musl"),
            "linux-arm64" => (elf(0xb7, &script, &stamp), "aarch64-unknown-linux-musl"),
            "darwin-arm64" => (macho(&stamp), "aarch64-apple-darwin"),
            "windows-x64" => (pe(&stamp, 3), "x86_64-pc-windows-msvc"),
            _ => unreachable!(),
        };
        write_mode(&dir.join(format!("cataly-{V}-{target}")), &bytes, 0o755);
        write_mode(
            &dir.join(format!("THIRD-PARTY-NOTICES-{target}.txt")),
            format!("Third-party software in Cataly (target {triple})\n").as_bytes(),
            0o644,
        );
        sha256(&bytes)
    });
    let setup = pe("native graphical setup", 2);
    write_mode(
        &root
            .join("bin/gh-data/artifacts/binary-windows-x64")
            .join(WINDOWS_SETUP),
        &setup,
        0o755,
    );
    (digests, sha256(&setup))
}

fn sign_manifest(root: &Path, folder: &Path) {
    let signed = Command::new("openssl")
        .args(["pkeyutl", "-sign", "-rawin", "-inkey"])
        .arg(root.join("home/.config/cataly-release/release.pem"))
        .arg("-in")
        .arg(folder.join("SHA256SUMS"))
        .output()
        .unwrap();
    assert!(signed.status.success(), "{signed:?}");
    std::fs::write(folder.join("SHA256SUMS.sig"), hex(&signed.stdout)).unwrap();
}

/// An older release on GitHub, with the assets install.sh reads and one it does not.
fn previous(root: &Path, version: &str, install: &[u8]) {
    let prev = root.join(format!("bin/gh-data/release-v{version}"));
    let extension = format!("// {version}\n").into_bytes();
    let mut files = vec![
        (format!("cataly-{version}.ts"), extension),
        ("install.sh".into(), install.to_vec()),
    ];
    let builds: &[(&str, &str)] = if version == "0.3.0" {
        &[
            ("", r#","edition":"full""#),
            ("-core", r#","edition":"core""#),
        ]
    } else {
        &[("", "")]
    };
    let commit = "0".repeat(40);
    for &(suffix, field) in builds {
        let script = fake_cataly(root, version, &commit, suffix, field);
        files.push((
            format!("cataly-{version}-linux-x64{suffix}"),
            elf(0x3e, &script, ""),
        ));
    }
    let mut sums = Vec::new();
    for (name, bytes) in &files {
        write_mode(&prev.join(name), bytes, 0o755);
        sums.push(format!("{}  {name}\n", sha256(bytes)));
    }
    std::fs::write(prev.join("SHA256SUMS"), sums.concat()).unwrap();
    sign_manifest(root, &prev);
    std::fs::write(prev.join(format!("cataly-{version}.tgz")), "not this").unwrap();
}

/// A checkout of the tag v9.9.9 with the release scripts, its signing key, the fakes and their
/// answers: the release run 42 succeeded, v9.9.8 is the earlier stable release, no release v9.9.9
/// and nothing of 9.9.9 on npm yet.
struct Setup {
    root: TempRoot,
    repo: PathBuf,
    key: String,
    /// SHA-256 of each target's binary, in `ALL` order.
    digests: [String; ALL.len()],
    wizard_digest: String,
}

impl Setup {
    fn new() -> Self {
        let root = TempRoot::new("publish");
        let (repo, key, install, commit) = checkout(&root);
        fakes(&root);
        let (digests, wizard_digest) = artifacts(&root, &commit, &key);
        previous(&root, PREV, install.as_bytes());
        let setup = Self {
            root,
            repo,
            key,
            digests,
            wizard_digest,
        };
        setup.run(&commit, "success");
        setup.releases(false);
        setup
    }

    fn releases(&self, newer_stable: bool) {
        self.answer(
            "releases",
            &json!([
                { "tag_name": "v9.9.10", "draft": true, "prerelease": false },
                { "tag_name": "v9.9.9-rc.1", "draft": false, "prerelease": true },
                { "tag_name": "v10.0.0", "draft": false, "prerelease": false,
                  "assets": [{"name": "SHA256SUMS"}, {"name": "other-linux-x64.tar.gz"}] },
                { "tag_name": "v10.1.0", "draft": false, "prerelease": false,
                  "assets": [{"name": "cataly-10.1.0.ts"}] },
                { "tag_name": format!("v{PREV}"), "draft": false, "prerelease": false,
                  "assets": [{"name": "SHA256SUMS"}, {"name": format!("cataly-{PREV}.ts")}] },
                { "tag_name": "v9.9.7", "draft": false, "prerelease": false },
                { "tag_name": "v9.10.0", "draft": !newer_stable, "prerelease": false,
                  "assets": [{"name": "SHA256SUMS"}, {"name": "SHA256SUMS.sig"},
                             {"name": "cataly-9.10.0.ts"}, {"name": "cataly-9.10.0-linux-x64"}] }
            ]),
        );
    }

    fn data(&self, fake: &str) -> PathBuf {
        self.root.join("bin").join(format!("{fake}-data"))
    }

    /// The answer to `gh api repos/vntrevx/Cataly/<path>`.
    fn answer(&self, path: &str, body: &serde_json::Value) {
        let file = format!("{API}_{}.json", path.replace('/', "_"));
        std::fs::write(self.data("gh").join(file), body.to_string()).unwrap();
    }

    /// The release run 42 on `head_sha` with `conclusion`, its build jobs and their digests.
    fn run(&self, head_sha: &str, conclusion: &str) {
        self.answer(
            "actions/workflows/release.yml/runs",
            &json!({ "workflow_runs": [
                { "id": 41, "head_branch": TAG, "head_sha": head_sha, "status": "completed",
                  "conclusion": "failure", "html_url": "https://github.com/vntrevx/Cataly/actions/runs/41",
                  "created_at": "2026-11-30T10:00:00Z" },
                { "id": RUN, "head_branch": TAG, "head_sha": head_sha, "status": "completed",
                  "conclusion": conclusion, "html_url": RUN_URL, "created_at": "2026-11-30T11:00:00Z" }
            ]}),
        );
        let jobs: Vec<_> = (500..)
            .zip(ALL)
            .map(|(id, t)| json!({ "id": id, "name": format!("build twice ({t})"), "conclusion": "success" }))
            .chain([json!({ "id": 1, "name": "summary", "conclusion": "success" })])
            .collect();
        self.answer(
            &format!("actions/runs/{RUN}/jobs"),
            &json!({ "jobs": jobs }),
        );
        for ((id, target), digest) in (500..).zip(ALL).zip(&self.digests) {
            self.digest(id, target, digest);
        }
    }

    /// The binary digest and (on Windows) Setup from one job.
    fn digest(&self, id: u64, target: &str, digest: &str) {
        let mut annotations = vec![
            json!({ "title": "other", "message": "0".repeat(64), "annotation_level": "notice" }),
            json!({ "title": format!("sha256 cataly-{V}-{target}"), "message": digest,
                    "annotation_level": "notice" }),
        ];
        if target == "windows-x64" {
            annotations.push(json!({ "title": format!("sha256 {WINDOWS_SETUP}"),
                "message": self.wizard_digest, "annotation_level": "notice" }));
        }
        self.answer(&format!("check-runs/{id}/annotations"), &json!(annotations));
    }

    /// The release v9.9.9 on GitHub, a draft or published, with these assets from `assets`.
    fn release(&self, draft: bool, assets: &[(String, Vec<u8>)]) {
        let dir = self.data("gh").join(format!("release-{TAG}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in assets {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
        let names: Vec<_> = assets.iter().map(|(n, _)| json!({ "name": n })).collect();
        std::fs::write(
            self.data("gh").join(format!("release-{TAG}.json")),
            json!({ "isDraft": draft, "isPrerelease": false, "assets": names }).to_string(),
        )
        .unwrap();
    }

    /// These packages are on npm at 9.9.9 with the dist-tag latest.
    fn on_npm(&self, packages: &[&str]) {
        for p in packages {
            let archive = format!("{p}-{V}.tgz");
            // release.sh creates the matching tarball before publish.sh checks the registry.
            std::os::unix::fs::symlink(
                self.folder().join(&archive),
                self.data("npm").join(archive),
            )
            .unwrap();
            std::fs::write(
                self.data("npm").join(format!("dist-tags-{p}.json")),
                json!({ "latest": V, "next": "9.9.9-rc.1" }).to_string(),
            )
            .unwrap();
        }
    }

    fn folder(&self) -> PathBuf {
        self.root.join(format!("release-local/{TAG}"))
    }

    /// The folder's files and bytes.
    fn signed(&self) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = std::fs::read_dir(self.folder())
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().into_string().unwrap(),
                    std::fs::read(e.path()).unwrap(),
                )
            })
            .collect();
        files.sort();
        files
    }

    /// `publish.sh 9.9.9 --dry-run`: exit success and stdout with stderr. Every XDG folder and HOME
    /// are temporary.
    fn publish(&self) -> (bool, String) {
        self.invoke(&["--dry-run"])
    }

    fn invoke(&self, flags: &[&str]) -> (bool, String) {
        std::fs::write(self.root.join("bin/publish.log"), "").unwrap();
        for data in ["gh", "npm"] {
            std::fs::write(self.data(data).join("calls.log"), "").unwrap();
        }
        let path = format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let xdg = self.root.join("xdg");
        // Long enough to push even the fresh install's socket past Linux's limit under TMPDIR.
        let tmp = xdg.join("tmp/github-actions/runner/work/cataly/release-staging/temporary-files");
        std::fs::create_dir_all(&tmp).unwrap();
        for dir in ["config", "state", "data", "cache", "run"] {
            std::fs::create_dir_all(xdg.join(dir)).unwrap();
        }
        let out = Command::new("sh")
            .arg(self.repo.join("scripts/publish.sh"))
            .arg(V)
            .args(flags)
            .current_dir(&self.repo)
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", xdg.join("config"))
            .env("XDG_STATE_HOME", xdg.join("state"))
            .env("XDG_DATA_HOME", xdg.join("data"))
            .env("XDG_CACHE_HOME", xdg.join("cache"))
            .env("XDG_RUNTIME_DIR", xdg.join("run"))
            .env("TMPDIR", tmp)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("NPM_CONFIG_UPDATE_NOTIFIER", "false")
            .output()
            .unwrap();
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }

    /// Chronological release and registry operations across both services.
    fn operations(&self) -> String {
        std::fs::read_to_string(self.root.join("bin/publish.log")).unwrap()
    }

    fn calls(&self, fake: &str) -> Vec<String> {
        std::fs::read_to_string(self.data(fake).join("calls.log"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn dry_runs(out: &str) -> Vec<&str> {
        out.lines().filter(|l| l.starts_with("dry-run:")).collect()
    }
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

/// release.sh signed the folder: every asset, SHA256SUMS listing every other file, a signature
/// that verifies with the throwaway key, each binary the one its build job reported. Returns the
/// names in order.
fn check_signed(s: &Setup) -> Vec<String> {
    let files = s.signed();
    let names: Vec<String> = files.iter().map(|(n, _)| n.clone()).collect();
    let mut want: Vec<String> = ALL
        .iter()
        .flat_map(|t| {
            [
                format!("cataly-{V}-{t}"),
                format!("cataly-{V}-{t}-core"),
                format!("THIRD-PARTY-NOTICES-{t}.txt"),
                format!("cataly-{t}-{V}.tgz"),
            ]
        })
        .chain([
            WINDOWS_SETUP.into(),
            format!("cataly-{V}.ts"),
            format!("cataly-{V}.tgz"),
            "install.sh".into(),
            "install.ps1".into(),
            "LICENSE".into(),
            "SHA256SUMS".into(),
            "SHA256SUMS.sig".into(),
        ])
        .collect();
    want.sort();
    assert_eq!(names, want);
    let file = |name: &str| &files.iter().find(|(n, _)| n == name).unwrap().1;
    let sums = String::from_utf8(file("SHA256SUMS").clone()).unwrap();
    for (name, bytes) in &files {
        if !name.starts_with("SHA256SUMS") {
            assert!(
                sums.contains(&format!("{}  {name}\n", sha256(bytes))),
                "{sums}"
            );
        }
    }
    let sig = std::str::from_utf8(file("SHA256SUMS.sig")).unwrap();
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, unhex(&s.key))
        .verify(sums.as_bytes(), &unhex(sig))
        .expect("the signature of SHA256SUMS verifies with the release key");
    for (target, digest) in ALL.iter().zip(&s.digests) {
        let binary = file(&format!("cataly-{V}-{target}"));
        assert_eq!(&sha256(binary), digest);
        assert_eq!(file(&format!("cataly-{V}-{target}-core")), binary);
    }
    assert_eq!(sha256(file(WINDOWS_SETUP)), s.wizard_digest);
    // GitHub's signed asset is extensionless, but Windows CreateProcess and the launcher
    // need cataly.exe on disk. The npm tarball contains the very same checked bytes.
    let archive = s.folder().join(format!("cataly-windows-x64-{V}.tgz"));
    let unpack = |name: &str| {
        Command::new("tar")
            .arg("-xOzf")
            .arg(&archive)
            .arg(name)
            .output()
            .unwrap()
    };
    let exe = unpack("package/cataly.exe");
    assert!(exe.status.success(), "{exe:?}");
    assert_eq!(&exe.stdout, file(&format!("cataly-{V}-windows-x64")));
    assert!(!unpack("package/cataly").status.success());
    names
}

/// Only reads reached gh and npm, in this order; the temporary folders publish.sh made read <tmp>.
fn check_reads(s: &Setup) {
    let tmp = s.root.join("xdg/tmp").display().to_string();
    let gh: Vec<String> = s
        .calls("gh")
        .into_iter()
        .map(|l| {
            l.split(' ')
                .map(|w| if w.starts_with(&tmp) { "<tmp>" } else { w })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    let mut want = vec![
        "auth status".to_string(),
        "api repos/vntrevx/Cataly/actions/workflows/release.yml/runs?event=push&branch=v9.9.9&per_page=100".into(),
        "api repos/vntrevx/Cataly/actions/runs/42/jobs?per_page=100".into(),
    ];
    want.extend(
        (500..500 + ALL.len())
            .map(|id| format!("api repos/vntrevx/Cataly/check-runs/{id}/annotations")),
    );
    want.extend(
        ALL.map(|t| format!("run download 42 -R vntrevx/Cataly -n binary-{t} --dir <tmp>")),
    );
    want.push("api --paginate repos/vntrevx/Cataly/releases?per_page=100".into());
    want.push(
        "release download v9.9.8 -R vntrevx/Cataly --dir <tmp> --pattern SHA256SUMS --pattern \
         SHA256SUMS.sig --pattern install.sh --pattern cataly-9.9.8-linux-x64 --pattern cataly-9.9.8.ts"
            .into(),
    );
    want.push("release view v9.9.9 -R vntrevx/Cataly --json isDraft,isPrerelease,assets".into());
    assert_eq!(gh, want);

    // The dry run checks the existing version and the tag it would move for each package.
    let mut want = vec!["whoami".to_string()];
    for package in ALL
        .map(|target| format!("cataly-{target}"))
        .into_iter()
        .chain(["cataly".to_string()])
    {
        want.push(format!("view {package}@{V} version"));
        want.push(format!("view {package} dist-tags --json"));
    }
    let npm: Vec<String> = s
        .calls("npm")
        .into_iter()
        .filter(|l| !l.starts_with("pack "))
        .collect();
    assert_eq!(npm, want);
}

#[test]
fn a_dry_run_signs_checks_install_and_upgrade_and_prints_every_change_in_order() {
    let s = Setup::new();
    s.on_npm(&["cataly-linux-x64"]);
    let (ok, out) = s.publish();
    assert!(ok, "{out}");

    let names = check_signed(&s);

    // Fresh install and the upgrade from 9.9.8 (not a draft or prerelease).
    assert!(
        out.contains("publish: 3/6 installs in empty homes"),
        "{out}"
    );
    assert!(out.contains("publish:   upgrade from v9.9.8\n"), "{out}");

    check_reads(&s);
    let folder = s.folder();

    // Every change, printed in order: draft, assets, npm platforms, launcher, then public latest.
    let notes = s.repo.join("release-notes/v9.9.9.md");
    let mut want = vec![format!(
        "dry-run: 'gh' 'release' 'create' 'v9.9.9' '-R' 'vntrevx/Cataly' '--draft' '--verify-tag' \
         '--title' 'v9.9.9' '--notes-file' '{}'",
        notes.display()
    )];
    want.extend(names.iter().map(|n| {
        format!(
            "dry-run: 'gh' 'release' 'upload' 'v9.9.9' '-R' 'vntrevx/Cataly' '{}/{n}'",
            folder.display()
        )
    }));
    for p in [
        "cataly-linux-arm64",
        "cataly-darwin-arm64",
        "cataly-windows-x64",
        "cataly",
    ] {
        want.push(format!(
            "dry-run: 'npm' 'publish' '{}/{p}-{V}.tgz' '--tag' 'latest'",
            folder.display()
        ));
    }
    want.push(
        "dry-run: 'gh' 'release' 'edit' 'v9.9.9' '-R' 'vntrevx/Cataly' '--draft=false' '--latest'"
            .into(),
    );
    assert_eq!(Setup::dry_runs(&out), want, "{out}");
    assert!(
        out.contains("publish:   cataly-linux-x64@9.9.9 is already on npm"),
        "{out}"
    );

    // A rerun keeps the signed folder and checks it instead of signing again.
    let before = s.signed();
    let (ok, out) = s.publish();
    assert!(ok, "{out}");
    assert!(
        out.contains("kept from an earlier run; checking it"),
        "{out}"
    );
    assert_eq!(s.signed(), before);
    assert!(!s.calls("gh").iter().any(|l| l.starts_with("run download")));
}

#[test]
fn upgrades_from_both_030_binaries_gate_publication_even_when_skipping_releases() {
    let s = Setup::new();
    // Only the signed 0.3.0 installer selects a distinct binary.
    previous(
        &s.root,
        "0.3.0",
        br#"binary="$1/cataly-0.3.0-linux-x64"
if [ "${CATALY_EDITION:-full}" = core ]; then binary="$binary-core"; fi
exec "$binary" install --from "$1"
"#,
    );
    s.answer(
        "releases",
        &json!([
            { "tag_name": "v0.3.0", "draft": false, "prerelease": false,
              "assets": [{"name": "SHA256SUMS"}, {"name": "cataly-0.3.0.ts"},
                         {"name": "cataly-0.3.0-linux-x64"}, {"name": "cataly-0.3.0-linux-x64-core"}] },
            { "tag_name": format!("v{PREV}"), "draft": false, "prerelease": false,
              "assets": [{"name": "SHA256SUMS"}, {"name": format!("cataly-{PREV}.ts")},
                         {"name": format!("cataly-{PREV}-linux-x64-core")}] }
        ]),
    );
    // The publisher's own install, hub, config and state must stay outside every smoke home.
    let owner = [
        "home/.local/bin/cataly",
        "xdg/data/cataly/current/cataly",
        "xdg/run/fake-hub",
        "xdg/config/cataly/config.toml",
        "xdg/state/cataly/cataly.db",
    ];
    for path in owner {
        write_mode(&s.root.join(path), b"owner", 0o600);
    }
    let check_owner = || {
        for path in owner {
            let bytes = std::fs::read(s.root.join(path)).unwrap();
            assert_eq!(bytes, b"owner", "{path}");
        }
    };
    let fakes = s.root.join("fakes");
    for suffix in ["", "-core"] {
        let refuse = fakes.join(format!("cataly-0.3.0{suffix}.refuse-update"));
        std::fs::write(&refuse, "").unwrap();
        let (ok, out) = s.publish();
        assert!(
            !ok && out.contains(&format!("failed over cataly-0.3.0-linux-x64{suffix}\n")),
            "{out}"
        );
        assert!(Setup::dry_runs(&out).is_empty(), "{out}");
        std::fs::remove_file(refuse).unwrap();
    }

    // A failed rollback and a successful one that restores different but still runnable
    // bytes must both stop a real (non-dry) attempt before the first remote write.
    for (fault, error) in [
        (
            "cataly-9.9.9.refuse-rollback",
            "cataly rollback to cataly-0.3.0-linux-x64 failed",
        ),
        (
            "cataly-0.3.0-core.damage-previous",
            "cataly rollback did not restore cataly-0.3.0-linux-x64-core",
        ),
    ] {
        let path = fakes.join(fault);
        std::fs::write(&path, "").unwrap();
        let (ok, out) = s.invoke(&[]);
        assert!(!ok && out.contains(error), "{out}");
        let ops = s.operations();
        for write in [
            "gh release create",
            "gh release upload",
            "gh release edit",
            "npm publish ",
            "npm dist-tag add",
        ] {
            assert!(!ops.contains(write), "{ops}");
        }
        check_owner();
        std::fs::remove_file(path).unwrap();
    }

    let (ok, out) = s.publish();
    assert!(ok, "{out}");
    assert!(out.contains("upgrade from v9.9.8\n"), "{out}");
    check_owner();
    let mut smoke = out
        .lines()
        .filter_map(|line| line.strip_prefix("smoke: ")?.split_once(' '));
    for old in ["0.3.0", "0.3.0", "0.3.0-core", "0.3.0-core", PREV] {
        assert_eq!(smoke.next(), Some((old, "hub")), "{out}");
        assert_eq!(smoke.next(), Some((old, "update")), "{out}");
        assert_eq!(smoke.next(), Some((V, "hub")), "{out}");
    }
    assert_eq!(smoke.next(), None, "{out}");
}

#[test]
fn unavailable_packages_and_missing_tags_keep_the_release_a_draft_until_resumed() {
    let s = Setup::new();
    let unavailable = s.data("npm").join("unavailable-cataly-windows-x64");
    std::fs::write(&unavailable, "").unwrap();
    let (ok, out) = s.invoke(&[]);
    assert!(
        !ok && out.contains("could not download cataly-windows-x64@9.9.9"),
        "{out}"
    );
    let ops = s.operations();
    assert!(ops.contains("gh release download v9.9.9"), "{ops}");
    assert!(!ops.contains("/cataly-9.9.9.tgz --tag"), "{ops}");
    assert!(!ops.contains("gh release edit"), "{ops}");

    // Once every platform is downloadable, the launcher may be published, but its tag has
    // not propagated. Neither release assets nor package versions can be uploaded twice.
    std::fs::remove_file(unavailable).unwrap();
    std::fs::write(s.data("npm").join("hold-tag-cataly"), "").unwrap();
    let (ok, out) = s.invoke(&[]);
    assert!(!ok && out.contains("dist-tag latest of cataly"), "{out}");
    let ops = s.operations();
    let (before, after) = ops.split_once("npm publish ").unwrap();
    for target in ALL {
        assert!(
            before.contains(&format!("npm pack cataly-{target}@{V} ")),
            "{ops}"
        );
        assert!(
            before.contains(&format!("npm view cataly-{target} dist-tags ")),
            "{ops}"
        );
    }
    assert!(after.contains("/cataly-9.9.9.tgz --tag latest"), "{ops}");
    assert!(!after.contains("gh release edit"), "{ops}");

    let (ok, out) = s.invoke(&[]);
    assert!(ok, "{out}");
    let ops = s.operations();
    assert!(!ops.contains("npm publish "), "{ops}");
    let (before, _) = ops.split_once("gh release edit v9.9.9").unwrap();
    let (checked, confirmed) = before
        .split_once("npm dist-tag add cataly@9.9.9 latest")
        .unwrap();
    assert!(checked.contains("npm pack cataly@9.9.9 "), "{ops}");
    assert!(confirmed.contains("npm view cataly dist-tags "), "{ops}");
    assert!(ops.contains("--draft=false --latest"), "{ops}");

    let (ok, out) = s.invoke(&[]);
    assert!(ok, "{out}");
    let ops = s.operations();
    assert!(!ops.contains("npm publish "), "{ops}");
    assert!(!ops.contains("npm dist-tag add"), "{ops}");
    assert!(!ops.contains("gh release edit"), "{ops}");
}

#[test]
fn a_stale_release_cannot_move_latest_on_either_service() {
    let s = Setup::new();
    s.releases(true);
    let tags = s.data("npm").join("dist-tags-cataly-linux-x64.json");
    std::fs::write(&tags, r#"{"latest":"9.10.0"}"#).unwrap();
    let (ok, out) = s.invoke(&[]);
    assert!(!ok && out.contains("newer stable release v9.10.0"), "{out}");
    let ops = s.operations();
    assert!(!ops.contains("gh release create"), "{ops}");
    assert!(!ops.contains("npm publish "), "{ops}");

    // GitHub may still be a draft when a newer version has already reached the registry.
    s.releases(false);
    let (ok, out) = s.invoke(&[]);
    assert!(!ok && out.contains("newer than 9.9.9"), "{out}");
    let ops = s.operations();
    assert!(!ops.contains("npm publish "), "{ops}");
    assert!(!ops.contains("gh release edit"), "{ops}");

    // Nor can resuming an existing package retag latest backwards.
    s.on_npm(&["cataly-linux-x64"]);
    std::fs::write(tags, r#"{"latest":"9.10.0"}"#).unwrap();
    let (ok, out) = s.invoke(&[]);
    assert!(!ok && out.contains("newer than 9.9.9"), "{out}");
    let ops = s.operations();
    assert!(!ops.contains("npm dist-tag add"), "{ops}");
    assert!(!ops.contains("gh release edit"), "{ops}");
}

#[test]
fn prerelease_confirms_next_before_publication_without_changing_latest() {
    let s = Setup::new();
    s.releases(true);
    let tags = s.data("npm").join("dist-tags-cataly.json");
    std::fs::write(&tags, r#"{"latest":"9.10.0"}"#).unwrap();
    let (ok, out) = s.invoke(&["--prerelease"]);
    assert!(ok, "{out}");
    let ops = s.operations();
    let (before, _) = ops.split_once("gh release edit v9.9.9").unwrap();
    let (_, after) = before.split_once("/cataly-9.9.9.tgz --tag next").unwrap();
    assert!(after.contains("npm view cataly@9.9.9 version"), "{ops}");
    assert!(after.contains("npm pack cataly@9.9.9 "), "{ops}");
    assert!(after.contains("npm view cataly dist-tags "), "{ops}");
    assert!(ops.contains("--draft=false --prerelease"), "{ops}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&std::fs::read(tags).unwrap()).unwrap(),
        json!({"latest": "9.10.0", "next": V})
    );
}

#[test]
fn neither_a_changed_previous_installer_nor_a_changed_registry_tarball_is_trusted() {
    let s = Setup::new();
    let installer = s.data("gh").join(format!("release-v{PREV}/install.sh"));
    let original = std::fs::read(&installer).unwrap();
    std::fs::write(&installer, "exit 1\n").unwrap();
    let (ok, out) = s.publish();
    assert!(
        !ok && out.contains("does not match its signed SHA256SUMS"),
        "{out}"
    );
    std::fs::write(installer, original).unwrap();

    let archive = s.data("npm").join("cataly-linux-x64-9.9.9.tgz");
    std::fs::write(archive, "different").unwrap();
    let (ok, out) = s.invoke(&[]);
    assert!(!ok && out.contains("on npm differs"), "{out}");
    let ops = s.operations();
    assert!(!ops.contains("npm dist-tag add"), "{ops}");
    assert!(!ops.contains("npm publish "), "{ops}");
    assert!(!ops.contains("gh release edit"), "{ops}");
}

#[test]
fn a_failed_run_is_refused() {
    let s = Setup::new();
    let commit = sh("git rev-parse HEAD", &s.repo);
    s.run(&commit, "failure");
    let (ok, out) = s.publish();
    assert!(!ok, "{out}");
    assert!(
        out.contains(&format!(
            "publish: the release run {RUN_URL} ended 'failure'; nothing of it is published"
        )),
        "{out}"
    );
    // A successful run of another commit is refused as well.
    s.run(&"f".repeat(40), "success");
    let (ok, out) = s.publish();
    assert!(!ok, "{out}");
    assert!(out.contains("built another commit than v9.9.9"), "{out}");
    assert!(!s.calls("gh").iter().any(|l| l.starts_with("run download")));
    assert!(!s.folder().exists());
}

#[test]
fn a_digest_mismatch_is_refused() {
    let s = Setup::new();
    s.digest(503, "windows-x64", &"a".repeat(64));
    let (ok, out) = s.publish();
    assert!(!ok, "{out}");
    assert!(
        out.contains(&format!(
            "publish: cataly-{V}-windows-x64 from {RUN_URL} has SHA-256 {}; its build job reported {}",
            s.digests[3],
            "a".repeat(64)
        )),
        "{out}"
    );
    assert!(!s.folder().exists());
    assert!(Setup::dry_runs(&out).is_empty(), "{out}");

    // A build job that reported no digest is refused before any download.
    s.answer("check-runs/502/annotations", &json!([]));
    let (ok, out) = s.publish();
    assert!(!ok, "{out}");
    assert!(out.contains("the darwin-arm64 build job of"), "{out}");
    assert!(!s.calls("gh").iter().any(|l| l.starts_with("run download")));
}

#[test]
fn an_obsolete_build_stamp_is_never_signed_even_with_a_matching_digest() {
    let s = Setup::new();
    let dir = s.data("gh").join("artifacts/binary-darwin-arm64");
    let name = format!("cataly-{V}-darwin-arm64");
    let mut bytes = std::fs::read(dir.join(&name)).unwrap();
    bytes.extend(b":full");
    std::fs::write(dir.join(&name), &bytes).unwrap();
    s.digest(502, "darwin-arm64", &sha256(&bytes));
    let (ok, out) = s.publish();
    assert!(
        !ok && out.contains(&format!("{name} lacks the build stamp")),
        "{out}"
    );
    assert!(!s.folder().exists());
    assert!(Setup::dry_runs(&out).is_empty(), "{out}");
}

#[test]
fn setup_with_the_wrong_digest_is_never_signed() {
    let s = Setup::new();
    let changed = pe("another native graphical setup", 2);
    let path = s
        .data("gh")
        .join("artifacts/binary-windows-x64")
        .join(WINDOWS_SETUP);
    write_mode(&path, &changed, 0o755);
    let (ok, out) = s.publish();
    assert!(!ok, "{out}");
    assert!(
        out.contains(&format!(
            "publish: {WINDOWS_SETUP} from {RUN_URL} has SHA-256 {}; its build job reported {}",
            sha256(&changed),
            s.wizard_digest,
        )),
        "{out}"
    );
    assert!(!s.folder().exists());
    assert!(Setup::dry_runs(&out).is_empty(), "{out}");
}

#[test]
fn a_valid_signature_does_not_make_extra_or_missing_assets_publishable() {
    let s = Setup::new();
    let (ok, out) = s.publish();
    assert!(ok, "{out}");
    let folder = s.folder();
    let sums = folder.join("SHA256SUMS");
    let manifest = std::fs::read_to_string(&sums).unwrap();

    // Another validly signed binary under the old updater's filename must stop a resume.
    let alias = format!("cataly-{V}-linux-x64-core");
    let path = folder.join(&alias);
    let canonical = folder.join(format!("cataly-{V}-linux-x64"));
    std::fs::remove_file(&path).unwrap();
    let other = b"not the workflow binary";
    std::fs::write(&path, other).unwrap();
    let changed = manifest.replace(
        &format!("{}  {alias}\n", s.digests[0]),
        &format!("{}  {alias}\n", sha256(other)),
    );
    std::fs::write(&sums, changed).unwrap();
    sign_manifest(&s.root, &folder);
    let (ok, out) = s.publish();
    assert!(
        !ok && out.contains(&format!("{alias} is not identical")),
        "{out}"
    );
    assert!(Setup::dry_runs(&out).is_empty(), "{out}");
    std::fs::copy(canonical, path).unwrap();

    let extra = format!("cataly-linux-x64-core-{V}.tgz");
    let bytes = b"unexpected package";
    std::fs::write(folder.join(&extra), bytes).unwrap();
    std::fs::write(&sums, format!("{manifest}{}  {extra}\n", sha256(bytes))).unwrap();
    sign_manifest(&s.root, &folder);
    let (ok, out) = s.publish();
    assert!(
        !ok && out.contains("does not contain exactly the release assets"),
        "{out}"
    );
    assert!(Setup::dry_runs(&out).is_empty(), "{out}");
    assert!(!s.calls("gh").iter().any(|l| l.starts_with("release ")));

    std::fs::remove_file(folder.join(extra)).unwrap();
    let missing = format!("cataly-darwin-arm64-{V}.tgz");
    std::fs::remove_file(folder.join(&missing)).unwrap();
    let retained: Vec<_> = manifest
        .lines()
        .filter(|line| !line.ends_with(&missing))
        .collect();
    std::fs::write(&sums, format!("{}\n", retained.join("\n"))).unwrap();
    sign_manifest(&s.root, &folder);

    let (ok, out) = s.publish();
    assert!(!ok, "{out}");
    assert!(
        out.contains(&format!("lacks the required npm tarball {missing}")),
        "{out}"
    );
    assert!(Setup::dry_runs(&out).is_empty(), "{out}");
    assert!(!s.calls("gh").iter().any(|l| l.starts_with("release ")));
}

#[test]
fn a_published_release_is_never_added_to_or_replaced() {
    let s = Setup::new();
    let all = [
        "cataly-linux-x64",
        "cataly-linux-arm64",
        "cataly-darwin-arm64",
        "cataly-windows-x64",
        "cataly",
    ];
    s.on_npm(&all);
    let (ok, out) = s.publish();
    assert!(ok, "{out}");
    let files = s.signed();

    // Published with every asset: nothing to upload, publish or put on npm.
    s.release(false, &files);
    let (ok, out) = s.publish();
    assert!(ok, "{out}");
    assert!(Setup::dry_runs(&out).is_empty(), "{out}");
    assert!(out.contains("publish:   read back"), "{out}");
    assert!(out.contains("already published"), "{out}");

    // Published without one asset: refused, nothing uploaded.
    let lacking: Vec<_> = files
        .iter()
        .filter(|(n, _)| n != "LICENSE")
        .cloned()
        .collect();
    s.release(false, &lacking);
    let (ok, out) = s.publish();
    assert!(!ok, "{out}");
    assert!(
        out.contains(
            "the published release v9.9.9 lacks LICENSE; nothing is added to a published release"
        ),
        "{out}"
    );
    assert!(Setup::dry_runs(&out).is_empty(), "{out}");

    // An asset that differs, on a published release or a draft: refused, never replaced.
    let mut changed = files.clone();
    changed.iter_mut().find(|(n, _)| n == "LICENSE").unwrap().1 = b"another licence".to_vec();
    for draft in [false, true] {
        s.release(draft, &changed);
        let (ok, out) = s.publish();
        assert!(!ok, "{out}");
        assert!(
            out.contains("LICENSE on the release v9.9.9 differs"),
            "{out}"
        );
        assert!(Setup::dry_runs(&out).is_empty(), "{out}");
    }

    // A draft lacking assets: only those are uploaded, then it is published.
    s.release(true, &lacking);
    let (ok, out) = s.publish();
    assert!(ok, "{out}");
    assert_eq!(
        Setup::dry_runs(&out),
        [
            format!(
                "dry-run: 'gh' 'release' 'upload' 'v9.9.9' '-R' 'vntrevx/Cataly' '{}/LICENSE'",
                s.folder().display()
            ),
            "dry-run: 'gh' 'release' 'edit' 'v9.9.9' '-R' 'vntrevx/Cataly' '--draft=false' '--latest'"
                .into()
        ],
        "{out}"
    );
}
