#![cfg(feature = "mock")]

pub mod common;

#[test]
fn search_aur_url_names_the_package_of_a_split_base() {
    let (_tmp, ret, stdout) =
        common::run_normal_capturing(&["-Sss", "split-base-docs"], common::Stream::Stdout).unwrap();
    assert_eq!(ret, 0, "{stdout}");
    assert!(
        stdout
            .lines()
            .any(|l| l == "    AUR URL : https://test.com/packages/split-base-docs"),
        "{stdout}"
    );
}

#[test]
fn mounted_aur_url_keeps_its_path_and_drops_credentials() {
    let (_tmp, ret, stdout) = common::run_normal_capturing(
        &[
            "--aururl=https://user:secret@test.com/aur",
            "-Sss",
            "split-base-docs",
        ],
        common::Stream::Stdout,
    )
    .unwrap();
    assert_eq!(ret, 0, "{stdout}");
    assert!(
        stdout
            .lines()
            .any(|l| l == "    AUR URL : https://test.com/aur/packages/split-base-docs"),
        "{stdout}"
    );
}

const AURACLE_LINK: &str = "\x1b]8;;https://test.com/pkgbase/auracle-git\x1b\\\
                            auracle-git-r316.dfbd170-1\x1b]8;;\x1b\\";
const POLYBAR_LINK: &str =
    "\x1b]8;;https://test.com/pkgbase/polybar\x1b\\polybar-3.5.6-1\x1b]8;;\x1b\\";

fn assert_link_in_detail_and_summary(stderr: &str, link: &str) {
    let linked = stderr.lines().filter(|line| line.contains(link)).count();
    assert!(
        linked >= 2,
        "expected the link in both the error detail and the summary: {stderr}"
    );
}

#[test]
fn failed_aur_builds_link_their_pkgbases() {
    let (_tmp, ret, stderr) = common::run_normal_capturing(
        &[
            "-Sdd",
            "--color",
            "always",
            "--makepkg",
            "/usr/bin/false",
            "auracle-git",
            "polybar",
        ],
        common::Stream::Stderr,
    )
    .unwrap();
    assert_eq!(ret, 1, "{stderr}");
    assert_link_in_detail_and_summary(&stderr, AURACLE_LINK);
    assert_link_in_detail_and_summary(&stderr, POLYBAR_LINK);
    assert!(
        stderr
            .lines()
            .any(|line| line.contains(AURACLE_LINK) && line.contains(POLYBAR_LINK)),
        "{stderr}"
    );
}

#[test]
fn failed_aur_package_build_links_its_pkgbase() {
    use std::os::unix::fs::PermissionsExt;

    let scripts = tempfile::TempDir::new().unwrap();
    let makepkg = scripts.path().join("makepkg");
    std::fs::write(
        &makepkg,
        "#!/bin/sh\ncase \" $* \" in *\" -feA \"*) exit 1 ;; esac\nexec makepkg \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&makepkg, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (_tmp, ret, stderr) = common::run_normal_capturing(
        &[
            "-Sdd",
            "--color",
            "always",
            "--makepkg",
            makepkg.to_str().unwrap(),
            "auracle-git",
        ],
        common::Stream::Stderr,
    )
    .unwrap();
    assert_eq!(ret, 1, "{stderr}");
    assert_link_in_detail_and_summary(&stderr, AURACLE_LINK);
}

#[test]
fn unsatisfied_aur_build_links_its_pkgbase() {
    let (_tmp, ret, stderr) = common::run_normal_capturing(
        &[
            "-S",
            "--color",
            "always",
            "--pacman",
            "/usr/bin/true",
            "auracle-git",
        ],
        common::Stream::Stderr,
    )
    .unwrap();
    assert_eq!(ret, 1, "{stderr}");
    assert_link_in_detail_and_summary(&stderr, AURACLE_LINK);
}

mod normal {
    use crate::common::run_normal as run;
    include!("common/tests.rs");
}

mod combined {
    use crate::common::run_combined as run;
    include!("common/tests.rs");
}

#[cfg(feature = "mock_chroot")]
mod chroot {
    use crate::common::run_chroot as run;
    include!("common/tests.rs");
}

mod repo {
    use crate::common::run_repo as run;
    include!("common/tests.rs");
}

#[cfg(feature = "mock_chroot")]
mod repo_chroot {
    use crate::common::run_repo_chroot as run;
    include!("common/tests.rs");
}
