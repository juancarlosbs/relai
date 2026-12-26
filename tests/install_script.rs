//! Runs scripts/install.sh with a fake `curl` that serves local files, so the
//! download, checksum and install steps are exercised without the network.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/install.sh");

struct Release {
    root: TempDir,
}

impl Release {
    /// A fake release for `target` whose tarball holds a `relai` printing `fake relai`.
    fn new(target: &str) -> Self {
        let root = TempDir::new().expect("tempdir");
        let base = root.path();
        for dir in ["bin", "srv", "pkg", "dest"] {
            fs::create_dir_all(base.join(dir)).expect("mkdir");
        }
        let binary = base.join("pkg/relai");
        fs::write(&binary, "#!/bin/sh\necho fake relai\n").expect("write binary");
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).expect("chmod");
        let tarball = format!("relai-{target}.tar.gz");
        run_ok(
            Command::new("tar")
                .args(["czf"])
                .arg(base.join("srv").join(&tarball))
                .arg("-C")
                .arg(base.join("pkg"))
                .arg("relai"),
        );
        let sum = sha256_in_dir(base.join("srv"), &tarball);
        fs::write(base.join("srv").join(format!("{tarball}.sha256")), sum).expect("write sum");

        let fake_curl = format!(
            "#!/bin/sh\nout=''\nurl=''\nwhile [ $# -gt 0 ]; do case \"$1\" in -o) out=\"$2\"; shift 2;; -*) shift;; *) url=\"$1\"; shift;; esac; done\necho \"$url\" >> '{log}'\n/bin/cp \"{srv}/${{url##*/}}\" \"$out\"\n",
            log = base.join("urls.log").display(),
            srv = base.join("srv").display()
        );
        let curl = base.join("bin/curl");
        fs::write(&curl, fake_curl).expect("write curl");
        fs::set_permissions(&curl, fs::Permissions::from_mode(0o755)).expect("chmod");
        Release { root }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    fn fake_uname(&self, os: &str, arch: &str) {
        let uname = self.path("bin/uname");
        fs::write(
            &uname,
            format!("#!/bin/sh\ncase \"$1\" in -s) echo {os};; -m) echo {arch};; esac\n"),
        )
        .expect("uname");
        fs::set_permissions(&uname, fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    fn install(&self, extra_env: &[(&str, &str)]) -> Output {
        let path = format!("{}:/usr/bin:/bin", self.path("bin").display());
        let mut command = Command::new("/bin/sh");
        command
            .arg(SCRIPT)
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.path("home"))
            .env("RELAI_INSTALL_DIR", self.path("dest"));
        for (key, value) in extra_env {
            command.env(key, value);
        }
        command.output().expect("run install.sh")
    }
}

fn sha256_in_dir(dir: PathBuf, file: &str) -> Vec<u8> {
    if let Ok(out) = Command::new("sha256sum")
        .arg(file)
        .current_dir(&dir)
        .output()
        && out.status.success()
    {
        return out.stdout;
    }
    run_ok(
        Command::new("shasum")
            .args(["-a", "256"])
            .arg(file)
            .current_dir(&dir),
    )
}

fn run_ok(command: &mut Command) -> Vec<u8> {
    let out = command.output().expect("spawn");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn dest_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("dest dir")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn installs_latest_release_for_detected_platform() {
    let release = Release::new("aarch64-apple-darwin");
    release.fake_uname("Darwin", "arm64");
    let out = release.install(&[]);
    assert!(out.status.success(), "{}", text(&out.stderr));

    let installed = release.path("dest/relai");
    assert_eq!(
        fs::metadata(&installed)
            .expect("installed")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(text(&run_ok(&mut Command::new(&installed))), "fake relai\n");
    assert_eq!(dest_entries(&release.path("dest")), ["relai"]);
    let urls = fs::read_to_string(release.path("urls.log")).expect("urls");
    assert!(
        urls.contains("/releases/latest/download/relai-aarch64-apple-darwin.tar.gz\n"),
        "{urls}"
    );
    assert!(
        urls.contains("relai-aarch64-apple-darwin.tar.gz.sha256"),
        "{urls}"
    );
}

#[test]
fn pinned_version_selects_tagged_download_on_linux() {
    let release = Release::new("x86_64-unknown-linux-musl");
    release.fake_uname("Linux", "x86_64");
    let out = release.install(&[("RELAI_VERSION", "0.1.0")]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let urls = fs::read_to_string(release.path("urls.log")).expect("urls");
    assert!(
        urls.contains("/releases/download/v0.1.0/relai-x86_64-unknown-linux-musl.tar.gz\n"),
        "{urls}"
    );
}

#[test]
fn checksum_mismatch_fails_and_leaves_no_binary() {
    let release = Release::new("aarch64-unknown-linux-musl");
    release.fake_uname("Linux", "aarch64");
    let sum = release.path("srv/relai-aarch64-unknown-linux-musl.tar.gz.sha256");
    fs::write(
        &sum,
        format!(
            "{}  relai-aarch64-unknown-linux-musl.tar.gz\n",
            "0".repeat(64)
        ),
    )
    .expect("corrupt sum");

    let out = release.install(&[]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("checksum"),
        "{}",
        text(&out.stderr)
    );
    assert!(
        dest_entries(&release.path("dest")).is_empty(),
        "{:?}",
        dest_entries(&release.path("dest"))
    );
}

#[test]
fn unsupported_platform_fails_with_its_name() {
    let release = Release::new("x86_64-apple-darwin");
    release.fake_uname("FreeBSD", "riscv64");
    let out = release.install(&[]);
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("FreeBSD"),
        "{}",
        text(&out.stderr)
    );
}

#[test]
fn rosetta_shell_on_apple_silicon_gets_the_native_binary() {
    let release = Release::new("aarch64-apple-darwin");
    release.fake_uname("Darwin", "x86_64");
    let sysctl = release.path("bin/sysctl");
    fs::write(&sysctl, "#!/bin/sh\necho 1\n").expect("sysctl");
    fs::set_permissions(&sysctl, fs::Permissions::from_mode(0o755)).expect("chmod");
    let out = release.install(&[]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let urls = fs::read_to_string(release.path("urls.log")).expect("urls");
    assert!(urls.contains("relai-aarch64-apple-darwin.tar.gz"), "{urls}");
}

#[test]
fn invalid_version_is_rejected_before_download() {
    let release = Release::new("x86_64-unknown-linux-musl");
    release.fake_uname("Linux", "x86_64");
    for bad in [
        "v0/../../attacker/evil/releases/download/v1",
        "../v0.1.0",
        "v0.1.0?foo=bar",
    ] {
        let out = release.install(&[("RELAI_VERSION", bad)]);
        assert!(!out.status.success(), "{bad} should fail");
        assert!(
            text(&out.stderr).contains("invalid RELAI_VERSION"),
            "{bad}: {}",
            text(&out.stderr)
        );
    }
    assert!(!release.path("urls.log").exists(), "must not download");
}
