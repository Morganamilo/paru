use crate::config::Config;
use crate::fmt::display_url;
use crate::print_error;

use std::fs::{OpenOptions, create_dir_all, metadata, remove_file};
use std::io::{BufRead, BufReader, Read, Write, stdout};
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use tr::tr;
use url::Url;

async fn save_aur_list(aur_url: &Url, cache_dir: &Path) -> Result<()> {
    let url = aur_url.join("packages.gz")?;
    let ver = option_env!("PARU_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));

    // Add user agent header so Anubis lets the request through
    let client = reqwest::Client::builder()
        .user_agent(format!("paru/{}", ver))
        .build()?;
    let resp = client
        .get(url.clone())
        .send()
        .await
        .with_context(|| format!("get {}", display_url(&url)))?;
    let success = resp.status().is_success();
    ensure!(success, "get {}: {}", display_url(&url), resp.status());

    let data = resp.bytes().await?;
    let decoder = GzDecoder::new(&*data);
    let data =
        std::io::read_to_string(decoder).with_context(|| tr!("failed to decode package list"))?;

    create_dir_all(cache_dir)?;
    let path = cache_dir.join("packages.aur");
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path);
    let mut file = file.with_context(|| tr!("failed to open cache file '{}'", path.display()))?;

    for line in data.lines().filter(|l| !l.is_empty()) {
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
    }

    Ok(())
}

pub async fn update_aur_cache(aur_url: &Url, cache_dir: &Path, timeout: Option<u64>) -> Result<()> {
    let path = cache_dir.join("packages.aur");
    let metadata = metadata(&path);

    if let Ok(mut file) = OpenOptions::new().read(true).open(&path) {
        let mut buf = vec![0; 1024];
        if let Ok(n) = file.read(&mut buf)
            && buf[0..n].contains(&b'\0')
        {
            let _ = std::fs::remove_file(&path);
            let _ = remove_file(&path);
            save_aur_list(aur_url, cache_dir).await?;
            return Ok(());
        }
    }

    let need_refresh = match metadata {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => return Err(anyhow::Error::new(err)),
        Ok(metadate) => match timeout {
            Some(timeout) => {
                metadate.modified()?
                    < SystemTime::now() - Duration::from_secs(60 * 60 * 24 * timeout)
            }
            None => false,
        },
    };

    if need_refresh {
        save_aur_list(aur_url, cache_dir).await?;
    }

    Ok(())
}

async fn aur_list<W: Write>(config: &Config, w: &mut W, timeout: Option<u64>) -> Result<()> {
    update_aur_cache(&config.aur_url, &config.cache_dir, timeout)
        .await
        .context(tr!("could not update aur cache"))?;
    let path = config.cache_dir.join("packages.aur");
    let file = OpenOptions::new().read(true).open(path)?;
    let file = BufReader::new(file);

    for line in file.split(b'\n') {
        let _ = w.write_all(&line?);
        let _ = w.write_all(b" AUR\n");
    }

    Ok(())
}

fn repo_list<W: Write>(config: &Config, w: &mut W) {
    for db in config.alpm.syncdbs() {
        for pkg in db.pkgs() {
            let _ = w.write_all(pkg.name().as_bytes());
            let _ = w.write_all(b" ");
            let _ = w.write_all(db.name().as_bytes());
            let _ = w.write_all(b"\n");
        }
    }
}

fn pkgbuild_list<W: Write>(config: &Config, w: &mut W) {
    for db in &config.pkgbuild_repos.repos {
        for base in db.pkgs(config) {
            for pkg in base.srcinfo.pkgnames() {
                let _ = w.write_all(pkg.as_bytes());
                let _ = w.write_all(b" ");
                let _ = w.write_all(db.name.as_bytes());
                let _ = w.write_all(b"\n");
            }
        }
    }
}

pub async fn print(config: &Config, timeout: Option<u64>) -> i32 {
    let stdout = stdout();
    let mut stdout = stdout.lock();

    repo_list(config, &mut stdout);
    pkgbuild_list(config, &mut stdout);

    if let Err(err) = aur_list(config, &mut stdout, timeout).await {
        print_error(config.color.error, err);
        return 1;
    }

    0
}
