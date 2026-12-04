#![cfg(target_os = "linux")]

use std::fs;
#[cfg(not(feature = "mock"))]
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn command(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_paru"));
    cmd.current_dir(dir)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_CACHE_HOME", dir.join("cache"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("PARU_CONF", dir.join("paru.conf"))
        .env("PARU_TEST_CAPTURE", dir.join("capture"))
        .env("CARGO_MANIFEST_DIR", env!("CARGO_MANIFEST_DIR"))
        .env("TOKIO_WORKER_THREADS", "2")
        .env("LC_ALL", "C");
    for key in [
        "AURDEST",
        "PKGEXT",
        "PARU_DEBUG",
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "REQUEST_METHOD",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn output(cmd: &mut Command) -> Output {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!("paru timed out: {output:?}");
        }
        thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn pacman_conf(dir: &Path) -> PathBuf {
    for name in ["root", "db", "gnupg"] {
        fs::create_dir(dir.join(name)).unwrap();
    }
    fs::write(
        dir.join("pacman.conf"),
        format!(
            "[options]\nRootDir = {0}/root\nDBPath = {0}/db\nGPGDir = {0}/gnupg\n\
             LogFile = {0}/pacman.log\nArchitecture = {1}\nSigLevel = Never\nParallelDownloads = 1\n",
            dir.display(),
            std::env::consts::ARCH,
        ),
    )
    .unwrap();
    script(dir, "pacman-conf", "/bin/cat pacman.conf")
}

fn cache_clean_fixture(dir: &Path, pacman_status: i32) {
    let pacman_conf = pacman_conf(dir);
    let pacman = script(
        dir,
        "pacman",
        &format!("touch \"$PARU_TEST_CAPTURE\"\nexit {pacman_status}"),
    );
    let sudo = script(dir, "sudo", "exec \"$@\"");
    fs::write(
        dir.join("paru.conf"),
        format!(
            "[options]\nBuildDir = {0}/build\n[bin]\nPacmanConf = {1}\n\
             Pacman = {2}\nSudo = {3}\n",
            dir.display(),
            pacman_conf.display(),
            pacman.display(),
            sudo.display(),
        ),
    )
    .unwrap();

    let clone = dir.join("build/fixture");
    fs::create_dir_all(clone.join(".git")).unwrap();
    fs::write(
        clone.join(".SRCINFO"),
        "pkgbase = fixture\n\tpkgver = 1\n\tpkgrel = 1\n\tarch = any\npkgname = fixture\n",
    )
    .unwrap();
    let diffs = dir.join("cache/paru/diff");
    fs::create_dir_all(&diffs).unwrap();
    fs::write(diffs.join("fixture.diff"), "saved diff").unwrap();
    fs::write(diffs.join("keep.txt"), "keep").unwrap();
}

#[test]
fn cache_clean_preserves_pacman_status_and_aur_cleanup() {
    for mode in ["all", "repo", "aur"] {
        for pacman_status in [0, 23] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            cache_clean_fixture(dir, pacman_status);
            let result =
                output(command(dir).args(["-Sc", "--delete", "--noconfirm", "--mode", mode]));
            let expected = if mode == "aur" { 0 } else { pacman_status };
            assert_eq!(result.status.code(), Some(expected), "{mode}: {result:?}");
            assert_eq!(dir.join("capture").exists(), mode != "aur", "{mode}");
            assert_eq!(dir.join("build/fixture").exists(), mode == "repo", "{mode}");
            assert_eq!(
                dir.join("cache/paru/diff/fixture.diff").exists(),
                mode == "repo",
                "{mode}",
            );
            assert_eq!(
                fs::read(dir.join("cache/paru/diff/keep.txt")).unwrap(),
                b"keep",
            );
        }
    }
}

#[test]
fn cache_clean_reports_aur_cleanup_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    cache_clean_fixture(dir, 0);
    fs::remove_dir_all(dir.join("cache/paru/diff")).unwrap();
    fs::write(dir.join("cache/paru/diff"), "not a directory").unwrap();
    let result = output(command(dir).args(["-Sc", "--delete", "--noconfirm"]));
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert!(dir.join("capture").exists());
    assert!(!dir.join("build/fixture").exists());
}

#[test]
fn cache_clean_uses_the_enumerated_directory() {
    for delete in [false, true] {
        for case in ["parent", "absolute", "sibling"] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            cache_clean_fixture(dir, 0);
            let cache = dir.join("build/fixture");
            let outside = if case == "sibling" {
                dir.join("build/sibling")
            } else {
                dir.join("outside")
            };
            fs::create_dir(&outside).unwrap();
            let pkgbase = match case {
                "parent" => "../outside".to_string(),
                "absolute" => outside.to_str().unwrap().to_string(),
                _ => "sibling".to_string(),
            };
            fs::write(
                cache.join(".SRCINFO"),
                format!(
                    "pkgbase = {pkgbase}\n\tpkgver = 1\n\tpkgrel = 1\n\tarch = any\npkgname = fixture\n",
                ),
            )
            .unwrap();

            for repo in [&cache, &outside] {
                git(repo, &["init", "--initial-branch=master"]);
                fs::write(repo.join("tracked"), "original").unwrap();
                git(repo, &["add", "."]);
                git(repo, &["commit", "-m", "cache fixture"]);
                fs::write(repo.join("tracked"), "edited").unwrap();
                fs::write(repo.join("artifact"), "artifact").unwrap();
            }

            let mut cmd = command(dir);
            cmd.args(["-Sc", "--noconfirm", "--mode", "aur"]);
            if delete {
                cmd.arg("--delete");
            }
            let result = output(&mut cmd);
            assert!(
                result.status.success(),
                "{case}, delete={delete}: {result:?}"
            );
            assert_eq!(
                fs::read(outside.join("tracked")).unwrap(),
                b"edited",
                "{case}, delete={delete}",
            );
            assert_eq!(fs::read(outside.join("artifact")).unwrap(), b"artifact");
            if delete {
                assert!(!cache.exists(), "{case}");
            } else {
                assert_eq!(fs::read(cache.join("tracked")).unwrap(), b"original");
                assert!(!cache.join("artifact").exists(), "{case}");
            }
        }
    }
}

#[test]
fn cache_clean_does_not_follow_directory_symlinks() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    cache_clean_fixture(dir, 0);
    let outside = dir.join("outside");
    fs::rename(dir.join("build/fixture"), &outside).unwrap();
    std::os::unix::fs::symlink(&outside, dir.join("build/fixture")).unwrap();
    fs::write(outside.join("artifact"), "keep").unwrap();

    let result = output(command(dir).args(["-Sc", "--delete", "--noconfirm", "--mode", "aur"]));
    assert!(result.status.success(), "{result:?}");
    assert_eq!(fs::read(outside.join("artifact")).unwrap(), b"keep");
    assert!(dir.join("build/fixture").is_symlink());
}

#[test]
fn cache_clean_keeps_installed_packages_with_different_base_names() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    cache_clean_fixture(dir, 0);
    let local = dir.join("db/local/fixture-1-1");
    fs::create_dir_all(&local).unwrap();
    fs::write(dir.join("db/local/ALPM_DB_VERSION"), "9\n").unwrap();
    fs::write(
        local.join("desc"),
        "%NAME%\nfixture\n\n%VERSION%\n1-1\n\n%ARCH%\nany\n\n",
    )
    .unwrap();
    let mut config = fs::read_to_string(dir.join("pacman.conf")).unwrap();
    config.push_str("CleanMethod = KeepInstalled\n");
    fs::write(dir.join("pacman.conf"), config).unwrap();
    fs::write(
        dir.join("build/fixture/.SRCINFO"),
        "pkgbase = different\n\tpkgver = 1\n\tpkgrel = 1\n\tarch = any\npkgname = fixture\n",
    )
    .unwrap();
    fs::write(dir.join("build/fixture/artifact"), "keep").unwrap();

    let result = output(command(dir).args(["-Sc", "--delete", "--noconfirm", "--mode", "aur"]));
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        fs::read(dir.join("build/fixture/artifact")).unwrap(),
        b"keep"
    );
}

fn local_pkgbuild_fixture(dir: &Path) {
    let pacman_conf = pacman_conf(dir);
    let makepkg = script(
        dir,
        "makepkg",
        "test \"$*\" = --printsrcinfo\n\
         . ./PKGBUILD\n\
         printf 'pkgbase = %s\\n\\tpkgver = 1\\n\\tpkgrel = 1\\n\\tarch = any\\npkgname = %s\\n' \"$pkgname\" \"$pkgname\"",
    );
    let forbidden = script(dir, "forbidden", "exit 99");
    fs::write(
        dir.join("paru.conf"),
        format!(
            "[bin]\nPacmanConf = {}\nMakepkg = {}\nPacman = {}\nSudo = {}\n",
            pacman_conf.display(),
            makepkg.display(),
            forbidden.display(),
            forbidden.display(),
        ),
    )
    .unwrap();
    for name in [".", "unselected", "nested/wanted"] {
        let path = dir.join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("PKGBUILD"),
            "touch \"$PARU_TEST_CAPTURE\"\npkgname=unselected\n",
        )
        .unwrap();
    }
}

#[test]
fn cwd_targets_do_not_source_unselected_pkgbuilds() {
    for operation in ["-Si", "-Ss", "-S"] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        local_pkgbuild_fixture(dir);
        let wanted = dir.join("wanted");
        fs::create_dir(&wanted).unwrap();
        fs::write(wanted.join("PKGBUILD"), "pkgname=wanted\n").unwrap();
        let result = output(
            command(dir)
                .args([operation, "--pkgbuilds", "./wanted"])
                .stdin(Stdio::null()),
        );
        assert_eq!(
            result.status.success(),
            operation == "-Si",
            "{operation}: {result:?}"
        );
        assert!(wanted.join(".SRCINFO").exists(), "{result:?}");
        assert!(!dir.join("capture").exists(), "{result:?}");
        for name in [".", "unselected", "nested/wanted"] {
            assert!(!dir.join(name).join(".SRCINFO").exists());
        }
    }
}

#[test]
fn cwd_targets_read_existing_split_metadata_without_sourcing_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    local_pkgbuild_fixture(dir);
    let path = dir.join("different-directory");
    fs::create_dir(&path).unwrap();
    fs::write(
        path.join("PKGBUILD"),
        "touch \"$PARU_TEST_CAPTURE\"\nexit 99\n",
    )
    .unwrap();
    fs::write(
        path.join(".SRCINFO"),
        "pkgbase = split\n\tpkgver = 1\n\tpkgrel = 1\n\tarch = any\n\
         pkgname = member\n\tprovides = virtual\npkgname = second\n",
    )
    .unwrap();
    let result = output(command(dir).args(["-Si", "--pkgbuilds", "./member", "./second"]));
    assert!(result.status.success(), "{result:?}");
    assert!(!dir.join("capture").exists(), "{result:?}");

    let consumer = dir.join("consumer");
    fs::create_dir(&consumer).unwrap();
    fs::write(consumer.join("PKGBUILD"), "exit 99\n").unwrap();
    fs::write(
        consumer.join(".SRCINFO"),
        "pkgbase = consumer\n\tpkgver = 1\n\tpkgrel = 1\n\tarch = any\n\
         pkgname = consumer\n\tdepends = virtual\n",
    )
    .unwrap();
    let result = output(
        command(dir)
            .args(["-S", "--pkgbuilds", "./consumer"])
            .stdin(Stdio::null()),
    );
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    let plan = String::from_utf8_lossy(&result.stdout);
    assert!(plan.contains("member"), "{result:?}");
    assert!(!dir.join("capture").exists(), "{result:?}");
}

#[test]
fn explicit_build_does_not_source_the_working_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("cwd");
    fs::create_dir(&dir).unwrap();
    local_pkgbuild_fixture(&dir);
    let wanted = tmp.path().join("wanted");
    fs::create_dir(&wanted).unwrap();
    fs::write(wanted.join("PKGBUILD"), "pkgname=wanted\n").unwrap();
    let result = output(
        command(&dir)
            .args(["-B", "--pkgbuilds"])
            .arg(&wanted)
            .stdin(Stdio::null()),
    );
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert!(!dir.join("capture").exists(), "{result:?}");
    for name in [".", "unselected", "nested/wanted"] {
        assert!(!dir.join(name).join(".SRCINFO").exists());
    }
}

fn git(dir: &Path, args: &[&str]) -> Output {
    let output = output(
        Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@localhost",
            ])
            .args(args),
    );
    assert!(output.status.success(), "{output:?}");
    output
}

struct PkgbuildReview {
    tmp: tempfile::TempDir,
    committed_srcinfo: bool,
}

impl PkgbuildReview {
    fn new(options: &str, committed_srcinfo: bool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let remote = dir.join("remote");
        fs::create_dir(&remote).unwrap();
        git(&remote, &["init", "-b", "master"]);
        let pacman_conf = pacman_conf(dir);
        let pager = script(
            dir,
            "pager",
            "cat > reviewed\nprintf 'review\\n' >> \"$PARU_TEST_CAPTURE\"",
        );
        let makepkg = script(
            dir,
            "makepkg",
            "printf 'makepkg\\n' >> \"$PARU_TEST_CAPTURE\"\n\
             test \"$*\" = --printsrcinfo\n\
             . ./PKGBUILD\n\
             printf 'pkgbase = fixture\\n\\tpkgver = %s\\n\\tpkgrel = 1\\n\\tarch = any\\npkgname = fixture\\n' \"$pkgver\"",
        );
        let forbidden = script(dir, "forbidden", "exit 99");
        fs::write(
            dir.join("paru.conf"),
            format!(
                "[bin]\nPacmanConf = {0}\nPager = {1}\nMakepkg = {2}\n\
                 Pacman = {3}\nSudo = {3}\n[options]\nBuildDir = {4}/build\n\
                 AurUrl = http://127.0.0.1:9\n[fixture]\nUrl = {5}\n{options}",
                pacman_conf.display(),
                pager.display(),
                makepkg.display(),
                forbidden.display(),
                dir.display(),
                url::Url::from_directory_path(&remote).unwrap(),
            ),
        )
        .unwrap();
        Self {
            tmp,
            committed_srcinfo,
        }
    }

    fn clone_dir(&self) -> PathBuf {
        self.tmp.path().join("build/repo/fixture")
    }

    fn push(&self, version: u32) {
        let remote = self.tmp.path().join("remote");
        fs::write(
            remote.join("PKGBUILD"),
            format!(
                "pkgname=fixture\npkgver={version}\npkgrel=1\n\
                 printf 'source-{version}\\n' >> \"$PARU_TEST_CAPTURE\"\n"
            ),
        )
        .unwrap();
        if self.committed_srcinfo {
            fs::write(
                remote.join(".SRCINFO"),
                format!(
                    "pkgbase = fixture\n\tpkgver = {version}\n\tpkgrel = 1\n\tarch = any\npkgname = fixture\n"
                ),
            )
            .unwrap();
        }
        git(&remote, &["add", "."]);
        git(&remote, &["commit", "-m", "fixture"]);
    }

    fn run(&self, args: &[&str], answer: &str) -> Output {
        let dir = self.tmp.path();
        fs::write(dir.join("capture"), "").unwrap();
        fs::write(dir.join("reviewed"), "").unwrap();
        fs::write(dir.join("answer"), answer).unwrap();
        output(
            command(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdin(fs::File::open(dir.join("answer")).unwrap())
                .args(["--pkgbuilds", "--color", "never"])
                .args(args),
        )
    }

    fn refresh(&self, answer: &str) -> Output {
        self.run(&["-Sy"], answer)
    }

    fn trace(&self) -> String {
        fs::read_to_string(self.tmp.path().join("capture")).unwrap()
    }

    fn tree(&self, reference: &str) -> Vec<u8> {
        git(
            &self.clone_dir(),
            &["rev-parse", &format!("{reference}^{{tree}}")],
        )
        .stdout
    }
}

#[test]
fn pkgbuild_refresh_reviews_the_upstream_of_an_unaccepted_clone() {
    let repo = PkgbuildReview::new("GenerateSrcinfo\n", false);
    repo.push(1);
    let output = repo.refresh("n\n");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(repo.trace(), "review\n");

    repo.push(2);
    let output = repo.refresh("y\n");
    assert!(output.status.success(), "{output:?}");
    let reviewed = fs::read_to_string(repo.tmp.path().join("reviewed")).unwrap();
    assert!(reviewed.contains("pkgver=2"), "{reviewed}");
    assert!(!reviewed.contains("pkgver=1"), "{reviewed}");
    assert_eq!(repo.trace(), "review\nmakepkg\nsource-2\n");
}

#[test]
fn pkgbuild_refresh_keeps_the_accepted_tree_after_rejection() {
    for answer in ["n\n", ""] {
        let repo = PkgbuildReview::new("GenerateSrcinfo\n", false);
        repo.push(1);
        let output = repo.refresh("y\n");
        assert!(output.status.success(), "{output:?}");
        let accepted = repo.tree("HEAD");

        repo.push(2);
        let output = repo.refresh(answer);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(repo.trace(), "review\n");
        assert_eq!(repo.tree("HEAD"), accepted);
        fs::remove_file(repo.clone_dir().join(".SRCINFO")).unwrap();

        let output = repo.run(&["-Si", "fixture/fixture"], "");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(repo.trace(), "makepkg\nsource-1\n");
    }
}

#[test]
fn pkgbuild_refresh_reviews_changes_after_an_upstream_rewind() {
    let repo = PkgbuildReview::new("GenerateSrcinfo\n", false);
    for version in [1, 2] {
        repo.push(version);
        let output = repo.refresh("y\n");
        assert!(output.status.success(), "{output:?}");
    }
    let clone = repo.clone_dir();
    git(&clone, &["config", "user.name", "fixture"]);
    git(&clone, &["config", "user.email", "fixture@localhost"]);
    fs::write(clone.join("settings"), "local settings\n").unwrap();
    git(&clone, &["add", "settings"]);
    git(&clone, &["commit", "-m", "local settings"]);
    git(&clone, &["update-ref", "AUR_SEEN", "HEAD"]);
    let accepted = repo.tree("AUR_SEEN");
    let remote = repo.tmp.path().join("remote");
    git(&remote, &["reset", "--hard", "HEAD~1"]);

    let output = repo.refresh("n\n");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(repo.tree("HEAD"), accepted);
    assert_eq!(repo.tree("AUR_SEEN"), accepted);
    assert_eq!(repo.trace(), "review\n");
    let reviewed = fs::read_to_string(repo.tmp.path().join("reviewed")).unwrap();
    assert!(reviewed.contains("-pkgver=2"), "{reviewed}");
    assert!(reviewed.contains("+pkgver=1"), "{reviewed}");

    let output = repo.refresh("y\n");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(repo.tree("HEAD"), repo.tree("AUR_SEEN"));
    assert_eq!(repo.trace(), "review\nmakepkg\nsource-1\n");
    assert_eq!(
        fs::read(clone.join("settings")).unwrap(),
        b"local settings\n"
    );

    repo.push(2);
    let output = repo.refresh("y\n");
    assert!(output.status.success(), "{output:?}");
    let accepted = repo.tree("AUR_SEEN");
    git(&remote, &["reset", "--hard", "HEAD~1"]);
    fs::write(remote.join("notes"), "upstream notes\n").unwrap();
    git(&remote, &["add", "notes"]);
    git(&remote, &["commit", "-m", "upstream notes"]);
    let output = repo.refresh("n\n");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(repo.tree("HEAD"), accepted);
    assert_eq!(repo.tree("AUR_SEEN"), accepted);
    assert_eq!(repo.trace(), "review\n");
    let reviewed = fs::read_to_string(repo.tmp.path().join("reviewed")).unwrap();
    assert!(reviewed.contains("+upstream notes"), "{reviewed}");
    assert!(reviewed.contains("-pkgver=2"), "{reviewed}");
    assert!(reviewed.contains("+pkgver=1"), "{reviewed}");

    let output = repo.refresh("y\n");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(repo.tree("HEAD"), repo.tree("AUR_SEEN"));
    assert_eq!(repo.trace(), "review\nmakepkg\nsource-1\n");
    assert_eq!(
        fs::read(clone.join("settings")).unwrap(),
        b"local settings\n"
    );
    assert_eq!(fs::read(clone.join("notes")).unwrap(), b"upstream notes\n");
}

#[test]
fn pkgbuild_refresh_reviews_a_checkout_that_differs_from_its_marker() {
    for version in [1, 3] {
        let repo = PkgbuildReview::new("GenerateSrcinfo\n", false);
        for initial in [1, 2] {
            repo.push(initial);
            let output = repo.refresh("y\n");
            assert!(output.status.success(), "{output:?}");
        }
        let clone = repo.clone_dir();
        let accepted = repo.tree("AUR_SEEN");
        if version == 1 {
            git(
                &repo.tmp.path().join("remote"),
                &["reset", "--hard", "HEAD~1"],
            );
            git(&clone, &["reset", "--hard", "HEAD~1"]);
        } else {
            let pkgbuild = fs::read_to_string(clone.join("PKGBUILD")).unwrap();
            fs::write(
                clone.join("PKGBUILD"),
                pkgbuild
                    .replace("pkgver=2", "pkgver=3")
                    .replace("source-2", "source-3"),
            )
            .unwrap();
            git(&clone, &["commit", "-am", "local version"]);
        }
        let head = repo.tree("HEAD");

        let output = repo.refresh("n\n");
        assert_eq!(output.status.code(), Some(1), "{version}: {output:?}");
        assert_eq!(repo.tree("HEAD"), head);
        assert_eq!(repo.tree("AUR_SEEN"), accepted);
        assert_eq!(repo.trace(), "review\n");
        let reviewed = fs::read_to_string(repo.tmp.path().join("reviewed")).unwrap();
        assert!(
            reviewed.contains(&format!("+pkgver={version}")),
            "{reviewed}"
        );
        assert!(reviewed.contains("-pkgver=2"), "{reviewed}");
        let output = repo.run(&["-Slq"], "");
        assert!(output.stdout.is_empty(), "{version}: {output:?}");
        assert_eq!(repo.trace(), "");

        let output = repo.refresh("y\n");
        assert!(output.status.success(), "{version}: {output:?}");
        assert_eq!(repo.tree("HEAD"), repo.tree("AUR_SEEN"));
        assert_eq!(repo.trace(), format!("review\nmakepkg\nsource-{version}\n"));
    }
}

#[test]
fn pkgbuild_refresh_marks_the_merged_tree_as_accepted() {
    let repo = PkgbuildReview::new("GenerateSrcinfo\n", false);
    for version in [1, 2] {
        repo.push(version);
        let output = repo.refresh("y\n");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(repo.tree("AUR_SEEN"), repo.tree("HEAD"));
    }

    let output = repo.refresh("");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(repo.trace(), "makepkg\nsource-2\n");
    assert_eq!(
        fs::read_to_string(repo.tmp.path().join("reviewed")).unwrap(),
        ""
    );
}

#[test]
fn unaccepted_pkgbuild_repositories_are_not_loaded() {
    for committed_srcinfo in [false, true] {
        for answer in ["n\n", ""] {
            let repo = PkgbuildReview::new("", committed_srcinfo);
            repo.push(1);
            let output = repo.refresh(answer);
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            assert_eq!(repo.trace(), "review\n");

            for args in [vec!["-Slq"], vec!["-Si", "fixture/fixture"]] {
                let output = repo.run(&args, "");
                assert!(output.stdout.is_empty(), "{output:?}");
                assert_eq!(repo.trace(), "", "{args:?}: {output:?}");
            }
            for target in ["unrelated", "fixture/fixture"] {
                let output = repo.run(&["-S", target], "y\n");
                assert!(!output.status.success(), "{output:?}");
                assert_eq!(repo.trace(), "", "{target}: {output:?}");
            }
        }
    }
}

#[test]
#[cfg(not(feature = "mock"))]
fn unreviewed_pkgbuild_repositories_do_not_fall_back_to_matching_aur_packages() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    for state in ["unaccepted", "stale", "accepted"] {
        let repo = PkgbuildReview::new("", true);
        repo.push(1);
        let initial = repo.refresh(if state == "unaccepted" { "n\n" } else { "y\n" });
        assert_eq!(
            initial.status.success(),
            state != "unaccepted",
            "{initial:?}"
        );
        if state == "stale" {
            repo.push(2);
            git(&repo.clone_dir(), &["fetch"]);
            git(&repo.clone_dir(), &["reset", "--hard", "HEAD@{u}"]);
        }
        let dir = repo.tmp.path();
        let local = dir.join("db/local");
        fs::create_dir_all(local.join("fixture-1-1")).unwrap();
        fs::write(local.join("ALPM_DB_VERSION"), "9\n").unwrap();
        fs::write(
            local.join("fixture-1-1/desc"),
            "%NAME%\nfixture\n\n%VERSION%\n1-1\n\n%BASE%\nfixture\n\n\
             %DESC%\nfixture\n\n%ARCH%\nany\n\n%REASON%\n0\n\n%VALIDATION%\nnone\n",
        )
        .unwrap();
        script(
            dir,
            "makepkg",
            "printf 'makepkg\\n' >> \"$PARU_TEST_CAPTURE\"\nexit 99",
        );
        script(
            dir,
            "forbidden",
            "printf 'forbidden\\n' >> \"$PARU_TEST_CAPTURE\"\nexit 99",
        );
        let git_wrapper = script(
            dir,
            "local-git",
            "for arg; do\n\
               case \"$arg\" in clone|fetch|ls-remote)\n\
                 printf 'git-network\\n' >> \"$PARU_TEST_CAPTURE\"\nexit 99;;\n\
               esac\n\
             done\n\
             exec git \"$@\"",
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let config = dir.join("paru.conf");
        fs::write(
            &config,
            fs::read_to_string(&config)
                .unwrap()
                .replace(
                    "[bin]\n",
                    &format!("[bin]\nGit = {}\n", git_wrapper.display()),
                )
                .replace(
                    "http://127.0.0.1:9",
                    &format!("http://{}", listener.local_addr().unwrap()),
                ),
        )
        .unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let done = Arc::new(AtomicBool::new(false));
        let server_requests = requests.clone();
        let server_done = done.clone();
        let server = thread::spawn(move || {
            loop {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        if server_done.load(Ordering::Relaxed) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(err) => panic!("{err}"),
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut request = String::new();
                if reader.read_line(&mut request).unwrap() == 0 {
                    continue;
                }
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
                        break;
                    }
                    if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                request.push_str(&String::from_utf8(body).unwrap());
                server_requests.lock().unwrap().push(request);
                let response = serde_json::json!({
                    "version": 5, "type": "multiinfo", "resultcount": 1,
                    "results": [raur::Package {
                        name: "fixture".into(),
                        package_base: "fixture".into(),
                        version: "2-1".into(),
                        ..Default::default()
                    }],
                })
                .to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response.len(),
                    response
                );
            }
        });
        let operations = [
            vec!["-S", "fixture"],
            vec!["-Su"],
            vec!["-Su", "--mode=aur,pkgbuilds"],
        ];
        let run = |args: &[&str]| {
            fs::write(dir.join("capture"), "").unwrap();
            output(
                command(dir)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .stdin(Stdio::null())
                    .args(["--color", "never", "--noconfirm", "--combinedupgrade"])
                    .args(args),
            )
        };
        let blocked = operations
            .iter()
            .filter(|_| state != "accepted")
            .map(|args| {
                let before = requests.lock().unwrap().len();
                let output = run(args);
                let after = requests.lock().unwrap().len();
                let observed = requests.lock().unwrap()[before..after].to_vec();
                (args, output, repo.trace(), before, after, observed)
            })
            .collect::<Vec<_>>();
        let aur_operations = [vec!["-Sua"], vec!["-S", "--aur", "fixture"]];
        let explicit_aur = aur_operations
            .iter()
            .map(|args| {
                let before = requests.lock().unwrap().len();
                let output = run(args);
                let after = requests.lock().unwrap().len();
                (args, output, before, after)
            })
            .collect::<Vec<_>>();

        fs::rename(repo.clone_dir(), dir.join("saved-clone")).unwrap();
        let controls = operations
            .iter()
            .map(|args| {
                let before = requests.lock().unwrap().len();
                let output = run(args);
                let after = requests.lock().unwrap().len();
                (args, output, before, after)
            })
            .collect::<Vec<_>>();
        done.store(true, Ordering::Relaxed);
        server.join().unwrap();

        for (args, output, trace, before, after, observed) in blocked {
            assert_eq!(
                before, after,
                "{state} {args:?}: requests {before} -> {after}: {observed:?}; {output:?}; trace={trace:?}"
            );
            assert!(!output.status.success(), "{args:?}: {output:?}");
            assert_eq!(trace, "", "{args:?}: {output:?}");
        }
        for (args, output, before, after) in explicit_aur {
            assert!(after > before, "{state} clone {args:?}: {output:?}");
        }
        for (args, output, before, after) in controls {
            assert!(after > before, "missing clone {args:?}: {output:?}");
        }
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|request| request.contains("/rpc") && request.contains("fixture"))
        );
    }
}

#[test]
fn unavailable_pkgbuild_repositories_warn_once_per_command() {
    for downloaded in [false, true] {
        let repo = PkgbuildReview::new("", false);
        repo.push(1);
        if downloaded {
            let output = repo.refresh("n\n");
            assert_eq!(output.status.code(), Some(1), "{output:?}");
        }

        let output = repo.run(&["-Si", "a", "b", "c", "d", "e"], "");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_eq!(repo.trace(), "");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr
                .lines()
                .filter(|line| line.starts_with(":: "))
                .count(),
            1,
            "{stderr}"
        );
    }
}

#[test]
fn upstream_refs_named_aur_seen_do_not_replace_review() {
    for reference in [&["tag", "AUR_SEEN"][..], &["branch", "-m", "AUR_SEEN"][..]] {
        let repo = PkgbuildReview::new("GenerateSrcinfo\n", false);
        repo.push(1);
        git(&repo.tmp.path().join("remote"), reference);

        for answer in ["n\n", ""] {
            let output = repo.refresh(answer);
            assert_eq!(output.status.code(), Some(1), "{reference:?}: {output:?}");
            assert_eq!(repo.trace(), "review\n");
            for args in [vec!["-Slq"], vec!["-Si", "fixture/fixture"]] {
                let output = repo.run(&args, "");
                assert!(output.stdout.is_empty(), "{reference:?}: {output:?}");
                assert_eq!(repo.trace(), "");
            }
        }

        repo.push(2);
        let output = repo.refresh("y\n");
        assert!(output.status.success(), "{reference:?}: {output:?}");
        let reviewed = fs::read_to_string(repo.tmp.path().join("reviewed")).unwrap();
        assert!(reviewed.contains("pkgver=2"), "{reviewed}");
        assert!(!reviewed.contains("pkgver=1"), "{reviewed}");
        assert_eq!(repo.trace(), "review\nmakepkg\nsource-2\n");
        assert_eq!(repo.tree("AUR_SEEN"), repo.tree("HEAD"));

        let output = repo.run(&["-Slq"], "");
        assert!(output.status.success(), "{reference:?}: {output:?}");
        assert_eq!(output.stdout, b"fixture\n");
        assert_eq!(repo.trace(), "");

        repo.push(3);
        let output = repo.refresh("n\n");
        assert_eq!(output.status.code(), Some(1), "{reference:?}: {output:?}");
        assert_eq!(repo.trace(), "review\n");
        let output = repo.refresh("y\n");
        assert!(output.status.success(), "{reference:?}: {output:?}");
        assert_eq!(repo.trace(), "review\nmakepkg\nsource-3\n");
        assert_eq!(repo.tree("AUR_SEEN"), repo.tree("HEAD"));
    }
}

#[test]
fn upstream_refs_named_aur_seen_do_not_allow_loading_cached_repositories() {
    for reference in [&["tag", "AUR_SEEN"][..], &["branch", "-m", "AUR_SEEN"][..]] {
        for committed_srcinfo in [false, true] {
            let repo = PkgbuildReview::new("", committed_srcinfo);
            repo.push(1);
            git(&repo.tmp.path().join("remote"), reference);
            fs::create_dir_all(repo.clone_dir().parent().unwrap()).unwrap();
            git(repo.tmp.path(), &["clone", "remote", "build/repo/fixture"]);

            for args in [vec!["-Slq"], vec!["-Si", "fixture/fixture"]] {
                let output = repo.run(&args, "");
                assert!(output.stdout.is_empty(), "{reference:?}: {output:?}");
                assert_eq!(repo.trace(), "");
            }
        }
    }
}

#[test]
fn file_manager_reviews_the_full_tree_with_an_upstream_aur_seen_tag() {
    let repo = PkgbuildReview::new("GenerateSrcinfo\n", false);
    repo.push(1);
    git(&repo.tmp.path().join("remote"), &["tag", "AUR_SEEN"]);
    let fm = script(
        repo.tmp.path(),
        "file-manager",
        "test \"$#\" = 1\n\
         test ! -e \"$1/fixture.diff\"\n\
         cat \"$1/fixture/PKGBUILD\" > \"${PARU_TEST_CAPTURE%/*}/reviewed\"\n\
         printf 'review\\n' >> \"$PARU_TEST_CAPTURE\"",
    );
    let args = ["-Sy", "--fm", fm.to_str().unwrap()];

    repo.push(2);
    let output = repo.run(&args, "n\n");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(repo.trace(), "review\n");
    let reviewed = fs::read_to_string(repo.tmp.path().join("reviewed")).unwrap();
    assert!(reviewed.contains("pkgver=2"), "{reviewed}");

    repo.push(3);
    let output = repo.run(&args, "y\n");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(repo.trace(), "review\nmakepkg\nsource-3\n");
    let reviewed = fs::read_to_string(repo.tmp.path().join("reviewed")).unwrap();
    assert!(reviewed.contains("pkgver=3"), "{reviewed}");
    assert_eq!(repo.tree("AUR_SEEN"), repo.tree("HEAD"));
}

#[test]
fn interrupted_pkgbuild_diff_keeps_the_accepted_checkout() {
    for phase in ["merge-tree", "diff"] {
        let mut repo = PkgbuildReview::new("", true);
        repo.push(1);
        let output = repo.refresh("y\n");
        assert!(output.status.success(), "{output:?}");
        let clone = repo.clone_dir();
        fs::write(clone.join("staged-note"), "staged\n").unwrap();
        git(&clone, &["add", "staged-note"]);
        fs::write(clone.join("local-note"), "untracked\n").unwrap();
        let accepted = ["PKGBUILD", ".SRCINFO", ".git/index"]
            .map(|path| (path, fs::read(clone.join(path)).unwrap()));
        let head = repo.tree("HEAD");

        repo.committed_srcinfo = false;
        let remote = repo.tmp.path().join("remote");
        fs::remove_file(remote.join(".SRCINFO")).unwrap();
        fs::create_dir(remote.join("new")).unwrap();
        fs::write(remote.join("new/PKGBUILD"), "pkgver=2\n").unwrap();
        repo.push(2);
        let wrapper = script(
            repo.tmp.path(),
            "interrupt-git",
            &format!(
                "for arg; do\n\
                   if [ \"$arg\" = {phase} ]; then\n\
                     git \"$@\"\n\
                     printf 'interrupt\\n' >> \"$PARU_TEST_CAPTURE\"\n\
                     kill -KILL \"$PPID\"\n\
                     exit 99\n\
                   fi\n\
                 done\n\
                 exec git \"$@\""
            ),
        );
        let config = repo.tmp.path().join("paru.conf");
        let original = fs::read_to_string(&config).unwrap();
        fs::write(
            &config,
            original.replace("[bin]\n", &format!("[bin]\nGit = {}\n", wrapper.display())),
        )
        .unwrap();

        let output = repo.refresh("");
        assert!(!output.status.success(), "{phase}: {output:?}");
        assert_eq!(repo.trace(), "interrupt\n", "{phase}: {output:?}");
        fs::write(config, original).unwrap();
        assert_eq!(repo.tree("HEAD"), head);
        assert_eq!(repo.tree("AUR_SEEN"), head);
        for (path, contents) in &accepted {
            assert_eq!(
                fs::read(clone.join(path)).unwrap(),
                *contents,
                "{phase}: {path}"
            );
        }
        assert_eq!(fs::read(clone.join("staged-note")).unwrap(), b"staged\n");
        assert_eq!(fs::read(clone.join("local-note")).unwrap(), b"untracked\n");
        assert!(!clone.join(".git/MERGE_HEAD").exists());
        assert!(!clone.join("new").exists());

        let output = repo.run(&["-Slq"], "");
        assert!(output.status.success(), "{phase}: {output:?}");
        assert_eq!(output.stdout, b"fixture\n");
        assert_eq!(repo.trace(), "");

        git(&clone, &["reset", "--quiet", "HEAD", "--", "staged-note"]);
        let output = repo.refresh("y\n");
        assert!(output.status.success(), "{phase}: {output:?}");
        assert_eq!(repo.tree("HEAD"), repo.tree("AUR_SEEN"));
        assert!(clone.join("new/PKGBUILD").exists());
        assert!(repo.trace().contains("source-2\n"));
        assert_eq!(fs::read(clone.join("staged-note")).unwrap(), b"staged\n");
        assert_eq!(fs::read(clone.join("local-note")).unwrap(), b"untracked\n");
    }
}

#[test]
fn pkgbuild_diff_conflicts_leave_the_checkout_usable_for_retry() {
    let repo = PkgbuildReview::new("", true);
    let remote = repo.tmp.path().join("remote");
    fs::write(remote.join("settings"), "original\n").unwrap();
    repo.push(1);
    let output = repo.refresh("y\n");
    assert!(output.status.success(), "{output:?}");
    let clone = repo.clone_dir();
    git(&clone, &["config", "user.name", "fixture"]);
    git(&clone, &["config", "user.email", "fixture@localhost"]);
    fs::write(clone.join("settings"), "local\n").unwrap();
    git(&clone, &["commit", "-am", "local settings"]);
    git(&clone, &["update-ref", "AUR_SEEN", "HEAD"]);
    let accepted = ["PKGBUILD", ".SRCINFO", "settings", ".git/index"]
        .map(|path| (path, fs::read(clone.join(path)).unwrap()));
    let head = repo.tree("HEAD");

    fs::write(remote.join("settings"), "upstream\n").unwrap();
    repo.push(2);
    for _ in 0..2 {
        let output = repo.refresh("y\n");
        assert!(!output.status.success(), "{output:?}");
        assert_eq!(repo.trace(), "");
        assert_eq!(repo.tree("HEAD"), head);
        assert!(!clone.join(".git/MERGE_HEAD").exists());
        for (path, contents) in &accepted {
            assert_eq!(fs::read(clone.join(path)).unwrap(), *contents, "{path}");
        }
        let output = repo.run(&["-Slq"], "");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"fixture\n");
    }

    fs::write(remote.join("settings"), "local\n").unwrap();
    repo.push(3);
    let output = repo.refresh("y\n");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(repo.tree("HEAD"), repo.tree("AUR_SEEN"));
    assert_eq!(fs::read(clone.join("settings")).unwrap(), b"local\n");
    assert!(
        fs::read_to_string(clone.join("PKGBUILD"))
            .unwrap()
            .contains("pkgver=3")
    );
}

#[test]
fn file_manager_saves_local_edits_after_reviewing_the_upstream_diff() {
    for edit in [false, true] {
        let repo = PkgbuildReview::new("GenerateSrcinfo\n", false);
        repo.push(1);
        let output = repo.refresh("y\n");
        assert!(output.status.success(), "{output:?}");
        let clone = repo.clone_dir();
        git(&clone, &["config", "user.name", "fixture"]);
        git(&clone, &["config", "user.email", "fixture@localhost"]);
        let remote = repo.tmp.path().join("remote");
        fs::write(remote.join("notes"), "upstream notes\n").unwrap();
        git(&remote, &["add", "notes"]);
        git(&remote, &["commit", "-m", "upstream notes"]);
        let edit_script = if edit {
            "sed -i 's/pkgver=1/pkgver=3/;s/source-1/source-3/' \"$1/fixture/PKGBUILD\"\n"
        } else {
            ""
        };
        let fm = script(
            repo.tmp.path(),
            "file-manager",
            &format!(
                "cat \"$1/fixture.diff\" > \"${{PARU_TEST_CAPTURE%/*}}/reviewed\"\n\
                 {edit_script}\
                 printf 'review\\n' >> \"$PARU_TEST_CAPTURE\""
            ),
        );
        let output = repo.run(
            &["-Sy", "--fm", fm.to_str().unwrap(), "--savechanges"],
            "y\n",
        );
        assert!(output.status.success(), "{edit}: {output:?}");
        let version = if edit { 3 } else { 1 };
        assert_eq!(repo.trace(), format!("review\nmakepkg\nsource-{version}\n"));
        let reviewed = fs::read_to_string(repo.tmp.path().join("reviewed")).unwrap();
        assert!(reviewed.contains("+upstream notes"), "{reviewed}");
        assert_eq!(repo.tree("HEAD"), repo.tree("AUR_SEEN"));
        assert!(
            String::from_utf8(git(&clone, &["show", "HEAD:PKGBUILD"]).stdout)
                .unwrap()
                .contains(&format!("pkgver={version}"))
        );
        assert_eq!(fs::read(clone.join("notes")).unwrap(), b"upstream notes\n");
    }
}

#[test]
fn file_manager_commits_are_accepted_only_after_confirmation() {
    for save_changes in [false, true] {
        for commits in [1, 2] {
            for answer in ["n\n", "y\n"] {
                let repo = PkgbuildReview::new("GenerateSrcinfo\n", false);
                repo.push(1);
                let output = repo.refresh("y\n");
                assert!(output.status.success(), "{output:?}");
                let clone = repo.clone_dir();
                git(&clone, &["config", "user.name", "fixture"]);
                git(&clone, &["config", "user.email", "fixture@localhost"]);
                let accepted = repo.tree("AUR_SEEN");
                let remote = repo.tmp.path().join("remote");
                fs::write(remote.join("notes"), "upstream notes\n").unwrap();
                git(&remote, &["add", "notes"]);
                git(&remote, &["commit", "-m", "upstream notes"]);
                let versions = if commits == 1 { "3" } else { "3 4" };
                let edit = if save_changes {
                    "printf 'pkgrel=2\\n' >> \"$1/fixture/PKGBUILD\"\n"
                } else {
                    ""
                };
                let fm = script(
                    repo.tmp.path(),
                    "file-manager",
                    &format!(
                        "cat \"$1/fixture.diff\" > \"${{PARU_TEST_CAPTURE%/*}}/reviewed\"\n\
                         for version in {versions}; do\n\
                           sed -i \"s/^pkgver=.*/pkgver=$version/;s/source-[0-9]*/source-$version/\" \"$1/fixture/PKGBUILD\"\n\
                           git -C \"$1/fixture\" commit -am \"file manager commit $version\"\n\
                         done\n\
                         {edit}\
                         printf 'review\\n' >> \"$PARU_TEST_CAPTURE\""
                    ),
                );
                let save = if save_changes {
                    "--savechanges"
                } else {
                    "--nosavechanges"
                };
                let output = repo.run(&["-Sy", "--fm", fm.to_str().unwrap(), save], answer);
                if answer == "n\n" {
                    assert_eq!(
                        output.status.code(),
                        Some(1),
                        "{save_changes}/{commits}: {output:?}"
                    );
                    assert_eq!(repo.tree("AUR_SEEN"), accepted);
                    assert_eq!(repo.trace(), "review\n");
                    let output = repo.run(&["-Slq"], "");
                    assert!(output.stdout.is_empty(), "{output:?}");
                    assert_eq!(repo.trace(), "");
                } else {
                    assert!(
                        output.status.success(),
                        "{save_changes}/{commits}: {output:?}"
                    );
                    assert_eq!(repo.tree("HEAD"), repo.tree("AUR_SEEN"));
                    assert_eq!(
                        repo.trace(),
                        format!("review\nmakepkg\nsource-{}\n", commits + 2)
                    );
                    let pkgbuild =
                        String::from_utf8(git(&clone, &["show", "HEAD:PKGBUILD"]).stdout).unwrap();
                    assert!(
                        pkgbuild.contains(&format!("pkgver={}", commits + 2)),
                        "{pkgbuild}"
                    );
                    if save_changes {
                        assert!(pkgbuild.contains("pkgrel=2"), "{pkgbuild}");
                    }
                    assert_eq!(fs::read(clone.join("notes")).unwrap(), b"upstream notes\n");
                }
            }
        }
    }
}

#[test]
fn file_manager_can_integrate_upstream_before_accepting() {
    for local_commit in [false, true] {
        let repo = PkgbuildReview::new("GenerateSrcinfo\n", false);
        repo.push(1);
        let output = repo.refresh("y\n");
        assert!(output.status.success(), "{output:?}");
        let clone = repo.clone_dir();
        git(&clone, &["config", "user.name", "fixture"]);
        git(&clone, &["config", "user.email", "fixture@localhost"]);
        if local_commit {
            fs::write(clone.join("settings"), "local settings\n").unwrap();
            git(&clone, &["add", "settings"]);
            git(&clone, &["commit", "-m", "local settings"]);
        }
        repo.push(2);
        repo.push(3);
        let update = if local_commit {
            "rebase"
        } else {
            "merge --ff-only"
        };
        let fm = script(
            repo.tmp.path(),
            "file-manager",
            &format!(
                "git -C \"$1/fixture\" {update} '@{{u}}'\n\
                 printf 'review\\n' >> \"$PARU_TEST_CAPTURE\""
            ),
        );
        let output = repo.run(
            &["-Sy", "--fm", fm.to_str().unwrap(), "--nosavechanges"],
            "y\n",
        );
        assert!(output.status.success(), "{local_commit}: {output:?}");
        assert_eq!(
            git(&clone, &["rev-parse", "HEAD"]).stdout,
            git(&clone, &["rev-parse", "AUR_SEEN"]).stdout,
        );
        assert_eq!(repo.trace(), "review\nmakepkg\nsource-3\n");
        git(&clone, &["merge-base", "--is-ancestor", "@{u}", "HEAD"]);
        if local_commit {
            assert_eq!(
                fs::read(clone.join("settings")).unwrap(),
                b"local settings\n"
            );
        } else {
            assert_eq!(
                git(&clone, &["rev-parse", "HEAD"]).stdout,
                git(&clone, &["rev-parse", "@{u}"]).stdout,
            );
        }
        assert!(!clone.join(".git/rebase-merge").exists());
        assert!(!clone.join(".git/rebase-apply").exists());
    }
}

#[test]
fn file_manager_local_edits_preserve_upstream_rewinds() {
    for operation in ["append", "drop", "amend", "merge"] {
        let repo = PkgbuildReview::new("GenerateSrcinfo\n", false);
        for version in [1, 2] {
            repo.push(version);
            let output = repo.refresh("y\n");
            assert!(output.status.success(), "{output:?}");
        }
        let clone = repo.clone_dir();
        git(&clone, &["config", "user.name", "fixture"]);
        git(&clone, &["config", "user.email", "fixture@localhost"]);
        if operation != "append" {
            fs::write(clone.join("settings"), "local settings\n").unwrap();
            git(&clone, &["add", "settings"]);
            git(&clone, &["commit", "-m", "local settings"]);
            git(&clone, &["update-ref", "AUR_SEEN", "HEAD"]);
        }
        let remote = repo.tmp.path().join("remote");
        git(&remote, &["reset", "--hard", "HEAD~1"]);
        if operation == "merge" {
            fs::write(remote.join("notes"), "replacement upstream\n").unwrap();
            git(&remote, &["add", "notes"]);
            git(&remote, &["commit", "-m", "replacement upstream"]);
        }
        let change = match operation {
            "append" => {
                "printf 'local settings\\n' > \"$1/fixture/settings\"\n\
                         git -C \"$1/fixture\" add settings\n\
                         git -C \"$1/fixture\" commit -m 'local settings'"
            }
            "drop" => "git -C \"$1/fixture\" reset --hard HEAD~1",
            "amend" => {
                "printf 'amended settings\\n' > \"$1/fixture/settings\"\n\
                        git -C \"$1/fixture\" commit -am 'amended settings' --amend"
            }
            "merge" => "git -C \"$1/fixture\" merge --no-edit '@{u}'",
            _ => unreachable!(),
        };
        let fm = script(
            repo.tmp.path(),
            "file-manager",
            &format!(
                "cat \"$1/fixture.diff\" > \"${{PARU_TEST_CAPTURE%/*}}/reviewed\"\n\
                 {change}\n\
                 printf 'review\\n' >> \"$PARU_TEST_CAPTURE\""
            ),
        );
        let output = repo.run(
            &["-Sy", "--fm", fm.to_str().unwrap(), "--nosavechanges"],
            "y\n",
        );
        assert!(output.status.success(), "{operation}: {output:?}");
        assert_eq!(repo.tree("HEAD"), repo.tree("AUR_SEEN"));
        assert_eq!(repo.trace(), "review\nmakepkg\nsource-1\n", "{operation}");
        let reviewed = fs::read_to_string(repo.tmp.path().join("reviewed")).unwrap();
        assert!(reviewed.contains("-pkgver=2"), "{operation}: {reviewed}");
        assert!(reviewed.contains("+pkgver=1"), "{operation}: {reviewed}");
        if operation == "drop" {
            assert!(!clone.join("settings").exists());
            assert_eq!(repo.tree("HEAD"), repo.tree("@{u}"));
        } else {
            let settings = if operation == "amend" {
                "amended settings\n"
            } else {
                "local settings\n"
            };
            assert_eq!(
                fs::read_to_string(clone.join("settings")).unwrap(),
                settings
            );
            assert_eq!(repo.tree("HEAD~1"), repo.tree("@{u}"));
        }
        if operation == "merge" {
            assert_eq!(
                fs::read(clone.join("notes")).unwrap(),
                b"replacement upstream\n"
            );
        }
        assert!(!clone.join(".git/rebase-merge").exists());
        assert!(!clone.join(".git/rebase-apply").exists());
    }
}

#[test]
fn file_manager_can_reset_below_the_original_fork_point() {
    for rewind in [false, true] {
        let repo = PkgbuildReview::new("GenerateSrcinfo\n", false);
        let accepted_version = if rewind { 3 } else { 2 };
        for version in 1..=accepted_version {
            repo.push(version);
            let output = repo.refresh("y\n");
            assert!(output.status.success(), "{output:?}");
        }
        if rewind {
            git(
                &repo.tmp.path().join("remote"),
                &["reset", "--hard", "HEAD~2"],
            );
        } else {
            repo.push(3);
        }
        let fm = script(
            repo.tmp.path(),
            "file-manager",
            "git -C \"$1/fixture\" reset --hard HEAD~1\n\
             printf 'review\\n' >> \"$PARU_TEST_CAPTURE\"",
        );
        let output = repo.run(
            &["-Sy", "--fm", fm.to_str().unwrap(), "--nosavechanges"],
            "y\n",
        );
        assert!(output.status.success(), "{output:?}");
        let clone = repo.clone_dir();
        let head = git(&clone, &["rev-parse", "HEAD"]).stdout;
        assert_eq!(head, git(&clone, &["rev-parse", "AUR_SEEN"]).stdout);
        assert_eq!(head, git(&clone, &["rev-parse", "@{u}"]).stdout);
        let version = if rewind { 1 } else { 3 };
        assert_eq!(repo.trace(), format!("review\nmakepkg\nsource-{version}\n"));
        assert!(!repo.clone_dir().join(".git/rebase-merge").exists());
        assert!(!repo.clone_dir().join(".git/rebase-apply").exists());
    }
}

#[test]
fn pkgbuild_refresh_does_not_accept_a_different_tree_after_updating() {
    let repo = PkgbuildReview::new("GenerateSrcinfo\n", false);
    repo.push(1);
    let output = repo.refresh("y\n");
    assert!(output.status.success(), "{output:?}");
    let clone = repo.clone_dir();
    git(&clone, &["config", "user.name", "fixture"]);
    git(&clone, &["config", "user.email", "fixture@localhost"]);
    repo.push(2);
    let wrapper = script(
        repo.tmp.path(),
        "changed-tree-git",
        "for arg; do\n\
           if [ \"$arg\" = rebase ]; then\n\
             git \"$@\"\n\
             printf 'pkgver=999\\n' >> PKGBUILD\n\
             git commit -am 'unexpected tree'\n\
             exit 0\n\
           fi\n\
         done\n\
         exec git \"$@\"",
    );
    let config = repo.tmp.path().join("paru.conf");
    let original = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        original.replace("[bin]\n", &format!("[bin]\nGit = {}\n", wrapper.display())),
    )
    .unwrap();

    let output = repo.refresh("y\n");
    assert!(!output.status.success(), "{output:?}");
    assert!(!clone.join(".git/AUR_SEEN").exists());
    assert_eq!(repo.trace(), "review\n");
    fs::write(config, original).unwrap();
    let output = repo.run(&["-Slq"], "");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(repo.trace(), "");
}

#[test]
fn interrupted_pkgbuild_update_cannot_load_a_partial_checkout() {
    let repo = PkgbuildReview::new("GenerateSrcinfo\n", false);
    repo.push(1);
    let output = repo.refresh("y\n");
    assert!(output.status.success(), "{output:?}");
    let clone = repo.clone_dir();
    let head = repo.tree("HEAD");
    repo.push(2);
    let wrapper = script(
        repo.tmp.path(),
        "interrupt-update-git",
        "for arg; do\n\
           if [ \"$arg\" = rebase ]; then\n\
             printf 'pkgver=999\\n' >> PKGBUILD\n\
             printf 'interrupt\\n' >> \"$PARU_TEST_CAPTURE\"\n\
             kill -KILL \"$PPID\"\n\
             exit 99\n\
           fi\n\
         done\n\
         exec git \"$@\"",
    );
    let config = repo.tmp.path().join("paru.conf");
    let original = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        original.replace("[bin]\n", &format!("[bin]\nGit = {}\n", wrapper.display())),
    )
    .unwrap();

    let output = repo.refresh("y\n");
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(repo.trace(), "review\ninterrupt\n");
    assert_eq!(repo.tree("HEAD"), head);
    for state in ["AUR_SEEN", "MERGE_HEAD", "rebase-merge", "rebase-apply"] {
        assert!(!clone.join(".git").join(state).exists(), "{state}");
    }
    fs::write(config, original).unwrap();
    for args in [vec!["-Slq"], vec!["-Si", "fixture/fixture"]] {
        let output = repo.run(&args, "");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_eq!(repo.trace(), "");
    }

    let output = repo.refresh("n\n");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(repo.trace(), "review\n");
    assert!(!clone.join(".git/AUR_SEEN").exists());
    let output = repo.refresh("y\n");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(repo.trace(), "review\nmakepkg\nsource-2\n");
    assert_eq!(repo.tree("HEAD"), repo.tree("AUR_SEEN"));
}

#[test]
fn pkgbuild_repository_is_not_loaded_during_a_merge() {
    let repo = PkgbuildReview::new("", true);
    repo.push(1);
    let output = repo.refresh("y\n");
    assert!(output.status.success(), "{output:?}");
    repo.push(2);
    git(&repo.clone_dir(), &["fetch"]);
    git(
        &repo.clone_dir(),
        &["merge", "--no-ff", "--no-commit", "HEAD@{u}"],
    );
    assert_eq!(repo.tree("HEAD"), repo.tree("AUR_SEEN"));
    assert!(repo.clone_dir().join(".git/MERGE_HEAD").exists());

    for args in [vec!["-Slq"], vec!["-Si", "fixture/fixture"]] {
        let output = repo.run(&args, "");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_eq!(repo.trace(), "", "{args:?}: {output:?}");
    }
    let output = repo.run(&["-S", "fixture/fixture"], "y\n");
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(repo.trace(), "");

    git(&repo.clone_dir(), &["merge", "--abort"]);
    let output = repo.run(&["-Slq"], "");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"fixture\n");
}

#[test]
fn pkgbuild_repository_is_not_loaded_during_rebase() {
    let repo = PkgbuildReview::new("", true);
    repo.push(1);
    let output = repo.refresh("y\n");
    assert!(output.status.success(), "{output:?}");
    git(
        &repo.clone_dir(),
        &["commit", "--allow-empty", "-m", "local"],
    );
    let editor = script(
        repo.tmp.path(),
        "sequence-editor",
        "sed -i '1ibreak' \"$1\"",
    );
    git(
        &repo.clone_dir(),
        &[
            "-c",
            &format!("sequence.editor={}", editor.display()),
            "rebase",
            "-i",
            "HEAD~1",
        ],
    );
    assert_eq!(repo.tree("HEAD"), repo.tree("AUR_SEEN"));
    assert!(repo.clone_dir().join(".git/rebase-merge").is_dir());

    let output = repo.run(&["-Slq"], "");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(repo.trace(), "");

    git(&repo.clone_dir(), &["rebase", "--abort"]);
    let output = repo.run(&["-Slq"], "");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"fixture\n");
}

#[test]
fn pkgbuild_skip_review_explicitly_allows_loading_the_repository() {
    let repo = PkgbuildReview::new("SkipReview\n", false);
    repo.push(1);
    let output = repo.refresh("");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(repo.trace(), "makepkg\nsource-1\n");

    let output = repo.run(&["-Slq"], "");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"fixture\n");
    fs::remove_file(repo.clone_dir().join(".SRCINFO")).unwrap();
    let output = repo.run(&["-Si", "fixture/fixture"], "");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(repo.trace(), "makepkg\nsource-1\n");
}

#[test]
fn pkgbuild_refresh_without_confirmation_marks_the_accepted_tree() {
    let repo = PkgbuildReview::new("", false);
    repo.push(1);
    let output = repo.run(&["-Sy", "--noconfirm"], "");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(repo.trace(), "makepkg\nsource-1\n");
    assert_eq!(repo.tree("AUR_SEEN"), repo.tree("HEAD"));
    let output = repo.run(&["-Slq"], "");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"fixture\n");
}

#[test]
fn pkgbuild_url_cache_without_git_metadata_is_not_loaded() {
    for committed_srcinfo in [false, true] {
        let repo = PkgbuildReview::new("", committed_srcinfo);
        repo.push(1);
        fs::create_dir_all(repo.clone_dir()).unwrap();
        for file in ["PKGBUILD", ".SRCINFO"] {
            let source = repo.tmp.path().join("remote").join(file);
            if source.exists() {
                fs::copy(source, repo.clone_dir().join(file)).unwrap();
            }
        }

        for args in [vec!["-Slq"], vec!["-Si", "fixture/fixture"]] {
            let output = repo.run(&args, "");
            assert!(output.stdout.is_empty(), "{output:?}");
            assert_eq!(repo.trace(), "", "{args:?}: {output:?}");
        }
    }
}

#[test]
fn pkgbuild_path_repository_does_not_require_a_review_marker() {
    let repo = PkgbuildReview::new("", false);
    repo.push(1);
    let remote = repo.tmp.path().join("remote");
    let config = repo.tmp.path().join("paru.conf");
    fs::write(
        &config,
        fs::read_to_string(&config).unwrap().replace(
            &format!("Url = {}", url::Url::from_directory_path(&remote).unwrap()),
            &format!("Path = {}", remote.display()),
        ),
    )
    .unwrap();

    let output = repo.run(&["-Slq"], "");
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.ends_with(b"fixture\n"), "{output:?}");
    assert_eq!(repo.trace(), "makepkg\nsource-1\n");
}

#[cfg(not(feature = "mock"))]
fn accept(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "server received no request");
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("{err}"),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
}

#[test]
fn pgp_keys_are_passed_as_operands() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pacman_conf = pacman_conf(dir);
    let gpg = script(
        dir,
        "gpg",
        "printf '%s\\n' \"$@\" >> \"$PARU_TEST_CAPTURE\"\n\
         case \"$2\" in --list-keys) exit 1;; --recv-keys) exit 78;; *) exit 79;; esac",
    );
    let makepkg = script(
        dir,
        "makepkg",
        "printf 'makepkg\\n' >> \"$PARU_TEST_CAPTURE\"\nexit 77",
    );
    let repo = dir.join("repo");
    fs::create_dir(&repo).unwrap();
    fs::write(repo.join("PKGBUILD"), "exit 76\n").unwrap();
    fs::write(
        repo.join(".SRCINFO"),
        "pkgbase = keys-fixture\n\tpkgver = 1\n\tpkgrel = 1\n\tarch = any\n\
         \tvalidpgpkeys = --version\npkgname = keys-fixture\n",
    )
    .unwrap();
    fs::write(
        dir.join("paru.conf"),
        format!(
            "[bin]\nPacmanConf = {}\nGpg = {}\nGpgFlags = --no-options\nMakepkg = {}\n\
             Sudo = /usr/bin/true\n[fixture]\nPath = {}\n",
            pacman_conf.display(),
            gpg.display(),
            makepkg.display(),
            repo.display(),
        ),
    )
    .unwrap();
    let output = output(command(dir).args([
        "-S",
        "--pkgbuilds",
        "--noconfirm",
        "--pgpfetch",
        "fixture/keys-fixture",
    ]));
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        fs::read_to_string(dir.join("capture")).unwrap(),
        "--no-options\n--list-keys\n--\n--version\n--no-options\n--recv-keys\n--\n--version\n"
    );
}

#[test]
fn config_environment_reaches_help_before_threads_start() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pacman = script(
        dir,
        "pacman",
        "printf '%s\\n' \"$PARU_TEST_VALUE\" \"$PARU_TEST_NESTED\" \"${AURDEST-unset}\" > \"$PARU_TEST_CAPTURE\"\n\
         set -- /proc/\"$PPID\"/task/*\n\
         test -d \"$1\"\n\
         printf '%s\\n' \"$#\" >> \"$PARU_TEST_CAPTURE\"",
    );
    fs::write(
        dir.join("inner.conf"),
        "PARU_TEST_VALUE = inner\nPARU_TEST_NESTED = nested\nAURDEST =\n",
    )
    .unwrap();
    fs::write(
        dir.join("outer.conf"),
        format!(
            "PARU_TEST_VALUE = outer\nInclude = {}/inner.conf\n",
            dir.display()
        ),
    )
    .unwrap();
    fs::write(
        dir.join("paru.conf"),
        format!(
            "[bin]\nPacman = {}\n[env]\nPARU_TEST_VALUE = first\n\
             Include = {}/outer.conf\nPARU_TEST_VALUE = last\n",
            pacman.display(),
            dir.display(),
        ),
    )
    .unwrap();

    let output = output(
        command(dir)
            .env("PARU_TEST_VALUE", "inherited")
            .args(["-S", "--help"]),
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        fs::read_to_string(dir.join("capture")).unwrap(),
        "last\nnested\n\n1\n"
    );
}

fn override_build_command(dir: &Path, options: &str, overrides: &str) -> Command {
    let pacman_conf = pacman_conf(dir);
    for name in ["fixture", "other"] {
        let recipe = dir.join(name);
        fs::create_dir(&recipe).unwrap();
        fs::write(
            recipe.join("PKGBUILD"),
            format!("pkgname={name}\npkgrel=1\n"),
        )
        .unwrap();
        fs::write(
            recipe.join(".SRCINFO"),
            format!(
                "pkgbase = {name}\n\tpkgver = 1\n\tpkgrel = 1\n\tarch = any\npkgname = {name}\n"
            ),
        )
        .unwrap();
    }
    let record = "{ printf '%s' \"${0##*/}:${PWD##*/}\"; for arg do printf ' [%s]' \"$arg\"; done; printf '\\n'; } >> \"$PARU_TEST_CAPTURE\"";
    let package = "name=${PWD##*/}\nrel=$(sed -n 's/^pkgrel=//p' PKGBUILD)\nfile=$name-1-$rel-any.pkg.tar.zst";
    let makepkg = script(
        dir,
        "makepkg",
        &format!(
            "{record}\n{package}\ncase \" $* \" in\n\
             *' --packagelist '*) printf '%s/%s\\n' \"${{PKGDEST:-$PWD}}\" \"$file\";;\n\
             *' -feA '*) touch \"${{PKGDEST:-$PWD}}/$file\";;\nesac"
        ),
    );
    script(
        dir,
        "makechrootpkg",
        &format!(
            "{record}\n{package}\ncase \" $* \" in *' -feA '*) touch \"$PKGDEST/$file\";; esac"
        ),
    );
    script(dir, "arch-nspawn", "exit 0");
    let sudo = script(
        dir,
        "sudo",
        &format!(
            "case \"$1\" in\n\
               arch-nspawn) {record}\n\
                 case \"$*\" in *'/override.conf '*' true') exit \"${{PARU_TEST_SYNC_STATUS:-0}}\";; esac\n\
                 exit 0;;\n\
               cp|-v) exit 0;;\n\
             esac\nexec \"$@\""
        ),
    );
    let pacman = script(
        dir,
        "pacman",
        "for arg do case \"$arg\" in *.pkg.tar.zst) test -f \"$arg\"; exit 78;; esac; done",
    );
    fs::write(
        dir.join("paru.conf"),
        format!(
            "[options]\nSkipReview\n{options}\n\
             [bin]\nPacmanConf = {1}\nMakepkg = {2}\nPacman = {3}\nSudo = {4}\n\
             [fixture]\nPath = {0}/fixture\n[other]\nPath = {0}/other\n\
             [override.package.fixture]\n{overrides}\n",
            dir.display(),
            pacman_conf.display(),
            makepkg.display(),
            pacman.display(),
            sudo.display(),
        ),
    )
    .unwrap();
    let path = std::env::join_paths(std::iter::once(dir.to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let mut cmd = command(dir);
    cmd.env("PATH", path)
        .env_remove("PKGDEST")
        .env_remove("MAKEPKG_CONF")
        .args(["-S", "--pkgbuilds", "--noconfirm", "--config"])
        .arg(dir.join("pacman.conf"));
    cmd
}

#[test]
fn relative_pkgbuild_patch_is_applied_in_the_package_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut cmd = override_build_command(dir, "", "PkgbuildPatches = { \"bump.patch\" }");
    let original = "pkgname=fixture\npkgrel=1\n";
    fs::write(dir.join("PKGBUILD"), original).unwrap();
    fs::write(
        dir.join("bump.patch"),
        "--- a/PKGBUILD\n+++ b/PKGBUILD\n@@ -1,2 +1,2 @@\n pkgname=fixture\n-pkgrel=1\n+pkgrel=2\n",
    )
    .unwrap();
    let result = output(cmd.arg("fixture/fixture"));
    assert_eq!(
        fs::read_to_string(dir.join("fixture/PKGBUILD")).unwrap(),
        "pkgname=fixture\npkgrel=2\n",
        "{result:?}"
    );
    assert_eq!(fs::read_to_string(dir.join("PKGBUILD")).unwrap(), original);
}

#[test]
fn package_overrides_are_passed_to_makepkg_as_arguments() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let mut cmd = override_build_command(
        dir,
        "BatchInstall",
        "Overrides = { CFLAGS = \"-O3 -march=native\" }",
    );
    let result = output(cmd.args(["fixture/fixture", "other/other"]));
    let capture =
        fs::read_to_string(dir.join("capture")).unwrap_or_else(|err| panic!("{err}: {result:?}"));
    for (name, expected) in [("fixture", true), ("other", false)] {
        let prefix = format!("makepkg:{name} ");
        let lines = capture
            .lines()
            .filter(|line| line.starts_with(&prefix))
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), 4, "{capture}\n{result:?}");
        for (line, phase) in lines
            .iter()
            .zip(["--verifysource", "-ofA", "--packagelist", "-feA"])
        {
            assert!(line.contains(&format!("[{phase}]")), "{line}");
            assert_eq!(
                line.ends_with(" [CFLAGS=-O3 -march=native]"),
                expected,
                "{line}"
            );
        }
    }
}

#[test]
fn chroot_build_copy_receives_the_package_makepkg_conf() {
    for (extra_pkgs, sync_fails) in [(false, false), (true, false), (false, true)] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::create_dir_all(dir.join("chroot/root")).unwrap();
        let override_conf = dir.join("override.conf");
        let global_conf = dir.join("global.conf");
        fs::write(&override_conf, "CFLAGS=-O2\n").unwrap();
        fs::write(&global_conf, "CFLAGS=-O1\n").unwrap();
        let mut cmd = override_build_command(
            dir,
            &format!(
                "Chroot = {0}/chroot\nMakepkgConf = {0}/global.conf",
                dir.display()
            ),
            &format!(
                "MakepkgConf = {}\nOverrides = {{ CFLAGS = \"-O3\" }}",
                override_conf.display()
            ),
        );
        cmd.arg("fixture/fixture");
        if extra_pkgs {
            cmd.args(["--chrootpkgs", "extra"]);
        }
        if sync_fails {
            cmd.args(["--nofailfast", "other/other"])
                .env("PARU_TEST_SYNC_STATUS", "42");
        }
        let result = output(&mut cmd);
        let capture = fs::read_to_string(dir.join("capture"))
            .unwrap_or_else(|err| panic!("{err}: {result:?}"));
        let lines: Vec<_> = capture.lines().collect();
        let at = |prefix: &str, marker: &str| {
            lines
                .iter()
                .position(|line| line.starts_with(prefix) && line.contains(marker))
                .unwrap_or_else(|| panic!("missing {prefix} … {marker}: {capture}\n{result:?}"))
        };
        let prepare = at("makechrootpkg:fixture", "[-ofA]");
        let sync_marker = format!("[-M] [{}]", override_conf.display());
        let sync = at("sudo:", &sync_marker);
        assert!(prepare < sync, "{capture}");
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains(&sync_marker))
                .count(),
            1,
            "{capture}"
        );
        assert!(
            lines[sync].contains("/chroot/") && !lines[sync].contains("/chroot/root]"),
            "{capture}"
        );
        assert!(
            lines[sync].ends_with(if extra_pkgs { "[extra]" } else { "[true]" }),
            "{capture}"
        );
        assert!(
            lines[prepare].ends_with("[--] [-ofA] [CFLAGS=-O3]"),
            "{capture}"
        );
        if sync_fails {
            assert!(
                lines.iter().all(|line| !line.starts_with("makepkg:fixture")
                    && !(line.starts_with("makechrootpkg:fixture") && line.contains("[-feA]"))),
                "{capture}"
            );
            let other = at("makepkg:other", "[--packagelist]");
            assert!(sync < other, "{capture}");
            assert!(
                lines[other].contains(&format!("[--config] [{}]", global_conf.display())),
                "{capture}"
            );
            assert!(!lines[other].contains("[CFLAGS=-O3]"), "{capture}");
            assert_eq!(
                lines
                    .iter()
                    .filter(|line| line.starts_with("sudo:"))
                    .count(),
                2,
                "{capture}"
            );
        } else {
            let list = at("makepkg:fixture", "[--packagelist]");
            let build = at("makechrootpkg:fixture", "[-feA]");
            assert!(sync < list && list < build, "{capture}");
            assert!(
                lines[list].contains(&format!("[--config] [{}]", override_conf.display())),
                "{capture}"
            );
            assert!(
                lines[build].contains("[--] [-feA]") && lines[build].ends_with("[CFLAGS=-O3]"),
                "{capture}"
            );
        }
    }
}

#[test]
fn chroot_builds_use_the_package_list_destination() {
    for (destination, config_source) in [
        ("absolute", "explicit"),
        ("relative", "explicit"),
        ("default", "explicit"),
        ("extra-output", "explicit"),
        ("mixed", "explicit"),
        ("default", "none"),
        ("default", "masked"),
        ("absolute", "xdg"),
        ("absolute", "relative-xdg"),
        ("absolute", "legacy"),
        ("absolute", "environment"),
        ("absolute", "mflags"),
        ("absolute", "mflags-default"),
        ("absolute", "mflags-sign"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let dir = root.as_path();
        let pacman_conf = pacman_conf(dir);
        let recipe = dir.join("recipe");
        fs::create_dir(&recipe).unwrap();
        fs::create_dir_all(dir.join("chroot/root")).unwrap();
        fs::write(recipe.join("PKGBUILD"), "exit 99\n").unwrap();
        fs::write(
            recipe.join(".SRCINFO"),
            "pkgbase = fixture\n\tpkgver = 1\n\tpkgrel = 1\n\tarch = any\n\
             pkgname = fixture-one\npkgname = fixture-two\n",
        )
        .unwrap();
        let expected = match destination {
            "absolute" | "extra-output" | "mixed" => dir.join("package output"),
            "relative" => recipe.join("package output"),
            _ => recipe.clone(),
        };
        let setting = match destination {
            "absolute" | "extra-output" | "mixed" => {
                format!("PKGDEST='{}'\n", expected.display())
            }
            "relative" => "PKGDEST='package output'\n".to_string(),
            _ => String::new(),
        };
        fs::write(dir.join("makepkg.conf"), &setting).unwrap();
        let xdg_name = r"config:with\escapes";
        let xdg_dir = if config_source == "relative-xdg" {
            recipe.join("subdir").join(xdg_name)
        } else {
            dir.join(xdg_name)
        };
        let xdg_conf = xdg_dir.join("pacman/makepkg.conf");
        let legacy_conf = dir.join(".makepkg.conf");
        match config_source {
            "none" => (),
            "legacy" => fs::write(&legacy_conf, &setting).unwrap(),
            "masked" => {
                fs::create_dir_all(xdg_conf.parent().unwrap()).unwrap();
                std::os::unix::fs::symlink("/dev/null", &xdg_conf).unwrap();
                fs::write(&legacy_conf, "PKGDEST=other\n").unwrap();
            }
            _ => {
                fs::create_dir_all(xdg_conf.parent().unwrap()).unwrap();
                fs::write(&xdg_conf, &setting).unwrap();
                fs::write(&legacy_conf, "PKGDEST=other\n").unwrap();
            }
        }
        let makepkg = script(
            dir,
            "makepkg",
            "conf=${MAKEPKG_CONF:-/etc/makepkg.conf}\n\
             while :; do\n\
               case \"$1\" in\n\
                 --config|--conf) conf=$2; shift 2;;\n\
                 --config=*|--conf=*) conf=${1#*=}; shift;;\n\
                 --di=*) cd \"${1#*=}\"; shift;;\n\
                 --sign) shift;;\n\
                 *) break;;\n\
               esac\n\
             done\n\
             if test \"$conf\" != /etc/makepkg.conf; then\n\
               . \"$conf\"\n\
             elif test -r \"$XDG_CONFIG_HOME/pacman/makepkg.conf\"; then\n\
               . \"$XDG_CONFIG_HOME/pacman/makepkg.conf\"\n\
             elif test -r \"$HOME/.makepkg.conf\"; then\n\
               . \"$HOME/.makepkg.conf\"\n\
             fi\n\
             test \"$*\" = '--packagelist --ignorearch'\n\
             printf 'packagelist\\n' >> \"$PARU_TEST_CAPTURE\"\n\
             dest=${PKGDEST:-$PWD}\nmkdir -p \"$dest\"\n\
             if test \"$PARU_TEST_DESTINATION\" = extra-output; then\n\
               printf 'elsewhere/unrelated-1-1-any.pkg.tar.zst\\n'\n\
             fi\n\
             printf '%s/fixture-one-1-1-any.pkg.tar.zst\\n' \"$dest\"\n\
             if test \"$PARU_TEST_DESTINATION\" = mixed; then dest=elsewhere; fi\n\
             printf '%s/fixture-two-1-1-any.pkg.tar.zst\\n' \"$dest\"",
        );
        script(
            dir,
            "makechrootpkg",
            "printf '%s\\n' invocation \"$@\" >> \"$PARU_TEST_CAPTURE.args\"\n\
             case \" $* \" in\n\
               *' -ofA '*) printf 'prepare\\n' >> \"$PARU_TEST_CAPTURE\";;\n\
               *' -feA '*)\n\
                 printf 'build=%s\\n' \"${PKGDEST-unset}\" >> \"$PARU_TEST_CAPTURE\"\n\
                 test -d \"$PKGDEST\"\n\
                 touch \"$PKGDEST/fixture-one-1-1-any.pkg.tar.zst\"\n\
                 touch \"$PKGDEST/fixture-two-1-1-any.pkg.tar.zst\";;\n\
               *) exit 99;;\n\
             esac",
        );
        let pacman = script(
            dir,
            "pacman",
            "install=false\n\
             for arg do\n\
               case \"$arg\" in *.pkg.tar.zst)\n\
                 printf 'install=%s\\n' \"$arg\" >> \"$PARU_TEST_CAPTURE\"\n\
                 test -f \"$arg\"\ninstall=true;;\n\
               esac\n\
             done\n\
             if \"$install\"; then exit 78; fi",
        );
        let sudo = script(
            dir,
            "sudo",
            "case \"$1\" in cp|arch-nspawn|-v) exit 0;; esac\nexec \"$@\"",
        );
        script(dir, "arch-nspawn", "exit 0");
        let makepkg_setting = match config_source {
            "explicit" => format!("MakepkgConf = {}/makepkg.conf\n", dir.display()),
            _ => String::new(),
        };
        fs::write(
            dir.join("paru.conf"),
            format!(
                "[options]\nSkipReview\nChroot = {0}/chroot\n{6}\
                 [bin]\nPacmanConf = {1}\nMakepkg = {2}\nPacman = {3}\nSudo = {4}\n\
                 [fixture]\nPath = {5}\n",
                dir.display(),
                pacman_conf.display(),
                makepkg.display(),
                pacman.display(),
                sudo.display(),
                recipe.display(),
                makepkg_setting,
            ),
        )
        .unwrap();
        let path = std::env::join_paths(std::iter::once(dir.to_path_buf()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        let xdg_env = if config_source == "relative-xdg" {
            Path::new(xdg_name)
        } else {
            xdg_dir.as_path()
        };
        let mut cmd = command(dir);
        cmd.env("PATH", path)
            .env("PARU_TEST_DESTINATION", destination)
            .env("XDG_CONFIG_HOME", xdg_env)
            .env_remove("PKGDEST")
            .env_remove("MAKEPKG_CONF")
            .args(["-S", "--pkgbuilds", "--noconfirm", "--config"])
            .arg(dir.join("pacman.conf"));
        if matches!(config_source, "environment" | "mflags-default") {
            cmd.env("MAKEPKG_CONF", dir.join("makepkg.conf"));
        }
        match config_source {
            "mflags" => {
                cmd.arg(format!("--mflags=--conf={}/makepkg.conf", dir.display()));
            }
            "mflags-default" => {
                cmd.arg("--mflags=--conf /etc/makepkg.conf");
            }
            "relative-xdg" => {
                cmd.arg("--mflags=--di=subdir");
            }
            "mflags-sign" => {
                cmd.arg("--mflags=--sign");
            }
            _ => (),
        }
        cmd.args(["fixture/fixture-one", "fixture/fixture-two"]);
        let result = output(&mut cmd);
        assert!(!result.status.success(), "{destination}: {result:?}");
        let capture = fs::read_to_string(dir.join("capture")).unwrap_or_else(|err| {
            panic!(
                "{destination}: {err}\nstatus: {}\nstdout: {}\nstderr: {}",
                result.status,
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr),
            )
        });
        let args = fs::read_to_string(dir.join("capture.args")).unwrap();
        let expected_config = match config_source {
            "xdg" | "relative-xdg" | "mflags-default" | "mflags-sign" => Some(xdg_conf),
            "legacy" => Some(legacy_conf),
            _ => None,
        };
        let invocations = args.split("invocation\n").skip(1).collect::<Vec<_>>();
        assert_eq!(
            invocations.len(),
            if destination == "mixed" { 1 } else { 2 }
        );
        for invocation in invocations {
            let (devtools, makepkg) = invocation.split_once("--\n").unwrap();
            let staging = "BUILDDIR=/build\nPKGDEST=/pkgdest\nSRCDEST=/srcdest\nSRCPKGDEST=/srcpkgdest\nLOGDEST=/logdest\n";
            if let Some(config) = &expected_config {
                let config = config
                    .to_str()
                    .unwrap()
                    .replace('\\', "\\\\")
                    .replace(':', "\\:");
                let bind = format!("-D\n{config}:/build/.makepkg.conf\n");
                assert!(devtools.contains(&bind), "{config_source}: {invocation}");
                assert!(makepkg.contains(staging), "{config_source}: {invocation}");
                let nosign = makepkg.find("--nosign\n").unwrap();
                if config_source == "mflags-sign" {
                    assert!(nosign < makepkg.find("--sign\n").unwrap(), "{invocation}");
                }
            } else {
                assert!(!devtools.contains("-D\n"), "{config_source}: {invocation}");
                assert!(!makepkg.contains(staging), "{config_source}: {invocation}");
                assert!(
                    !makepkg.contains("--nosign\n"),
                    "{config_source}: {invocation}"
                );
            }
        }
        if destination == "mixed" {
            assert_eq!(capture, "prepare\npackagelist\n", "{result:?}");
        } else {
            let mut lines = capture.lines();
            assert_eq!(lines.next(), Some("prepare"), "{result:?}");
            assert_eq!(lines.next(), Some("packagelist"), "{result:?}");
            assert_eq!(
                lines.next(),
                Some(format!("build={}", expected.display()).as_str()),
                "{destination}: {result:?}"
            );
            let mut installed = lines.collect::<Vec<_>>();
            installed.sort_unstable();
            assert_eq!(
                installed,
                [
                    format!(
                        "install={}/fixture-one-1-1-any.pkg.tar.zst",
                        expected.display()
                    ),
                    format!(
                        "install={}/fixture-two-1-1-any.pkg.tar.zst",
                        expected.display()
                    ),
                ],
                "{destination}: {result:?}"
            );
        }
    }
}

#[test]
fn chroot_clears_pkgext_before_reading_pacman_configuration() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pacman_conf = script(
        dir,
        "pacman-conf",
        "printf '%s\\n' \"${PKGEXT-unset}\" > \"$PARU_TEST_CAPTURE\"\nexit 78",
    );
    fs::write(
        dir.join("paru.conf"),
        format!(
            "[bin]\nPacmanConf = {}\n[env]\nPKGEXT = .pkg.tar.configured\n",
            pacman_conf.display(),
        ),
    )
    .unwrap();

    for chroot in [false, true] {
        let mut cmd = command(dir);
        cmd.env("PKGEXT", ".pkg.tar.inherited").arg("-Q");
        if chroot {
            cmd.arg("--chroot");
        }
        let output = output(&mut cmd);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(
            fs::read_to_string(dir.join("capture")).unwrap(),
            if chroot {
                "unset\n"
            } else {
                ".pkg.tar.configured\n"
            },
        );
    }
}

#[test]
fn configured_aurdest_and_cli_select_the_cached_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pacman_conf = pacman_conf(dir);
    for name in ["configured", "environment", "cli"] {
        let repo = dir.join(name).join("repo/fixture");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "master"]);
        fs::write(repo.join("PKGBUILD"), "").unwrap();
        fs::write(
            repo.join(".SRCINFO"),
            format!("pkgbase = {name}\n\tpkgver = 1\n\tpkgrel = 1\npkgname = {name}\n"),
        )
        .unwrap();
    }
    fs::write(
        dir.join("paru.conf"),
        format!(
            "[bin]\nPacmanConf = {0}\n[env]\nAURDEST = {1}/environment\n\
             [options]\nBuildDir = {1}/configured\n\
             [fixture]\nUrl = https://paru.invalid/fixture.git\nSkipReview\n",
            pacman_conf.display(),
            dir.display(),
        ),
    )
    .unwrap();

    for (cli, expected) in [(false, "environment\n"), (true, "cli\n")] {
        let mut cmd = command(dir);
        cmd.args(["-Slq", "--pkgbuilds"]);
        if cli {
            cmd.arg("--builddir").arg(dir.join("cli"));
        }
        let output = output(&mut cmd);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
}

#[cfg(feature = "mock")]
#[test]
fn getpkgbuilds_routes_custom_and_official_repositories() {
    use std::io::Write;

    let custom_first = ["custom", "extra-staging", "core-debug"];
    let official_first = ["extra-staging", "custom", "core-debug"];
    let cases: &[(&[&str], &[&str], Option<&str>, Option<&str>, bool)] = &[
        (&["devel"], &custom_first, None, Some("devel"), false),
        (&["devel"], &official_first, Some("devel"), None, false),
        (&["custom/devel"], &custom_first, None, Some("devel"), false),
        (
            &["extra-staging/devel"],
            &custom_first,
            Some("devel"),
            None,
            false,
        ),
        (
            &["core-debug/devel"],
            &custom_first,
            Some("devel"),
            None,
            false,
        ),
        (
            &["--repo", "custom/devel"],
            &custom_first,
            Some("devel"),
            None,
            false,
        ),
        (
            &["--aur", "core-debug/devel"],
            &custom_first,
            None,
            Some("devel"),
            false,
        ),
        (
            &["custom/devel", "extra-staging/polybar"],
            &custom_first,
            Some("polybar"),
            Some("devel"),
            false,
        ),
        (&["devel"], &custom_first, None, None, true),
        (&["custom/devel"], &custom_first, None, None, true),
    ];

    for (args, repos, official, aur, pkgbuild) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let pacman_conf = pacman_conf(dir);
        fs::create_dir(dir.join("db/sync")).unwrap();
        let mut conf = fs::OpenOptions::new()
            .append(true)
            .open(dir.join("pacman.conf"))
            .unwrap();
        for repo in *repos {
            fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/repo/repo.db"),
                dir.join(format!("db/sync/{repo}.db")),
            )
            .unwrap();
            writeln!(conf, "[{repo}]\nServer = https://repo.invalid").unwrap();
        }
        let pkgctl = script(dir, "pkgctl", "printf '%s\\n' \"$@\" >> pkgctl-capture");
        let git = script(dir, "git", "printf '%s\\n' \"$@\" >> git-capture");
        let mut config = format!(
            "[options]\nAurUrl = https://aur.invalid\n[bin]\nPacmanConf = {}\nPkgctl = {}\nGit = {}\n",
            pacman_conf.display(),
            pkgctl.display(),
            git.display(),
        );
        if *pkgbuild {
            let path = dir.join("pkgbuild");
            fs::create_dir(&path).unwrap();
            fs::write(path.join("PKGBUILD"), "pkgname=devel\n").unwrap();
            fs::write(
                path.join(".SRCINFO"),
                "pkgbase = devel\n\tpkgver = 1\n\tpkgrel = 1\npkgname = devel\n",
            )
            .unwrap();
            config.push_str(&format!("[custom]\nPath = {}\n", path.display()));
        }
        fs::write(dir.join("paru.conf"), config).unwrap();

        let output = output(command(dir).arg("-G").args(*args));
        assert!(output.status.success(), "{args:?}, {repos:?}: {output:?}");
        if *pkgbuild {
            assert_eq!(
                fs::read_to_string(dir.join("devel/PKGBUILD")).unwrap(),
                "pkgname=devel\n",
                "{args:?}, {repos:?}"
            );
        }
        for (name, expected) in [
            (
                "pkgctl-capture",
                official.map(|pkg| format!("repo\nclone\n--protocol\nhttps\n{pkg}\n")),
            ),
            (
                "git-capture",
                aur.map(|pkg| {
                    format!("clone\n--no-progress\n--\nhttps://aur.invalid/{pkg}\n{pkg}\n")
                }),
            ),
        ] {
            match expected {
                Some(expected) => {
                    let capture = fs::read_to_string(dir.join(name))
                        .unwrap_or_else(|err| panic!("{args:?}, {repos:?}: {name}: {err}"));
                    assert_eq!(capture, expected, "{args:?}, {repos:?}: {name}");
                }
                None => assert!(
                    !dir.join(name).exists(),
                    "{args:?}, {repos:?}: unexpected {name}"
                ),
            }
        }
    }
}

#[cfg(not(feature = "mock"))]
#[test]
fn configured_proxy_routes_the_aur_request() {
    use std::io::{BufRead, BufReader, Read, Write};

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pacman_conf = pacman_conf(dir);
    let origin = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let aur_url = format!("http://{}", origin.local_addr().unwrap());
    fs::write(
        dir.join("paru.conf"),
        format!(
            "[bin]\nPacmanConf = {}\n[options]\nAurUrl = {}\n[env]\nhttp_proxy = http://{}\n",
            pacman_conf.display(),
            aur_url,
            proxy.local_addr().unwrap(),
        ),
    )
    .unwrap();
    let server = thread::spawn(move || {
        let mut stream = accept(&proxy);
        let mut reader = BufReader::new(&stream);
        let mut request = String::new();
        reader.read_line(&mut request).unwrap();
        let mut length = 0;
        loop {
            let mut header = String::new();
            assert_ne!(reader.read_line(&mut header).unwrap(), 0);
            if header == "\r\n" {
                break;
            }
            if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let response = serde_json::json!({
            "version": 5, "type": "search", "resultcount": 1,
            "results": [raur::Package {
                name: "startup-proxy-fixture".into(),
                version: "1-1".into(),
                ..Default::default()
            }],
        })
        .to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.len(), response).unwrap();
        (request, String::from_utf8(body).unwrap())
    });

    let output = output(command(dir).args(["-Ssq", "--aur", "startup-proxy-fixture"]));
    let (request, body) = server.join().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(request, format!("POST {aur_url}/rpc HTTP/1.1\r\n"));
    let params: Vec<_> = url::form_urlencoded::parse(body.as_bytes()).collect();
    assert!(
        params
            .iter()
            .any(|(key, value)| key == "type" && value == "search")
    );
    assert!(
        params
            .iter()
            .any(|(key, value)| key == "arg" && value == "startup-proxy-fixture")
    );
    assert_eq!(output.stdout, b"startup-proxy-fixture\n");
}

fn pkgbuild_copy_repo(dir: &Path, base: &str) {
    let pacman_conf = pacman_conf(dir);
    let forbidden = script(
        dir,
        "forbidden",
        "printf called > \"$PARU_TEST_CAPTURE\"\nexit 99",
    );
    let repo = dir.join("repo");
    for (folder, pkgbase, pkgname) in [("recipe", base, "target"), ("other", "aaa-good", "good")] {
        let path = repo.join(folder);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("PKGBUILD"), "exit 99\n").unwrap();
        fs::write(
            path.join(".SRCINFO"),
            format!("pkgbase = {pkgbase}\n\tpkgver = 1\n\tpkgrel = 1\n\tarch = any\npkgname = {pkgname}\n"),
        )
        .unwrap();
    }
    fs::write(
        dir.join("paru.conf"),
        format!(
            "[bin]\nPacmanConf = {}\nMakepkg = {}\nSudo = {}\n[fixture]\nPath = {}\n",
            pacman_conf.display(),
            forbidden.display(),
            forbidden.display(),
            repo.display(),
        ),
    )
    .unwrap();
}

#[test]
fn pkgbuild_copy_rejects_unsafe_bases_before_removing_anything() {
    for base in [
        "../outside",
        "/absolute",
        "link/outside",
        "outside/",
        "./outside",
        ".",
        "..",
        ".git",
        ".ssh",
        "-outside",
        "out side",
        "out:side",
        "out\\side",
        "café",
        "out\0side",
        "out\x1b]2;name-marker\x07side",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("work");
        fs::create_dir(&dir).unwrap();
        std::os::unix::fs::symlink(tmp.path(), dir.join("link")).unwrap();
        let base = if base == "/absolute" {
            tmp.path().join("outside").to_str().unwrap().to_owned()
        } else {
            base.to_owned()
        };
        pkgbuild_copy_repo(&dir, &base);
        let hidden = matches!(base.as_str(), ".git" | ".ssh");
        let victim = (!base.contains('\0') && !hidden).then(|| dir.join(&base));
        if let Some(victim) = &victim {
            fs::create_dir_all(victim).unwrap();
            fs::write(victim.join("PKGBUILD"), "original package\n").unwrap();
            fs::write(victim.join("marker"), "keep\n").unwrap();
        }
        fs::create_dir(dir.join("aaa-good")).unwrap();
        fs::write(dir.join("aaa-good/PKGBUILD"), "original good package\n").unwrap();

        let output = output(command(&dir).args([
            "-G",
            "--color",
            "never",
            "--pkgbuilds",
            "fixture/good",
            "fixture/target",
        ]));
        assert_eq!(output.status.code(), Some(1), "{base}: {output:?}");
        if let Some(victim) = &victim {
            assert_eq!(
                fs::read(victim.join("marker")).unwrap(),
                b"keep\n",
                "{base}"
            );
        }
        if hidden {
            assert!(!dir.join(&base).exists(), "{base}");
        }
        assert!(
            !output.stderr.iter().any(|byte| [0, 7, 27].contains(byte)),
            "{base:?}: {output:?}"
        );
        assert_eq!(
            fs::read(dir.join("aaa-good/PKGBUILD")).unwrap(),
            b"original good package\n",
            "{base}"
        );
        assert!(!dir.join("capture").exists(), "{base}");
    }
}

#[test]
fn pkgbuild_copy_rejects_overlapping_directories_before_removing_anything() {
    for (cwd, base) in [
        ("repo", "recipe"),
        (".", "repo"),
        ("repo/recipe", "nested"),
        (".", "alias"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        pkgbuild_copy_repo(dir, base);
        let source = dir.join("repo/recipe");
        fs::write(source.join("marker"), "keep source\n").unwrap();
        fs::write(dir.join("repo/PKGBUILD"), "exit 99\n").unwrap();
        fs::write(
            dir.join("repo/.SRCINFO"),
            "pkgbase = root\n\tpkgver = 1\n\tpkgrel = 1\n\tarch = any\npkgname = root\n",
        )
        .unwrap();
        std::os::unix::fs::symlink(&source, dir.join("alias")).unwrap();
        script(dir, "pacman-conf", "/bin/cat \"$PARU_TEST_PACMAN_CONF\"");
        let cwd = dir.join(cwd);
        fs::create_dir(cwd.join("aaa-good")).unwrap();
        fs::write(cwd.join("aaa-good/PKGBUILD"), "original good package\n").unwrap();
        fs::write(
            cwd.join("aaa-good/.SRCINFO"),
            "pkgbase = aaa-good\n\tpkgver = 1\n\tpkgrel = 1\n\tarch = any\npkgname = old-good\n",
        )
        .unwrap();

        let output = output(
            command(dir)
                .current_dir(&cwd)
                .env("PARU_TEST_PACMAN_CONF", dir.join("pacman.conf"))
                .args(["-G", "--pkgbuilds", "fixture/good", "fixture/target"]),
        );
        assert_eq!(output.status.code(), Some(1), "{cwd:?}: {output:?}");
        assert_eq!(fs::read(source.join("marker")).unwrap(), b"keep source\n");
        assert_eq!(fs::read(source.join("PKGBUILD")).unwrap(), b"exit 99\n");
        assert_eq!(
            fs::read(cwd.join("aaa-good/PKGBUILD")).unwrap(),
            b"original good package\n"
        );
        assert!(!dir.join("capture").exists());
        assert!(!source.join("nested").exists());
    }
}

#[test]
fn pkgbuild_copy_keeps_other_selected_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    pkgbuild_copy_repo(dir, "downloaded");
    let repo = dir.join("repo");
    let source = repo.join("aaa-good");
    fs::rename(repo.join("recipe"), &source).unwrap();
    fs::write(source.join("marker"), "keep source\n").unwrap();
    fs::write(source.join("PKGBUILD"), "target recipe\n").unwrap();
    script(dir, "pacman-conf", "/bin/cat \"$PARU_TEST_PACMAN_CONF\"");

    let output = output(
        command(dir)
            .current_dir(&repo)
            .env("PARU_TEST_PACMAN_CONF", dir.join("pacman.conf"))
            .args(["-G", "--pkgbuilds", "fixture/good", "fixture/target"]),
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(fs::read(source.join("marker")).unwrap(), b"keep source\n");
    assert_eq!(
        fs::read(source.join("PKGBUILD")).unwrap(),
        b"target recipe\n"
    );
    assert!(!repo.join("downloaded").exists());
    assert!(!dir.join("capture").exists());
}

#[test]
fn pkgbuild_copy_keeps_independent_recipe_directory_names() {
    for base in ["downloaded", "@Mixed_Name+1.0-2"] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        pkgbuild_copy_repo(dir, base);
        let destination = dir.join(base);
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("PKGBUILD"), "original\n").unwrap();
        fs::write(destination.join("marker"), "old\n").unwrap();

        let output = output(command(dir).args(["-G", "--pkgbuilds", "fixture/target"]));
        assert!(output.status.success(), "{base}: {output:?}");
        assert_eq!(
            fs::read(destination.join("PKGBUILD")).unwrap(),
            b"exit 99\n"
        );
        assert!(!destination.join("marker").exists());
        assert!(!dir.join("capture").exists());
    }
}

#[cfg(not(feature = "mock"))]
#[test]
fn aur_comments_escape_terminal_controls_after_html_decoding() {
    use std::io::{BufRead, BufReader, Read, Write};

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let pacman_conf = pacman_conf(dir);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    fs::write(
        dir.join("paru.conf"),
        format!(
            "[bin]\nPacmanConf = {}\n[options]\nAurUrl = http://{}\n",
            pacman_conf.display(),
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let server = thread::spawn(move || {
        for _ in 0..4 {
            let mut stream = accept(&listener);
            let mut reader = BufReader::new(&stream);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut length = 0;
            loop {
                let mut header = String::new();
                assert_ne!(reader.read_line(&mut header).unwrap(), 0);
                if header == "\r\n" {
                    break;
                }
                if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            let response = if request.starts_with("POST /rpc ") {
                serde_json::json!({
                    "version": 5,
                    "type": "multiinfo",
                    "resultcount": 1,
                    "results": [raur::Package {
                        name: "fixture".into(),
                        package_base: "fixture".into(),
                        version: "1-1".into(),
                        ..Default::default()
                    }],
                })
                .to_string()
            } else {
                assert_eq!(request, "GET /packages/fixture HTTP/1.1\r\n");
                "<div class='comments'><h4 class='comment-header'>naïve 日本語 &#27;[8mheader&#27;[0m</h4><div class='article-content'>first line\nbody\x1b]2;title\x07 &#27;[8mhidden&#27;[0m</div></div>".into()
            };
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.len(), response).unwrap();
        }
    });

    for color in ["never", "always"] {
        let output = output(command(dir).args(["-Gc", "--color", color, "fixture"]));
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        for expected in [
            "naïve",
            "日本語",
            r"\u{1b}[8mheader\u{1b}[0m",
            r"body\u{1b}]2;title\u{7}",
            r"\u{1b}[8mhidden\u{1b}[0m",
        ] {
            assert!(text.contains(expected), "{color}: {text:?}");
        }
        assert!(!text.contains("\x1b[8m"), "{text:?}");
        assert!(!text.contains("\x1b]2;"), "{text:?}");
        assert!(!text.contains('\x07'), "{text:?}");
        assert_eq!(text.contains('\x1b'), color == "always", "{text:?}");
    }
    server.join().unwrap();
}

#[cfg(not(feature = "mock"))]
#[test]
fn package_descriptions_and_urls_escape_terminal_controls() {
    use std::io::{BufRead, BufReader, Read, Write};

    for (name, version, url, description, rendered_name, rendered_version, rendered_description) in [
        (
            "terminal-fixture",
            "1-1",
            "https://example.org/naïve",
            "naïve 日本語 café",
            "terminal-fixture",
            "1-1",
            "naïve 日本語 café",
        ),
        (
            "terminal-fixture\x1b]2;name-marker\x07\x7f\u{009b}",
            "1\x1b]2;version-marker\x07-1",
            "https://example.org/\x1b\\\x1b]2;url-marker\x07",
            "safe\x1b]2;desc-marker\x07tail\x7f\u{009b}",
            r"terminal-fixture\u{1b}]2;name-marker\u{7}\u{7f}\u{9b}",
            r"1\u{1b}]2;version-marker\u{7}-1",
            r"safe\u{1b}]2;desc-marker\u{7}tail\u{7f}\u{9b}",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let pacman_conf = pacman_conf(dir);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        fs::write(
            dir.join("paru.conf"),
            format!(
                "[bin]\nPacmanConf = {}\n[options]\nAurUrl = http://{}\n",
                pacman_conf.display(),
                listener.local_addr().unwrap()
            ),
        )
        .unwrap();
        let server = thread::spawn(move || {
            for _ in 0..7 {
                let mut stream = accept(&listener);
                let mut reader = BufReader::new(&stream);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                assert_eq!(request, "POST /rpc HTTP/1.1\r\n");
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    assert_ne!(reader.read_line(&mut header).unwrap(), 0);
                    if header == "\r\n" {
                        break;
                    }
                    if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let info = url::form_urlencoded::parse(&body)
                    .any(|(key, value)| key == "type" && value == "info");
                let response = serde_json::json!({
                    "version": 5,
                    "type": if info { "multiinfo" } else { "search" },
                    "resultcount": 1,
                    "results": [raur::Package {
                        name: name.into(),
                        package_base: "terminal-fixture".into(),
                        version: version.into(),
                        description: Some(description.into()),
                        url: Some(url.into()),
                        ..Default::default()
                    }],
                })
                .to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.len(), response).unwrap();
            }
        });
        for mode in ["-Ss", "-Sss", "-Si"] {
            for color in ["always", "never"] {
                let output = output(command(dir).args([mode, "--aur", "--color", color, name]));
                assert!(output.status.success(), "{mode} {color}: {output:?}");
                let text = String::from_utf8(output.stdout).unwrap();
                assert!(
                    text.contains(rendered_description),
                    "{mode} {color}: {text:?}"
                );
                assert!(text.contains(rendered_name), "{mode} {color}: {text:?}");
                assert!(text.contains(rendered_version), "{mode} {color}: {text:?}");
                assert!(!text.contains("\x1b]2;url-marker"), "{text:?}");
                assert!(!text.contains("\x1b]2;desc-marker"), "{text:?}");
                assert!(!text.contains(['\x07', '\x7f', '\u{009b}']), "{text:?}");
                if color == "always" {
                    assert!(text.contains("\x1b[1m"), "{text:?}");
                    if mode != "-Si" && !url.contains('\x1b') {
                        assert!(text.contains(&format!("\x1b]8;;{url}\x1b\\")), "{text:?}");
                    }
                } else {
                    assert!(!text.contains('\x1b'), "{text:?}");
                }
                if url.contains('\x1b') {
                    assert!(!text.contains("\x1b]8;;https://example.org/"), "{text:?}");
                }
            }
        }
        let output = output(command(dir).args(["-Ssq", "--aur", "--color", "always", name]));
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, format!("{rendered_name}\n").as_bytes());
        server.join().unwrap();
    }
}

#[test]
fn pkgbuild_search_and_info_escape_terminal_metadata() {
    let repo = PkgbuildReview::new("", true);
    repo.push(1);
    let name = "terminal-fixture\x1b]2;name-marker\x07";
    let version = "1\x1b]2;version-marker\x07";
    let repository = "fixture\x07repo-marker";
    let arch = "x86_64\x1b\x1b\x1b\x1b\x1b\x07";
    let rendered_name = r"terminal-fixture\u{1b}]2;name-marker\u{7}";
    let rendered_version = r"1\u{1b}]2;version-marker\u{7}-1";
    let rendered_repository = r"fixture\u{7}repo-marker";
    let rendered_arch = r"x86_64\u{1b}\u{1b}\u{1b}\u{1b}\u{1b}\u{7}";
    let remote = repo.tmp.path().join("remote");
    fs::write(
        remote.join(".SRCINFO"),
        format!(
            "pkgbase = fixture\n\tpkgver = {version}\n\tpkgrel = 1\n\tarch = any\n\tarch = {arch}\n\
             pkgname = {name}\n\tpkgdesc = naïve 日本語 café\n\
             \turl = https://example.org/\n\tdepends_{arch} = dep\x1b]2;dep-marker\x07\n"
        ),
    )
    .unwrap();
    git(&remote, &["add", ".SRCINFO"]);
    git(&remote, &["commit", "-m", "metadata fixture"]);
    let config = repo.tmp.path().join("paru.conf");
    fs::write(
        &config,
        fs::read_to_string(&config)
            .unwrap()
            .replace("[fixture]", &format!("[{repository}]")),
    )
    .unwrap();
    let output = repo.refresh("y\n");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(repo.trace(), "review\n");

    for mode in ["-Ss", "-Sss", "-Ssq", "-Si"] {
        for color in ["always", "never"] {
            let target = if mode == "-Si" {
                name
            } else {
                "terminal-fixture"
            };
            let output = repo.run(&[mode, "--color", color, target], "");
            assert!(output.stderr.is_empty(), "{mode} {color}: {output:?}");
            assert_eq!(repo.trace(), "");
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.contains(rendered_name), "{mode} {color}: {text:?}");
            assert!(!text.contains(['\x07', '\x7f', '\u{009b}']), "{text:?}");
            for marker in ["name", "version", "repo", "dep"] {
                assert!(
                    !text.contains(&format!("\x1b]2;{marker}-marker")),
                    "{text:?}"
                );
            }
            if mode == "-Ssq" {
                assert_eq!(text, format!("{rendered_name}\n"));
            } else {
                assert!(text.contains(rendered_version), "{mode} {color}: {text:?}");
                assert!(
                    text.contains(rendered_repository),
                    "{mode} {color}: {text:?}"
                );
            }
            if color == "never" {
                assert!(!text.contains('\x1b'), "{text:?}");
            } else if mode != "-Ssq" {
                assert!(text.contains("\x1b["), "{text:?}");
            }
            if mode == "-Si" {
                assert!(
                    text.contains(&format!("Depends On {rendered_arch}")),
                    "{text:?}"
                );
                assert!(text.contains(r"dep\u{1b}]2;dep-marker\u{7}"), "{text:?}");
                if color == "never" {
                    let widths = text
                        .lines()
                        .filter_map(|line| {
                            line.split_once(": ")
                                .map(|(label, _)| label.chars().count())
                        })
                        .collect::<Vec<_>>();
                    assert!(widths.iter().all(|width| *width == widths[0]), "{text:?}");
                }
            }
        }
    }
}
