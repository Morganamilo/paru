use std::collections::{HashMap, HashSet};
use std::env::var;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{OpenOptions, read_link, symlink_metadata};
use std::io::{BufRead, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;

use crate::args::{Arg, Args};
use crate::chroot::Chroot;
use crate::clean::clean_untracked;
use crate::completion::update_aur_cache;
use crate::config::{Config, LocalRepos, Mode, Op, Sign, YesNoAllTree, YesNoAsk};
use crate::devel::{DevelInfo, fetch_devel_info, load_devel_info, save_devel_info};
use crate::download::{self, Bases};
use crate::exec::{command_status, has_command};
use crate::fmt::{
    escape_control, escape_control_multiline, print_indent, print_install, print_install_verbose,
};
use crate::keys::check_pgp_keys;
use crate::pkgbuild::PkgbuildRepo;
use crate::resolver::{explicit_targets, flags, resolver};
use crate::upgrade::{Upgrades, get_upgrades};
use crate::util::{ask, now_secs, repo_aur_pkgs, split_repo_aur_targets};
use crate::{args, config, exec, news, print_error, printtr, repo};

use alpm::{Alpm, Depend, Version};
use alpm_utils::depends::{satisfies, satisfies_nover, satisfies_provide, satisfies_provide_nover};
use alpm_utils::{DbListExt, Targ};
use ansiterm::Style;
use anyhow::{Context, Result, bail, ensure};
use aur_depends::{Actions, Base, Conflict, DepMissing, RepoPackage};
use log::debug;
use raur::{Cache, Raur};
use srcinfo::{ArchVecs, Srcinfo};
use tr::tr;

#[derive(Copy, Clone, Debug)]
pub struct Status(pub i32);

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Status: {}", self.0)
    }
}

impl std::error::Error for Status {}

impl Status {
    pub fn err(n: i32) -> Result<()> {
        bail!(Status(n))
    }
}

struct Installer {
    refresh: usize,
    sysupgrade: usize,
    install_targets: bool,
    done_something: bool,
    ran_pacman: bool,
    upgrades: Upgrades,
    srcinfos: HashMap<String, Srcinfo>,
    remove_make: Vec<String>,
    conflicts: HashSet<String>,
    failed: Vec<Base>,
    chroot: Chroot,
    deps: Vec<String>,
    exp: Vec<String>,
    explicit_targets: HashSet<String>,
    install_queue: Vec<String>,
    conflict: bool,
    devel_info: DevelInfo,
    new_devel_info: DevelInfo,
    built: Vec<String>,
}

pub async fn install(config: &mut Config, targets_str: &[String]) -> Result<()> {
    let mut installer = Installer::new(config);
    installer.install_targets = !config.no_install;
    installer.install(config, targets_str).await
}

pub async fn build_dirs(config: &mut Config, dirs: Vec<PathBuf>) -> Result<()> {
    let mut installer = Installer::new(config);
    let repo = PkgbuildRepo::from_pkgbuilds(config, &dirs)?;

    let targets = repo
        .pkgs(config)
        .iter()
        .flat_map(|s| s.srcinfo.pkgnames())
        .map(|name| format!("./{}", name))
        .collect::<Vec<_>>();

    config.pkgbuild_repos.repos.push(repo);
    installer.install_targets = config.install;
    installer.install(config, &targets).await
}

impl Installer {
    fn new(config: &Config) -> Self {
        let mut fetch = config.fetch.clone();
        fetch.clone_dir = fetch.clone_dir.join("repo");
        fetch.diff_dir = fetch.diff_dir.join("repo");

        Self {
            sysupgrade: config.args.count("u", "sysupgrade"),
            refresh: config.args.count("y", "refresh"),
            install_targets: true,
            done_something: false,
            ran_pacman: false,
            upgrades: Upgrades::default(),
            srcinfos: HashMap::new(),
            remove_make: Vec::new(),
            conflicts: HashSet::new(),
            failed: Vec::new(),
            chroot: chroot(config),
            deps: Vec::new(),
            exp: Vec::new(),
            explicit_targets: HashSet::new(),
            install_queue: Vec::new(),
            conflict: false,
            devel_info: DevelInfo::default(),
            new_devel_info: DevelInfo::default(),
            built: Vec::new(),
        }
    }

    fn early_refresh(&self, config: &mut Config) -> Result<()> {
        let mut args = config.pacman_globals();
        for _ in 0..config.args.count("y", "refresh") {
            args.arg("y");
        }
        args.targets.clear();
        exec::pacman(config, &args)?.success()?;
        config.args.remove("y").remove("refresh");
        Ok(())
    }

    fn early_pacman(&mut self, config: &mut Config, targets: Vec<String>) -> Result<()> {
        let mut args = config.pacman_args();
        args.targets.clear();
        args.targets(targets.iter().map(|i| i.as_str()));
        exec::pacman(config, &args)?.success()?;
        config.args.remove("y").remove("refresh");
        config.args.remove("u").remove("sysupgrade");
        Ok(())
    }

    fn sudo_loop(&self, config: &Config) -> Result<()> {
        if !config.sudo_loop.is_empty() {
            let mut flags = config.sudo_flags.clone();
            flags.extend(config.sudo_loop.clone());
            exec::spawn_sudo(config.sudo_bin.clone(), flags)?;
        }
        Ok(())
    }

    async fn news(&self, config: &Config) -> Result<()> {
        let c = config.color;

        if config.news_on_upgrade && self.sysupgrade != 0 {
            let mut ret = 0;
            match news::news(config).await {
                Ok(v) => ret = v,
                Err(err) => eprintln!(
                    "{} {}: {}",
                    c.error.paint(tr!("error:")),
                    tr!("could not get news",),
                    err
                ),
            }

            if ret != 1 && !ask(config, &tr!("Proceed with installation?"), true) {
                return Status::err(1);
            }
        }

        Ok(())
    }

    async fn download_pkgbuilds(&mut self, config: &Config, bases: &Bases) -> Result<()> {
        for base in &bases.bases {
            let path = config.build_dir.join(base.package_base()).join(".SRCINFO");
            if path.exists() {
                let srcinfo = Srcinfo::from_path(path);
                if let Ok(srcinfo) = srcinfo {
                    self.srcinfos
                        .insert(srcinfo.base.pkgbase.to_string(), srcinfo);
                }
            }
        }

        download::new_aur_pkgbuilds(config, bases, &self.srcinfos).await?;

        for base in &bases.bases {
            let path = config.build_dir.join(base.package_base()).join(".SRCINFO");
            if path.exists() {
                let srcinfo = Srcinfo::from_path(path)
                    .with_context(|| tr!("failed to parse srcinfo for '{}'", base))?;
                self.srcinfos
                    .insert(base.package_base().to_string(), srcinfo);
            } else {
                bail!(tr!("could not find .SRCINFO for '{}'", base.package_base()));
            }
        }
        Ok(())
    }

    fn set_conflict_ask<'a>(args: &mut Args<&'a str>, ask: &'a mut String) {
        if let Some(arg) = args.args.iter_mut().find(|a| a.key == "ask") {
            let num = arg.value.unwrap_or_default();
            let mut num = num.parse::<i32>().unwrap_or_default();
            num |= alpm::QuestionType::ConflictPkg as i32;
            *ask = num.to_string();
            arg.value = Some(ask.as_str());
        } else {
            let value = alpm::QuestionType::ConflictPkg as i32;
            *ask = value.to_string();
            args.push_value("ask", ask.as_str());
        }
    }

    fn chroot_install(&self, config: &Config, build: &[Base], repo_targs: &[String]) -> Result<()> {
        if !config.chroot {
            return Ok(());
        }

        if !config.args.has_arg("w", "downloadonly") {
            let mut targets = Vec::new();

            let iter = build.iter().filter(|b| {
                self.install_targets
                    && !self
                        .failed
                        .iter()
                        .any(|f| b.package_base() == f.package_base())
            });
            let should_install = |name: &str, target: bool| {
                if config.sysupgrade {
                    self.explicit_targets.contains(name)
                        || (target && config.alpm.localdb().pkg(name).is_ok())
                } else {
                    target
                }
            };

            for base in iter {
                match base {
                    Base::Aur(base) => {
                        for pkg in &base.pkgs {
                            if should_install(&pkg.pkg.name, pkg.target) {
                                targets.push(pkg.pkg.name.as_str())
                            }
                        }
                    }
                    Base::Pkgbuild(base) => {
                        for pkg in &base.pkgs {
                            if should_install(&pkg.pkg.pkgname, pkg.target) {
                                targets.push(pkg.pkg.pkgname.as_str())
                            }
                        }
                    }
                }
            }

            targets.extend(repo_targs.iter().map(|s| s.as_str()));

            let mut args = config.pacman_globals();
            args.op("sync");
            copy_sync_args(config, &mut args);
            if config.args.has_arg("asexplicit", "asexp") {
                args.arg("asexplicit");
            } else if config.args.has_arg("asdeps", "asdep") {
                args.arg("asdeps");
            }

            if config.mode.repo() {
                for _ in 0..config.args.count("y", "refresh") {
                    args.arg("y");
                }
                for _ in 0..config.args.count("u", "sysupgrade") {
                    args.arg("u");
                }
            }

            args.targets = targets;
            let mut ask = String::new();

            if !self.built.is_empty()
                && (!config.args.has_arg("u", "sysupgrade")
                    || config.combined_upgrade
                    || !config.mode.repo())
            {
                if self.conflict {
                    if config.use_ask {
                        Self::set_conflict_ask(&mut args, &mut ask);
                    }
                } else {
                    args.arg("noconfirm");
                }
            }

            if !args.targets.is_empty()
                || args.has_arg("u", "sysupgrade")
                || args.has_arg("y", "refresh")
            {
                exec::pacman(config, &args)?.success()?;
            }
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn dep_or_exp(
        &mut self,
        config: &Config,
        base: &Base,
        version: &str,
        pkg: &str,
        target: bool,
        make: bool,
        pkgdest: &mut HashMap<String, String>,
    ) -> Result<()> {
        if !needs_install(config, base, version, pkg) {
            return Ok(());
        }

        let assume = if config.chroot {
            // TODO handle nover
            config
                .assume_installed
                .iter()
                .map(|a| Depend::new(a.as_str()))
                .any(|assume| satisfies_provide(Depend::new(pkg), assume))
        } else {
            false
        };

        if config.chroot && (make || assume) {
            return Ok(());
        }

        if config.args.has_arg("asexplicit", "asexp") {
            self.exp.push(pkg.to_string());
        } else if config.args.has_arg("asdeps", "asdeps") {
            self.deps.push(pkg.to_string());
        } else if config.alpm.localdb().pkg(pkg).is_err() {
            if target {
                self.exp.push(pkg.to_string())
            } else {
                self.deps.push(pkg.to_string())
            }
        }

        let path = pkgdest.remove(pkg).with_context(|| {
            tr!(
                "could not find package '{pkg}' in package list for '{base}'",
                pkg = pkg,
                base = base
            )
        })?;

        self.conflict |= self.conflicts.contains(pkg);
        self.install_queue.push(path);
        Ok(())
    }

    fn do_install(&mut self, config: &Config) -> Result<()> {
        if !self.install_queue.is_empty() {
            let mut args = config.pacman_globals();
            let mut ask = String::new();
            args.op("upgrade");
            copy_sync_args(config, &mut args);

            for _ in 0..args.count("d", "nodeps") {
                args.arg("d");
            }

            if self.conflict {
                if config.use_ask {
                    Self::set_conflict_ask(&mut args, &mut ask);
                }
            } else {
                args.arg("noconfirm");
            }

            debug!("flushing install queue");
            args.targets = self.install_queue.iter().map(|s| s.as_str()).collect();
            exec::pacman(config, &args)?.success()?;

            if config.devel {
                save_devel_info(config, &self.devel_info)?;
            }

            asdeps(config, &self.deps)?;
            asexp(config, &self.exp)?;
            self.deps.clear();
            self.exp.clear();
            self.install_queue.clear();
        }
        Ok(())
    }

    fn build_cleanup(&self, config: &Config, build: &[Base]) -> Result<()> {
        let mut ret = 0;

        if !self.remove_make.is_empty() {
            let mut args = config.pacman_globals();
            args.op("remove").arg("noconfirm");
            args.targets = self.remove_make.iter().map(|s| s.as_str()).collect();

            if let Err(err) = exec::pacman(config, &args) {
                print_error(config.color.error, err);
                ret = 1;
            }
        }

        if config.clean_after {
            for base in build {
                let path = match base {
                    Base::Aur(base) => config.build_dir.join(base.package_base()),
                    Base::Pkgbuild(base) => config
                        .pkgbuild_repos
                        .repo(&base.repo)
                        .unwrap()
                        .base(config, base.package_base())
                        .unwrap()
                        .path
                        .clone(),
                };

                if let Err(err) = clean_untracked(config, &path) {
                    print_error(config.color.error, err);
                    ret = 1;
                }
            }
        }

        if !self.failed.is_empty() {
            let failed = self
                .failed
                .iter()
                .map(|f| f.to_string())
                .collect::<Vec<_>>();
            bail!(tr!("packages failed to build: {}", failed.join("  ")));
        }

        if ret != 0 { Status::err(ret) } else { Ok(()) }
    }

    fn debug_paths(
        &mut self,
        config: &Config,
        base: &mut Base,
        pkgdest: &HashMap<String, String>,
    ) -> Result<HashMap<String, String>> {
        let mut debug_paths = HashMap::new();

        if config.install_debug {
            for dest in pkgdest.values() {
                let file = dest.rsplit('/').next().unwrap();

                match base {
                    Base::Aur(base) => {
                        let mut debug = Vec::new();
                        for pkg in &base.pkgs {
                            if pkg.make {
                                continue;
                            }
                            let debug_pkg = format!("{}-debug-", pkg.pkg.name);

                            if file.starts_with(&debug_pkg) {
                                let debug_pkg = format!("{}-debug", pkg.pkg.name);
                                let mut pkg = pkg.clone();
                                let mut raur_pkg = (*pkg.pkg).clone();
                                raur_pkg.name = debug_pkg;
                                pkg.pkg = raur_pkg.into();
                                debug_paths.insert(pkg.pkg.name.clone(), dest.clone());
                                debug.push(pkg);
                            }
                        }
                        base.pkgs.extend(debug);
                    }
                    Base::Pkgbuild(base) => {
                        let mut debug = Vec::new();
                        for pkg in &base.pkgs {
                            if pkg.make {
                                continue;
                            }
                            let debug_pkg = format!("{}-debug-", pkg.pkg.pkgname);

                            if file.starts_with(&debug_pkg) {
                                let debug_pkg = format!("{}-debug", pkg.pkg.pkgname);
                                let mut pkg = pkg.clone();
                                pkg.pkg.pkgname = debug_pkg;
                                debug_paths.insert(pkg.pkg.pkgname.clone(), dest.clone());
                                debug.push(pkg);
                            }
                        }
                        base.pkgs.extend(debug);
                    }
                }
            }
        }

        for (pkg, path) in &debug_paths {
            if !Path::new(path).exists() {
                match base {
                    Base::Aur(base) => base.pkgs.retain(|p| p.pkg.name != *pkg),
                    Base::Pkgbuild(base) => base.pkgs.retain(|p| p.pkg.pkgname != *pkg),
                }
            } else {
                printtr!("adding {} to the install list", pkg);
            }
        }

        Ok(debug_paths)
    }

    // TODO: sort out args
    fn build_pkgbuild(
        &mut self,
        config: &mut Config,
        base: &mut Base,
        repo: Option<(&str, &str)>,
        dir: &Path,
    ) -> Result<(HashMap<String, String>, String)> {
        let c = config.color;
        let pkgdest = repo.map(|r| r.1);

        if config.chroot {
            let mut extra = Vec::new();
            if config.repos == LocalRepos::None {
                extra.extend(self.built.iter().map(|s| s.as_str()));
            }
            let mut chroot_flags: Vec<&str> =
                config.chroot_flags.iter().map(|s| s.as_str()).collect();
            chroot_flags.push("-cu");
            self.chroot
                .build(dir, &extra, &chroot_flags, &["-ofA"], &config.env)
                .with_context(|| tr!("failed to download sources for '{}'", base))?;

            if !self.chroot.extra_pkgs.is_empty() {
                let mut pkgs = vec!["pacman", "-S", "--asdeps", "--needed", "--noconfirm", "--"];
                pkgs.extend(self.chroot.extra_pkgs.iter().map(|s| s.as_str()));
                self.chroot.run_usr(&pkgs)?;
            }
        } else {
            // download sources
            let mut args = vec!["--verifysource", "-Af"];
            if !config.keep_src {
                args.push("-Cc");
            }
            exec::makepkg(config, dir, &args)?
                .success()
                .with_context(|| tr!("failed to download sources for '{}'", base))?;

            // pkgver bump
            let mut args = vec!["-ofA"];
            if !config.keep_src {
                args.push("-C");
            }
            exec::makepkg(config, dir, &args)?
                .success()
                .with_context(|| tr!("failed to build '{}'", base))?;
        }

        printtr!("{}: parsing pkg list...", base);
        let (pkgdests, version) = parse_package_list(config, dir, pkgdest)?;

        if !base.packages().all(|p| pkgdests.contains_key(p)) {
            bail!(tr!("package list does not match srcinfo"));
        }

        let needs_build = needs_build(config, base, &pkgdests, &version);
        if needs_build {
            // actual build
            if config.chroot {
                let mut destinations = base
                    .packages()
                    .filter_map(|pkg| pkgdests.get(pkg))
                    .map(|path| Path::new(path).parent());
                let output_dir = destinations
                    .next()
                    .flatten()
                    .context("package list is empty")?;
                ensure!(
                    destinations.all(|dest| dest == Some(output_dir)),
                    "{}",
                    tr!("package list contains different output directories")
                );
                let mut env = config.env.clone();
                env.push((
                    "PKGDEST".to_string(),
                    output_dir
                        .to_str()
                        .context("pkgdest is not utf8")?
                        .to_string(),
                ));
                let mut extra = Vec::new();
                if config.repos == LocalRepos::None {
                    extra.extend(self.built.iter().map(|s| s.as_str()));
                }
                self.chroot
                    .build(
                        dir,
                        &extra,
                        &config.chroot_flags,
                        &["-feA", "--noconfirm", "--noprepare", "--holdver"],
                        &env,
                    )
                    .with_context(|| tr!("failed to build '{}'", base))?;
            } else {
                let mut args = vec!["-feA", "--noconfirm", "--noprepare", "--holdver"];
                if !config.keep_src {
                    args.push("-c");
                }
                exec::makepkg_dest(config, dir, &args, pkgdest)?
                    .success()
                    .with_context(|| tr!("failed to build '{}'", base))?;
            }
        } else {
            println!(
                "{} {}",
                c.warning.paint("::"),
                tr!(
                    "{}-{} is up to date -- skipping build",
                    base.package_base(),
                    base.version()
                )
            )
        }

        let debug_paths = self.debug_paths(config, base, &pkgdests)?;

        self.add_pkg(config, base, repo, &pkgdests, &debug_paths)?;
        self.queue_install(base, &pkgdests, &debug_paths);
        Ok((pkgdests, version))
    }

    fn queue_install(
        &mut self,
        base: &mut Base,
        pkgdest: &HashMap<String, String>,
        debug_paths: &HashMap<String, String>,
    ) {
        let to_install: Vec<_> = match base {
            Base::Aur(a) => a.pkgs.iter().map(|a| a.pkg.name.as_str()).collect(),
            Base::Pkgbuild(c) => c.pkgs.iter().map(|a| a.pkg.pkgname.as_str()).collect(),
        };

        let to_install = to_install
            .iter()
            .filter_map(|p| pkgdest.get(*p))
            .chain(debug_paths.values())
            .cloned();

        self.built.extend(to_install);
    }

    fn sync_devel_info(&mut self, base: &Base) {
        if let Some(info) = self.new_devel_info.info.remove(base.package_base()) {
            self.devel_info
                .info
                .insert(base.package_base().to_string(), info);
        } else {
            self.devel_info.info.remove(base.package_base());
        }
    }

    fn add_pkg(
        &mut self,
        config: &mut Config,
        base: &Base,
        repo: Option<(&str, &str)>,
        pkgdest: &HashMap<String, String>,
        debug_paths: &HashMap<String, String>,
    ) -> Result<()> {
        let paths = base
            .packages()
            .filter_map(|p| pkgdest.get(p))
            .chain(debug_paths.values())
            .map(|s| s.as_str())
            .collect::<Vec<_>>();
        sign_pkg(config, &paths)?;

        if let Some(ref repo) = repo {
            if let Some(repo) = self.upgrades.aur_repos.get(base.package_base()) {
                let repo = config
                    .alpm
                    .syncdbs()
                    .iter()
                    .find(|db| db.name() == *repo)
                    .unwrap();
                let path = repo::file(repo).unwrap();
                let name = repo.name().to_string();
                repo::add(config, path, &name, &paths)?;
                repo::refresh(config, &[name])?;
            } else {
                let (name, path) = repo;
                repo::add(config, path, name, &paths)?;
                repo::refresh(config, &[name])?;
            }
            self.sync_devel_info(base);
            if config.devel {
                save_devel_info(config, &self.devel_info)?;
            }
        }

        Ok(())
    }

    fn build_install_pkgbuild(
        &mut self,
        config: &mut Config,
        base: &mut Base,
        repo: Option<(&str, &str)>,
    ) -> Result<()> {
        let dir = match base {
            Base::Aur(_) => config.build_dir.join(base.package_base()),
            Base::Pkgbuild(c) => config
                .pkgbuild_repos
                .repo(&c.repo)
                .unwrap()
                .base(config, &c.srcinfo.base.pkgbase)
                .unwrap()
                .path
                .clone(),
        };

        let pkgdest = repo.map(|r| r.1);
        let build = base.build();

        if !config.chroot
            && (!config.batch_install || !deps_not_satisfied(config, base)?.is_empty())
        {
            self.do_install(config)?;
            self.conflict = false;
        }

        let mut missing = if config.args.count("d", "nodeps") > 1 {
            Vec::new()
        } else if config.chroot {
            if config.repos == LocalRepos::None {
                // todo
                Vec::new()
            } else {
                deps_not_satisfied_by_repo(config, base)?
            }
        } else {
            deps_not_satisfied(config, base)?
        };

        let ver = config.args.count("d", "nodeps") == 0;
        let arch = config.alpm.architectures().first().unwrap_or_default();

        match &*base {
            Base::Aur(a) => {
                for pkg in &a.pkgs {
                    missing.retain(|mis| {
                        let provides = pkg.pkg.provides.iter().map(|p| Depend::new(p.as_str()));
                        let v = Version::new(pkg.pkg.version.as_str());
                        if ver {
                            !satisfies(Depend::new(*mis), &pkg.pkg.name, v, provides)
                        } else {
                            !satisfies_nover(Depend::new(*mis), &pkg.pkg.name, provides)
                        }
                    })
                }
            }
            Base::Pkgbuild(c) => {
                for pkg in &c.pkgs {
                    missing.retain(|mis| {
                        let provides = pkg.pkg.provides.arch(arch).map(Depend::new);
                        let v = Version::new(c.version().as_str());
                        if ver {
                            !satisfies(Depend::new(*mis), &pkg.pkg.pkgname, v, provides)
                        } else {
                            !satisfies_nover(Depend::new(*mis), &pkg.pkg.pkgname, provides)
                        }
                    })
                }
            }
        }

        if !missing.is_empty() {
            bail!(tr!(
                "can't build {base}, deps not satisfied: {deps}",
                base = base,
                deps = missing.join("  ")
            ));
        }

        let (mut pkgdest, version) = if build {
            self.build_pkgbuild(config, base, repo, &dir)?
        } else {
            printtr!("{}: parsing pkg list...", base);
            let (pkgdests, version) = parse_package_list(config, &dir, pkgdest)?;
            let debug_paths = self.debug_paths(config, base, &pkgdests)?;
            self.add_pkg(config, base, repo, &pkgdests, &debug_paths)?;
            self.queue_install(base, &pkgdests, &debug_paths);
            (pkgdests, version)
        };

        match &*base {
            Base::Aur(b) => {
                for pkg in &b.pkgs {
                    if pkg.target && !self.install_targets {
                        continue;
                    }
                    self.dep_or_exp(
                        config,
                        base,
                        &version,
                        &pkg.pkg.name,
                        pkg.target,
                        pkg.make,
                        &mut pkgdest,
                    )?
                }
            }
            Base::Pkgbuild(b) => {
                for pkg in &b.pkgs {
                    if pkg.target && !self.install_targets {
                        continue;
                    }
                    self.dep_or_exp(
                        config,
                        base,
                        &version,
                        &pkg.pkg.pkgname,
                        pkg.target,
                        pkg.make,
                        &mut pkgdest,
                    )?
                }
            }
        }

        if repo.is_none() {
            self.sync_devel_info(base);
        }

        Ok(())
    }

    async fn build_install_pkgbuilds(
        &mut self,
        config: &mut Config,
        build: &mut [Base],
    ) -> Result<()> {
        if config.devel {
            printtr!("fetching devel info...");
            self.devel_info = load_devel_info(config)?.unwrap_or_default();
            self.new_devel_info = fetch_devel_info(config, build, &self.srcinfos).await?;
        }

        let (_, repo) = repo::repo_aur_dbs(config);
        let default_repo = repo.first();
        if let Some(repo) = default_repo {
            let file = repo::file(repo).unwrap();
            repo::init(config, file, repo.name())?;
        }

        if config.chroot {
            if !self.chroot.exists() {
                self.chroot.create(config)?;
            } else {
                self.chroot.update()?;
            }
        }

        let repo_server =
            default_repo.map(|r| (r.name().to_string(), repo::file(r).unwrap().to_string()));
        drop(repo);

        for base in build {
            self.failed.push(base.clone());
            let repo_server = repo_server
                .as_ref()
                .map(|(name, file)| (name.as_str(), file.as_str()));

            let err = self.build_install_pkgbuild(config, base, repo_server);

            match err {
                Ok(_) => {
                    self.failed.pop().unwrap();
                }
                Err(e) => {
                    if config.fail_fast {
                        self.failed.pop().unwrap();
                        return Err(e);
                    }
                    print_error(config.color.error, e);
                }
            }
        }

        if !config.chroot {
            self.do_install(config)?;
        }

        Ok(())
    }

    pub async fn install(&mut self, config: &mut Config, targets_str: &[String]) -> Result<()> {
        self.sudo_loop(config)?;
        self.news(config).await?;

        config.set_op_args_globals(Op::Sync);
        config.targets = targets_str.to_vec();
        config.args.targets = config.targets.clone();

        let targets = args::parse_targets(targets_str);
        let (mut repo_targets, aur_targets) = split_repo_aur_targets(config, &targets)?;

        if targets_str.is_empty() && self.sysupgrade == 0 && !self.sysupgrade == 0 {
            bail!(tr!("no targets specified (use -h for help)"));
        }

        if config.mode.repo() {
            if config.combined_upgrade {
                if config.args.has_arg("y", "refresh") {
                    self.early_refresh(config)?;
                }
            } else if !config.chroot
                && (config.args.has_arg("y", "refresh")
                    || config.args.has_arg("u", "sysupgrade")
                    || !repo_targets.is_empty()
                    || config.mode == Mode::REPO)
            {
                let targets = repo_targets.iter().map(|t| t.to_string()).collect();
                repo_targets.clear();
                self.done_something = true;
                self.ran_pacman = true;
                self.early_pacman(config, targets)?;
            }
        }

        if targets_str.is_empty() && self.sysupgrade == 0 && self.refresh == 0 {
            return Ok(());
        }

        config.init_alpm()?;

        if self.refresh != 0 {
            config.pkgbuild_repos.refresh(config)?;
            self.done_something = true;
        }
        self.resolve_targets(config, &repo_targets, &aur_targets)
            .await
    }

    async fn resolve_targets<'a>(
        &mut self,
        config: &mut Config,
        repo_targets: &[Targ<'a>],
        aur_targets: &[Targ<'a>],
    ) -> Result<()> {
        if (config.mode.aur() || config.mode.pkgbuild())
            && (self.sysupgrade != 0 || !aur_targets.is_empty())
        {
            config.pkgbuild_repos.ensure_reviewed(config)?;
        }
        let mut cache = Cache::new();
        let flags = flags(config);
        let c = config.color;

        let repos = config.pkgbuild_repos.clone();
        let repos = repos.aur_depends_repo(config);
        let mut resolver = resolver(
            config,
            &config.alpm,
            config.raur.as_ref().unwrap(),
            &mut cache,
            repos.clone(),
            flags,
        );

        if self.sysupgrade != 0 {
            // TODO?
            let upgrades = get_upgrades(config, &mut resolver).await?;
            for pkg in &upgrades.repo_skip {
                let arg = Arg {
                    key: "ignore".to_string(),
                    value: Some(pkg.to_string()),
                };

                config.args.args.push(arg);
            }
            self.upgrades = upgrades;
        }

        let mut targets = repo_targets.to_vec();
        targets.extend(aur_targets);
        targets.extend(self.upgrades.aur_keep.iter().map(|p| Targ {
            repo: Some(config.aur_namespace()),
            pkg: p,
        }));
        targets.extend(self.upgrades.pkgbuild_keep.iter().map(|(repo, pkg)| Targ {
            repo: Some(repo),
            pkg,
        }));

        targets.extend(self.upgrades.repo_keep.iter().map(Targ::from));

        if self.shoud_just_pacman(config.mode, aur_targets, &self.upgrades, self.ran_pacman) {
            print_warnings(config, &cache, None);
            let mut args = config.pacman_args();
            let targets = targets.iter().map(|t| t.to_string()).collect::<Vec<_>>();
            args.targets = targets.iter().map(|s| s.as_str()).collect();

            if !args.targets.is_empty()
                || args.has_arg("u", "sysupgrade")
                || args.has_arg("y", "refresh")
            {
                let code = exec::pacman(config, &args)?.code();
                return Status::err(code);
            }

            return Ok(());
        }

        if targets.is_empty() && !self.upgrade_later(config) {
            print_warnings(config, &cache, None);
            if !self.done_something || self.sysupgrade != 0 {
                printtr!(" there is nothing to do");
            }
            return Ok(());
        }

        println!(
            "{} {}",
            c.action.paint("::"),
            c.bold.paint(tr!("Resolving dependencies..."))
        );

        let mut actions = resolver.resolve_targets(&targets).await?;
        debug!("{:#?}", actions);
        if config.chroot
            && config.repos != LocalRepos::None
            && self.sysupgrade != 0
            && !aur_targets.is_empty()
            && actions.missing.is_empty()
        {
            self.explicit_targets =
                explicit_targets(config, &mut cache, aur_targets, repos, flags).await?;
        }
        let repo_targs = actions
            .install
            .iter()
            .filter(|p| p.target)
            .map(|p| p.pkg.name().to_string())
            .collect::<Vec<_>>();

        self.prepare_build(config, &cache, &mut actions).await?;

        let mut build = actions.build;

        let mut err = Ok(());

        if !build.is_empty() {
            err = self.build_install_pkgbuilds(config, &mut build).await;
        }

        if err.is_ok() && config.chroot {
            if config.repos == LocalRepos::None {
                err = self.chroot_install(config, &[], &repo_targs);
                self.do_install(config)?;
            } else {
                err = self.chroot_install(config, &build, &repo_targs);
            }
        }

        self.build_cleanup(config, &build)?;
        err
    }

    fn shoud_just_pacman(
        &self,
        mode: Mode,
        aur_targets: &[Targ<'_>],
        upgrades: &Upgrades,
        ran_pacman: bool,
    ) -> bool {
        if !mode.aur() && !mode.pkgbuild() {
            return true;
        }
        if self.sysupgrade != 0 || self.refresh != 0 {
            return false;
        }
        if ran_pacman {
            return false;
        }
        aur_targets.is_empty() && upgrades.aur_keep.is_empty() && upgrades.pkgbuild_keep.is_empty()
    }

    async fn prepare_build(
        &mut self,
        config: &Config,
        cache: &Cache,
        actions: &mut Actions<'_>,
    ) -> Result<()> {
        if !actions.build.is_empty() && nix::unistd::getuid().is_root() {
            bail!(tr!("can't install AUR package as root"));
        }
        if !actions.build.is_empty() && config.args.has_arg("w", "downloadonly") {
            bail!(tr!("--downloadonly can't be used for AUR packages"));
        }

        let conflicts = check_actions(config, actions, self.install_targets)?;

        self.conflicts = conflicts
            .0
            .iter()
            .map(|c| c.pkg.clone())
            .chain(conflicts.1.iter().map(|c| c.pkg.clone()))
            .collect::<HashSet<_>>();

        let c = config.color;

        print_warnings(config, cache, Some(actions));
        check_release_age(config, actions.iter_aur_pkgs().map(|p| &*p.pkg))?;

        if actions.build.is_empty() && actions.install.is_empty() {
            printtr!(" there is nothing to do");
            return Ok(());
        }

        if config.pacman.verbose_pkg_lists {
            print_install_verbose(config, actions, &self.upgrades.devel);
        } else {
            print_install(config, actions, &self.upgrades.devel);
        }

        let has_make = if !config.chroot
            && (actions.build.iter().any(|p| p.make()) || actions.install.iter().any(|p| p.make))
        {
            if config.remove_make == YesNoAsk::Ask {
                ask(
                    config,
                    &tr!("Remove make dependencies after install?"),
                    false,
                )
            } else {
                config.remove_make == YesNoAsk::Yes
            }
        } else {
            false
        };

        if !config.skip_review && actions.iter_aur_pkgs().next().is_some() {
            if !ask(config, &tr!("Proceed to review?"), true) {
                return Status::err(1);
            }
        } else if !ask(config, &tr!("Proceed with installation?"), true) {
            return Status::err(1);
        }

        if actions.build.is_empty() {
            if !config.chroot {
                repo_install(config, &actions.install, &self.conflicts)?;
            }
            return Ok(());
        }

        let bases = actions.iter_aur_pkgs().cloned().collect();
        self.download_pkgbuilds(config, &bases).await?;
        recheck_release_age(config, actions.iter_aur_pkgs().map(|p| &*p.pkg)).await?;

        if !config.skip_review {
            let pkgs = actions
                .build
                .iter()
                .filter(|b| b.build())
                .filter_map(|b| match b {
                    Base::Aur(pkg) => Some(pkg.package_base()),
                    Base::Pkgbuild(_) => None,
                })
                .collect::<Vec<_>>();
            let reviewed = review(config, &config.fetch, &pkgs, false, &[])?;
            mark_reviewed(&config.fetch, &reviewed)?;
        }

        for pkg in &actions.build {
            match pkg {
                Base::Aur(base) => {
                    let dir = config.fetch.clone_dir.join(base.package_base());
                    pre_build_command(config, &dir, base.package_base(), &base.version())?;
                }
                Base::Pkgbuild(c) => {
                    let dir = &config
                        .pkgbuild_repos
                        .repo(&c.repo)
                        .unwrap()
                        .base(config, c.package_base())
                        .unwrap()
                        .path;
                    pre_build_command(config, dir, c.package_base(), &c.version())?;
                }
            }
        }

        let arch = config
            .alpm
            .architectures()
            .first()
            .context(tr!("no architecture"))?;

        let incompatible = self
            .srcinfos
            .values()
            .flat_map(|s| &s.pkgs)
            .filter(|p| !p.arch.iter().any(|a| a == "any") && !p.arch.iter().any(|a| a == arch))
            .collect::<Vec<_>>();

        if !incompatible.is_empty() {
            println!(
                "{} {}",
                c.error.paint("::"),
                c.bold.paint(tr!(
                    "The following packages are not compatible with your architecture:"
                ))
            );
            print!("    ");
            print_indent(
                Style::new(),
                0,
                4,
                config.cols,
                "  ",
                incompatible.iter().map(|i| i.pkgname.as_str()),
            );
            if !ask(
                config,
                &tr!("Would you like to try build them anyway?"),
                true,
            ) {
                return Status::err(1);
            }
        }

        if config.pgp_fetch {
            check_pgp_keys(config, actions, &self.srcinfos)?;
        }

        if !config.chroot {
            repo_install(config, &actions.install, &self.conflicts)?;
        } else {
            return Ok(());
        }

        update_aur_list(config);

        if has_make {
            self.remove_make.extend(
                actions
                    .install
                    .iter()
                    .filter(|p| p.make)
                    .map(|p| p.pkg.name().to_string())
                    .collect::<Vec<_>>(),
            );

            self.remove_make.extend(
                actions
                    .iter_aur_pkgs()
                    .filter(|p| p.make)
                    .map(|p| p.pkg.name.clone()),
            );
            self.remove_make.extend(
                actions
                    .iter_pkgbuilds()
                    .filter(|(_, p)| p.make)
                    .map(|(_, p)| p.pkg.pkgname.clone()),
            );
        }

        Ok(())
    }

    fn upgrade_later(&self, config: &Config) -> bool {
        config.mode.repo() && config.chroot && (self.sysupgrade != 0 || self.refresh != 0)
    }
}

fn is_debug(pkg: &alpm::Package) -> bool {
    if let Some(base) = pkg.base()
        && pkg.name().ends_with("-debug")
        && pkg.name().trim_end_matches("-debug") == base
    {
        return true;
    }

    false
}

fn print_warnings(config: &Config, cache: &Cache, actions: Option<&Actions>) {
    let mut warnings = crate::download::Warnings::default();

    if !config.mode.aur() && !config.mode.pkgbuild() {
        return;
    }

    if config.sysupgrade && config.mode.aur() {
        let (_, mut pkgs) = repo_aur_pkgs(config);
        pkgs.retain(|pkg| config.pkgbuild_repos.pkg(config, pkg.name()).is_none());

        warnings.missing = pkgs
            .iter()
            .filter(|pkg| !cache.contains(pkg.name()))
            .filter(|pkg| !is_debug(pkg))
            .map(|pkg| pkg.name())
            .filter(|pkg| !config.no_warn.is_match(pkg))
            .collect::<Vec<_>>();

        warnings.ood = pkgs
            .iter()
            .filter(|pkg| !is_debug(pkg))
            .filter_map(|pkg| cache.get(pkg.name()))
            .filter(|pkg| pkg.out_of_date.is_some())
            .map(|pkg| pkg.name.as_str())
            .filter(|pkg| !config.no_warn.is_match(pkg))
            .collect::<Vec<_>>();

        warnings.orphans = pkgs
            .iter()
            .filter(|pkg| !is_debug(pkg))
            .filter_map(|pkg| cache.get(pkg.name()))
            .filter(|pkg| pkg.maintainer.is_none())
            .map(|pkg| pkg.name.as_str())
            .filter(|pkg| !config.no_warn.is_match(pkg))
            .collect::<Vec<_>>();
    }

    if let Some(actions) = actions {
        warnings.ood.extend(
            actions
                .iter_aur_pkgs()
                .map(|pkg| &pkg.pkg)
                .filter(|pkg| pkg.out_of_date.is_some())
                .filter(|pkg| !config.no_warn.is_match(&pkg.name))
                .map(|pkg| pkg.name.as_str()),
        );

        warnings.orphans.extend(
            actions
                .iter_aur_pkgs()
                .map(|pkg| &pkg.pkg)
                .filter(|pkg| pkg.maintainer.is_none())
                .filter(|pkg| !config.no_warn.is_match(&pkg.name))
                .map(|pkg| pkg.name.as_str()),
        );
    }

    warnings.missing.sort_unstable();
    warnings.ood.sort_unstable();
    warnings.ood.dedup();
    warnings.orphans.sort_unstable();
    warnings.orphans.dedup();

    warnings.all(config.color, config.cols);
}

fn human_age(secs: i64) -> String {
    let secs = secs.max(0);
    if secs >= 86400 {
        let n = secs / 86400;
        tr!("{n} day" | "{n} days" % n)
    } else if secs >= 3600 {
        let n = secs / 3600;
        tr!("{n} hour" | "{n} hours" % n)
    } else if secs >= 60 {
        let n = secs / 60;
        tr!("{n} minute" | "{n} minutes" % n)
    } else {
        tr!("{n} second" | "{n} seconds" % secs)
    }
}

async fn recheck_release_age<'a>(
    config: &Config,
    packages: impl Iterator<Item = &'a raur::Package>,
) -> Result<()> {
    if config.min_release_age.is_none() {
        return Ok(());
    }

    let expected = packages
        .filter(|pkg| !config.is_release_age_exempt(&pkg.name))
        .collect::<Vec<_>>();
    if expected.is_empty() {
        return Ok(());
    }

    let names = expected.iter().map(|pkg| &pkg.name).collect::<Vec<_>>();
    // Revalidate after the last fetch, before any downloaded PKGBUILD is executed.
    let refreshed = config.raur.as_ref().unwrap().info(&names).await?;
    check_release_age(config, refreshed.iter())?;

    for pkg in expected {
        let current = refreshed.iter().find(|current| current.name == pkg.name);
        ensure!(
            current.is_some_and(|current| {
                current.id == pkg.id
                    && current.package_base_id == pkg.package_base_id
                    && current.package_base == pkg.package_base
                    && current.version == pkg.version
                    && current.last_modified == pkg.last_modified
            }),
            tr!(
                "AUR package '{}' changed while downloading PKGBUILDs; retry the operation",
                pkg.name
            )
        );
    }

    Ok(())
}

fn check_release_age<'a>(
    config: &Config,
    packages: impl Iterator<Item = &'a raur::Package>,
) -> Result<()> {
    let Some(max) = config.min_release_age else {
        return Ok(());
    };

    let now = now_secs();
    let max = max.as_secs() as i64;

    let mut too_new = packages
        .filter(|p| config.is_too_new(&p.name, p.last_modified, now, max))
        .map(|p| (p.name.as_str(), now.saturating_sub(p.last_modified)))
        .collect::<Vec<_>>();

    if too_new.is_empty() {
        return Ok(());
    }

    too_new.sort_unstable();
    too_new.dedup();

    let list = too_new
        .iter()
        .map(|(name, age)| format!("{} ({})", name, tr!("updated {} ago", human_age(*age))))
        .collect::<Vec<_>>()
        .join(", ");

    bail!(
        "{}\n    {}",
        tr!(
            "the following AUR packages are newer than the minimum release age of {}: {}",
            human_age(max),
            list
        ),
        tr!(
            "pass --nominimumreleaseage with your operation to override (e.g. paru -Syu --nominimumreleaseage), or add a package to MinimumReleaseAgeExclude"
        )
    );
}

fn fmt_stack(want: &DepMissing) -> String {
    match &want.dep {
        Some(dep) => format!("{} ({})", want.pkg, dep),
        None => want.pkg.to_string(),
    }
}

fn print_conflicts(c: config::Colors, conflicts: &[Conflict], title: &str) {
    if !conflicts.is_empty() {
        eprintln!("{} {}", c.error.paint("::"), c.bold.paint(title));

        for conflict in conflicts {
            eprint!("    {}: ", conflict.pkg);

            for conflict in &conflict.conflicting {
                eprint!("{}", conflict.pkg);
                if let Some(conflict) = &conflict.conflict {
                    eprint!(" ({})", conflict);
                }
                eprint!("  ");
            }
            eprintln!();
        }
        eprintln!();
    }
}

fn check_actions(
    config: &Config,
    actions: &mut Actions,
    install_targets: bool,
) -> Result<(Vec<Conflict>, Vec<Conflict>)> {
    let c = config.color;
    let dups = actions.duplicate_targets();
    ensure!(
        dups.is_empty(),
        tr!("duplicate packages: {}", dups.join(" "))
    );

    if !actions.missing.is_empty() {
        let mut err = tr!("could not find all required packages:");
        for missing in &actions.missing {
            if missing.stack.is_empty() {
                write!(err, "\n    {} (target)", c.error.paint(&missing.dep))?;
            } else {
                let stack = missing
                    .stack
                    .iter()
                    .map(fmt_stack)
                    .collect::<Vec<_>>()
                    .join(" -> ");
                err.push_str(&tr!(
                    "\n    {missing} (wanted by: {stack})",
                    missing = c.error.paint(&missing.dep),
                    stack = stack
                ));
            };
        }

        bail!("{}", err);
    }

    for pkg in &actions.unneeded {
        eprintln!(
            "{} {}",
            c.warning.paint("::"),
            tr!("{}-{} is up to date -- skipping", pkg.name, pkg.version)
        );
    }

    let build_only_targets = if install_targets {
        None
    } else {
        let mut build_only_targets = HashSet::new();

        for base in &actions.build {
            match base {
                Base::Aur(base) => build_only_targets.extend(
                    base.pkgs
                        .iter()
                        .filter(|pkg| pkg.target)
                        .map(|pkg| pkg.pkg.name.clone()),
                ),
                Base::Pkgbuild(base) => build_only_targets.extend(
                    base.pkgs
                        .iter()
                        .filter(|pkg| pkg.target)
                        .map(|pkg| pkg.pkg.pkgname.clone()),
                ),
            }
        }

        // Installed copies of build-only targets stay installed, so their conflicts still matter
        build_only_targets.retain(|pkg| config.alpm.localdb().pkg(pkg.as_str()).is_err());

        Some(build_only_targets)
    };

    let filter_build_only_targets = |conflicts: &mut Vec<Conflict>| {
        if let Some(build_only_targets) = build_only_targets.as_ref() {
            conflicts.retain_mut(|conflict| {
                if build_only_targets.contains(&conflict.pkg) {
                    return false;
                }

                conflict
                    .conflicting
                    .retain(|pkg| !build_only_targets.contains(&pkg.pkg));
                !conflict.conflicting.is_empty()
            });
        }
    };

    let conflicts = if !config.chroot || install_targets {
        println!(
            "{} {}",
            c.action.paint("::"),
            c.bold.paint(tr!("Calculating conflicts..."))
        );
        let mut conflicts = actions.calculate_conflicts(!config.chroot);
        filter_build_only_targets(&mut conflicts);
        conflicts
    } else {
        Vec::new()
    };
    println!(
        "{} {}",
        c.action.paint("::"),
        c.bold.paint(tr!("Calculating inner conflicts..."))
    );
    let mut inner_conflicts = actions.calculate_inner_conflicts(!config.chroot);
    filter_build_only_targets(&mut inner_conflicts);

    if !conflicts.is_empty() || !inner_conflicts.is_empty() {
        eprintln!();
    }

    print_conflicts(c, &inner_conflicts, tr!("Inner conflicts found:").as_str());

    print_conflicts(c, &conflicts, tr!("Conflicts found:").as_str());

    if (!conflicts.is_empty() || !inner_conflicts.is_empty()) && !config.use_ask {
        eprintln!(
            "{} {}",
            c.warning.paint("::"),
            c.bold.paint(tr!(
                "Conflicting packages will have to be confirmed manually"
            ))
        );
        if config.no_confirm {
            bail!(tr!("can not install conflicting packages with --noconfirm"));
        }
    }

    Ok((conflicts, inner_conflicts))
}

fn repo_install(
    config: &Config,
    install: &[RepoPackage],
    conflicts: &HashSet<String>,
) -> Result<i32> {
    if install.is_empty() {
        return Ok(0);
    }

    let mut deps = Vec::new();
    let mut exp = Vec::new();

    let targets = install
        .iter()
        .map(|p| format!("{}/{}", p.pkg.db().unwrap().name(), p.pkg.name()))
        .collect::<Vec<_>>();

    let mut args = config.pacman_args();
    args.remove("asdeps")
        .remove("asdep")
        .remove("asexplicit")
        .remove("asexp")
        .remove("y")
        .remove("i")
        .remove("refresh");

    if !install.iter().any(|pkg| conflicts.contains(pkg.pkg.name())) {
        args.arg("noconfirm");
    }
    args.targets = targets.iter().map(|s| s.as_str()).collect();

    if !config.combined_upgrade || !config.mode.repo() {
        args.remove("u").remove("sysupgrade");
    }

    if config.args.has_arg("asexplicit", "asexp") {
        exp.extend(install.iter().map(|p| p.pkg.name()));
    } else if config.args.has_arg("asdeps", "asdep") {
        deps.extend(install.iter().map(|p| p.pkg.name()));
    } else {
        for pkg in install {
            if config.alpm.localdb().pkg(pkg.pkg.name()).is_err() {
                if pkg.target {
                    exp.push(pkg.pkg.name())
                } else {
                    deps.push(pkg.pkg.name())
                }
            }
        }
    }

    exec::pacman(config, &args)?.success()?;
    asdeps(config, &deps)?;
    asexp(config, &exp)?;

    Ok(0)
}

fn asdeps<S: AsRef<str>>(config: &Config, pkgs: &[S]) -> Result<()> {
    set_install_reason(config, "asdeps", pkgs)
}

fn asexp<S: AsRef<str>>(config: &Config, pkgs: &[S]) -> Result<()> {
    set_install_reason(config, "asexplicit", pkgs)
}

fn set_install_reason<S: AsRef<str>>(config: &Config, reason: &str, pkgs: &[S]) -> Result<()> {
    let alpm = config.new_alpm()?;
    let db = alpm.localdb();

    let pkgs = pkgs
        .iter()
        .map(|s| s.as_ref())
        .filter(|p| db.pkg(*p).is_ok());

    let mut args = config.pacman_globals();
    args.op("database").arg(reason).targets(pkgs);
    if args.targets.is_empty() {
        return Ok(());
    }

    let output = exec::pacman_output(config, &args)?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn pre_build_command(config: &Config, dir: &Path, base: &str, version: &str) -> Result<()> {
    if let Some(ref pb_cmd) = config.pre_build_command {
        let mut cmd = Command::new("sh");
        cmd.env("PKGBASE", base)
            .env("VERSION", version)
            .current_dir(dir)
            .arg("-c")
            .arg(pb_cmd);
        exec::command(&mut cmd)?;
    }
    Ok(())
}

pub(crate) struct ReviewedRepo {
    name: String,
    head: String,
    upstream: Option<String>,
    fork_point: Option<String>,
    seen: Option<(String, String)>,
    tree: String,
    /// Directory the review is limited to, for PKGBUILD repos with a Path.
    path: Option<String>,
    /// Nothing under `path` changed since the last review.
    path_unchanged: bool,
}

impl ReviewedRepo {
    fn changed(&self) -> bool {
        !self.path_unchanged
            && self
                .seen
                .as_ref()
                .is_none_or(|(_, tree)| tree != &self.tree)
    }

    fn pathspec(&self) -> Option<String> {
        self.path
            .as_ref()
            .map(|path| format!(":(top,literal){path}"))
    }
}

fn review_command(fetch: &aur_fetch::Fetch, pkg: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(&fetch.git);
    cmd.current_dir(fetch.clone_dir.join(pkg))
        .args(&fetch.git_flags)
        .args(["-c", "core.warnAmbiguousRefs=false"])
        .args(args);
    cmd
}

fn review_git(fetch: &aur_fetch::Fetch, pkg: &str, args: &[&str]) -> Result<std::process::Output> {
    exec::command_output(&mut review_command(fetch, pkg, args))
}

fn review_fork_point(fetch: &aur_fetch::Fetch, pkg: &str, head: &str) -> Result<Option<String>> {
    let config = review_git(
        fetch,
        pkg,
        &[
            "config",
            "--bool",
            "--default=true",
            "--get",
            "rebase.forkPoint",
        ],
    )?;
    if std::str::from_utf8(&config.stdout)?.trim() == "false" {
        return Ok(None);
    }
    let output = review_command(
        fetch,
        pkg,
        &["merge-base", "--fork-point", "HEAD@{u}", head],
    )
    .output()?;
    if output.status.code() == Some(1) && output.stdout.is_empty() {
        return Ok(None);
    }
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let point = std::str::from_utf8(&output.stdout)?.trim();
    ensure!(!point.is_empty(), "missing fork point");
    Ok(Some(point.to_owned()))
}

fn merged_tree(
    fetch: &aur_fetch::Fetch,
    pkg: &str,
    head: &str,
    upstream: &str,
    fork_point: Option<&str>,
) -> Result<String> {
    let base = fork_point.map(|point| format!("--merge-base={point}"));
    let mut args = vec!["merge-tree", "--write-tree"];
    if let Some(base) = &base {
        args.push(base);
    }
    args.extend([head, upstream]);
    let output = review_git(fetch, pkg, &args)?;
    Ok(std::str::from_utf8(&output.stdout)?.trim().to_owned())
}

fn review_plan(
    fetch: &aur_fetch::Fetch,
    pkgs: &[&str],
    merge: bool,
    paths: &[(&str, &str)],
) -> Result<Vec<ReviewedRepo>> {
    let seen = seen_repos(fetch, pkgs);
    pkgs.iter()
        .map(|&pkg| {
            let mut args = vec!["rev-parse", "HEAD^{commit}", "HEAD^{tree}"];
            if merge {
                args.push("HEAD@{u}^{commit}");
            }
            if seen.contains(&pkg) {
                args.extend([
                    "AUR_SEEN^{commit}",
                    "AUR_SEEN^{tree}",
                    "--symbolic-full-name",
                    "AUR_SEEN",
                ]);
            }
            let output = review_git(fetch, pkg, &args)?;
            let mut refs = std::str::from_utf8(&output.stdout)?.lines();
            let head = refs.next().context("missing HEAD")?.to_owned();
            let mut tree = refs.next().context("missing HEAD tree")?.to_owned();
            let upstream = if merge {
                Some(refs.next().context("missing upstream")?.to_owned())
            } else {
                None
            };
            let seen = if seen.contains(&pkg) {
                let commit = refs.next().context("missing review marker")?.to_owned();
                let tree = refs.next().context("missing reviewed tree")?.to_owned();
                ensure!(refs.next() == Some("AUR_SEEN"), "invalid review marker");
                Some((commit, tree))
            } else {
                None
            };
            ensure!(refs.next().is_none(), "unexpected review references");
            let fork_point = if merge {
                review_fork_point(fetch, pkg, &head)?
            } else {
                None
            };
            if let Some(upstream) = &upstream {
                tree = merged_tree(fetch, pkg, &head, upstream, fork_point.as_deref())?;
            }
            let path = paths
                .iter()
                .find(|(name, _)| *name == pkg)
                .map(|(_, path)| path.trim_matches('/').to_owned())
                .filter(|path| !path.is_empty());
            let path_unchanged = match (&path, &seen) {
                (Some(path), Some((_, seen_tree))) => {
                    let subtree = |tree: &str| {
                        review_git(
                            fetch,
                            pkg,
                            &["rev-parse", "--verify", "-q", &format!("{tree}:{path}")],
                        )
                        .ok()
                        .map(|output| output.stdout)
                    };
                    let seen_subtree = subtree(seen_tree);
                    seen_subtree.is_some() && seen_subtree == subtree(&tree)
                }
                _ => false,
            };
            Ok(ReviewedRepo {
                name: pkg.to_owned(),
                head,
                upstream,
                fork_point,
                seen,
                tree,
                path,
                path_unchanged,
            })
        })
        .collect()
}

pub(crate) fn mark_reviewed(fetch: &aur_fetch::Fetch, repos: &[ReviewedRepo]) -> Result<()> {
    let mut heads = Vec::new();
    for repo in repos {
        let output = review_git(
            fetch,
            &repo.name,
            &["rev-parse", "HEAD^{commit}", "HEAD^{tree}"],
        )?;
        let mut refs = std::str::from_utf8(&output.stdout)?.lines();
        let head = refs.next().context("missing HEAD")?.to_owned();
        ensure!(
            refs.next() == Some(repo.tree.as_str()) && refs.next().is_none(),
            tr!("repo {} changed after review; review it again", repo.name)
        );
        heads.push(head);
    }
    for (repo, head) in repos.iter().zip(heads) {
        review_git(
            fetch,
            &repo.name,
            &["update-ref", "--no-deref", "AUR_SEEN", &head],
        )?;
    }
    Ok(())
}

pub(crate) fn merge_reviewed(
    fetch: &aur_fetch::Fetch,
    repos: &[ReviewedRepo],
    pkgs: &[&str],
) -> Result<()> {
    let names = repos
        .iter()
        .map(|repo| repo.name.as_str())
        .collect::<Vec<_>>();
    let seen = seen_repos(fetch, &names);
    for repo in repos {
        let output = review_git(fetch, &repo.name, &["rev-parse", "HEAD"])?;
        ensure!(
            std::str::from_utf8(&output.stdout)?.trim() == repo.head
                && seen.contains(&repo.name.as_str()) == repo.seen.is_some(),
            tr!("repo {} changed after review; review it again", repo.name)
        );
    }
    for repo in repos {
        if let Some((seen, _)) = &repo.seen {
            review_git(
                fetch,
                &repo.name,
                &["update-ref", "--no-deref", "-d", "AUR_SEEN", seen],
            )?;
        }
    }
    for &pkg in pkgs {
        if let Some(repo) = repos.iter().find(|repo| repo.name == pkg) {
            let upstream = repo
                .upstream
                .as_deref()
                .context("missing reviewed upstream")?;
            review_git(fetch, pkg, &["reset", "--hard", "-q", &repo.head])?;
            review_git(
                fetch,
                pkg,
                &[
                    "rebase",
                    "--stat",
                    "--no-fork-point",
                    "--onto",
                    upstream,
                    repo.fork_point.as_deref().unwrap_or(upstream),
                ],
            )?;
        } else {
            fetch.merge(&[pkg])?;
        }
    }
    mark_reviewed(fetch, repos)
}

fn update_review_head(fetch: &aur_fetch::Fetch, repo: &mut ReviewedRepo, head: &str) -> Result<()> {
    repo.tree = if let Some(upstream) = &repo.upstream {
        merged_tree(
            fetch,
            &repo.name,
            head,
            upstream,
            repo.fork_point.as_deref(),
        )?
    } else {
        let output = review_git(
            fetch,
            &repo.name,
            &["rev-parse", &format!("{head}^{{tree}}")],
        )?;
        std::str::from_utf8(&output.stdout)?.trim().to_owned()
    };
    repo.head = head.to_owned();
    // edited after the plan, so show it again
    repo.path_unchanged = false;
    Ok(())
}

fn review_is_ancestor(fetch: &aur_fetch::Fetch, pkg: &str, base: &str, head: &str) -> Result<bool> {
    let output =
        review_command(fetch, pkg, &["merge-base", "--is-ancestor", base, head]).output()?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!("{}", String::from_utf8_lossy(&output.stderr).trim()),
    }
}

fn file_manager_changes(fetch: &aur_fetch::Fetch, repos: &mut [ReviewedRepo]) -> Result<()> {
    for repo in repos {
        let output = review_git(fetch, &repo.name, &["rev-parse", "HEAD^{commit}"])?;
        let head = std::str::from_utf8(&output.stdout)?.trim();
        if head != repo.head {
            if let Some(upstream) = &repo.upstream {
                if let Some(fork_point) = &repo.fork_point
                    && review_is_ancestor(fetch, &repo.name, head, fork_point)?
                {
                    repo.fork_point = Some(head.to_owned());
                } else if review_is_ancestor(fetch, &repo.name, upstream, head)?
                    && match &repo.fork_point {
                        None => true,
                        Some(fork_point) => {
                            review_is_ancestor(fetch, &repo.name, fork_point, upstream)?
                                || !review_is_ancestor(fetch, &repo.name, fork_point, head)?
                        }
                    }
                {
                    repo.fork_point = Some(upstream.clone());
                }
            }
            update_review_head(fetch, repo, head)?;
        }
    }
    Ok(())
}

fn save_review_changes(fetch: &aur_fetch::Fetch, repos: &mut [ReviewedRepo]) -> Result<()> {
    for repo in repos.iter() {
        let output = review_git(fetch, &repo.name, &["rev-parse", "HEAD"])?;
        ensure!(
            std::str::from_utf8(&output.stdout)?.trim() == repo.head,
            tr!("repo {} changed after review; review it again", repo.name)
        );
    }
    let names = repos.iter().map(|r| r.name.as_str()).collect::<Vec<_>>();
    fetch.commit(&names, "paru save changes")?;
    for repo in repos {
        let output = review_git(
            fetch,
            &repo.name,
            &["rev-list", "--parents", "-n", "1", "HEAD"],
        )?;
        let refs = std::str::from_utf8(&output.stdout)?
            .split_whitespace()
            .collect::<Vec<_>>();
        let head = refs.first().context("missing saved commit")?;
        if *head == repo.head {
            continue;
        }
        ensure!(
            refs.len() == 2 && refs[1] == repo.head,
            tr!("repo {} changed after review; review it again", repo.name)
        );
        update_review_head(fetch, repo, head)?;
    }
    Ok(())
}

fn review_diffs(fetch: &aur_fetch::Fetch, repos: &[&ReviewedRepo]) -> Result<Vec<String>> {
    repos
        .iter()
        .map(|repo| {
            let git = |args: &[&str]| review_git(fetch, &repo.name, args);
            let seen = repo
                .seen
                .as_ref()
                .context("missing review marker")?
                .0
                .as_str();
            let tree = repo.tree.as_str();
            let target = repo.upstream.as_deref().unwrap_or(&repo.head);
            let range = format!("{seen}..{target}");
            let pathspec = repo.pathspec();
            let mut log_args = vec!["log", range.as_str(), "--color=never"];
            if let Some(pathspec) = &pathspec {
                log_args.extend(["--", pathspec.as_str()]);
            }
            let log = git(&log_args)?;
            let mut metadata_only = true;
            for revision in [seen, tree] {
                let entries = git(&["ls-tree", "-z", revision])?;
                for entry in entries.stdout.split(|&byte| byte == 0) {
                    if let Some(tab) = entry.iter().position(|&byte| byte == b'\t')
                        && &entry[tab + 1..] == b".SRCINFO"
                        && !entry.starts_with(b"100644 blob ")
                        && !entry.starts_with(b"100755 blob ")
                    {
                        metadata_only = false;
                    }
                }
            }
            let mut args = vec![
                "--no-literal-pathspecs",
                "-c",
                "core.attributesFile=/dev/null",
                "diff",
                "--stat",
                "--patch",
                "--no-ext-diff",
                "--no-textconv",
                "--color=never",
                seen,
                tree,
                "--",
            ];
            if let Some(pathspec) = &pathspec {
                args.push(pathspec);
            }
            if metadata_only {
                args.push(":(top,exclude,glob).SRCINF[O]");
            }
            let git_dir = git(&["rev-parse", "--absolute-git-dir"])?;
            let git_dir = git_dir
                .stdout
                .strip_suffix(b"\n")
                .context("missing Git directory")?;
            let worktree = tempfile::tempdir()?;
            let isolated = |args: &[&str]| {
                exec::command_output(
                    review_command(fetch, &repo.name, args)
                        .current_dir(worktree.path())
                        .env("GIT_DIR", OsStr::from_bytes(git_dir))
                        .env("GIT_WORK_TREE", worktree.path())
                        .env("GIT_INDEX_FILE", worktree.path().join("index"))
                        .env("GIT_ATTR_NOSYSTEM", "1")
                        .env_remove("GIT_ATTR_SOURCE"),
                )
            };
            isolated(&["read-tree", "--empty"])?;
            let diff = isolated(&args)?;
            let mut text = String::from_utf8_lossy(&log.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&diff.stdout));
            text.push('\n');
            Ok(text)
        })
        .collect()
}

fn file_manager(
    config: &Config,
    fetch: &aur_fetch::Fetch,
    fm: &str,
    repos: &[ReviewedRepo],
) -> Result<tempfile::TempDir> {
    let pkgs = repos.iter().map(|r| r.name.as_str()).collect::<Vec<_>>();
    let changed = repos
        .iter()
        .filter(|r| r.changed() && r.seen.is_some())
        .collect::<Vec<_>>();
    let has_diff = changed.iter().map(|r| r.name.as_str()).collect::<Vec<_>>();
    let diffs = review_diffs(fetch, &changed)?;
    std::fs::create_dir_all(&fetch.diff_dir)?;
    for (pkg, diff) in has_diff.iter().zip(diffs) {
        std::fs::write(fetch.diff_dir.join(format!("{pkg}.diff")), diff)?;
    }
    let view = tempfile::Builder::new().prefix("aur").tempdir()?;
    fetch.make_view(view.path(), &pkgs, &has_diff)?;
    run_file_manager(config, fm, view.path())?;
    Ok(view)
}

fn run_file_manager(config: &Config, fm: &str, dir: &Path) -> Result<()> {
    let mut cmd = Command::new(fm);
    cmd.args(&config.fm_flags).arg(dir).current_dir(dir);
    let ret =
        command_status(&mut cmd).with_context(|| tr!("failed to execute file manager: {}", fm))?;
    ensure!(
        ret.success().is_ok(),
        tr!("file manager '{}' did not execute successfully", fm)
    );
    Ok(())
}

fn print_dir(
    config: &Config,
    pkgdir: &Path,
    stdin: &mut impl Write,
    buf: &mut Vec<u8>,
    bat: bool,
) -> Result<()> {
    let c = config.color;
    let root = pkgdir.canonicalize()?;
    let mut files = Vec::new();
    for args in [
        &["ls-files", "--cached", "-z"][..],
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "--directory",
            "-z",
        ][..],
    ] {
        files.extend(
            exec::command_output(
                Command::new(&config.git_bin)
                    .args(&config.git_flags)
                    .args(args)
                    .current_dir(pkgdir),
            )?
            .stdout,
        );
    }

    for name in files
        .split(|&byte| byte == 0)
        .filter(|name| !name.is_empty())
    {
        let file = pkgdir.join(OsStr::from_bytes(name));
        let metadata = match symlink_metadata(&file) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| tr!("failed to open: {}", file.display().to_string()));
            }
        };
        if metadata.file_type().is_symlink() {
            let s = format!(
                "  {} -> {}\n\n",
                escape_control(&file.strip_prefix(pkgdir)?.display().to_string()),
                escape_control(&read_link(&file)?.display().to_string())
            );
            let _ = write!(stdin, "  {}", c.bold.paint(s));
            continue;
        }
        if name == b".SRCINFO" {
            continue;
        }
        if metadata.is_dir() {
            let file = file.strip_prefix(pkgdir)?;
            let _ = writeln!(
                stdin,
                "  {}\n",
                c.bold.paint(tr!(
                    "directory: {}",
                    escape_control(&file.display().to_string())
                ))
            );
            continue;
        }
        if !metadata.is_file() || !file.canonicalize()?.starts_with(&root) {
            continue;
        }

        let mut pkgfile = OpenOptions::new()
            .read(true)
            .open(&file)
            .with_context(|| tr!("failed to open: {}", file.display().to_string()))?;
        buf.clear();
        std::io::Read::by_ref(&mut pkgfile)
            .take(8192)
            .read_to_end(buf)?;
        if buf.contains(&0)
            || std::str::from_utf8(buf)
                .is_err_and(|err| err.error_len().is_some() || buf.len() < 8192)
        {
            let file = file.strip_prefix(pkgdir)?;
            let _ = writeln!(
                stdin,
                "  {}\n",
                c.bold.paint(tr!(
                    "binary file: {}",
                    escape_control(&file.display().to_string())
                ))
            );
            continue;
        }

        pkgfile.read_to_end(buf)?;
        let text = match std::str::from_utf8(buf) {
            Ok(text) if !buf.contains(&0) => escape_control_multiline(text),
            _ => {
                let file = file.strip_prefix(pkgdir)?;
                let _ = writeln!(
                    stdin,
                    "  {}\n",
                    c.bold.paint(tr!(
                        "binary file: {}",
                        escape_control(&file.display().to_string())
                    ))
                );
                continue;
            }
        };

        let name = file.strip_prefix(pkgdir)?.display().to_string();
        let _ = writeln!(stdin, "  {}:", c.bold.paint(escape_control(&name)));
        if bat
            && !name.chars().any(char::is_control)
            && matches!(text, std::borrow::Cow::Borrowed(_))
        {
            let mut cmd = Command::new(&config.bat_bin);
            cmd.arg("--paging=never")
                .arg("--style=plain")
                .arg("--color=always")
                .arg(&file)
                .args(&config.bat_flags);
            let output = exec::command_output(&mut cmd)?;

            for line in output.stdout.lines() {
                let _ = stdin.write_all(b"    ");
                let _ = stdin.write_all(line?.as_bytes());
                let _ = stdin.write_all(b"\n");
            }
        } else {
            for line in text.lines() {
                let _ = writeln!(stdin, "    {line}");
            }
        }
        let _ = stdin.write_all(b"\n");
    }

    Ok(())
}

fn less_prompt_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars().filter(|&c| c != '$') {
        if matches!(c, '?' | ':' | '.' | '%' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn print_review_diff(config: &Config, stdin: &mut impl Write, diff: &str, indent: bool) {
    let c = config.color;
    let indent = if indent { "    " } else { "" };
    for line in diff.trim_end_matches('\n').split('\n') {
        let style = if line.starts_with("diff ") || line.starts_with("index ") {
            c.bold
        } else if line.starts_with('+') {
            c.new_version
        } else if line.starts_with('-') {
            c.old_version
        } else if line.starts_with("@@") {
            c.action
        } else {
            Style::new()
        };
        let _ = writeln!(
            stdin,
            "{indent}{}",
            style.paint(escape_control_multiline(line))
        );
    }
}

pub(crate) fn seen_repos<'a>(fetch: &aur_fetch::Fetch, pkgs: &[&'a str]) -> Vec<&'a str> {
    pkgs.iter()
        .copied()
        .filter(|&pkg| {
            let mut cmd = Command::new(&fetch.git);
            cmd.current_dir(fetch.clone_dir.join(pkg))
                .args(&fetch.git_flags)
                .args([
                    "-c",
                    "core.warnAmbiguousRefs=false",
                    "rev-parse",
                    "--verify",
                    "--symbolic-full-name",
                    "AUR_SEEN",
                ]);
            exec::command_output(&mut cmd).is_ok_and(|output| output.stdout == b"AUR_SEEN\n")
        })
        .collect()
}

pub(crate) fn review(
    config: &Config,
    fetch: &aur_fetch::Fetch,
    pkgs: &[&str],
    merge: bool,
    paths: &[(&str, &str)],
) -> Result<Vec<ReviewedRepo>> {
    let c = config.color;

    if pkgs.is_empty() {
        return Ok(Vec::new());
    }
    let mut reviewed = review_plan(fetch, pkgs, merge, paths)?;
    if !config.no_confirm {
        if let Some(ref fm) = config.fm {
            let _view = file_manager(config, fetch, fm, &reviewed)?;
            file_manager_changes(fetch, &mut reviewed)?;

            if !ask(config, &tr!("Accept changes?"), true) {
                return Err(Status(1).into());
            }

            if config.save_changes {
                save_review_changes(fetch, &mut reviewed)?;
            }
        } else {
            let unseen = reviewed
                .iter()
                .filter(|repo| repo.changed())
                .collect::<Vec<_>>();
            let has_diff = unseen
                .iter()
                .copied()
                .filter(|repo| repo.seen.is_some())
                .collect::<Vec<_>>();
            let printed = !unseen.is_empty();
            let diffs = review_diffs(fetch, &has_diff)?;

            if printed {
                let pager_unconfigured = config.pager_cmd.is_none()
                    && var("PARU_PAGER").is_err()
                    && var("PAGER").is_err();
                let pager = if has_command("less") { "less" } else { "cat" };

                let pager = config
                    .pager_cmd
                    .clone()
                    .or_else(|| var("PARU_PAGER").ok())
                    .or_else(|| var("PAGER").ok())
                    .unwrap_or_else(|| pager.to_string());

                exec::RAISE_SIGPIPE.store(false, Ordering::Relaxed);
                let mut command = Command::new("sh");

                let mut less = var("LESS").unwrap_or_else(|_| "SRXF".to_string());
                if pager_unconfigured && pager == "less" {
                    let prompt = tr!("Press 'q' to finish reviewing and continue, 'h' for help");
                    less = format!("-Ps{}$ {}", less_prompt_escape(&prompt), less);
                }
                command.env("LESS", less);
                command.arg("-c").arg(&pager).stdin(Stdio::piped());
                let mut child = exec::spawn(&mut command)?;

                let mut stdin = child.stdin.take().unwrap();

                if pager_unconfigured && pager == "less" {
                    let _ = write!(
                        stdin,
                        "{}",
                        c.bold
                            .paint(tr!("Paging with less. Press 'q' to quit or 'h' for help."))
                    );
                    let _ = stdin.write_all(b"\n\n");
                }

                for (repo, diff) in has_diff.iter().zip(diffs) {
                    let _ = writeln!(
                        stdin,
                        "{} {}:",
                        c.action.paint("::"),
                        c.bold.paint(escape_control(&repo.name))
                    );
                    print_review_diff(config, &mut stdin, &diff, pager_unconfigured);
                    let _ = stdin.write_all(b"\n");
                }

                let bat = config.color.enabled && has_command(&config.bat_bin);

                let mut buf = Vec::new();
                for repo in &unseen {
                    if repo.seen.is_none() {
                        let mut dir = fetch.clone_dir.join(&repo.name);
                        if let Some(path) = &repo.path {
                            dir.push(path);
                        }
                        let _ = writeln!(
                            stdin,
                            "{} {}:",
                            c.action.paint("::"),
                            c.bold.paint(escape_control(&repo.name))
                        );
                        print_dir(config, &dir, &mut stdin, &mut buf, bat)?;
                    }
                }

                drop(stdin);
                exec::wait(&command, &mut child)?;
                exec::RAISE_SIGPIPE.store(true, Ordering::Relaxed);

                if !ask(config, &tr!("Accept changes?"), true) {
                    return Err(Status(1).into());
                }
            } else {
                printtr!(" nothing new to review");
            }
        }
    }

    Ok(reviewed)
}

fn update_aur_list(config: &Config) {
    let url = config.aur_url.clone();
    let dir = config.cache_dir.clone();
    let interval = config.completion_interval;

    tokio::spawn(async move {
        let _ = update_aur_cache(&url, &dir, Some(interval)).await;
    });
}

fn chroot(config: &Config) -> Chroot {
    let mut chroot = Chroot {
        #[cfg(not(feature = "mock_chroot"))]
        sudo: config.sudo_bin.clone(),
        #[cfg(feature = "mock_chroot")]
        sudo: "sudo".to_string(),
        path: config.chroot_dir.clone(),
        pacman_conf: config
            .pacman_conf
            .as_deref()
            .unwrap_or("/etc/pacman.conf")
            .to_string(),
        makepkg_conf: config.makepkg_conf.clone(),
        mflags: config.mflags.clone(),

        ro: Default::default(),
        rw: Default::default(),
        extra_pkgs: config.chroot_pkgs.clone(),
        root_pkgs: config.root_chroot_pkgs.clone(),
    };

    if config.args.count("d", "nodeps") > 1 {
        chroot.mflags.push("-d".to_string());
    }

    chroot
}

fn trim_dep_ver(dep: &str, trim: bool) -> &str {
    if trim {
        dep.split_once(is_ver_char).map_or(dep, |(x, _)| x)
    } else {
        dep
    }
}

fn check_deps_local<'a>(
    alpm: &Alpm,
    missing: &mut Vec<&'a str>,
    deps: impl Iterator<Item = &'a str>,
    nover: bool,
) {
    let db = alpm.localdb().pkgs();

    for dep in deps {
        let not_found = db.find_satisfier(trim_dep_ver(dep, nover)).is_none();

        if not_found {
            missing.push(dep)
        }
    }
}

fn check_deps_sync<'a>(
    alpm: &Alpm,
    missing: &mut Vec<&'a str>,
    deps: impl Iterator<Item = &'a str>,
    nover: bool,
) {
    let db = alpm.syncdbs();

    for dep in deps {
        let not_found = db.find_satisfier(trim_dep_ver(dep, nover)).is_none();

        if not_found {
            missing.push(dep)
        }
    }
}

fn supported_deps<'a>(config: &'a Config, deps: &'a ArchVecs) -> impl Iterator<Item = &'a str> {
    let arch = config.alpm.architectures().first().unwrap_or_default();
    deps.arch(arch)
}

fn deps_not_satisfied<'a>(config: &'a Config, base: &'a Base) -> Result<Vec<&'a str>> {
    let nover = config.args.count("d", "nodeps") > 0;

    let alpm = config.new_alpm()?;
    let mut missing = Vec::new();

    match base {
        Base::Aur(base) => {
            for pkg in &base.pkgs {
                check_deps_local(
                    &alpm,
                    &mut missing,
                    pkg.pkg.depends.iter().map(|s| s.as_str()),
                    nover,
                );
                check_deps_local(
                    &alpm,
                    &mut missing,
                    pkg.pkg.make_depends.iter().map(|s| s.as_str()),
                    nover,
                );
                if !config.no_check {
                    check_deps_local(
                        &alpm,
                        &mut missing,
                        pkg.pkg.check_depends.iter().map(|s| s.as_str()),
                        nover,
                    );
                }
            }
        }
        Base::Pkgbuild(base) => {
            check_deps_local(
                &alpm,
                &mut missing,
                supported_deps(config, &base.srcinfo.base.makedepends),
                nover,
            );
            if !config.no_check {
                check_deps_local(
                    &alpm,
                    &mut missing,
                    supported_deps(config, &base.srcinfo.base.checkdepends),
                    nover,
                );
            }

            for pkg in &base.pkgs {
                check_deps_local(
                    &alpm,
                    &mut missing,
                    supported_deps(config, &pkg.pkg.depends),
                    nover,
                );
            }
        }
    }

    if nover {
        missing.retain(|dep| {
            !config
                .alpm
                .assume_installed()
                .iter()
                .any(|provide| satisfies_provide_nover(Depend::new(*dep), provide))
        });
    } else {
        missing.retain(|dep| {
            !config
                .alpm
                .assume_installed()
                .iter()
                .any(|provide| satisfies_provide(Depend::new(*dep), provide))
        });
    }

    Ok(missing)
}

fn deps_not_satisfied_by_repo<'a>(config: &'a Config, base: &'a Base) -> Result<Vec<&'a str>> {
    let nover = config.args.count("d", "nodeps") > 0;
    let alpm = config.new_alpm()?;
    let mut missing = Vec::new();

    match base {
        Base::Aur(base) => {
            for pkg in &base.pkgs {
                check_deps_sync(
                    &alpm,
                    &mut missing,
                    pkg.pkg.depends.iter().map(|s| s.as_str()),
                    nover,
                );
                check_deps_sync(
                    &alpm,
                    &mut missing,
                    pkg.pkg.make_depends.iter().map(|s| s.as_str()),
                    nover,
                );
                if !config.no_check {
                    check_deps_sync(
                        &alpm,
                        &mut missing,
                        pkg.pkg.check_depends.iter().map(|s| s.as_str()),
                        nover,
                    );
                }
            }
        }
        Base::Pkgbuild(base) => {
            check_deps_sync(
                &alpm,
                &mut missing,
                supported_deps(config, &base.srcinfo.base.makedepends),
                nover,
            );
            if !config.no_check {
                check_deps_sync(
                    &alpm,
                    &mut missing,
                    supported_deps(config, &base.srcinfo.base.checkdepends),
                    nover,
                );
            }

            for pkg in &base.pkgs {
                check_deps_sync(
                    &alpm,
                    &mut missing,
                    supported_deps(config, &pkg.pkg.depends),
                    nover,
                );
            }
        }
    }

    Ok(missing)
}

pub fn copy_sync_args<'a>(config: &'a Config, args: &mut Args<&'a str>) {
    config
        .args
        .args
        .iter()
        .filter(|a| matches!(&*a.key, "overwrite" | "ignore"))
        .for_each(|a| args.push(&a.key, a.value.as_deref()));

    config
        .assume_installed
        .iter()
        .for_each(|a| args.push("assume-installed", Some(a.as_str())));

    if config.args.has_arg("dbonly", "dbonly") {
        args.arg("dbonly");
    }

    for _ in 0..config.args.count("d", "nodeps") {
        args.arg("d");
    }
}

fn parse_package_list(
    config: &Config,
    dir: &Path,
    pkgdest: Option<&str>,
) -> Result<(HashMap<String, String>, String)> {
    let output =
        exec::makepkg_output_dest(config, dir, &["--packagelist", "--ignorearch"], pkgdest)?;
    let output = String::from_utf8(output.stdout).context("pkgdest is not utf8")?;
    let dir = std::path::absolute(dir)?;
    let mut pkgdests = HashMap::new();
    let mut version = String::new();

    for line in output.trim().lines() {
        let file = line.rsplit('/').next().unwrap();

        let split = file.split('-').collect::<Vec<_>>();
        ensure!(
            split.len() >= 4,
            "{}",
            tr!("can't find package name in packagelist: {}", line)
        );

        // pkgname-pkgver-pkgrel-arch.pkgext
        // This assumes 3 dashes after the pkgname, Will cause an error
        // if the PKGEXT contains a dash. Please no one do that.
        let pkgname = split[..split.len() - 3].join("-");
        version = split[split.len() - 3..split.len() - 1].join("-");
        let path = dir.join(line);
        pkgdests.insert(
            pkgname,
            path.to_str().context("pkgdest is not utf8")?.to_string(),
        );
    }

    Ok((pkgdests, version))
}

fn needs_build(
    config: &Config,
    base: &Base,
    pkgdest: &HashMap<String, String>,
    version: &str,
) -> bool {
    if (config.rebuild == YesNoAllTree::Yes && base.target()) || config.rebuild != YesNoAllTree::No
    {
        return true;
    }

    if config.args.has_arg("needed", "needed") {
        let mut all_installed = true;
        let c = config.color;

        if config.repos != LocalRepos::None {
            let (_, repos) = repo::repo_aur_dbs(config);

            if !base
                .packages()
                .filter_map(|p| repos.pkg(p).ok())
                .any(|p| p.version() == version)
            {
                all_installed = false
            }
        } else if !base
            .packages()
            .filter_map(|p| config.alpm.localdb().pkg(p).ok())
            .any(|p| p.version() == version)
        {
            all_installed = false
        }

        if all_installed {
            println!(
                "{} {}",
                c.warning.paint("::"),
                tr!(
                    "{}-{} is up to date -- skipping",
                    base.package_base(),
                    base.version()
                )
            );
            return false;
        }
    }

    !base
        .packages()
        .all(|p| Path::new(pkgdest.get(p).unwrap()).exists())
}

fn sign_pkg(config: &Config, paths: &[&str]) -> Result<()> {
    if config.sign != Sign::No {
        let c = config.color;
        println!(
            "{} {}",
            c.action.paint("::"),
            c.bold.paint(tr!("Signing packages..."))
        );

        for path in paths {
            let mut cmd = Command::new("gpg");
            cmd.args(["--detach-sign", "--no-armor", "--batch", "--yes"]);

            if let Sign::Key(ref k) = config.sign {
                cmd.arg("-u").arg(k);
            }

            let sig = format!("{}.sig", path);
            cmd.arg("--output").arg(&sig).arg(path);

            exec::command(&mut cmd)?;
        }
    }

    Ok(())
}

fn needs_install(config: &Config, base: &Base, version: &str, pkg: &str) -> bool {
    if config.args.has_arg("needed", "needed")
        && let Ok(pkg) = config.alpm.localdb().pkg(pkg)
        && pkg.version().as_str() == version
    {
        let c = config.color;
        println!(
            "{} {}",
            c.warning.paint("::"),
            tr!(
                "{}-{} is up to date -- skipping install",
                base.package_base(),
                base.version()
            )
        );
        return false;
    }

    true
}

fn is_ver_char(c: char) -> bool {
    matches!(c, '<' | '=' | '>')
}

#[cfg(test)]
mod review_tests {
    use super::{
        file_manager_changes, mark_reviewed, print_dir, print_review_diff, review_diffs,
        review_plan, save_review_changes,
    };
    use crate::config::{Colors, Config};
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    use std::path::Path;
    use std::process::Command;

    fn git(path: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    #[test]
    fn aur_review_accepts_file_manager_commits_and_saved_edits() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("fixture");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-b", "master"]);
        git(&repo, &["config", "user.name", "fixture"]);
        git(&repo, &["config", "user.email", "fixture@localhost"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        git(&repo, &["config", "core.hooksPath", "/dev/null"]);
        fs::write(repo.join("PKGBUILD"), "pkgname=fixture\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "fixture"]);
        git(&repo, &["update-ref", "AUR_SEEN", "HEAD"]);
        let mut fetch = aur_fetch::Fetch::with_cache_dir(dir.path());
        fetch.clone_dir = dir.path().into();

        for save in [false, true] {
            let mut plans = review_plan(&fetch, &["fixture"], false, &[]).unwrap();
            let seen = plans[0].seen.clone();
            fs::write(repo.join("PKGBUILD"), format!("pkgname=edited-{save}\n")).unwrap();
            git(&repo, &["commit", "-am", "manual edit"]);
            file_manager_changes(&fetch, &mut plans).unwrap();
            assert_eq!(plans[0].seen, seen);
            assert!(plans[0].upstream.is_none());
            assert!(plans[0].fork_point.is_none());
            if save {
                fs::write(repo.join("PKGBUILD"), "pkgname=saved\n").unwrap();
                save_review_changes(&fetch, &mut plans).unwrap();
            }
            mark_reviewed(&fetch, &plans).unwrap();
            assert!(!review_plan(&fetch, &["fixture"], false, &[]).unwrap()[0].changed());
        }

        let mut plans = review_plan(&fetch, &["fixture"], false, &[]).unwrap();
        file_manager_changes(&fetch, &mut plans).unwrap();
        fs::write(repo.join("PKGBUILD"), "pkgname=changed-after-prompt\n").unwrap();
        git(&repo, &["commit", "-am", "later edit"]);
        assert!(save_review_changes(&fetch, &mut plans).is_err());
        assert!(mark_reviewed(&fetch, &plans).is_err());
    }

    #[test]
    fn review_is_limited_to_the_repo_path() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("mono");
        fs::create_dir_all(repo.join("pkgs/a")).unwrap();
        fs::create_dir_all(repo.join("pkgs/b")).unwrap();
        git(&repo, &["init", "-b", "master"]);
        git(&repo, &["config", "user.name", "fixture"]);
        git(&repo, &["config", "user.email", "fixture@localhost"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        fs::write(repo.join("pkgs/a/PKGBUILD"), "pkgname=a\n").unwrap();
        fs::write(repo.join("pkgs/b/PKGBUILD"), "pkgname=b\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "initial"]);
        git(&repo, &["update-ref", "AUR_SEEN", "HEAD"]);
        let mut fetch = aur_fetch::Fetch::with_cache_dir(dir.path());
        fetch.clone_dir = dir.path().into();
        let paths = [("mono", "/pkgs/a")];

        fs::write(repo.join("pkgs/b/PKGBUILD"), "pkgname=b\npkgver=2\n").unwrap();
        git(&repo, &["commit", "-am", "only b"]);
        assert!(!review_plan(&fetch, &["mono"], false, &paths).unwrap()[0].changed());
        assert!(review_plan(&fetch, &["mono"], false, &[]).unwrap()[0].changed());

        fs::write(repo.join("pkgs/a/PKGBUILD"), "pkgname=a\npkgver=2\n").unwrap();
        git(&repo, &["commit", "-am", "only a"]);
        let plans = review_plan(&fetch, &["mono"], false, &paths).unwrap();
        assert!(plans[0].changed());
        let diff = review_diffs(&fetch, &[&plans[0]]).unwrap().remove(0);
        assert!(diff.contains("only a"), "{diff}");
        assert!(diff.contains("pkgs/a/PKGBUILD"), "{diff}");
        assert!(!diff.contains("only b"), "{diff}");
        assert!(!diff.contains("pkgs/b/PKGBUILD"), "{diff}");
    }

    #[test]
    fn initial_review_includes_nested_and_local_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init"]);
        fs::create_dir_all(repo.join("keys/pgp")).unwrap();
        fs::write(repo.join("PKGBUILD"), "pkgname=fixture\n").unwrap();
        fs::write(repo.join("keys/pgp/helper.asc"), "nested-body\n").unwrap();
        fs::write(repo.join("keys/.SRCINFO"), "nested-srcinfo\n").unwrap();
        fs::create_dir_all(repo.join("packages/local")).unwrap();
        fs::write(repo.join("packages/local/PKGBUILD"), "pkgname=local\n").unwrap();
        fs::write(repo.join(".SRCINFO"), "hidden-srcinfo\n").unwrap();
        fs::write(repo.join("archive.bin"), b"\0binary-body\xff").unwrap();
        fs::write(repo.join(".gitignore"), "ignored*\n").unwrap();
        fs::write(repo.join("edited"), "original-body\n").unwrap();
        fs::write(repo.join("deleted"), "deleted-body\n").unwrap();
        fs::write(repo.join("renamed"), "renamed-body\n").unwrap();
        fs::create_dir(repo.join("replaced")).unwrap();
        fs::write(repo.join("replaced/file"), "old-directory-body\n").unwrap();
        fs::write(
            repo.join(OsStr::from_bytes(b"non-utf8-\xff")),
            "non-utf8-body\n",
        )
        .unwrap();
        let external = dir.path().join("external");
        fs::write(&external, "external-private-body\n").unwrap();
        symlink(&external, repo.join("external-link")).unwrap();
        git(&repo, &["add", "."]);
        fs::write(repo.join("ignored-tracked"), "tracked-ignored-body\n").unwrap();
        git(&repo, &["add", "-f", "ignored-tracked"]);
        fs::write(repo.join("edited"), "edited-body\n").unwrap();
        fs::remove_file(repo.join("deleted")).unwrap();
        fs::remove_file(repo.join("replaced/file")).unwrap();
        fs::remove_dir(repo.join("replaced")).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("file"), "outside-directory-body\n").unwrap();
        symlink(&outside, repo.join("replaced")).unwrap();
        git(&repo, &["mv", "renamed", "destination"]);
        fs::write(repo.join("new"), "untracked-body\n").unwrap();
        fs::write(
            repo.join("packages/local/local.patch"),
            "local-patch-body\n",
        )
        .unwrap();
        fs::create_dir_all(repo.join("build-tree/nested")).unwrap();
        fs::write(
            repo.join("build-tree/nested/output"),
            "build-residue-body\n",
        )
        .unwrap();
        fs::write(repo.join("ignored-build"), "ignored-build-body\n").unwrap();

        let mut config = Config::default();
        config.color = Colors::from("never");
        config.git_flags = vec!["-c".into(), "core.quotePath=true".into()];
        let mut output = Vec::new();
        print_dir(&config, &repo, &mut output, &mut Vec::new(), false).unwrap();
        let output = String::from_utf8(output).unwrap();
        for body in [
            "nested-body",
            "nested-srcinfo",
            "edited-body",
            "renamed-body",
            "non-utf8-body",
            "tracked-ignored-body",
            "untracked-body",
            "local-patch-body",
        ] {
            assert!(output.contains(&format!("    {body}\n")), "{output}");
        }
        assert!(output.contains("destination:"), "{output}");
        assert!(output.contains("binary file: archive.bin"), "{output}");
        assert!(output.contains("directory: build-tree"), "{output}");
        assert!(output.find("nested-body").unwrap() < output.find("untracked-body").unwrap());
        assert!(
            output.contains(&format!("external-link -> {}", external.display())),
            "{output}"
        );
        for absent in [
            "hidden-srcinfo",
            "original-body",
            "deleted-body",
            "external-private-body",
            "outside-directory-body",
            "ignored-build-body",
            "binary-body",
            "build-residue-body",
            "renamed:",
        ] {
            assert!(!output.contains(absent), "{output}");
        }

        fs::remove_file(repo.join(".SRCINFO")).unwrap();
        symlink(&external, repo.join(".SRCINFO")).unwrap();
        let mut output = Vec::new();
        print_dir(&config, &repo, &mut output, &mut Vec::new(), false).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(
            output.contains(&format!(".SRCINFO -> {}", external.display())),
            "{output}"
        );
        assert!(!output.contains("external-private-body"), "{output}");
    }

    #[test]
    fn initial_review_summarizes_binary_files_before_bat() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init"]);
        fs::write(dir.path().join("archive.bin"), b"\0binary-body\xff").unwrap();
        git(dir.path(), &["add", "archive.bin"]);
        let mut config = Config::default();
        config.color = Colors::from("never");
        config.bat_bin = "/bin/false".into();
        let mut output = Vec::new();
        print_dir(&config, dir.path(), &mut output, &mut Vec::new(), true).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("binary file: archive.bin"), "{output}");
        assert!(!output.contains("binary-body"), "{output}");
    }

    #[test]
    fn initial_review_escapes_terminal_controls_before_bat() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init"]);
        let name = "PKGBUILD\x1b[8m";
        let text = format!(
            "{}\n\tvisible\x1b[8mhidden\x1b[0m\rreturned\x07\u{009b}\n",
            "x".repeat(8192)
        );
        fs::write(dir.path().join(name), &text).unwrap();
        fs::write(dir.path().join("safe\x1b[8m.sh"), "safe-body\n").unwrap();
        symlink("target\x1b]2;title\x07", dir.path().join("link\x1b[8m")).unwrap();
        git(dir.path(), &["add", "."]);
        let mut config = Config::default();
        config.color = Colors::from("never");
        config.bat_bin = "/bin/false".into();

        for bat in [false, true] {
            let mut output = Vec::new();
            print_dir(&config, dir.path(), &mut output, &mut Vec::new(), bat).unwrap();
            let output = String::from_utf8(output).unwrap();
            assert!(output.contains(r"PKGBUILD\u{1b}[8m:"), "{output:?}");
            assert!(
                output.contains("safe\\u{1b}[8m.sh:\n    safe-body\n"),
                "{output:?}"
            );
            assert!(
                output.contains(r"link\u{1b}[8m -> target\u{1b}]2;title\u{7}"),
                "{output:?}"
            );
            assert!(
                output
                    .contains("    \tvisible\\u{1b}[8mhidden\\u{1b}[0m\\rreturned\\u{7}\\u{9b}\n"),
                "{output:?}"
            );
            assert!(
                !output
                    .chars()
                    .any(|c| c.is_control() && c != '\n' && c != '\t'),
                "{output:?}"
            );
        }
        assert_eq!(fs::read_to_string(dir.path().join(name)).unwrap(), text);
    }

    #[test]
    fn review_diff_only_hides_regular_root_srcinfo() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("fixture");
        fs::create_dir_all(repo.join("keys")).unwrap();
        git(&repo, &["init", "-b", "master"]);
        git(&repo, &["config", "user.name", "fixture"]);
        git(&repo, &["config", "user.email", "fixture@localhost"]);
        git(&repo, &["config", "diff.external", "/bin/false"]);
        git(&repo, &["config", "diff.refusing.textconv", "/bin/false"]);
        fs::write(
            repo.join(".gitattributes"),
            "* -diff\nPKGBUILD diff=refusing\n",
        )
        .unwrap();
        fs::write(repo.join("PKGBUILD"), "pkgname=fixture-0\n").unwrap();
        fs::write(repo.join("archive.bin"), b"\0archive-body-0\n").unwrap();
        fs::write(repo.join(".SRCINFO"), "metadata-0\n").unwrap();
        fs::write(repo.join("keys/.SRCINFO"), "nested-0\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "fixture"]);
        git(&repo, &["update-ref", "AUR_SEEN", "HEAD"]);
        git(&repo, &["config", "branch.master.remote", "."]);
        git(
            &repo,
            &["config", "branch.master.merge", "refs/heads/upstream"],
        );
        let mut fetch = aur_fetch::Fetch::with_cache_dir(dir.path());
        fetch.clone_dir = dir.path().into();

        for version in 1..=5 {
            let metadata = repo.join(".SRCINFO");
            if metadata.is_dir() {
                fs::remove_dir_all(&metadata).unwrap();
            } else {
                fs::remove_file(&metadata).unwrap();
            }
            match version {
                1 | 5 => fs::write(&metadata, format!("metadata-{version}\n")).unwrap(),
                2 | 3 => symlink(format!("target-{version}"), &metadata).unwrap(),
                4 => {
                    fs::create_dir(&metadata).unwrap();
                    fs::write(metadata.join("helper"), "directory-body\n").unwrap();
                }
                _ => unreachable!(),
            }
            fs::write(
                repo.join("PKGBUILD"),
                format!("pkgname=fixture-{version}\n# \x1b[8mdiff-hidden\x1b[0m\rreturned\x07\n"),
            )
            .unwrap();
            fs::write(repo.join("keys/.SRCINFO"), format!("nested-{version}\n")).unwrap();
            fs::write(
                repo.join("archive.bin"),
                format!("\0archive-body-{version}\n"),
            )
            .unwrap();
            git(&repo, &["add", "-A"]);
            git(&repo, &["commit", "-m", "fixture\x1b[8mlog-hidden\x1b[0m"]);
            git(&repo, &["update-ref", "refs/heads/upstream", "HEAD"]);
            fs::write(repo.join("PKGBUILD"), "dirty-preserved\n").unwrap();
            let index = fs::read(repo.join(".git/index")).unwrap();

            for literal in [false, true] {
                fetch.git_flags = if literal {
                    vec!["--literal-pathspecs".into()]
                } else {
                    Vec::new()
                };
                let plans = review_plan(&fetch, &["fixture"], true, &[]).unwrap();
                let diff = review_diffs(&fetch, &plans.iter().collect::<Vec<_>>())
                    .unwrap()
                    .remove(0);
                assert!(
                    diff.contains(&format!("+pkgname=fixture-{version}")),
                    "{diff}"
                );
                assert!(diff.contains(&format!("+nested-{version}")), "{diff}");
                assert!(diff.contains("archive.bin"), "{diff}");
                assert!(!diff.contains("archive-body"), "{diff}");
                for color in ["never", "always"] {
                    let mut config = Config::default();
                    config.color = Colors::from(color);
                    let mut output = Vec::new();
                    print_review_diff(&config, &mut output, &diff, literal);
                    let output = String::from_utf8(output).unwrap();
                    assert!(
                        output.contains(r"\u{1b}[8mdiff-hidden\u{1b}[0m\rreturned\u{7}"),
                        "{output:?}"
                    );
                    assert!(
                        output.contains(r"\u{1b}[8mlog-hidden\u{1b}[0m"),
                        "{output:?}"
                    );
                    assert!(!output.contains("\x1b[8m"), "{output:?}");
                    assert!(!output.contains(['\r', '\x07']), "{output:?}");
                    if color == "never" {
                        assert!(!output.contains('\x1b'), "{output:?}");
                    } else {
                        assert!(output.contains("\x1b[32m+pkgname="), "{output:?}");
                    }
                }
                assert_eq!(
                    fs::read(repo.join("PKGBUILD")).unwrap(),
                    b"dirty-preserved\n"
                );
                assert_eq!(fs::read(repo.join(".git/index")).unwrap(), index);
                match version {
                    1 => assert!(!diff.contains("metadata-1"), "{diff}"),
                    2 | 3 => assert!(diff.contains(&format!("+target-{version}")), "{diff}"),
                    4 => assert!(diff.contains("+directory-body"), "{diff}"),
                    5 => assert!(diff.contains("-directory-body"), "{diff}"),
                    _ => unreachable!(),
                }
            }
            git(&repo, &["update-ref", "AUR_SEEN", "HEAD"]);
        }
    }
}

#[cfg(all(test, feature = "mock"))]
mod release_age_tests {
    use super::recheck_release_age;
    use crate::config::Config;
    use crate::mock::Mock;
    use crate::util::now_secs;
    use raur::Package;
    use std::time::Duration;

    fn package() -> Package {
        Package {
            id: 1,
            name: "pkg".into(),
            package_base: "pkg".into(),
            package_base_id: 1,
            version: "1-1".into(),
            last_modified: now_secs() - 2 * 86_400,
            ..Package::default()
        }
    }

    fn config(current: Vec<Package>) -> Config {
        let mut config = Config::default();
        config.min_release_age = Some(Duration::from_secs(86_400));
        config.raur = Some(Mock::with_packages(current));
        config
    }

    #[tokio::test]
    async fn unchanged_old_release_is_accepted() {
        let expected = package();
        let config = config(vec![expected.clone()]);
        recheck_release_age(&config, std::iter::once(&expected))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn push_without_version_bump_is_rejected() {
        let expected = package();
        let mut current = expected.clone();
        current.last_modified = now_secs();
        let mut config = config(vec![current]);
        config.cache.insert(expected.clone().into());
        let error = recheck_release_age(&config, std::iter::once(&expected))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("pkg"));
        assert!(error.to_string().contains("minimum release age"));
    }

    #[tokio::test]
    async fn changed_metadata_requires_resolving_again() {
        let expected = package();
        for field in ["id", "base", "version"] {
            let mut current = expected.clone();
            match field {
                "id" => current.id += 1,
                "base" => current.package_base = "other".into(),
                "version" => current.version = "2-1".into(),
                _ => unreachable!(),
            }
            let error = recheck_release_age(&config(vec![current]), std::iter::once(&expected))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("pkg"));
            assert!(error.to_string().contains("retry the operation"));
        }
    }

    #[tokio::test]
    async fn missing_fresh_info_does_not_use_cached_package() {
        let expected = package();
        let mut config = config(Vec::new());
        config.cache.insert(expected.clone().into());
        assert!(
            recheck_release_age(&config, std::iter::once(&expected))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn disabled_and_exempt_packages_do_not_require_fresh_info() {
        let mut expected = package();
        let mut config = config(Vec::new());
        config.min_release_age = None;
        recheck_release_age(&config, std::iter::once(&expected))
            .await
            .unwrap();
        config.min_release_age = Some(Duration::from_secs(86_400));
        config.devel_suffixes = vec!["-git".into()];
        expected.name = "pkg-git".into();
        recheck_release_age(&config, std::iter::once(&expected))
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    const OLD_SRCINFO: &str = "pkgbase = devel
        pkgver = 0
        pkgrel = 1
        arch = armv7h
        source = git+@SOURCE@/.git
        validpgpkeys = AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA

    pkgname = devel
    ";
    const NEW_SRCINFO: &str = "pkgbase = devel
        pkgver = 1
        pkgrel = 1
        arch = x86_64
        source = git+@SOURCE@
        validpgpkeys = BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB

    pkgname = devel
    ";

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "init.templateDir=",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
    }

    fn fixture(old: Option<&str>, new: &str) -> (TempDir, Config, Bases) {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("devel");
        fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "--initial-branch=master"]);

        let mut config = Config::default();
        config.fetch = aur_fetch::Fetch::with_cache_dir(tmp.path().join("cache"));
        config.build_dir = config.fetch.clone_dir.clone();
        let git_bin = tmp.path().join("git");
        fs::write(
            &git_bin,
            r#"#!/bin/sh
export GIT_ALLOW_PROTOCOL=file
exec git -c core.hooksPath=/dev/null -c init.templateDir= -c "url.file://$(dirname "$0")/.insteadOf=https://aur.archlinux.org/" "$@"
"#,
        )
        .unwrap();
        fs::set_permissions(&git_bin, fs::Permissions::from_mode(0o755)).unwrap();
        config.fetch.git = git_bin;
        fs::write(origin.join("PKGBUILD"), "pkgname=devel\n").unwrap();

        let source = url::Url::from_file_path(&origin).unwrap();
        if let Some(old) = old {
            fs::write(
                origin.join(".SRCINFO"),
                old.replace("@SOURCE@", source.as_str()),
            )
            .unwrap();
            git(&origin, &["add", "."]);
            git(&origin, &["commit", "-m", "Initial metadata"]);
            config.fetch.download(&["devel"]).unwrap();
        }

        fs::write(
            origin.join(".SRCINFO"),
            new.replace("@SOURCE@", source.as_str()),
        )
        .unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-m", "Updated metadata"]);

        let bases = std::iter::once(raur::ArcPackage::new(raur::Package {
            name: "devel".into(),
            package_base: "devel".into(),
            version: "1-1".into(),
            ..Default::default()
        }))
        .collect();
        (tmp, config, bases)
    }

    #[tokio::test]
    async fn download_pkgbuilds_refreshes_srcinfo() {
        let without_key = OLD_SRCINFO.replace(
            "        validpgpkeys = AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n",
            "",
        );
        for old in [None, Some(without_key.as_str()), Some(OLD_SRCINFO)] {
            let (tmp, config, bases) = fixture(old, NEW_SRCINFO);
            let mut installer = Installer::new(&config);
            installer.download_pkgbuilds(&config, &bases).await.unwrap();

            let expected = Srcinfo::from_path(tmp.path().join("devel/.SRCINFO")).unwrap();
            assert_eq!(installer.srcinfos["devel"], expected);
            assert_eq!(
                installer.srcinfos["devel"].base.valid_pgp_keys,
                ["BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"]
            );

            fs::remove_dir_all(tmp.path().join("devel")).unwrap();
            installer.download_pkgbuilds(&config, &bases).await.unwrap();
            assert_eq!(installer.srcinfos["devel"], expected);
        }
    }

    #[tokio::test]
    async fn download_pkgbuilds_rejects_invalid_updated_srcinfo() {
        let (_tmp, config, bases) = fixture(Some(OLD_SRCINFO), "invalid srcinfo\n");
        let mut installer = Installer::new(&config);
        let error = installer
            .download_pkgbuilds(&config, &bases)
            .await
            .unwrap_err();
        assert!(error.downcast_ref::<srcinfo::Error>().is_some());
    }

    #[tokio::test]
    async fn download_pkgbuilds_rejects_missing_updated_srcinfo() {
        let (tmp, config, bases) = fixture(Some(OLD_SRCINFO), NEW_SRCINFO);
        let origin = tmp.path().join("devel");
        git(&origin, &["rm", ".SRCINFO"]);
        git(&origin, &["commit", "-m", "Remove metadata"]);
        let mut installer = Installer::new(&config);
        let error = installer
            .download_pkgbuilds(&config, &bases)
            .await
            .unwrap_err();
        assert!(!config.build_dir.join("devel/.SRCINFO").exists());
        assert!(error.downcast_ref::<String>().is_some());
    }

    #[cfg(feature = "mock")]
    fn gendb_config(tmp: &TempDir, config: &mut Config) {
        let local = tmp.path().join("db/local");
        fs::create_dir_all(local.join("devel-0-1")).unwrap();
        fs::write(local.join("ALPM_DB_VERSION"), "9\n").unwrap();
        fs::write(
            local.join("devel-0-1/desc"),
            "%NAME%\ndevel\n\n%VERSION%\n0-1\n\n%BASE%\ndevel\n\n%ARCH%\nx86_64\n\n",
        )
        .unwrap();
        config.pacman.root_dir = "/".into();
        config.pacman.db_path = tmp.path().join("db").to_str().unwrap().into();
        config.pacman.architecture = vec!["x86_64".into()];
        config.init_alpm().unwrap();
        config.state_dir = tmp.path().join("state");
        config.devel_path = config.state_dir.join("devel.toml");
        config.raur = Some(crate::mock::Mock::new().unwrap());
    }

    #[cfg(feature = "mock")]
    #[tokio::test]
    async fn pre_build_command_requires_review_acceptance() {
        if let Some(marker) = std::env::var_os("PARU_REVIEW_HOOK_MARKER") {
            let (tmp, mut config, _) = fixture(None, NEW_SRCINFO);
            gendb_config(&tmp, &mut config);
            config.pager_cmd = Some("cat >/dev/null".into());
            config.pre_build_command = Some(format!(
                "printf '%s\\n' \"$PKGBASE\" > '{}'; exit 77",
                Path::new(&marker).display()
            ));
            config.raur = Some(crate::mock::Mock::with_packages(vec![raur::Package {
                name: "devel".into(),
                package_base: "devel".into(),
                version: "1-1".into(),
                ..Default::default()
            }]));
            let mut cache = Cache::new();
            let mut actions = aur_depends::Resolver::new(
                &config.alpm,
                &mut cache,
                config.raur.as_ref().unwrap(),
                aur_depends::Flags::AUR,
            )
            .resolve_targets(&["devel"])
            .await
            .unwrap();
            let mut installer = Installer::new(&config);
            assert!(
                installer
                    .prepare_build(&config, &cache, &mut actions)
                    .await
                    .is_err()
            );
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        for (answer, accepted) in [("y\nn\n", false), ("y\ny\n", true)] {
            let marker = tmp.path().join("hook");
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "install::tests::pre_build_command_requires_review_acceptance",
                    "--nocapture",
                ])
                .env("PARU_REVIEW_HOOK_MARKER", &marker)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(answer.as_bytes())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(marker.exists(), accepted, "{output:?}");
            if accepted {
                assert_eq!(fs::read(&marker).unwrap(), b"devel\n");
            }
        }
    }

    #[cfg(feature = "mock")]
    #[tokio::test]
    async fn gendb_refreshes_srcinfo() {
        for old in [None, Some(OLD_SRCINFO), Some("invalid srcinfo\n")] {
            let (tmp, mut config, _) = fixture(old, NEW_SRCINFO);
            gendb_config(&tmp, &mut config);
            crate::devel::gendb(&mut config).await.unwrap();

            let devel = load_devel_info(&config).unwrap().unwrap();
            let repos = &devel.info["devel"].repos;
            assert_eq!(repos.len(), 1);
            let source = url::Url::from_file_path(tmp.path().join("devel")).unwrap();
            assert_eq!(repos.iter().next().unwrap().url, source.as_str());
        }
    }

    #[cfg(feature = "mock")]
    #[tokio::test]
    async fn gendb_discards_stale_srcinfo_when_update_is_invalid() {
        let (tmp, mut config, _) = fixture(Some(OLD_SRCINFO), "invalid srcinfo\n");
        gendb_config(&tmp, &mut config);
        crate::devel::gendb(&mut config).await.unwrap();

        let devel = load_devel_info(&config).unwrap().unwrap();
        assert!(devel.info.is_empty());
    }
}

#[cfg(all(test, feature = "mock"))]
mod chroot_upgrade_tests {
    use super::*;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    fn config() -> (tempfile::TempDir, Config) {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        let testdata = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
        config.pacman = pacmanconf::Config::with_opts(
            None,
            Some(testdata.join("pacman.conf").to_str().unwrap()),
            Some("/"),
        )
        .unwrap();
        config.pacman.db_path = testdata.join("db").to_str().unwrap().into();
        config.chroot = true;
        config.mode = Mode::all();
        config.sysupgrade = true;
        config.no_confirm = true;
        config.args.arg("u".into());
        config.init_alpm().unwrap();
        config.raur = Some(crate::mock::Mock::default());
        let pacman = tmp.path().join("pacman");
        fs::write(&pacman, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\n").unwrap();
        fs::set_permissions(&pacman, Permissions::from_mode(0o700)).unwrap();
        config.globals.bin = pacman.to_str().unwrap().into();
        (tmp, config)
    }

    fn package(name: &str, provides: &[&str]) -> raur::ArcPackage {
        raur::Package {
            name: name.into(),
            package_base: name.into(),
            version: "2-1".into(),
            provides: provides.iter().map(|p| p.to_string()).collect(),
            ..Default::default()
        }
        .into()
    }

    async fn resolve(
        config: &mut Config,
        cache: &mut Cache,
        explicit: &[&str],
        upgrades: &[&str],
    ) -> (Installer, Vec<Base>) {
        let mut installer = Installer::new(config);
        let flags = flags(config);
        let targets = explicit
            .iter()
            .chain(upgrades)
            .map(Targ::from)
            .collect::<Vec<_>>();
        let repos = config.pkgbuild_repos.aur_depends_repo(config);
        let actions = resolver(
            config,
            &config.alpm,
            config.raur.as_ref().unwrap(),
            cache,
            repos.clone(),
            flags,
        )
        .resolve_targets(&targets)
        .await
        .unwrap();
        assert!(actions.missing.is_empty(), "{:?}", actions.missing);
        let targets = explicit.iter().map(Targ::from).collect::<Vec<_>>();
        let before = cache.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
        installer.explicit_targets = explicit_targets(config, cache, &targets, repos, flags)
            .await
            .unwrap();
        assert_eq!(
            before,
            cache.iter().map(|p| p.name.clone()).collect::<Vec<_>>()
        );
        (installer, actions.build)
    }

    fn installed_targets(
        config: &Config,
        installer: &Installer,
        build: &[Base],
        repo_targets: &[String],
    ) -> Vec<String> {
        installer
            .chroot_install(config, build, repo_targets)
            .unwrap();
        let args = fs::read_to_string(format!("{}.args", config.globals.bin)).unwrap();
        args.lines()
            .skip_while(|&arg| arg != "--")
            .skip(1)
            .map(str::to_string)
            .collect()
    }

    #[tokio::test]
    async fn chroot_upgrade_installs_explicit_and_installed_targets() {
        let (_tmp, mut config) = config();
        let mut cache = [
            package("new-target", &[]),
            package("polybar", &[]),
            package("repo-only", &[]),
        ]
        .into_iter()
        .collect();
        let (installer, build) = resolve(
            &mut config,
            &mut cache,
            &["aur/new-target"],
            &["aur/polybar", "aur/repo-only"],
        )
        .await;
        let mut targets = installed_targets(&config, &installer, &build, &[]);
        targets.sort();
        assert_eq!(targets, ["new-target", "polybar"]);
    }

    #[tokio::test]
    async fn chroot_upgrade_preserves_versioned_provider_choice() {
        let (_tmp, mut config) = config();
        let mut cache = [
            package("polybar", &["virtual=1"]),
            package("provider-a", &["virtual=2"]),
            package("provider-b", &["virtual=2"]),
        ]
        .into_iter()
        .collect();
        let (installer, build) = resolve(
            &mut config,
            &mut cache,
            &["aur/virtual>=2"],
            &["aur/provider-a", "aur/provider-b"],
        )
        .await;
        let selected = build[0].packages().next().unwrap();
        assert_ne!(selected, "polybar");
        assert_eq!(
            installed_targets(&config, &installer, &build, &[]),
            [selected]
        );
    }

    #[tokio::test]
    async fn chroot_upgrade_keeps_split_package_targets_separate() {
        let (_tmp, mut config) = config();
        let mut cache = ["split-main", "split-extra"]
            .into_iter()
            .map(|name| {
                raur::Package {
                    name: name.into(),
                    package_base: "split".into(),
                    version: "2-1".into(),
                    ..Default::default()
                }
                .into()
            })
            .collect();
        let (installer, build) = resolve(
            &mut config,
            &mut cache,
            &["aur/split-main"],
            &["aur/split-extra"],
        )
        .await;
        assert_eq!(build.len(), 1);
        assert_eq!(build[0].package_count(), 2);
        assert_eq!(
            installed_targets(&config, &installer, &build, &[]),
            ["split-main"]
        );
    }

    #[tokio::test]
    async fn chroot_upgrade_installs_explicit_build_dependencies_in_either_order() {
        let (tmp, mut config) = config();
        let recipes = tmp.path().join("recipes");
        for (name, deps) in [
            ("app", "makedepends = tool\nmakedepends = helper\n"),
            ("tool", ""),
            ("helper", ""),
        ] {
            let path = recipes.join(name);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("PKGBUILD"), "").unwrap();
            fs::write(
                path.join(".SRCINFO"),
                format!(
                    "pkgbase = {name}\npkgver = 1\npkgrel = 1\narch = any\n{deps}pkgname = {name}\n"
                ),
            )
            .unwrap();
        }
        let mut repo = PkgbuildRepo::new("recipes".into(), recipes.clone());
        repo.source = crate::pkgbuild::RepoSource::Path(recipes);
        config.pkgbuild_repos.repos.push(repo);

        for targets in [
            ["recipes/app", "recipes/tool"],
            ["recipes/tool", "recipes/app"],
        ] {
            let (installer, build) = resolve(&mut config, &mut Cache::new(), &targets, &[]).await;
            let mut installed = installed_targets(&config, &installer, &build, &[]);
            installed.sort();
            assert_eq!(installed, ["app", "tool"], "{targets:?}");
        }
    }

    #[tokio::test]
    async fn chroot_upgrade_preserves_pkgbuild_repository() {
        let (tmp, mut config) = config();
        for name in ["first", "second"] {
            let path = tmp.path().join(name);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("PKGBUILD"), "").unwrap();
            fs::write(
                path.join(".SRCINFO"),
                format!("pkgbase = {name}\npkgver = 2\npkgrel = 1\narch = any\npkgname = {name}\nprovides = virtual=2\n"),
            )
            .unwrap();
            let mut repo = PkgbuildRepo::new(name.into(), path.clone());
            repo.source = crate::pkgbuild::RepoSource::Path(path);
            config.pkgbuild_repos.repos.push(repo);
        }
        let (installer, build) = resolve(
            &mut config,
            &mut Cache::new(),
            &["second/virtual>=2"],
            &["first/first"],
        )
        .await;
        assert_eq!(
            installed_targets(&config, &installer, &build, &[]),
            ["second"]
        );
    }

    #[tokio::test]
    async fn chroot_upgrade_preserves_repository_groups() {
        let (_tmp, mut config) = config();
        let targets = ["base-devel"];
        let (repo_targets, aur_targets) = split_repo_aur_targets(&mut config, &targets).unwrap();
        assert!(aur_targets.is_empty());
        let flags = flags(&mut config);
        let mut cache = Cache::new();
        let actions = resolver(
            &config,
            &config.alpm,
            config.raur.as_ref().unwrap(),
            &mut cache,
            Vec::new(),
            flags,
        )
        .resolve_targets(&repo_targets)
        .await
        .unwrap();
        assert!(actions.missing.is_empty(), "{:?}", actions.missing);
        let repo_targets = actions
            .install
            .iter()
            .filter(|pkg| pkg.target)
            .map(|pkg| pkg.pkg.name().to_string())
            .collect::<Vec<_>>();
        assert!(repo_targets.len() > 1);
        let installer = Installer::new(&config);
        assert_eq!(
            installed_targets(&config, &installer, &actions.build, &repo_targets),
            repo_targets
        );
    }

    #[tokio::test]
    async fn chroot_upgrade_records_explicit_targets_before_building() {
        let (_tmp, mut config) = config();
        config.mode = Mode::PKGBUILD;
        config.repos = LocalRepos::Default;
        config.args.arg("w".into());
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/pkgbuild-repo");
        let mut repo = PkgbuildRepo::new("pkgbuild".into(), path.clone());
        repo.source = crate::pkgbuild::RepoSource::Path(path);
        config.pkgbuild_repos.repos.push(repo);
        let mut installer = Installer::new(&config);
        let result = installer
            .resolve_targets(&mut config, &[], &[Targ::from("pkgbuild/a")])
            .await;
        assert!(result.is_err());
        assert_eq!(installer.explicit_targets, HashSet::from(["a".into()]));
    }
}
