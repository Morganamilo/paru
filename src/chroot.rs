use crate::config::Config;
use crate::exec;
use anyhow::{Context, Result};
use nix::unistd::{AccessFlags, Uid, User, access};
use std::ffi::{OsStr, OsString};
use std::fs::Permissions;
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const DEFAULT_MAKEPKG_CONF: &str = "/etc/makepkg.conf";

#[derive(Debug)]
pub struct Chroot {
    pub sudo: String,
    pub path: PathBuf,
    pub pacman_conf: String,
    pub makepkg_conf: Option<String>,
    pub mflags: Vec<String>,
    pub ro: Vec<String>,
    pub rw: Vec<String>,
    pub extra_pkgs: Vec<String>,
    pub root_pkgs: Vec<String>,
}

fn pacman_conf(pacman_conf: &str) -> Result<tempfile::NamedTempFile> {
    let mut tmp = tempfile::NamedTempFile::new()?;
    tmp.as_file()
        .set_permissions(Permissions::from_mode(0o644))?;
    let conf = pacmanconf::Config::expand_with_opts(None, Some(pacman_conf), Some("/"))?;

    // Bug with dbpath in pacstrap
    let conf = conf
        .lines()
        .filter(|l| !l.starts_with("DBPath"))
        .collect::<Vec<_>>()
        .join("\n");

    tmp.as_file_mut().write_all(conf.as_bytes())?;
    tmp.flush()?;
    Ok(tmp)
}

fn bind_user_makepkg_conf(path: &Path) -> OsString {
    let mut bind = Vec::new();
    for &byte in path.as_os_str().as_bytes() {
        if matches!(byte, b':' | b'\\') {
            bind.push(b'\\');
        }
        bind.push(byte);
    }
    // nspawn creates missing mount parents as root. Leave the build user's .config writable.
    bind.extend_from_slice(b":/build/.makepkg.conf");
    OsString::from_vec(bind)
}

impl Chroot {
    fn makepkg_conf(&self) -> &str {
        self.makepkg_conf.as_deref().unwrap_or(DEFAULT_MAKEPKG_CONF)
    }

    fn user_makepkg_conf(&self, pkgbuild: &Path) -> Option<PathBuf> {
        let mut explicit_conf = self.makepkg_conf.as_deref();
        let mut makepkg_dir = None;
        let mut flags = self.mflags.iter().map(String::as_str);
        while let Some(flag) = flags.next() {
            if flag == "--" {
                break;
            }
            if let Some(long) = flag.strip_prefix("--") {
                let (name, arg) = long
                    .split_once('=')
                    .map_or((long, None), |(a, b)| (a, Some(b)));
                match name {
                    "co" | "con" | "conf" | "confi" | "config" => {
                        explicit_conf = arg.or_else(|| flags.next());
                    }
                    "d" | "di" | "dir" => makepkg_dir = arg.or_else(|| flags.next()),
                    "k" | "ke" | "key" if arg.is_none() => {
                        let _ = flags.next();
                    }
                    _ => (),
                }
            } else if let Some(short) = flag.strip_prefix('-')
                && let Some((index, name)) = short
                    .char_indices()
                    .find(|(_, name)| matches!(name, 'D' | 'p'))
            {
                let arg = &short[index + 1..];
                let value = if arg.is_empty() {
                    flags.next()
                } else {
                    Some(arg)
                };
                if name == 'D' {
                    makepkg_dir = value;
                }
            }
        }

        let custom_conf = match explicit_conf {
            Some(path) => !path.is_empty() && path != DEFAULT_MAKEPKG_CONF,
            None => std::env::var_os("MAKEPKG_CONF")
                .is_some_and(|path| !path.is_empty() && path != DEFAULT_MAKEPKG_CONF),
        };
        if custom_conf {
            return None;
        }

        let user_home = PathBuf::from(
            std::env::var_os("HOME")
                .filter(|path| !path.is_empty())
                .unwrap_or_else(|| "/".into()),
        );
        let config_dir = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| user_home.join(".config"));
        let working_dir = pkgbuild.join(makepkg_dir.unwrap_or(""));
        [
            config_dir.join("pacman/makepkg.conf"),
            user_home.join(".makepkg.conf"),
        ]
        .into_iter()
        .map(|path| working_dir.join(path))
        .find(|path| access(path, AccessFlags::R_OK).is_ok())
        .filter(|path| path.is_file())
        .and_then(|path| std::path::absolute(path).ok())
    }

    pub fn exists(&self) -> bool {
        self.path.join("root").exists()
    }

    pub fn create(&self, config: &Config) -> Result<()> {
        let mut cmd = Command::new(&config.sudo_bin);
        cmd.arg("install").arg("-dm755").arg(&self.path);
        exec::command(&mut cmd)?;

        let tmp = pacman_conf(&self.pacman_conf)?;
        let dir = self.path.join("root");

        let mut cmd = Command::new(&self.sudo);
        cmd.arg("mkarchroot")
            .arg("-C")
            .arg(tmp.path())
            .arg("-M")
            .arg(self.makepkg_conf())
            .arg(dir)
            .args(&self.root_pkgs);

        exec::command(&mut cmd)?;
        Ok(())
    }

    pub fn run<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<()> {
        self.run_as(true, args)
    }
    pub fn run_usr<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<()> {
        self.run_as(false, args)
    }

    fn run_as<S: AsRef<OsStr>>(&self, root: bool, args: &[S]) -> Result<()> {
        let dir = if root {
            self.path.join("root")
        } else {
            let user = User::from_uid(Uid::current())
                .context("failed to get username")?
                .context("failed to get username")?;
            self.path.join(&user.name)
        };
        let tmp = pacman_conf(&self.pacman_conf)?;

        let mut cmd = Command::new(&self.sudo);
        cmd.arg("arch-nspawn")
            .arg("-C")
            .arg(tmp.path())
            .arg("-M")
            .arg(self.makepkg_conf())
            .arg(dir);

        for file in &self.ro {
            cmd.arg("--bind-ro");
            cmd.arg(file);
        }

        for file in &self.rw {
            cmd.arg("--bind");
            cmd.arg(file);
        }

        cmd.args(args);

        exec::command(&mut cmd)?;
        Ok(())
    }

    pub fn update(&self) -> Result<()> {
        let conf = pacmanconf::Config::with_opts(None, Some(self.pacman_conf.as_str()), Some("/"))?;
        let db = Path::new(&conf.db_path).join("sync");
        let dir = self.path.join("root");
        let mut cmd = Command::new(&self.sudo);
        cmd.arg("cp")
            .arg("-auT")
            .arg(&db)
            .arg(dir.join(db.strip_prefix("/")?));
        let _ = exec::command(&mut cmd);

        self.run(&["pacman", "-Syu", "--noconfirm"])
    }

    pub fn build<S: AsRef<OsStr>>(
        &self,
        pkgbuild: &Path,
        pkgs: &[&str],
        chroot_flags: &[S],
        flags: &[&str],
        env: &[(String, String)],
    ) -> Result<()> {
        let mut cmd = Command::new("makechrootpkg");

        cmd.current_dir(pkgbuild)
            .args(chroot_flags)
            .arg("-r")
            .arg(&self.path);

        for pkg in pkgs {
            cmd.arg("-I").arg(pkg);
        }

        for file in &self.ro {
            cmd.arg("-D").arg(file);
        }

        for file in &self.rw {
            cmd.arg("-d").arg(file);
        }

        let user_conf = self.user_makepkg_conf(pkgbuild);
        if let Some(path) = &user_conf {
            cmd.arg("-D").arg(bind_user_makepkg_conf(path));
        }

        cmd.arg("--").args(flags);
        if user_conf.is_some() {
            // Package signing uses the host keyring.
            cmd.arg("--nosign");
            // A host config may override the staging paths that devtools sets in the chroot.
            cmd.args([
                "BUILDDIR=/build",
                "PKGDEST=/pkgdest",
                "SRCDEST=/srcdest",
                "SRCPKGDEST=/srcpkgdest",
                "LOGDEST=/logdest",
            ]);
        }
        cmd.args(&self.mflags);

        for (key, value) in env {
            if key == "PKGDEST" {
                cmd.env(key, value);
            } else {
                cmd.arg(format!("{}={}", key, value));
            }
        }

        exec::command(&mut cmd)?;
        Ok(())
    }
}
