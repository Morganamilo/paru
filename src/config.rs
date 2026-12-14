use crate::args::Args;
use crate::devel::save_devel_info;
use crate::exec::{self, Status};
use crate::fmt::color_repo;
use crate::info::get_terminal_width;
use crate::pkgbuild::PkgbuildRepos;
use crate::util::{get_provider, reopen_stdin};
use crate::{alpm_debug_enabled, help, printtr, repo};

use std::env::consts::ARCH;
use std::env::{VarError, var};
use std::fmt;
use std::fs::{OpenOptions, read_to_string, remove_file};
use std::io::{BufRead, IsTerminal, stderr, stdin, stdout};
use std::iter;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use alpm::{
    AnyDownloadEvent, AnyQuestion, Depend, DownloadEvent, DownloadResult, LogLevel, Question,
};
use ansiterm::Color::{Blue, Cyan, Green, Purple, Red, Yellow};
use ansiterm::Style;
use anyhow::{Context, Error, Result, anyhow, bail, ensure};

use bitflags::bitflags;
use cini::{Callback, CallbackKind, Ini};
use globset::{Glob, GlobSet, GlobSetBuilder};
use tr::tr;
use url::Url;

const NON_EXPANDABLE_DIRECTIVES: [&str; 3] = ["Pager", "PreBuildCommand", "PostBuildCommand"];
const NON_EXPANDABLE_DIRECTIVE_SECTIONS: [&str; 1] = ["env"];

#[derive(Debug, Default)]
pub struct Alpm {
    alpm: Option<alpm::Alpm>,
}

impl std::ops::Deref for Alpm {
    type Target = alpm::Alpm;
    fn deref(&self) -> &Self::Target {
        self.alpm.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for Alpm {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.alpm.as_mut().unwrap()
    }
}

impl Alpm {
    fn new(alpm: alpm::Alpm) -> Self {
        Self { alpm: Some(alpm) }
    }
}

#[derive(Debug, SmartDefault, Clone, PartialEq, Eq)]
pub enum LocalRepos {
    #[default]
    None,
    Default,
    Repo(Vec<String>),
}

impl LocalRepos {
    pub fn new(repo: Option<&str>) -> Self {
        match repo {
            Some(s) => LocalRepos::Repo(s.split_whitespace().map(|s| s.to_string()).collect()),
            None => LocalRepos::Default,
        }
    }
}

#[derive(Debug, Default, Copy, Clone)]
pub struct Colors {
    pub enabled: bool,
    pub field: Style,
    pub error: Style,
    pub warning: Style,
    pub bold: Style,
    pub upgrade: Style,
    //pub base: Style,
    pub action: Style,
    pub sl_repo: Style,
    pub sl_pkg: Style,
    pub sl_version: Style,
    pub sl_installed: Style,
    //pub ss_repo: Style,
    pub ss_name: Style,
    pub ss_ver: Style,
    pub ss_stats: Style,
    pub ss_orphaned: Style,
    pub ss_installed: Style,
    pub ss_ood: Style,
    pub code: Style,
    pub news_date: Style,
    pub old_version: Style,
    pub new_version: Style,
    pub install_version: Style,
    pub number_menu: Style,
    pub group: Style,
    pub stats_line_separator: Style,
    pub stats_value: Style,
}

impl From<&str> for Colors {
    fn from(s: &str) -> Self {
        match s {
            "auto" if stdout().is_terminal() && stderr().is_terminal() => Colors::new(),
            "always" => Colors::new(),
            _ => Colors::default(),
        }
    }
}

impl Colors {
    pub fn new() -> Colors {
        Colors {
            enabled: true,
            field: Style::new().bold(),
            error: Style::new().fg(Red),
            warning: Style::new().fg(Yellow),
            bold: Style::new().bold(),
            upgrade: Style::new().fg(Green).bold(),
            //base: Style::new().fg(Blue),
            action: Style::new().fg(Blue).bold(),
            sl_repo: Style::new().fg(Purple).bold(),
            sl_pkg: Style::new().bold(),
            sl_version: Style::new().fg(Green).bold(),
            sl_installed: Style::new().fg(Cyan).bold(),
            //ss_repo: Style::new().fg(Blue).bold(),
            ss_name: Style::new().bold(),
            ss_ver: Style::new().fg(Green).bold(),
            ss_stats: Style::new().bold(),
            ss_orphaned: Style::new().fg(Red).bold(),
            ss_installed: Style::new().fg(Cyan).bold(),
            ss_ood: Style::new().fg(Red).bold(),
            code: Style::new().fg(Cyan),
            news_date: Style::new().fg(Cyan).bold(),
            old_version: Style::new().fg(Red),
            install_version: Style::new().fg(ansiterm::Color::Fixed(243)),
            new_version: Style::new().fg(Green),
            number_menu: Style::new().fg(Purple),
            group: Style::new().fg(Blue).bold(),
            stats_line_separator: Style::new().fg(Blue).bold(),
            stats_value: Style::new().fg(Cyan),
        }
    }
}

pub trait ConfigEnum: Sized + PartialEq + Copy + Clone + fmt::Debug + 'static {
    const VALUE_LOOKUP: &'static [(&'static str, Self)];

    fn as_str(&self) -> &'static str {
        Self::VALUE_LOOKUP
            .iter()
            .find(|(_, v)| self == v)
            .map(|(k, _)| k)
            .unwrap()
    }

    fn default_or(self, key: &str, value: Option<&str>) -> Result<Self> {
        value.map_or(Ok(self), |value| ConfigEnum::from_str(key, value))
    }

    fn from_str(key: &str, value: &str) -> Result<Self> {
        let val = Self::VALUE_LOOKUP
            .iter()
            .find(|(name, _)| name == &value)
            .map(|(_, res)| *res);

        if let Some(val) = val {
            Ok(val)
        } else {
            let okvalues = Self::VALUE_LOOKUP
                .iter()
                .map(|v| v.0)
                .collect::<Vec<&str>>()
                .join("|");
            bail!(tr!(
                "invalid value '{val}' for key '{key}', expected: {exp}",
                val = value,
                key = key,
                exp = okvalues
            ))
        }
    }
}

type ConfigEnumValues<T> = &'static [(&'static str, T)];

#[derive(Debug, SmartDefault, PartialEq, Eq)]
pub enum Sign {
    #[default]
    No,
    Yes,
    Key(String),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    #[default]
    Default,
    ChrootCtl,
    Database,
    DepTest,
    Files,
    GetPkgBuild,
    Query,
    Remove,
    RepoCtl,
    Show,
    Sync,
    Upgrade,
    Build,
}

impl ConfigEnum for Op {
    const VALUE_LOOKUP: ConfigEnumValues<Self> = &[
        ("chrootctl", Self::ChrootCtl),
        ("database", Self::Database),
        ("deptest", Self::DepTest),
        ("files", Self::Files),
        ("getpkgbuild", Self::GetPkgBuild),
        ("query", Self::Query),
        ("remove", Self::Remove),
        ("repoctl", Self::RepoCtl),
        ("show", Self::Show),
        ("sync", Self::Sync),
        ("upgrade", Self::Upgrade),
        ("build", Self::Build),
        ("default", Self::Default),
    ];
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortBy {
    Base,
    BaseId,
    Id,
    Modified,
    Name,
    Popularity,
    Submitted,
    Votes,
}

impl ConfigEnum for SortBy {
    const VALUE_LOOKUP: ConfigEnumValues<Self> = &[
        ("base", Self::Base),
        ("baseid", Self::BaseId),
        ("id", Self::Id),
        ("modified", Self::Modified),
        ("name", Self::Name),
        ("popularity", Self::Popularity),
        ("submitted", Self::Submitted),
        ("votes", Self::Votes),
    ];
}

impl ConfigEnum for raur::SearchBy {
    const VALUE_LOOKUP: ConfigEnumValues<Self> = &[
        ("checkdepends", Self::CheckDepends),
        ("depends", Self::Depends),
        ("maintainer", Self::Maintainer),
        ("makedepends", Self::MakeDepends),
        ("name-desc", Self::NameDesc),
        ("name", Self::Name),
        ("submitter", Self::Submitter),
        ("provides", Self::Provides),
        ("replaces", Self::Replaces),
        ("groups", Self::Groups),
        ("keywords", Self::Keywords),
        ("comaintainers", Self::CoMaintainers),
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
    Auto,
    BottomUp,
    TopDown,
}

impl ConfigEnum for SortMode {
    const VALUE_LOOKUP: ConfigEnumValues<Self> = &[
        ("auto", Self::Auto),
        ("bottomup", Self::BottomUp),
        ("topdown", Self::TopDown),
    ];
}

impl SortMode {
    pub fn is_top_down(self, interactive: bool) -> bool {
        match (self, interactive) {
            (SortMode::TopDown, _) => true,
            (SortMode::BottomUp, _) => false,
            (SortMode::Auto, true) => false,
            (SortMode::Auto, false) => true,
        }
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Mode: u32 {
        const AUR =  1 << 0;
        const REPO = 1 << 1;
        const PKGBUILD = 1 << 2;
    }
}

impl Mode {
    pub fn aur(self) -> bool {
        self.contains(Self::AUR)
    }

    pub fn repo(self) -> bool {
        self.contains(Self::REPO)
    }

    pub fn pkgbuild(self) -> bool {
        self.contains(Self::PKGBUILD)
    }
}

impl FromStr for Mode {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self> {
        let mode = match input {
            "all" => Mode::all(),
            "aur" => Mode::AUR,
            "repo" => Mode::REPO,
            "pkgbuilds" => Mode::PKGBUILD,
            _ => {
                let mut mode = Mode::empty();
                for c in input.chars() {
                    match c {
                        'a' => mode |= Mode::AUR,
                        'r' => mode |= Mode::REPO,
                        'p' => mode |= Mode::PKGBUILD,
                        _ => bail!(tr!("unknown mode {}", input)),
                    }
                }
                mode
            }
        };
        Ok(mode)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YesNoAll {
    Yes,
    No,
    All,
}

impl ConfigEnum for YesNoAll {
    const VALUE_LOOKUP: ConfigEnumValues<Self> =
        &[("yes", Self::Yes), ("no", Self::No), ("all", Self::All)];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YesNoAsk {
    Yes,
    No,
    Ask,
}

impl ConfigEnum for YesNoAsk {
    const VALUE_LOOKUP: ConfigEnumValues<Self> =
        &[("yes", Self::Yes), ("no", Self::No), ("ask", Self::Ask)];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YesNoAllTree {
    Yes,
    No,
    All,
    Tree,
}

impl ConfigEnum for YesNoAllTree {
    const VALUE_LOOKUP: ConfigEnumValues<Self> = &[
        ("yes", Self::Yes),
        ("no", Self::No),
        ("all", Self::All),
        ("tree", Self::Tree),
    ];
}

#[derive(SmartDefault, Debug)]
pub struct Config {
    pub args: Args<String>,
    pub globals: Args<String>,

    pub cols: Option<usize>,

    pub op: Op,

    pub raur: Option<crate::RaurHandle>,
    #[default(aur_fetch::Fetch::with_cache_dir(""))]
    pub fetch: aur_fetch::Fetch,
    pub cache: raur::Cache,
    pub need_root: bool,

    pub pacman: pacmanconf::Config,
    pub alpm: Alpm,
    pub color: Colors,
    pub targets: Vec<String>,

    #[default(Url::parse("https://aur.archlinux.org").unwrap())]
    pub aur_url: Url,
    pub aur_rpc_url: Option<Url>,
    #[default(Url::parse("https://archlinux.org").unwrap())]
    pub arch_url: Url,
    pub build_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub state_dir: PathBuf,
    pub devel_path: PathBuf,

    pub news: u32,
    pub stats: bool,
    pub order: bool,
    pub gendb: bool,

    #[default(YesNoAll::No)]
    pub redownload: YesNoAll,
    #[default(YesNoAllTree::No)]
    pub rebuild: YesNoAllTree,
    #[default(YesNoAsk::No)]
    pub remove_make: YesNoAsk,
    #[default(SortBy::Votes)]
    pub sort_by: SortBy,
    #[default(raur::SearchBy::NameDesc)]
    pub search_by: raur::SearchBy,
    pub limit: usize,
    #[default(SortMode::Auto)]
    pub sort_mode: SortMode,
    #[default(Mode::empty())]
    pub mode: Mode,
    pub aur_filter: bool,
    pub interactive: bool,

    #[default = 7]
    pub completion_interval: u64,

    pub help: bool,
    pub version: bool,

    pub skip_review: bool,
    pub no_check: bool,
    pub no_confirm: bool,
    pub devel: bool,
    pub clean_after: bool,
    #[default(YesNoAll::No)]
    pub provides: YesNoAll,
    pub pgp_fetch: bool,
    pub combined_upgrade: bool,
    pub batch_install: bool,
    pub use_ask: bool,
    pub save_changes: bool,
    pub clean: usize,
    pub optional: bool,
    pub complete: bool,
    pub print: bool,
    pub news_on_upgrade: bool,
    pub comments: usize,
    pub ssh: bool,
    pub keep_repo_cache: bool,
    pub fail_fast: bool,
    pub keep_src: bool,

    pub sign: Sign,
    pub sign_db: Sign,

    pub pre_build_command: Option<String>,
    pub post_build_command: Option<String>,

    #[default = "makepkg"]
    pub makepkg_bin: String,
    #[default = "pacman"]
    pub pacman_bin: String,
    pub pacman_conf_bin: Option<String>,
    #[default = "git"]
    pub git_bin: String,
    #[default = "gpg"]
    pub gpg_bin: String,
    #[default = "sudo"]
    pub sudo_bin: String,
    #[default = "pkgctl"]
    pub pkgctl_bin: String,
    #[default = "bat"]
    pub bat_bin: String,
    pub fm: Option<String>,
    pub sudo_loop: Vec<String>,

    pub mflags: Vec<String>,
    pub git_flags: Vec<String>,
    pub gpg_flags: Vec<String>,
    pub sudo_flags: Vec<String>,
    pub bat_flags: Vec<String>,
    pub fm_flags: Vec<String>,
    pub chroot_flags: Vec<String>,
    pub pager_cmd: Option<String>,

    pub devel_suffixes: Vec<String>,
    #[default(GlobSet::empty())]
    pub no_warn: GlobSet,
    #[default(GlobSetBuilder::new())]
    pub no_warn_builder: GlobSetBuilder,
    pub install_debug: bool,

    pub min_release_age: Option<std::time::Duration>,
    #[default(GlobSet::empty())]
    pub min_release_age_exclude: GlobSet,
    #[default(GlobSetBuilder::new())]
    pub min_release_age_exclude_builder: GlobSetBuilder,

    pub upgrade_menu: bool,

    pub makepkg_conf: Option<String>,
    pub pacman_conf: Option<String>,

    pub repos: LocalRepos,
    #[default(Path::new("/var/lib/aurbuild/").join(ARCH))]
    pub chroot_dir: PathBuf,
    pub chroot: bool,
    pub chroot_pkgs: Vec<String>,
    #[default(vec!["base-devel".to_string()])]
    pub root_chroot_pkgs: Vec<String>,
    pub install: bool,
    pub uninstall: bool,
    pub sysupgrade: bool,
    pub refresh: bool,
    pub quiet: bool,
    pub list: bool,
    pub delete: u32,
    pub no_install: bool,

    pub env: Vec<(String, String)>,

    //pacman
    pub db_path: Option<String>,
    pub root: Option<String>,
    pub verbose: bool,
    pub ask: usize,
    pub arch: Option<String>,

    pub ignore: Vec<String>,
    pub ignore_group: Vec<String>,
    pub ignore_devel_source: Vec<String>,
    #[default(GlobSet::empty())]
    pub ignore_devel: GlobSet,
    #[default(GlobSetBuilder::new())]
    pub ignore_devel_builder: GlobSetBuilder,
    pub assume_installed: Vec<String>,

    #[default(PkgbuildRepos::new(aur_fetch::Fetch::with_cache_dir("repo")))]
    pub pkgbuild_repos: PkgbuildRepos,
}

struct ConfigParser<'a> {
    config: &'a mut Config,
    section: Option<String>,
    system_config: Option<(PathBuf, Option<String>)>,
}

struct DirectiveStatus {
    recognized: bool,
}

impl Ini for ConfigParser<'_> {
    type Err = Error;

    fn callback(&mut self, cb: Callback) -> Result<(), Self::Err> {
        let err = match cb.kind {
            CallbackKind::Directive(_, key, value) => {
                let expanded = if NON_EXPANDABLE_DIRECTIVES.contains(&key)
                    || self
                        .section
                        .as_deref()
                        .is_some_and(|section| NON_EXPANDABLE_DIRECTIVE_SECTIONS.contains(&section))
                {
                    Ok(value.map(str::to_string))
                } else {
                    value
                        .map(|value| expand_env_with(value, |name| var(name)))
                        .transpose()
                };

                match expanded {
                    Err(error) => match key {
                        "Include" => Err(error),
                        _ => match self.parse_directive(key, value) {
                            Ok(DirectiveStatus { recognized: false }) => Ok(()),
                            _ => Err(error),
                        },
                    },
                    Ok(value) => self.parse_directive(key, value.as_deref()).map(|_| ()),
                }
            }
            CallbackKind::Section(section) => {
                self.section = Some(section.to_string());
                if !matches!(section, "options" | "bin" | "env")
                    && self.config.pkgbuild_repos.repo(section).is_none()
                {
                    if matches!(section, "local" | "aur" | "pkg" | "base") || section.contains('.')
                    {
                        bail!(tr!("section can not be called {}", section));
                    }
                    self.config.pkgbuild_repos.add_repo(section.to_string());
                }
                Ok(())
            }
        };

        let filename = cb.filename.unwrap_or("paru.conf");
        err.map_err(|e| anyhow!("{}:{}: {}", filename, cb.line_number, e))
    }
}

impl<'a> ConfigParser<'a> {
    fn load(
        config: &'a mut Config,
        system_path: &Path,
        user_path: &Path,
        override_path: Option<&Path>,
    ) -> Result<()> {
        let mut parser = Self {
            config,
            section: None,
            system_config: None,
        };
        let exists = |path: &Path| {
            path.try_exists()
                .with_context(|| path.display().to_string())
        };

        if let Some(path) = override_path {
            ensure!(
                exists(path)?,
                tr!("config file '{}' does not exist", path.display())
            );
            parser.parse_file(path)?;
            return Ok(());
        }

        if exists(system_path)? {
            let canonical_path = system_path
                .canonicalize()
                .with_context(|| system_path.display().to_string())?;
            let section = parser.parse_file(system_path)?;
            parser.system_config = Some((canonical_path, section));
        }
        if user_path.exists() && !parser.is_system_config(user_path) {
            parser.parse_file(user_path)?;
        }
        Ok(())
    }

    fn parse_file(&mut self, path: &Path) -> Result<Option<String>> {
        self.section = None;
        log::debug!("loading config from {}", path.display());
        let ini = read_to_string(path).with_context(|| path.display().to_string())?;
        self.parse_with_section(None, Some(&path.to_string_lossy()), &ini)
            .map(|section| section.map(str::to_owned))
    }

    fn is_system_config(&self, path: &Path) -> bool {
        self.system_config.as_ref().is_some_and(|(system_path, _)| {
            path.canonicalize().is_ok_and(|path| path == *system_path)
        })
    }

    fn parse_directive(&mut self, key: &str, value: Option<&str>) -> Result<DirectiveStatus> {
        if key == "Include" {
            let value = match value {
                Some(value) => value,
                None => bail!(tr!("value can not be empty for key '{}'", key)),
            };

            if self.is_system_config(Path::new(value)) {
                if let Some((_, Some(section))) = &self.system_config {
                    self.section = Some(section.clone());
                }
                return Ok(DirectiveStatus { recognized: true });
            }

            let ini = read_to_string(value)?;

            let section = self.section.clone();
            let section = section.as_deref();
            let section = self
                .parse_with_section(section, Some(value), &ini)?
                .map(|s| s.to_string());
            self.section = section;
            return Ok(DirectiveStatus { recognized: true });
        }

        let section = match &self.section {
            Some(section) => section.as_str(),
            None => bail!(tr!("key '{}' does not belong to a section", key)),
        };

        match section {
            "options" => self.config.parse_option(key, value),
            "bin" => self.config.parse_bin(key, value),
            "env" => self.config.parse_env(key, value),
            repo => self.config.parse_repo(repo, key, value),
        }
    }
}

/// Whether `pkg` ends with any of the configured devel suffixes.
pub fn matches_devel(suffixes: &[String], pkg: &str) -> bool {
    suffixes.iter().any(|suff| pkg.ends_with(suff))
}

enum ExpansionState {
    Backslash(usize),
    Dollar,
    Name(String),
    NameBraced(String),
    Text,
}

fn expand_env_with<F>(value: &str, mut resolve_var: F) -> Result<String>
where
    F: FnMut(&str) -> Result<String, VarError>,
{
    let mut expansion_state = ExpansionState::Text;
    let mut output = String::with_capacity(value.len());
    let mut resolve_value = |name: &str| match resolve_var(name) {
        Err(VarError::NotPresent) => {
            bail!(tr!("undefined environment variable '{}'", name))
        }
        Err(VarError::NotUnicode(_)) => {
            bail!(tr!("invalid non-unicode environment variable '{}'", name))
        }
        Ok(value) => Ok(value),
    };

    for character in value.chars() {
        expansion_state = match expansion_state {
            ExpansionState::Backslash(count) => match character {
                '$' => {
                    if count % 2 == 0 {
                        output.extend(iter::repeat_n('\\', count));
                        ExpansionState::Dollar
                    } else {
                        output.extend(iter::repeat_n('\\', count - 1));
                        output.push('$');
                        ExpansionState::Text
                    }
                }
                '\\' => ExpansionState::Backslash(count + 1),
                _ => {
                    output.extend(iter::repeat_n('\\', count));
                    output.push(character);
                    ExpansionState::Text
                }
            },
            ExpansionState::Dollar => match character {
                '$' => {
                    output.push('$');
                    ExpansionState::Dollar
                }
                '\\' => {
                    output.push('$');
                    ExpansionState::Backslash(1)
                }
                '{' => ExpansionState::NameBraced(String::new()),
                _ => {
                    if character.is_ascii_alphanumeric() || character == '_' {
                        ExpansionState::Name(character.to_string())
                    } else {
                        output.push('$');
                        output.push(character);
                        ExpansionState::Text
                    }
                }
            },
            ExpansionState::Name(mut name) => {
                if character.is_ascii_alphanumeric() || character == '_' {
                    name.push(character);
                    ExpansionState::Name(name)
                } else {
                    output.push_str(&resolve_value(&name)?);
                    match character {
                        '$' => ExpansionState::Dollar,
                        '\\' => ExpansionState::Backslash(1),
                        _ => {
                            output.push(character);
                            ExpansionState::Text
                        }
                    }
                }
            }
            ExpansionState::NameBraced(mut name) => {
                if character == '}' {
                    ensure!(
                        !name.is_empty()
                            && name
                                .chars()
                                .all(|character| character.is_ascii_alphanumeric()
                                    || character == '_'),
                        tr!("invalid environment variable '{}'", name)
                    );
                    output.push_str(&resolve_value(&name)?);
                    ExpansionState::Text
                } else {
                    name.push(character);
                    ExpansionState::NameBraced(name)
                }
            }
            ExpansionState::Text => match character {
                '$' => ExpansionState::Dollar,
                '\\' => ExpansionState::Backslash(1),
                _ => {
                    output.push(character);
                    ExpansionState::Text
                }
            },
        };
    }

    match expansion_state {
        ExpansionState::Backslash(count) => {
            output.extend(iter::repeat_n('\\', count));
        }
        ExpansionState::Dollar => {
            output.push('$');
        }
        ExpansionState::Name(name) => {
            output.push_str(&resolve_value(&name)?);
        }
        ExpansionState::NameBraced(_) => {
            bail!(tr!("unclosed environment variable expansion"));
        }
        ExpansionState::Text => {}
    }

    Ok(output)
}

impl Config {
    pub fn is_devel(&self, pkg: &str) -> bool {
        matches_devel(&self.devel_suffixes, pkg)
    }

    pub fn is_release_age_exempt(&self, pkg: &str) -> bool {
        self.is_devel(pkg) || self.min_release_age_exclude.is_match(pkg)
    }

    pub fn is_too_new(&self, pkg: &str, last_modified: i64, now: i64, max: i64) -> bool {
        !self.is_release_age_exempt(pkg) && now.saturating_sub(last_modified) < max
    }

    pub fn new() -> Result<Self> {
        let cache =
            dirs::cache_dir().ok_or_else(|| anyhow!(tr!("failed to find cache directory")))?;
        let cache = cache.join("paru");
        let config =
            dirs::config_dir().ok_or_else(|| anyhow!(tr!("failed to find config directory")))?;
        let config = config.join("paru");
        let state = dirs::state_dir()
            .or_else(dirs::cache_dir)
            .ok_or_else(|| anyhow!(tr!("failed to find state directory")))?;
        let state = state.join("paru");

        let build_dir = cache.join("clone");
        let old_old_devel_path = cache.join("devel.json");
        let old_devel_path = state.join("devel.json");
        let devel_path = state.join("devel.toml");
        let config_path = config.join("paru.conf");

        let old = if old_devel_path.exists() {
            Some(&old_devel_path)
        } else if old_old_devel_path.exists() {
            Some(&old_old_devel_path)
        } else {
            None
        };

        let cache_dir = cache;
        let state_dir = state;

        let color = Colors::from("never");
        let cols = get_terminal_width();

        let mut config = Self {
            cols,
            color,
            build_dir,
            cache_dir,
            state_dir,
            devel_path,
            ..Self::default()
        };

        if let Some(old) = old
            && let Ok(devel) = OpenOptions::new().read(true).open(old)
            && let Ok(devel) = serde_json::from_reader(devel)
        {
            save_devel_info(&config, &devel)?;
            let _ = remove_file(&old_devel_path);
            let _ = remove_file(&old_old_devel_path);
        }

        let override_path = var("PARU_CONF").ok().map(PathBuf::from);
        ConfigParser::load(
            &mut config,
            Path::new("/etc/paru.conf"),
            &config_path,
            override_path.as_deref(),
        )?;

        Ok(config)
    }

    pub fn set_op_args_globals(&mut self, op: Op) {
        self.op = op;
        self.args.op = op.as_str().to_string();
        self.globals.op = op.as_str().to_string();
    }

    pub fn pacman_args(&self) -> Args<&str> {
        self.args.as_str()
    }

    pub fn pacman_globals(&self) -> Args<&str> {
        self.globals.as_str()
    }

    pub fn parse_args<S: AsRef<str>, I: IntoIterator<Item = S>>(&mut self, iter: I) -> Result<()> {
        let iter = iter.into_iter();
        let mut iter = iter.peekable();
        let mut op_count = 0;
        let mut end_of_ops = false;

        if let Ok(aurdest) = var("AURDEST") {
            self.build_dir = aurdest.into();
        }

        while let Some(arg) = iter.next() {
            let value = iter.peek().map(|s| s.as_ref());
            let arg = arg.as_ref();
            if self.parse_arg(arg, value, &mut op_count, &mut end_of_ops)? {
                iter.next();
            }

            ensure!(
                op_count <= 1,
                tr!("only one operation may be used at a time")
            );
        }

        if let Some((i, _)) = self.targets.iter().enumerate().find(|t| t.1 == "-") {
            self.targets.remove(i);
            self.parse_stdin()?;
            reopen_stdin()?;
        }

        self.args.op = self.op.as_str().to_string();
        self.args.targets = self.targets.clone();
        self.args.bin = self.pacman_bin.clone();

        self.globals.op = self.op.as_str().to_string();
        self.globals.bin = self.pacman_bin.clone();

        if self.help {
            match self.op {
                Op::GetPkgBuild | Op::Show | Op::Default => {
                    help::help();
                    std::process::exit(0);
                }
                _ => {
                    let status = exec::pacman(self, &self.args).unwrap_or(Status(1));
                    std::process::exit(status.code());
                }
            }
        }

        if self.version {
            version();
            std::process::exit(0);
        }

        Ok(())
    }

    pub fn init(&mut self) -> Result<()> {
        self.init_pacmanconf()?;
        self.init_alpm()?;

        if self.pacman.color && !self.globals.has_arg("color", "color") {
            self.color = Colors::from("auto");
        }

        #[cfg(not(feature = "mock"))]
        {
            use std::time::Duration;

            let ver = option_env!("PARU_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
            let client = reqwest::Client::builder()
                .tcp_keepalive(Duration::new(15, 0))
                .user_agent(format!("paru/{}", ver))
                .build()?;

            let rpc_url = match &self.aur_rpc_url {
                Some(rpc) => rpc.to_string(),
                None => self.aur_url.join("rpc")?.to_string(),
            };

            self.raur = Some(raur::Handle::new_with_settings(client, rpc_url));
        }

        #[cfg(feature = "mock")]
        {
            self.raur = Some(crate::mock::Mock::new()?);
        }

        let aur_url = if self.ssh {
            self.aur_url
                .to_string()
                .replacen("https://", "ssh://aur@", 1)
                .parse()
                .expect("change AUR URL schema from HTTPS to SSH")
        } else {
            self.aur_url.clone()
        };

        self.fetch = aur_fetch::Fetch {
            git: self.git_bin.clone().into(),
            git_flags: self.git_flags.clone(),
            clone_dir: self.build_dir.clone(),
            diff_dir: self.cache_dir.join("diff"),
            aur_url: aur_url.clone(),
        };

        self.pkgbuild_repos.fetch = aur_fetch::Fetch {
            git: self.git_bin.clone().into(),
            git_flags: self.git_flags.clone(),
            clone_dir: self.build_dir.join("repo"),
            diff_dir: self.cache_dir.join("repo/diff"),
            aur_url,
        };

        for repo in &mut self.pkgbuild_repos.repos {
            if repo.source.url().is_some() {
                repo.path = self.pkgbuild_repos.fetch.clone_dir.join(&repo.path);
            }
        }

        if self.mode == Mode::empty() {
            self.mode = Mode::all();
        }

        if !self.mode.pkgbuild() {
            self.pkgbuild_repos.repos.clear();
        }

        self.need_root = self.need_root();

        if let LocalRepos::Repo(repos) = &self.repos {
            let (_, db) = repo::repo_aur_dbs(self);
            for repo in repos {
                if !db.iter().any(|db| db.name() == repo) {
                    bail!("{}", tr!("no local repo named {}", repo))
                }
            }
        }

        if self.repos != LocalRepos::None {
            let (_, repos) = repo::repo_aur_dbs(self);

            if repos.is_empty() {
                bail!(
                    "no local repos configured, add one to your pacman.conf:
    [options]
    CacheDir = /var/lib/repo/aur

    [aur]
    SigLevel = PackageOptional DatabaseOptional
    Server = file:///var/lib/repo/aur

then initialise it with:
    paru -Ly"
                );
            }

            for repo in repos {
                if !self.pacman.repos.iter().any(|r| r.name == repo.name()) {
                    bail!(tr!(
                        "can not find local repo '{}' in pacman.conf",
                        repo.name()
                    ));
                }
            }
        }

        self.no_warn = self.no_warn_builder.build()?;
        self.min_release_age_exclude = self.min_release_age_exclude_builder.build()?;
        self.ignore_devel = self.ignore_devel_builder.build()?;

        if !self.assume_installed.is_empty() && !self.chroot {
            self.mflags.push("-d".to_string());
        }
        if self.no_check {
            self.mflags.push("--nocheck".to_string());
        }

        Ok(())
    }

    fn init_pacmanconf(&mut self) -> Result<()> {
        self.pacman = pacmanconf::Config::with_opts(
            self.pacman_conf_bin.as_deref(),
            self.pacman_conf.as_deref(),
            self.root.as_deref(),
        )?;

        if let Some(ref dbpath) = self.db_path {
            self.pacman.db_path = dbpath.clone();
        }

        self.ignore.extend(self.pacman.ignore_pkg.clone());
        self.ignore_group.extend(self.pacman.ignore_group.clone());

        Ok(())
    }

    pub fn new_alpm(&self) -> Result<alpm::Alpm> {
        let mut alpm = alpm::Alpm::new(self.pacman.root_dir.as_str(), self.pacman.db_path.as_str())
            .with_context(|| {
                tr!(
                    "failed to initialize alpm: root={} dbpath={}",
                    self.pacman.root_dir,
                    self.pacman.db_path
                )
            })?;

        alpm.set_question_cb((self.no_confirm, self.color), question);
        alpm.set_dl_cb((), download);
        alpm.set_log_cb(self.color, log);
        alpm_utils::configure_alpm(&mut alpm, &self.pacman)?;

        if !self.chroot {
            for dep in &self.assume_installed {
                alpm.add_assume_installed(&Depend::new(dep.as_str()))?;
            }
        }

        for pkg in &self.ignore {
            alpm.add_ignorepkg(pkg.as_str())?;
        }

        for group in &self.ignore_group {
            alpm.add_ignoregroup(group.as_str())?;
        }

        Ok(alpm)
    }

    pub fn init_alpm(&mut self) -> Result<()> {
        self.alpm = Alpm::new(self.new_alpm()?);
        Ok(())
    }

    fn parse_stdin(&mut self) -> Result<()> {
        for line in stdin().lock().lines() {
            self.targets.push(line?);
        }

        Ok(())
    }

    fn need_root(&self) -> bool {
        let args = &self.args;

        if self.op == Op::Database {
            return !args.has_arg("k", "check");
        } else if self.op == Op::Files {
            return args.has_arg("y", "refresh");
        } else if self.op == Op::Query {
            return args.has_arg("k", "check");
        } else if self.op == Op::Remove {
            return !(args.has_arg("p", "print") || args.has_arg("p", "print-format"));
        } else if self.op == Op::Sync {
            if args.has_arg("y", "refresh") {
                return true;
            }

            return !(args.has_arg("p", "print")
                || args.has_arg("p", "print-format")
                || args.has_arg("s", "search")
                || args.has_arg("l", "list")
                || args.has_arg("g", "groups")
                || args.has_arg("i", "info")
                || (args.has_arg("c", "clean") && !self.mode.repo()));
        } else if self.op == Op::Upgrade || self.op == Op::Build {
            return true;
        }

        false
    }

    fn parse_repo(
        &mut self,
        repo: &str,
        key: &str,
        value: Option<&str>,
    ) -> Result<DirectiveStatus> {
        let enabled = value != Some("no");
        let value = value.context(tr!("key can not be empty"));

        let repo = self.pkgbuild_repos.repo_mut(repo).unwrap();

        match key {
            "Url" => repo.source.set_url(Url::parse(value?)?),
            "Path" => repo.source.set_path(value?.to_string()),
            "Depth" => repo.depth = value?.parse()?,
            "SkipReview" => repo.skip_review = enabled,
            "GenerateSrcinfo" => repo.force_srcinfo = enabled,
            _ => {
                eprintln!("{}", tr!("error: unknown option '{}' in repo", key));
                return Ok(DirectiveStatus { recognized: false });
            }
        }

        Ok(DirectiveStatus { recognized: true })
    }

    fn parse_env(&mut self, key: &str, value: Option<&str>) -> Result<DirectiveStatus> {
        let value = value.context(tr!("key can not be empty"))?;

        ensure!(!key.is_empty(), tr!("key can not be empty"));
        ensure!(!key.contains('\0'), tr!("key can not contain null bytes"));
        ensure!(
            !value.contains('\0'),
            tr!("value can not contain null bytes")
        );

        self.env.push((key.to_owned(), value.to_string()));
        Ok(DirectiveStatus { recognized: true })
    }

    fn parse_bin(&mut self, key: &str, value: Option<&str>) -> Result<DirectiveStatus> {
        let value = value
            .map(|s| s.to_string())
            .ok_or_else(|| anyhow!(tr!("key can not be empty")))?;

        match key {
            "Makepkg" => self.makepkg_bin = value,
            "Pacman" => self.pacman_bin = value,
            "PacmanConf" => self.pacman_conf_bin = Some(value),
            "Git" => self.git_bin = value,
            "Pkgctl" => self.pkgctl_bin = value,
            "Gpg" => self.gpg_bin = value,
            "Sudo" => self.sudo_bin = value,
            "Pager" => self.pager_cmd = Some(value),
            "Bat" => self.bat_bin = value,
            "FileManager" => self.fm = Some(value),
            "MFlags" => update_config_list(&mut self.mflags, &value),
            "GitFlags" => update_config_list(&mut self.git_flags, &value),
            "GpgFlags" => update_config_list(&mut self.gpg_flags, &value),
            "SudoFlags" => update_config_list(&mut self.sudo_flags, &value),
            "BatFlags" => update_config_list(&mut self.bat_flags, &value),
            "FileManagerFlags" => update_config_list(&mut self.fm_flags, &value),
            "ChrootFlags" => update_config_list(&mut self.chroot_flags, &value),
            "PreBuildCommand" => self.pre_build_command = Some(value),
            "PostBuildCommand" => self.post_build_command = Some(value),
            _ => {
                eprintln!(
                    "{}",
                    tr!("error: unknown option '{}' in section [bin]", key)
                );
                return Ok(DirectiveStatus { recognized: false });
            }
        };

        Ok(DirectiveStatus { recognized: true })
    }

    fn parse_option(&mut self, key: &str, value: Option<&str>) -> Result<DirectiveStatus> {
        let enabled = value != Some("no");
        let mut ok1 = true;
        let mut ok2 = true;

        match key {
            "SkipReview" => self.skip_review = enabled,
            "BottomUp" => self.sort_mode = SortMode::BottomUp,
            "TopDown" => self.sort_mode = SortMode::TopDown,
            "Auto" => self.sort_mode = SortMode::Auto,
            "AurOnly" => self.mode = Mode::AUR,
            "PkgbuildsOnly" => self.mode = Mode::PKGBUILD,
            "RepoOnly" => self.mode = Mode::REPO,
            "SudoLoop" => {
                self.sudo_loop = value
                    .unwrap_or("-v")
                    .split_whitespace()
                    .map(|s| s.to_string())
                    .collect()
            }
            "NoSudoLoop" => self.sudo_loop.clear(),
            "Devel" => self.devel = enabled,
            "NoCheck" => self.no_check = enabled,
            "CleanAfter" => self.clean_after = enabled,
            "Provides" => self.provides = YesNoAll::Yes.default_or(key, value)?,
            "PgpFetch" => self.pgp_fetch = enabled,
            "CombinedUpgrade" => self.combined_upgrade = enabled,
            "BatchInstall" => self.batch_install = enabled,
            "UseAsk" => self.use_ask = enabled,
            "SaveChanges" => self.save_changes = enabled,
            "NewsOnUpgrade" => self.news_on_upgrade = enabled,
            "InstallDebug" => self.install_debug = enabled,
            "Redownload" => self.redownload = YesNoAll::Yes.default_or(key, value)?,
            "Rebuild" => self.rebuild = YesNoAllTree::Yes.default_or(key, value)?,
            "RemoveMake" => self.remove_make = YesNoAsk::Yes.default_or(key, value)?,
            "UpgradeMenu" => self.upgrade_menu = enabled,
            "LocalRepo" => self.repos = LocalRepos::new(value),
            "NoLocalRepo" => self.repos = LocalRepos::None,
            "Chroot" => {
                self.chroot = true;
                if let Some(p) = value {
                    self.chroot_dir = p.into();
                }
            }
            "NoChroot" => self.chroot = false,
            "Sign" => {
                self.sign = match value {
                    Some(v) => Sign::Key(v.to_string()),
                    None => Sign::Yes,
                }
            }
            "NoSign" => self.sign = Sign::No,
            "KeepRepoCache" => self.keep_repo_cache = enabled,
            "FailFast" => self.fail_fast = enabled,
            "KeepSrc" => self.keep_src = enabled,
            "SignDb" => {
                self.sign_db = match value {
                    Some(v) => Sign::Key(v.to_string()),
                    None => Sign::Yes,
                }
            }
            "NoSignDb" => self.sign_db = Sign::No,

            _ => ok1 = false,
        }

        if ok1 {
            return Ok(DirectiveStatus { recognized: true });
        }

        let has_value = value.is_some();
        let value = value
            .map(|s| s.to_string())
            .ok_or_else(|| anyhow!(tr!("value can not be empty for key '{}'", key)));

        match key {
            "RootChrootPkgs" => {
                self.root_chroot_pkgs
                    .extend(value?.split_whitespace().map(|s| s.to_string()));
            }
            "AurUrl" => self.aur_url = value?.parse()?,
            "AurRpcUrl" => self.aur_rpc_url = Some(value?.parse()?),
            "BuildDir" | "CloneDir" => self.build_dir = PathBuf::from(value?),
            "Redownload" => self.redownload = ConfigEnum::from_str(key, value?.as_str())?,
            "Rebuild" => self.rebuild = ConfigEnum::from_str(key, value?.as_str())?,
            "RemoveMake" => self.remove_make = ConfigEnum::from_str(key, value?.as_str())?,
            "SortBy" => self.sort_by = ConfigEnum::from_str(key, value?.as_str())?,
            "SearchBy" => self.search_by = ConfigEnum::from_str(key, value?.as_str())?,
            "Limit" => self.limit = value?.parse()?,
            "CompletionInterval" => self.completion_interval = value?.parse()?,
            "PacmanConf" => self.pacman_conf = Some(value?),
            "MakepkgConf" => self.makepkg_conf = Some(value?),
            "DevelSuffixes" => update_config_list(&mut self.devel_suffixes, &value?),
            "IgnoreDevelSource" => {
                self.ignore_devel_source
                    .extend(value?.split_whitespace().map(|s| s.to_string()));
            }
            "IgnoreDevel" => {
                for word in value?.split_whitespace() {
                    self.ignore_devel_builder.add(Glob::new(word)?);
                }
            }
            "NoWarn" => {
                for word in value?.split_whitespace() {
                    self.no_warn_builder.add(Glob::new(word)?);
                }
            }
            "MinimumReleaseAge" => self.min_release_age = Some(parse_release_age(&value?)?),
            "MinimumReleaseAgeExclude" => {
                for word in value?.split_whitespace() {
                    self.min_release_age_exclude_builder.add(Glob::new(word)?);
                }
            }
            "Mode" => {
                for word in value?.split_whitespace() {
                    self.mode |= word.parse()?;
                }
            }
            _ => ok2 = false,
        };

        if !(ok1 || ok2) {
            eprintln!(
                "{}",
                tr!("error: unknown option '{}' in section [options]", key)
            );
            Ok(DirectiveStatus { recognized: false })
        } else {
            ensure!(
                ok1 || has_value,
                tr!("option '{}' does not take a value", key)
            );
            Ok(DirectiveStatus { recognized: true })
        }
    }

    pub fn aur_namespace(&self) -> &'static str {
        if self.pacman.repos.iter().any(|r| r.name == "aur") {
            // hack for search install
            "__aur__"
        } else {
            "aur"
        }
    }
}

fn update_config_list(words: &mut Vec<String>, value: &str) {
    if value.is_empty() {
        words.clear();
    }
    words.extend(value.split_whitespace().map(str::to_owned));
}

pub fn version() {
    let ver = option_env!("PARU_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
    print!("paru v{}", ver);
    #[cfg(feature = "git")]
    print!(" +git");
    println!(" - libalpm v{}", alpm::version());
}

fn question(question: AnyQuestion, (no_confirm, c): &mut (bool, Colors)) {
    match question.question() {
        Question::SelectProvider(mut question) => {
            let providers = question.providers();
            let len = providers.len();

            println!();
            let prompt = tr!(
                "There are {n} providers available for {pkg}:",
                n = len,
                pkg = question.depend()
            );
            print!("{} {}", c.action.paint("::"), c.bold.paint(prompt));

            let mut db = String::new();
            for (n, pkg) in providers.iter().enumerate() {
                let pkg_db = pkg.db().unwrap();
                if pkg_db.name() != db {
                    db = pkg_db.name().to_string();
                    println!(
                        "\n{} {} {}:",
                        c.action.paint("::"),
                        c.bold.paint(tr!("Repository")),
                        color_repo(c.enabled, pkg_db.name())
                    );
                    print!("    ");
                }
                print!("{}) {}  ", n + 1, pkg.name());
            }

            let index = get_provider(len, *no_confirm);
            question.set_index(index as i32);
        }
        Question::InstallIgnorepkg(mut question) => {
            question.set_install(true);
        }
        _ => (),
    }
}

fn download(filename: &str, event: AnyDownloadEvent, _: &mut ()) {
    if filename.ends_with(".sig") {
        return;
    }

    match event.event() {
        DownloadEvent::Init(_) => println!("  syncing {}...", filename),
        DownloadEvent::Completed(c) if c.result == DownloadResult::Failed => {
            printtr!("  failed to sync {}", filename);
        }
        _ => (),
    }
}

/// Parse a release-age duration: an integer with an optional unit suffix
/// (`s`, `m`, `h`, `d`, `w`). A bare number is interpreted as days.
pub fn parse_release_age(s: &str) -> Result<std::time::Duration> {
    let s = s.trim();
    let (num, unit_secs) = match s.as_bytes().last() {
        Some(b's') => (&s[..s.len() - 1], 1),
        Some(b'm') => (&s[..s.len() - 1], 60),
        Some(b'h') => (&s[..s.len() - 1], 60 * 60),
        Some(b'd') => (&s[..s.len() - 1], 60 * 60 * 24),
        Some(b'w') => (&s[..s.len() - 1], 60 * 60 * 24 * 7),
        Some(b'0'..=b'9') => (s, 60 * 60 * 24),
        _ => bail!(tr!("invalid release age '{}'", s)),
    };

    let num: u64 = num
        .trim()
        .parse()
        .map_err(|_| anyhow!(tr!("invalid release age '{}'", s)))?;

    let secs = num
        .checked_mul(unit_secs)
        .filter(|&secs| secs <= i64::MAX as u64)
        .ok_or_else(|| anyhow!(tr!("release age '{}' is too large", s)))?;

    Ok(std::time::Duration::from_secs(secs))
}

fn log(level: LogLevel, msg: &str, color: &mut Colors) {
    let err = color.error;
    let warn = color.warning;

    match level {
        LogLevel::WARNING => eprint!("{} {}", warn.paint("::"), msg),
        LogLevel::ERROR => eprint!("{} {}", err.paint("error:"), msg),
        LogLevel::DEBUG if alpm_debug_enabled() => eprint!("debug: <alpm> {}", msg),
        _ => (),
    }
}

#[cfg(test)]
mod env_tests {
    use super::{Config, ConfigParser, SortMode, expand_env_with};
    use cini::Ini;
    use std::collections::HashMap;
    use std::env::VarError;
    use std::fs;
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    fn expand(value: &str) -> String {
        let vars = vars();
        expand_env_with(value, |name| {
            vars.get(name)
                .map(|value| value.to_string())
                .ok_or(VarError::NotPresent)
        })
        .unwrap()
    }

    fn vars() -> HashMap<&'static str, &'static str> {
        [
            ("HOME", "/home/user"),
            ("XDG_DATA_HOME", "/home/user/.local/share"),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn errors_on_include_expansion_instead_of_parsing() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("$UNDEFINED"), "[options]\nBottomUp\n").unwrap();
        let mut config = Config::default();
        let mut parser = ConfigParser {
            config: &mut config,
            section: None,
            system_config: None,
        };

        let result = parser.parse(
            None,
            &format!("Include = {}/$UNDEFINED\n", directory.path().display()),
        );

        assert!(result.is_err());
        assert_eq!(config.sort_mode, SortMode::Auto);
    }

    #[test]
    fn errors_on_invalid_name() {
        assert!(expand_env_with("${HOME-}", |_| Ok(String::new())).is_err());
        assert!(expand_env_with("${}", |_| Ok(String::new())).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn errors_on_non_unicode_name() {
        let result = expand_env_with("$BIRB", |_| {
            Err(VarError::NotUnicode(OsString::from_vec(vec![0xff])))
        });

        assert_eq!(
            result.unwrap_err().to_string(),
            "invalid non-unicode environment variable 'BIRB'"
        );
    }

    #[test]
    fn errors_on_unclosed_braced() {
        assert!(expand_env_with("${HOME", |_| Ok(String::new())).is_err());
    }

    #[test]
    fn errors_on_undefined() {
        let result = expand_env_with("$UNDEFINED", |_| Err(VarError::NotPresent));

        assert_eq!(
            result.unwrap_err().to_string(),
            "undefined environment variable 'UNDEFINED'"
        );
    }

    #[test]
    fn errors_with_file_position_on_include() {
        let directory = tempfile::tempdir().unwrap();
        let included_file = directory.path().join("included.conf");
        fs::write(
            &included_file,
            "[options]\n\
             CloneDir = ${HOME-}\n",
        )
        .unwrap();
        let mut config = Config::default();
        let mut parser = ConfigParser {
            config: &mut config,
            section: None,
            system_config: None,
        };

        let result = parser.parse(
            Some("main.conf"),
            &format!("Include = {}\n", included_file.display()),
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "main.conf:1: {}:2: invalid environment variable 'HOME-'",
                included_file.display()
            )
        );
    }

    #[test]
    fn escapes() {
        assert_eq!(expand("\\$!"), "$!");
        assert_eq!(expand("\\$HOME"), "$HOME");
        assert_eq!(expand("\\\\"), "\\\\");
        assert_eq!(expand("\\n"), "\\n");
    }

    #[test]
    fn expands_braced() {
        assert_eq!(expand("${HOME}"), "/home/user");
    }

    #[test]
    fn expands_multiple() {
        assert_eq!(
            expand("$HOME/${XDG_DATA_HOME}"),
            "/home/user//home/user/.local/share"
        );
    }

    #[test]
    fn expands_simple() {
        assert_eq!(expand("$HOME"), "/home/user");
    }

    #[test]
    fn ignores_undefined_in_unrecognized_options() {
        let mut config = Config::default();
        let mut parser = ConfigParser {
            config: &mut config,
            section: None,
            system_config: None,
        };

        parser
            .parse(
                None,
                "[options]\n\
                 BottomUp\n\
                 Unrecognized = $UNDEFINED\n",
            )
            .unwrap();

        assert_eq!(config.sort_mode, SortMode::BottomUp);
    }

    #[test]
    fn preserves_literals() {
        assert_eq!(expand("$ HOME"), "$ HOME");
        assert_eq!(expand("$"), "$");
        assert_eq!(expand("$\\"), "$\\");
    }

    #[test]
    fn preserves_non_expandable_directive_sections() {
        let mut config = Config::default();
        let mut parser = ConfigParser {
            config: &mut config,
            section: None,
            system_config: None,
        };

        parser
            .parse(None, "[env]\nLD_LIBRARY_PATH = $ORIGIN/$LIB\n")
            .unwrap();

        assert_eq!(
            config.env,
            vec![("LD_LIBRARY_PATH".to_string(), "$ORIGIN/$LIB".to_string())]
        );
    }

    #[test]
    fn preserves_non_expandable_directives() {
        let mut config = Config::default();
        let mut parser = ConfigParser {
            config: &mut config,
            section: None,
            system_config: None,
        };

        parser
            .parse(
                None,
                "[bin]\n\
                 Pager = less -R -- \"$PAGER\"\n\
                 PreBuildCommand = echo \"$PKGBASE\" \"${VERSION:-dev}\"\n\
                 PostBuildCommand = echo \"$PKGBASE\" \"${VERSION:-dev}\"\n",
            )
            .unwrap();

        assert_eq!(config.pager_cmd.as_deref(), Some("less -R -- \"$PAGER\""));
        assert_eq!(
            config.pre_build_command.as_deref(),
            Some("echo \"$PKGBASE\" \"${VERSION:-dev}\"")
        );
        assert_eq!(
            config.post_build_command.as_deref(),
            Some("echo \"$PKGBASE\" \"${VERSION:-dev}\"")
        );
    }
}

#[cfg(test)]
mod sort_tests {
    use super::{Config, SortMode};

    #[test]
    fn sorting_options_override_config_in_command_line_order() {
        let mut config = Config::default();
        let mut op_count = 0;
        let mut end_of_ops = false;
        config.parse_option("BottomUp", None).unwrap();
        assert!(!config.sort_mode.is_top_down(false));

        for (arg, search_top_down, menu_top_down) in [
            ("--topdown", true, true),
            ("--bottomup", false, false),
            ("--auto", true, false),
        ] {
            assert!(
                !config
                    .parse_arg(arg, None, &mut op_count, &mut end_of_ops)
                    .unwrap()
            );
            assert_eq!(config.sort_mode.is_top_down(false), search_top_down);
            assert_eq!(config.sort_mode.is_top_down(true), menu_top_down);
        }
        assert_eq!(op_count, 0);
        assert!(
            config
                .parse_arg("--auto=topdown", None, &mut op_count, &mut end_of_ops)
                .is_err()
        );
    }

    #[test]
    fn auto_config_restores_operation_dependent_ordering() {
        let mut config = Config::default();
        assert_eq!(config.sort_mode, SortMode::Auto);
        config.parse_option("BottomUp", None).unwrap();
        config.parse_option("Auto", None).unwrap();
        assert!(config.sort_mode.is_top_down(false));
        assert!(!config.sort_mode.is_top_down(true));
        config.parse_option("TopDown", None).unwrap();
        assert!(config.sort_mode.is_top_down(true));
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, ConfigParser, LocalRepos, Sign, parse_release_age};
    use globset::{Glob, GlobSetBuilder};
    use std::fs;
    use std::path::Path;

    #[test]
    fn user_config_layers_over_system_config() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let system = dir.path().join("system.conf");
        let user = dir.path().join("user.conf");
        fs::write(
            &system,
            "[options]\nLocalRepo = aur\nChroot\n[bin]\nSudo = system-sudo\nGitFlags = --quiet\n",
        )?;
        fs::write(&user, "[bin]\nSudo = user-sudo\nGitFlags = --no-pager\n")?;

        let mut config = Config::default();
        ConfigParser::load(&mut config, &system, &user, None)?;
        assert_eq!(config.repos, LocalRepos::Repo(vec!["aur".into()]));
        assert!(config.chroot);
        assert_eq!(config.sudo_bin, "user-sudo");
        assert_eq!(config.git_flags, ["--quiet", "--no-pager"]);

        config.parse_args(["--nolocalrepo", "--nochroot", "--sudo", "cli-sudo"])?;
        assert_eq!(config.repos, LocalRepos::None);
        assert!(!config.chroot);
        assert_eq!(config.sudo_bin, "cli-sudo");
        Ok(())
    }

    #[test]
    fn post_build_command_from_command_line() -> anyhow::Result<()> {
        let mut config = Config::default();
        config.parse_args(["--post-build-command", "echo done"])?;
        assert_eq!(config.post_build_command.as_deref(), Some("echo done"));

        let mut config = Config::default();
        config.parse_args(["--post-build-command=echo done"])?;
        assert_eq!(config.post_build_command.as_deref(), Some("echo done"));

        let mut config = Config::default();
        assert!(config.parse_args(["--post-build-command"]).is_err());
        Ok(())
    }

    #[test]
    fn user_config_disables_inherited_options() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let system = dir.path().join("system.conf");
        let user = dir.path().join("user.conf");
        fs::write(
            &system,
            "[options]\nDevel\nPgpFetch = yes\nNoCheck\nLocalRepo = no\nChroot = no\n\
             SudoLoop\nSign = no\nSignDb = no\n[fixture]\nSkipReview\nGenerateSrcinfo\n",
        )?;
        fs::write(
            &user,
            "[options]\nDevel = no\nPgpFetch = no\nNoCheck = no\nNoLocalRepo\nNoChroot\n\
             NoSudoLoop\nNoSign\nNoSignDb\n[fixture]\nSkipReview = no\nGenerateSrcinfo = no\n",
        )?;

        let mut config = Config::default();
        ConfigParser::load(&mut config, &system, &user, Some(&system))?;
        assert!(config.devel && config.pgp_fetch && config.no_check && config.chroot);
        assert_eq!(config.repos, LocalRepos::Repo(vec!["no".into()]));
        assert_eq!(config.chroot_dir, Path::new("no"));
        assert_eq!(config.sudo_loop, ["-v"]);
        assert_eq!(config.sign, Sign::Key("no".into()));
        assert_eq!(config.sign_db, Sign::Key("no".into()));
        let repo = config.pkgbuild_repos.repo("fixture").unwrap();
        assert!(repo.skip_review && repo.force_srcinfo);

        let mut config = Config::default();
        ConfigParser::load(&mut config, &system, &user, None)?;
        assert!(!config.devel && !config.pgp_fetch && !config.no_check && !config.chroot);
        assert_eq!(config.repos, LocalRepos::None);
        assert!(config.sudo_loop.is_empty());
        assert_eq!(config.sign, Sign::No);
        assert_eq!(config.sign_db, Sign::No);
        let repo = config.pkgbuild_repos.repo("fixture").unwrap();
        assert!(!repo.skip_review && !repo.force_srcinfo);

        config.parse_args(["--devel", "--pgpfetch", "--chroot", "--localrepo=no"])?;
        assert!(config.devel && config.pgp_fetch && config.chroot);
        assert_eq!(config.repos, LocalRepos::Repo(vec!["no".into()]));
        assert_eq!(config.chroot_dir, Path::new("no"));
        Ok(())
    }

    #[test]
    fn empty_assignments_clear_inherited_flags_and_suffixes() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let system = dir.path().join("system.conf");
        let user = dir.path().join("user.conf");
        fs::write(
            &system,
            "[options]\nDevelSuffixes = -git -svn\n[bin]\nMFlags = --skippgpcheck\nSudoFlags = -n\n",
        )?;
        fs::write(
            &user,
            "[options]\nDevelSuffixes =\nDevelSuffixes = -git\n\
             [bin]\nMFlags =\nMFlags = --check\nSudoFlags =\n",
        )?;

        let mut config = Config::default();
        ConfigParser::load(&mut config, &system, &user, None)?;
        assert_eq!(config.devel_suffixes, ["-git"]);
        assert_eq!(config.mflags, ["--check"]);
        assert!(config.sudo_flags.is_empty());
        Ok(())
    }

    #[test]
    fn explicit_config_replaces_system_and_user_files() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let system = dir.path().join("system.conf");
        let user = dir.path().join("user.conf");
        let explicit = dir.path().join("explicit.conf");
        fs::write(&system, "[options]\nChroot\n")?;
        fs::write(&user, "[options]\nLocalRepo\n")?;
        fs::write(&explicit, "[bin]\nSudo = explicit-sudo\n")?;

        let mut config = Config::default();
        ConfigParser::load(&mut config, &system, &user, Some(&explicit))?;
        assert!(!config.chroot);
        assert_eq!(config.repos, LocalRepos::None);
        assert_eq!(config.sudo_bin, "explicit-sudo");
        Ok(())
    }

    #[test]
    fn include_of_system_config_reuses_its_section() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let system = dir.path().join("system.conf");
        let alias = dir.path().join("alias.conf");
        let user = dir.path().join("user.conf");
        fs::write(&system, "[bin]\nGitFlags = --quiet\n")?;
        std::os::unix::fs::symlink(&system, &alias)?;
        fs::write(
            &user,
            format!("Include = {}\nGitFlags = --no-pager\n", alias.display()),
        )?;

        let mut config = Config::default();
        ConfigParser::load(&mut config, &system, &user, None)?;
        assert_eq!(config.git_flags, ["--quiet", "--no-pager"]);
        Ok(())
    }

    #[test]
    fn user_config_link_to_system_config_is_applied_once() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let system = dir.path().join("system.conf");
        let user = dir.path().join("user.conf");
        fs::write(&system, "[bin]\nGitFlags = --quiet\n")?;
        std::os::unix::fs::symlink(&system, &user)?;

        let mut config = Config::default();
        ConfigParser::load(&mut config, &system, &user, None)?;
        assert_eq!(config.git_flags, ["--quiet"]);
        Ok(())
    }

    #[test]
    fn user_config_path_with_nondirectory_parent_falls_back_to_system() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let system = dir.path().join("system.conf");
        let user_dir = dir.path().join("user");
        let user = user_dir.join("paru.conf");
        fs::write(&system, "[options]\nChroot\n")?;
        fs::write(&user_dir, "")?;

        let mut config = Config::default();
        ConfigParser::load(&mut config, &system, &user, None)?;
        assert!(config.chroot);
        Ok(())
    }

    #[test]
    fn user_config_starts_without_a_section() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let system = dir.path().join("system.conf");
        let user = dir.path().join("user.conf");
        fs::write(&system, "[options]\nChroot\n")?;
        fs::write(&user, "LocalRepo\n")?;

        let mut config = Config::default();
        let error = ConfigParser::load(&mut config, &system, &user, None).unwrap_err();
        let location = format!("{}:1:", user.display());
        assert!(error.to_string().starts_with(&location), "{error}");
        Ok(())
    }

    #[test]
    fn release_age_units() {
        let secs = |s| parse_release_age(s).unwrap().as_secs();
        assert_eq!(secs("7"), 7 * 86400);
        assert_eq!(secs("7d"), 7 * 86400);
        assert_eq!(secs("48h"), 48 * 3600);
        assert_eq!(secs("30m"), 30 * 60);
        assert_eq!(secs("45s"), 45);
        assert_eq!(secs("2w"), 2 * 7 * 86400);
        assert_eq!(secs("0"), 0);
    }

    #[test]
    fn release_age_invalid() {
        assert!(parse_release_age("").is_err());
        assert!(parse_release_age("7y").is_err());
        assert!(parse_release_age("abc").is_err());
        assert!(parse_release_age("-1").is_err());
        assert!(parse_release_age("d").is_err());
        assert!(parse_release_age("100000000000000000d").is_err());
    }

    #[test]
    fn release_age_signed_limit() {
        assert_eq!(
            parse_release_age("9223372036854775807s").unwrap().as_secs(),
            i64::MAX as u64
        );
        assert!(parse_release_age("9223372036854775808s").is_err());
        assert!(parse_release_age("106751991167301d").is_err());
    }

    #[test]
    fn release_age_boundary_and_future_dates() {
        let config = Config::default();
        assert!(!config.is_too_new("pkg", 86_400, 172_800, 86_400));
        assert!(config.is_too_new("pkg", 86_401, 172_800, 86_400));
        assert!(!config.is_too_new("pkg", 0, 172_800, 86_400));
        assert!(config.is_too_new("pkg", 172_801, 172_800, 1));
        assert!(!config.is_too_new("pkg", i64::MIN, i64::MAX, 1));
        assert!(config.is_too_new("pkg", i64::MAX, i64::MIN, 1));
    }

    #[test]
    fn release_age_exemptions() {
        let config = Config {
            devel_suffixes: vec!["-git".into()],
            min_release_age_exclude: GlobSetBuilder::new()
                .add(Glob::new("trusted-*").unwrap())
                .build()
                .unwrap(),
            ..Default::default()
        };
        assert!(!config.is_too_new("pkg-git", 100, 100, 60));
        assert!(!config.is_too_new("trusted-pkg", 100, 100, 60));
        assert!(config.is_too_new("pkg", 100, 100, 60));
    }
}
