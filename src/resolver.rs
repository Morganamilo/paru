use crate::RaurHandle;
use crate::config::{Alpm, Config, LocalRepos, YesNoAll, YesNoAllTree};
use crate::fmt::color_repo;
use crate::util::{NumberMenu, get_provider};

use std::collections::HashSet;
use std::convert::Infallible;
use std::io::{Write, stdout};

use alpm_utils::Targ;
use anyhow::Result;
use aur_resolver::{Flags, PkgbuildRepo, Resolver};
use raur::Cache;
use tr::tr;

pub fn flags(config: &mut Config) -> aur_resolver::Flags {
    let mut flags = Flags::new();

    if config.args.has_arg("needed", "needed") {
        flags |= Flags::NEEDED;
    }
    if config.args.count("u", "sysupgrade") > 1 {
        flags |= Flags::ENABLE_DOWNGRADE;
    }
    if config.args.count("d", "nodeps") > 0 {
        flags |= Flags::NO_DEP_VERSION;
        config.mflags.push("-d".to_string());
    }
    if config.args.count("d", "nodeps") > 1 {
        flags |= Flags::NO_DEPS;
    }
    if config.no_check {
        flags.remove(Flags::CHECK_DEPENDS);
    }
    if !config.mode.pkgbuild() {
        flags &= !Flags::PKGBUILDS;
    }
    if !config.mode.aur() {
        flags &= !Flags::AUR;
    }
    if !config.mode.repo() {
        flags &= !Flags::REPO;
    }
    match config.provides {
        YesNoAll::Yes => flags |= Flags::TARGET_PROVIDES | Flags::MISSING_PROVIDES,
        YesNoAll::No => flags.remove(
            Flags::PROVIDES
                | Flags::MISSING_PROVIDES
                | Flags::TARGET_PROVIDES
                | Flags::NON_TARGET_PROVIDES,
        ),
        YesNoAll::All => flags |= Flags::PROVIDES,
    }
    if config.interactive {
        flags.remove(Flags::TARGET_PROVIDES);
    }
    if config.repos != LocalRepos::None || config.rebuild == YesNoAllTree::Tree || config.chroot {
        flags |= Flags::RESOLVE_SATISFIED_PKGBUILDS;
    }

    log::debug!("AUR depends flags: {:?}", flags);
    flags
}

pub fn resolver<'a, 'b>(
    config: &Config,
    alpm: &'a Alpm,
    raur: &'b RaurHandle,
    cache: &'b mut Cache,
    pkgbuild_repos: Vec<PkgbuildRepo<'a>>,
    flags: Flags,
) -> Resolver<'a, 'b, RaurHandle> {
    let devel_suffixes = config.devel_suffixes.clone();
    let c = config.color;
    let no_confirm = config.no_confirm;

    let mut resolver = aur_resolver::Resolver::new(alpm, cache, raur, flags)
        .pkgbuild_repos(pkgbuild_repos)
        .custom_aur_namespace(Some(config.aur_namespace().to_string()))
        .is_devel(move |pkg| devel_suffixes.iter().any(|suff| pkg.ends_with(suff)))
        .group_callback(move |groups| {
            let total: usize = groups.iter().map(|g| g.group.packages().len()).sum();
            let mut pkgs = Vec::new();
            println!(
                "{} {} {}:",
                c.action.paint("::"),
                c.bold.paint(tr!("There are {} members in group", total)),
                c.group.paint(groups[0].group.name()),
            );

            let mut repo = String::new();
            let mut n = 1;

            for group in groups {
                if group.db.name() != repo {
                    if !repo.is_empty() {
                        println!();
                    }
                    repo = group.db.name().to_string();
                    println!(
                        "{} {} {}",
                        c.action.paint("::"),
                        c.bold.paint(tr!("Repository")),
                        color_repo(c.enabled, group.db.name())
                    );
                    print!("    ");
                }

                for pkg in group.group.packages() {
                    print!("{}) {}  ", n, pkg.name());
                    n += 1;
                }
            }

            print!("{}", tr!("\n\nEnter a selection (default=all): "));
            let _ = stdout().lock().flush();

            let mut input = String::new();
            if !no_confirm {
                crate::util::read_line_or_exit(&mut input);
            }

            let menu = NumberMenu::new(input.trim());

            for (n, pkg) in (1..).zip(groups.iter().flat_map(|g| g.group.packages())) {
                if menu.contains(n, "") {
                    pkgs.push(pkg);
                }
            }

            pkgs
        });

    if !config.args.has_arg("u", "sysupgrade") {
        resolver = resolver.provider_callback(move |dep, pkgs| {
            let prompt = tr!(
                "There are {n} providers available for {pkg}:",
                n = pkgs.len(),
                pkg = dep
            );
            println!("{} {}", c.action.paint("::"), c.bold.paint(prompt));
            println!(
                "{} {} {}:",
                c.action.paint("::"),
                c.bold.paint(tr!("Repository")),
                color_repo(c.enabled, "AUR")
            );
            print!("    ");
            for (n, pkg) in pkgs.iter().enumerate() {
                print!("{}) {}  ", n + 1, pkg);
            }

            get_provider(pkgs.len(), no_confirm)
        });
    }

    resolver
}

struct CachedRaur;

#[async_trait::async_trait]
impl raur::Raur for CachedRaur {
    type Err = Infallible;

    async fn raw_info<S: AsRef<str> + Send + Sync>(
        &self,
        _pkgs: &[S],
    ) -> Result<Vec<raur::Package>, Infallible> {
        Ok(Vec::new())
    }

    async fn search_by<S: AsRef<str> + Send + Sync>(
        &self,
        _query: S,
        _by: raur::SearchBy,
    ) -> Result<Vec<raur::Package>, Infallible> {
        Ok(Vec::new())
    }

    async fn cache_info<S: AsRef<str> + Send + Sync>(
        &self,
        cache: &mut Cache,
        pkgs: &[S],
    ) -> Result<Vec<raur::ArcPackage>, Infallible> {
        // rehashing the cache can change which provider the resolver selects.
        Ok(pkgs
            .iter()
            .filter_map(|pkg| cache.get(pkg.as_ref()).cloned())
            .collect())
    }
}

pub async fn explicit_targets(
    config: &Config,
    cache: &mut Cache,
    targets: &[Targ<'_>],
    repos: Vec<PkgbuildRepo<'_>>,
    flags: Flags,
) -> Result<HashSet<String>> {
    let actions = Resolver::new(
        &config.alpm,
        cache,
        &CachedRaur,
        (flags | Flags::NO_DEPS) & !Flags::NEEDED,
    )
    .pkgbuild_repos(repos)
    .custom_aur_namespace(Some(config.aur_namespace().to_string()))
    .resolve_targets(targets)
    .await?;

    Ok(actions
        .build
        .iter()
        .flat_map(|base| base.packages())
        .map(str::to_string)
        .collect())
}
