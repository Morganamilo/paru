use crate::config::Config;

use crate::exec;
use crate::print_error;
use crate::printtr;
use crate::util::ask;

use std::fs::{DirEntry, read_dir, remove_dir_all, remove_file, set_permissions};

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use alpm_utils::DbListExt;
use anyhow::{Context, Result};
use srcinfo::Srcinfo;
use tr::tr;

pub fn clean(config: &Config) -> Result<i32> {
    let mut ret = 0;
    if config.mode.repo() {
        ret = exec::pacman(config, &config.args)?.code();
    }

    if config.mode.aur() {
        let rm = config.delete >= 1;
        let remove_all = config.clean >= 2;
        let clean_method = &config.pacman.clean_method;
        let keep_installed = clean_method.iter().any(|a| a == "KeepInstalled");
        let keep_current = clean_method.iter().any(|a| a == "KeepCurrent");

        if config.mode.repo() {
            println!();
        }

        let question = if remove_all {
            tr!("Do you want to clean ALL AUR packages from cache?")
        } else {
            tr!("Do you want to clean all other AUR packages from cache?")
        };

        printtr!("Clone Directory: {}", config.fetch.clone_dir.display());

        if ask(config, &question, !remove_all) {
            clean_aur(config, keep_installed, keep_current, remove_all, rm)?;
        }

        printtr!("\nDiff Directory: {}", config.fetch.diff_dir.display());

        let question = tr!("Do you want to remove all saved diffs?");
        if ask(config, &question, true) {
            clean_diff(config)?;
        }
    }

    Ok(ret)
}

fn clean_diff(config: &Config) -> Result<()> {
    if !config.fetch.diff_dir.exists() {
        return Ok(());
    }

    let diffs = read_dir(&config.fetch.diff_dir).with_context(|| {
        tr!(
            "can't open diff dir: {}",
            config.fetch.diff_dir.display().to_string()
        )
    })?;

    for diff in diffs {
        let diff = diff?;

        if !diff.file_type()?.is_dir() && diff.path().extension().map(|s| s == "diff") == Some(true)
        {
            remove_file(diff.path())
                .with_context(|| tr!("could not remove '{}'", diff.path().display().to_string()))?;
        }
    }

    Ok(())
}

fn clean_aur(
    config: &Config,
    keep_installed: bool,
    keep_current: bool,
    remove_all: bool,
    rm: bool,
) -> Result<()> {
    if !config.fetch.clone_dir.exists() {
        return Ok(());
    }

    let cached_pkgs = read_dir(&config.fetch.clone_dir)
        .with_context(|| tr!("can't open clone dir: {}", config.fetch.clone_dir.display()))?;

    for file in cached_pkgs {
        if let Err(err) =
            clean_aur_pkg(config, &file?, remove_all, keep_installed, keep_current, rm)
        {
            print_error(config.color.error, err);
            continue;
        }
    }

    Ok(())
}

fn fix_perms(file: &Path) -> Result<()> {
    let pkg = file.join("pkg");
    let metadata = pkg.symlink_metadata()?;
    if !metadata.is_dir() {
        return Ok(());
    }
    let mut perms = metadata.permissions();
    perms.set_mode(0o755);
    set_permissions(pkg, perms)?;
    Ok(())
}

fn clean_aur_pkg(
    config: &Config,
    file: &DirEntry,
    remove_all: bool,
    keep_installed: bool,
    keep_current: bool,
    rm: bool,
) -> Result<()> {
    if !file.file_type()?.is_dir()
        || !file.path().join(".git").exists()
        || !file.path().join(".SRCINFO").exists()
    {
        return Ok(());
    }

    let _ = fix_perms(&file.path());

    if remove_all {
        return do_remove(config, &file.path(), rm);
    }

    let srcinfo = Srcinfo::from_path(file.path().join(".SRCINFO")).with_context(|| {
        let file_name = file.file_name();
        tr!(
            "could not parse .SRCINFO for '{}'",
            file_name.to_string_lossy()
        )
    })?;

    if config.clean == 1 {
        if keep_installed {
            let local_db = config.alpm.localdb();
            for pkg in &srcinfo.pkgs {
                if let Ok(pkg) = local_db.pkg(&*pkg.pkgname)
                    && pkg.version().as_str() == srcinfo.version()
                {
                    return Ok(());
                }
            }
        }

        if keep_current {
            for pkg in &srcinfo.pkgs {
                let sync_dbs = config.alpm.syncdbs();
                if let Ok(pkg) = sync_dbs.pkg(&*pkg.pkgname)
                    && pkg.version().as_str() == srcinfo.version()
                {
                    return Ok(());
                }
            }
        }
    }

    do_remove(config, &file.path(), rm)
}

fn do_remove(config: &Config, path: &Path, rm: bool) -> Result<()> {
    if rm {
        remove_dir_all(path)
            .with_context(|| tr!("could not remove '{}'", path.display().to_string()))
    } else {
        clean_untracked(config, path)
    }
}

pub fn clean_untracked(config: &Config, path: &Path) -> Result<()> {
    let mut cmd = Command::new(&config.git_bin);
    cmd.args(&config.git_flags)
        .current_dir(path)
        .args(["restore", "-SWq", "."]);
    exec::command_output(&mut cmd)?;

    let mut cmd = Command::new(&config.git_bin);
    // An explicit pathspec makes git clean recurse into untracked directories.
    cmd.args(&config.git_flags)
        .current_dir(path)
        .args(["clean", "-fx"]);
    exec::command_output(&mut cmd)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn clean_untracked_preserves_vcs_sources() {
        for subdir in ["", "package"] {
            let repo = tempfile::tempdir().unwrap();
            let path = repo.path().join(subdir);
            let git = |args: &[&str]| {
                let output = Command::new("git")
                    .current_dir(repo.path())
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .args(args)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            };

            git(&["init", "-q"]);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("PKGBUILD"), "original").unwrap();
            fs::write(path.join(".gitignore"), "*.log\n").unwrap();
            git(&["add", "."]);
            git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "-qm",
                "initial",
            ]);
            git(&["init", "--bare", path.join("upstream").to_str().unwrap()]);
            fs::write(path.join("PKGBUILD"), "modified").unwrap();
            fs::write(path.join("build.log"), "").unwrap();
            fs::write(path.join("artifact"), "").unwrap();
            fs::create_dir(path.join("src")).unwrap();
            fs::write(path.join("src/source"), "").unwrap();
            if !subdir.is_empty() {
                fs::write(repo.path().join("outside"), "").unwrap();
            }

            clean_untracked(&Config::default(), &path).unwrap();

            assert!(path.join("upstream/HEAD").is_file());
            assert!(path.join("src/source").is_file());
            assert!(!path.join("artifact").exists());
            assert!(!path.join("build.log").exists());
            assert_eq!(
                fs::read_to_string(path.join("PKGBUILD")).unwrap(),
                "original"
            );
            if !subdir.is_empty() {
                assert!(repo.path().join("outside").is_file());
            }
        }
    }
}
