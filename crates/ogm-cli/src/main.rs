use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use ogm_core::{
    catalog::CatalogEntry, desktop, glob::matches_any, merge_catalog_entries, model::CustomGame,
    parse_hyprland_animations, reconcile, Appearance, Category, WebInfo,
};
use ogm_net::{ArtworkSource, GithubClient, PageClient, PageSource, ReleasesSource, SgdbClient};
use ogm_store::{
    load_catalog_fragments, parse_catalog, read_installed_version, Config, Paths, RefreshLock,
    State, UserGames,
};

mod gamepad;

const CATALOG_TOML: &str = include_str!("../../../catalog.toml");

#[derive(Parser)]
#[command(name = "ogm", about = "omarchy-games-menu backend")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Scan desktop entries and write state.json
    Scan {
        /// Print full state JSON instead of a summary
        #[arg(long)]
        json: bool,
    },
    /// Check GitHub releases and SteamGridDB artwork
    Refresh {
        /// Ignore the refresh interval cache
        #[arg(long)]
        force: bool,
    },
    /// Launch a game by id
    Launch { id: String },
    /// Add a custom game
    Add {
        #[arg(long)]
        name: String,
        #[arg(long)]
        exec: String,
        #[arg(long)]
        category: Option<String>,
        #[arg(long)]
        github: Option<String>,
        #[arg(long)]
        sgdb_query: Option<String>,
        #[arg(long)]
        icon: Option<String>,
        #[arg(long)]
        web_url: Option<String>,
        #[arg(long)]
        update_url: Option<String>,
        #[arg(long)]
        update_regex: Option<String>,
    },
    /// Remove a game (custom: delete; catalog: hide)
    Remove { id: String },
    /// Hide a game from state.json
    Hide { id: String },
    /// Unhide a game
    Show { id: String },
    /// Print paths and configuration status
    Doctor,
    /// List games from state.json
    List {
        #[arg(long)]
        json: bool,
    },
    /// Stream controller input as line-delimited JSON (used by the overlay)
    Gamepad {
        /// List detected joystick devices and exit
        #[arg(long)]
        list: bool,
    },
    /// Print the current Omarchy appearance as JSON (used by the overlay)
    Appearance,
}

fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    ogm_core::time::epoch_to_rfc3339(secs)
}

fn slugify(name: &str) -> String {
    let mut out = String::new();
    let mut last_dash = true;
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn unique_id(base: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(base) {
        return base.to_string();
    }
    for n in 2.. {
        let candidate = format!("{base}-{n}");
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!()
}

fn parse_category(s: &str) -> Result<Category> {
    serde_json::from_value(serde_json::Value::String(s.to_lowercase()))
        .map_err(|_| anyhow::anyhow!("unknown category {s:?} (port, decomp, recomp, fangame, wine, arcade, emulator, tool, custom)"))
}

struct DiscoveredEntry {
    entry: desktop::DesktopEntry,
    stem: String,
    /// Selected via X-OGM-Managed=true (vs the legacy desktop_globs).
    via_marker: bool,
}

fn scan_applications_dirs(config: &Config) -> Vec<DiscoveredEntry> {
    let mut out = Vec::new();
    for dir in &config.applications_dirs {
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let via_glob = matches_any(stem, &config.desktop_globs);
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let parsed = desktop::parse_desktop(&text);
            let managed = parsed.ogm.as_ref().and_then(|m| m.managed);
            if managed == Some(false) {
                // Explicit opt-out: X-OGM-Managed=false wins over glob discovery.
                continue;
            }
            let via_marker = managed == Some(true);
            if !via_marker && !via_glob {
                continue;
            }
            out.push(DiscoveredEntry {
                entry: parsed,
                stem: stem.to_string(),
                via_marker,
            });
        }
    }
    out.sort_by(|a, b| a.stem.cmp(&b.stem));
    out
}

/// X-OGM-* metadata becomes the topmost catalog-like override: it wins over
/// catalog.d fragments and the bundled catalog, but fields it doesn't set
/// (github/sgdb_query/category, and always name/version_file) carry over from
/// the catalog entry with the same desktop_id.
fn synthesize_marker_overlay(
    discovered: &[DiscoveredEntry],
    catalog: &[CatalogEntry],
) -> Vec<CatalogEntry> {
    let mut overlay = Vec::new();
    for d in discovered {
        let Some(meta) = d.entry.ogm.as_ref().filter(|m| m.managed == Some(true)) else {
            continue;
        };
        let base = catalog
            .iter()
            .find(|e| e.desktop_id.as_deref() == Some(d.stem.as_str()));
        overlay.push(CatalogEntry {
            id: base.map(|e| e.id.clone()).unwrap_or_else(|| d.stem.clone()),
            desktop_id: Some(d.stem.clone()),
            name: base.and_then(|e| e.name.clone()),
            category: meta
                .category
                .or_else(|| base.map(|e| e.category))
                .unwrap_or(Category::Custom),
            github: meta
                .github
                .clone()
                .or_else(|| base.and_then(|e| e.github.clone())),
            sgdb_query: meta
                .sgdb_query
                .clone()
                .or_else(|| base.and_then(|e| e.sgdb_query.clone())),
            web_url: meta
                .web_url
                .clone()
                .or_else(|| base.and_then(|e| e.web_url.clone())),
            update_url: meta
                .update_url
                .clone()
                .or_else(|| base.and_then(|e| e.update_url.clone())),
            update_regex: meta
                .update_regex
                .clone()
                .or_else(|| base.and_then(|e| e.update_regex.clone())),
            version_file: base.and_then(|e| e.version_file.clone()),
            hidden_default: base.map(|e| e.hidden_default).unwrap_or(false),
            includes: meta
                .includes
                .clone()
                .or_else(|| base.map(|e| e.includes.clone()))
                .unwrap_or_default(),
            recomp: meta
                .recomp
                .unwrap_or_else(|| base.is_some_and(|e| e.recomp)),
        });
    }
    overlay
}

fn detect_installed_versions(catalog: &[CatalogEntry]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for entry in catalog {
        if let Some(vf) = &entry.version_file {
            if let Some(v) = read_installed_version(Path::new(vf)) {
                out.insert(entry.id.clone(), v);
            }
        }
    }
    out
}

/// Bundled catalog.toml merged with catalog.d fragments (fragments win).
/// Returns the merged entries plus per-file fragment reports and warnings.
fn load_full_catalog(
    paths: &Paths,
    config: &Config,
) -> Result<(Vec<CatalogEntry>, ogm_store::CatalogFragments)> {
    let bundled = parse_catalog(CATALOG_TOML).context("parsing bundled catalog")?;
    let fragments = load_catalog_fragments(&config.all_catalog_dirs(paths));
    let merged = merge_catalog_entries(&bundled, &fragments.entries);
    Ok((merged, fragments))
}

fn run_scan(paths: &Paths) -> Result<State> {
    let config = Config::load(paths).context("loading config.toml")?;
    let user = UserGames::load(paths).context("loading games.json")?;
    let prev = State::load(paths).context("loading state.json")?;
    let (catalog, fragments) = load_full_catalog(paths, &config)?;
    let discovered = scan_applications_dirs(&config);
    let catalog =
        merge_catalog_entries(&catalog, &synthesize_marker_overlay(&discovered, &catalog));
    let versions = detect_installed_versions(&catalog);
    let discovered_pairs: Vec<(desktop::DesktopEntry, String)> = discovered
        .iter()
        .map(|d| (d.entry.clone(), d.stem.clone()))
        .collect();
    let games = reconcile(
        &catalog,
        &discovered_pairs,
        &user.custom,
        &user.hidden_set(),
        &prev.games,
        &versions,
        &now_rfc3339(),
    );
    let state = State {
        version: 1,
        generated_at: now_rfc3339(),
        games,
        errors: fragments.warnings,
    };
    state.save(paths).context("writing state.json")?;
    Ok(state)
}

fn cover_path(paths: &Paths, id: &str) -> PathBuf {
    paths.covers_dir().join(format!("{id}.jpg"))
}

fn has_linked_cover(cover: &Path, sgdb: Option<&ogm_core::SgdbInfo>) -> bool {
    cover.exists()
        && sgdb
            .and_then(|info| info.cover.as_deref())
            .is_some_and(|linked| Path::new(linked) == cover)
}

fn sgdb_queries(catalog: &[CatalogEntry], user: &UserGames) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for entry in catalog {
        if let (Some(desktop_id), Some(q)) = (&entry.desktop_id, &entry.sgdb_query) {
            map.insert(desktop_id.clone(), q.clone());
        }
        if let Some(q) = &entry.sgdb_query {
            map.insert(entry.id.clone(), q.clone());
        }
    }
    for c in &user.custom {
        if let Some(q) = &c.sgdb_query {
            map.insert(c.id.clone(), q.clone());
        }
    }
    map
}

/// Walk SGDB search candidates (already ordered exact-match-first) and take
/// the first one that has a 600x900 grid; if none do, record the first
/// candidate's metadata without a cover. Bounded to 5 candidates.
async fn fetch_sgdb_info<S: ArtworkSource + ?Sized>(
    source: &S,
    game_id: &str,
    query: &str,
    cover: &Path,
    errors: &mut Vec<String>,
) -> Option<ogm_core::SgdbInfo> {
    const MAX_CANDIDATES: usize = 5;
    let candidates = match source.search_games(query).await {
        Ok(c) if !c.is_empty() => c,
        Ok(_) => {
            errors.push(format!("sgdb {game_id}: no match for {query:?}"));
            return None;
        }
        Err(e) => {
            errors.push(format!("sgdb {game_id}: {e}"));
            return None;
        }
    };
    let mut chosen: Option<(ogm_net::SgdbGame, String)> = None;
    for cand in candidates.iter().take(MAX_CANDIDATES) {
        match source.best_grid(cand.id).await {
            Ok(Some(url)) => {
                chosen = Some((cand.clone(), url));
                break;
            }
            Ok(None) => {}
            Err(e) => errors.push(format!("sgdb {game_id}: grids for {}: {e}", cand.id)),
        }
    }
    let (hit, cover) = match chosen {
        Some((hit, url)) => match source.download(&url, cover).await {
            Ok(()) => (hit, Some(cover.display().to_string())),
            Err(e) => {
                errors.push(format!("sgdb {game_id}: download: {e}"));
                (hit, None)
            }
        },
        None => (candidates[0].clone(), None),
    };
    Some(ogm_core::SgdbInfo {
        id: hit.id,
        release_date: hit.release_date,
        cover,
        hero: None,
    })
}

async fn run_refresh(paths: &Paths, force: bool) -> Result<()> {
    // The overlay detaches refresh, so two overlay launches can overlap.
    // Both writing state.json would silently drop the loser's covers.
    let Some(_lock) = RefreshLock::acquire(paths).context("taking refresh lock")? else {
        eprintln!("refresh already running; skipping");
        return Ok(());
    };
    let config = Config::load(paths).context("loading config.toml")?;
    let user = UserGames::load(paths).context("loading games.json")?;
    let mut state = State::load(paths).context("loading state.json")?;
    let (catalog, fragments) = load_full_catalog(paths, &config)?;
    // Marker metadata (X-OGM-SGDBQuery etc.) lives in desktop files, which
    // load_full_catalog doesn't read — scan them here too, or games that are
    // only known via the marker overlay never get cover lookups.
    let discovered = scan_applications_dirs(&config);
    let catalog =
        merge_catalog_entries(&catalog, &synthesize_marker_overlay(&discovered, &catalog));
    let now = now_rfc3339();
    let now_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let stale_after = (config.refresh_interval_hours.max(1)) as i64 * 3600;

    let mut errors: Vec<String> = fragments.warnings;

    let github = GithubClient::new(config.github_token.clone()).context("github client")?;
    for game in &mut state.games {
        let Some(info) = &game.github else { continue };
        let checked = info
            .checked_at
            .as_deref()
            .and_then(ogm_core::time::rfc3339_to_epoch);
        let stale = checked.map(|c| now_epoch - c > stale_after).unwrap_or(true);
        if !force && !stale {
            continue;
        }
        let repo = info.repo.clone();
        match github.latest_release(&repo, None).await {
            Ok(ogm_net::ReleaseOutcome::Released(rel)) => {
                let info = game.github.as_mut().expect("checked above");
                info.latest_tag = Some(rel.tag.clone());
                info.latest_url = Some(rel.url);
                info.published_at = rel.published_at;
                info.checked_at = Some(now.clone());
                info.has_update =
                    ogm_core::has_update(game.installed_version.as_deref(), Some(rel.tag.as_str()));
            }
            Ok(ogm_net::ReleaseOutcome::NotModified) => {
                game.github.as_mut().expect("checked above").checked_at = Some(now.clone());
            }
            Ok(ogm_net::ReleaseOutcome::NotFound) => {
                let info = game.github.as_mut().expect("checked above");
                info.checked_at = Some(now.clone());
                info.has_update = false;
            }
            Err(e) => errors.push(format!("github {}: {e}", game.id)),
        }
    }

    if !config.sgdb_api_key.is_empty() {
        let sgdb = SgdbClient::new(config.sgdb_api_key.clone()).context("sgdb client")?;
        let queries = sgdb_queries(&catalog, &user);
        // Indexed so each cover can be flushed to state.json as it lands.
        for i in 0..state.games.len() {
            let id = state.games[i].id.clone();
            let Some(query) = queries.get(&id).cloned() else {
                continue;
            };
            let cover = cover_path(paths, &id);
            // A file without matching state metadata is orphaned and must be
            // fetched again so refresh can rebuild the SGDB linkage.
            if has_linked_cover(&cover, state.games[i].sgdb.as_ref()) {
                continue;
            }
            if let Some(info) = fetch_sgdb_info(&sgdb, &id, &query, &cover, &mut errors).await {
                state.games[i].sgdb = Some(info);
                // Persist per cover: a refresh that dies midway (the overlay
                // used to kill it on close) keeps the covers it already
                // fetched instead of orphaning the downloaded files, and the
                // overlay's state.json watch shows them as they arrive.
                state.generated_at = now.clone();
                state.save(paths).context("writing state.json")?;
            }
        }
    }

    let pages = PageClient::new().context("page client")?;
    for game in &mut state.games {
        let Some(web) = &game.web else { continue };
        let checked = web
            .checked_at
            .as_deref()
            .and_then(ogm_core::time::rfc3339_to_epoch);
        let stale = checked.map(|c| now_epoch - c > stale_after).unwrap_or(true);
        if !force && !stale {
            continue;
        }
        check_web_page(
            &pages,
            &game.id,
            game.web.as_mut().expect("checked above"),
            &now,
            &mut errors,
        )
        .await;
    }

    state.generated_at = now;
    state.errors = errors;
    state.save(paths).context("writing state.json")?;
    if !state.errors.is_empty() {
        for e in &state.errors {
            eprintln!("warning: {e}");
        }
    }
    Ok(())
}

/// Poll one game's update URL: regex extraction when set (a "version"),
/// content fingerprint otherwise. Errors are collected and prior web
/// fields are kept, same contract as the sgdb path.
async fn check_web_page<P: PageSource + ?Sized>(
    source: &P,
    game_id: &str,
    web: &mut WebInfo,
    now: &str,
    errors: &mut Vec<String>,
) {
    let page = match source.fetch(&web.update_url).await {
        Ok(p) => p,
        Err(e) => {
            errors.push(format!("web {game_id}: {e}"));
            return;
        }
    };
    let (found, is_version) = match &web.regex {
        Some(pattern) => match ogm_core::web::extract_version(&page.body, pattern) {
            Some(v) => (v, true),
            None => {
                errors.push(format!("web {game_id}: regex matched nothing"));
                return;
            }
        },
        None => (
            ogm_core::web::fingerprint(
                page.etag.as_deref(),
                page.last_modified.as_deref(),
                &page.body,
            ),
            false,
        ),
    };
    ogm_core::web::apply_web_check(web, found, is_version, now);
}

fn run_launch(paths: &Paths, id: &str) -> Result<()> {
    let mut state = State::load(paths).context("loading state.json")?;
    let Some(game) = state.games.iter_mut().find(|g| g.id == id) else {
        bail!("no game with id {id:?} in state.json (run `ogm scan`?)");
    };
    let exec = game.exec.clone();
    game.last_played = Some(now_rfc3339());
    game.play_count += 1;
    if let Some(web) = &mut game.web {
        web.has_update = false;
    }
    state.save(paths).context("writing state.json")?;
    std::process::Command::new("setsid")
        .args(["sh", "-c", &exec])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("spawning game process")?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_add(
    paths: &Paths,
    name: &str,
    exec: &str,
    category: Option<&str>,
    github: Option<&str>,
    sgdb_query: Option<&str>,
    icon: Option<&str>,
    web_url: Option<&str>,
    update_url: Option<&str>,
    update_regex: Option<&str>,
) -> Result<String> {
    let mut user = UserGames::load(paths).context("loading games.json")?;
    let state = State::load(paths).context("loading state.json")?;
    let config = Config::load(paths).context("loading config.toml")?;
    let (catalog, _) = load_full_catalog(paths, &config)?;
    let taken: HashSet<String> = state
        .games
        .iter()
        .map(|g| g.id.clone())
        .chain(catalog.iter().map(|c| c.id.clone()))
        .chain(user.custom.iter().map(|c| c.id.clone()))
        .collect();
    let id = unique_id(&slugify(name), &taken);
    if id.is_empty() {
        bail!("could not derive an id from name {name:?}");
    }
    user.custom.push(CustomGame {
        id: id.clone(),
        name: name.to_string(),
        exec: exec.to_string(),
        category: category
            .map(parse_category)
            .transpose()?
            .unwrap_or(Category::Custom),
        github: github.map(|s| s.to_string()),
        sgdb_query: sgdb_query.map(|s| s.to_string()),
        icon: icon.map(|s| s.to_string()),
        web_url: web_url.map(|s| s.to_string()),
        update_url: update_url.map(|s| s.to_string()),
        update_regex: update_regex.map(|s| s.to_string()),
    });
    user.save(paths).context("writing games.json")?;
    run_scan(paths)?;
    Ok(id)
}

fn run_remove(paths: &Paths, id: &str) -> Result<()> {
    let mut user = UserGames::load(paths).context("loading games.json")?;
    let before = user.custom.len();
    user.custom.retain(|c| c.id != id);
    if user.custom.len() == before {
        user.hide(id);
    }
    user.save(paths).context("writing games.json")?;
    run_scan(paths)?;
    Ok(())
}

fn run_hide(paths: &Paths, id: &str, hide: bool) -> Result<()> {
    let mut user = UserGames::load(paths).context("loading games.json")?;
    if hide {
        user.hide(id);
    } else {
        user.show(id);
    }
    user.save(paths).context("writing games.json")?;
    run_scan(paths)?;
    Ok(())
}

fn run_doctor(paths: &Paths) -> Result<()> {
    let config = Config::load(paths).context("loading config.toml")?;
    let user = UserGames::load(paths).context("loading games.json")?;
    let (catalog, fragments) = load_full_catalog(paths, &config)?;
    let discovered = scan_applications_dirs(&config);
    let state = State::load(paths).context("loading state.json")?;
    println!("config:      {}", paths.config_file().display());
    println!("games.json:  {}", paths.games_file().display());
    println!("state.json:  {}", paths.state_file().display());
    println!("covers:      {}", paths.covers_dir().display());
    println!(
        "sgdb key:    {}",
        if config.sgdb_api_key.is_empty() {
            "missing"
        } else {
            "present"
        }
    );
    println!(
        "github token:{}",
        if config.github_token.is_none() {
            " missing"
        } else {
            " present"
        }
    );
    println!("refresh:     every {}h", config.refresh_interval_hours);
    println!("applications dirs:");
    for d in &config.applications_dirs {
        println!("  {}", d.display());
    }
    println!(
        "catalog entries: {} ({} from fragments)",
        catalog.len(),
        fragments.entries.len()
    );
    println!("catalog dirs:");
    for d in config.all_catalog_dirs(paths) {
        println!("  {}", d.display());
    }
    for (file, count) in &fragments.files {
        println!("  {} -> {} entries", file.display(), count);
    }
    for w in &fragments.warnings {
        println!("  warning: {w}");
    }
    println!("discovered:        {}", discovered.len());
    println!(
        "  via X-OGM marker: {}",
        discovered.iter().filter(|d| d.via_marker).count()
    );
    println!(
        "  via legacy glob only: {}",
        discovered.iter().filter(|d| !d.via_marker).count()
    );
    println!("custom:            {}", user.custom.len());
    println!("hidden:            {}", user.hidden.len());
    println!("state games:       {}", state.games.len());
    Ok(())
}

fn run_list(paths: &Paths, json: bool) -> Result<()> {
    let state = State::load(paths).context("loading state.json")?;
    if json {
        println!("{}", serde_json::to_string_pretty(&state.games)?);
        return Ok(());
    }
    for game in &state.games {
        let update = if game.github.as_ref().map(|g| g.has_update).unwrap_or(false) {
            " [update]"
        } else {
            ""
        };
        println!(
            "{:28} {:9} {}{}",
            game.id,
            game.category.as_str(),
            game.name,
            update
        );
    }
    Ok(())
}

fn read_optional(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn run_appearance() -> Result<()> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")?;
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".local/state"));
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let theme_dir = state_home.join("omarchy/current/theme");
    let colors = read_optional(&theme_dir.join("colors.toml"));
    let theme_shell = read_optional(&theme_dir.join("shell.toml"));
    let user_shell = read_optional(&config_home.join("omarchy/shell.toml"));
    let animations = std::process::Command::new("hyprctl")
        .args(["getoption", "animations:enabled", "-j"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|json| parse_hyprland_animations(&json));

    let appearance = colors
        .as_deref()
        .map(|colors| {
            Appearance::from_sources(
                colors,
                theme_shell.as_deref(),
                user_shell.as_deref(),
                animations,
            )
        })
        .transpose()
        .unwrap_or_else(|error| {
            eprintln!("warning: {error}; using built-in appearance");
            None
        })
        .unwrap_or_else(|| {
            Appearance::fallback_from_shell(
                theme_shell.as_deref(),
                user_shell.as_deref(),
                animations,
            )
        });
    println!("{}", serde_json::to_string(&appearance)?);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let paths = Paths::from_xdg().context("resolving XDG directories")?;
    match cli.command {
        Command::Scan { json } => {
            let state = run_scan(&paths)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&state)?);
            } else {
                println!(
                    "{} games -> {}",
                    state.games.len(),
                    paths.state_file().display()
                );
            }
        }
        Command::Refresh { force } => run_refresh(&paths, force).await?,
        Command::Launch { id } => run_launch(&paths, &id)?,
        Command::Add {
            name,
            exec,
            category,
            github,
            sgdb_query,
            icon,
            web_url,
            update_url,
            update_regex,
        } => {
            let id = run_add(
                &paths,
                &name,
                &exec,
                category.as_deref(),
                github.as_deref(),
                sgdb_query.as_deref(),
                icon.as_deref(),
                web_url.as_deref(),
                update_url.as_deref(),
                update_regex.as_deref(),
            )?;
            println!("{id}");
        }
        Command::Remove { id } => run_remove(&paths, &id)?,
        Command::Hide { id } => run_hide(&paths, &id, true)?,
        Command::Show { id } => run_hide(&paths, &id, false)?,
        Command::Doctor => run_doctor(&paths)?,
        Command::List { json } => run_list(&paths, json)?,
        Command::Gamepad { list } => {
            if list {
                gamepad::list()?
            } else {
                gamepad::run()?
            }
        }
        Command::Appearance => run_appearance()?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_basic() {
        assert_eq!(slugify("My Cool Game!"), "my-cool-game");
        assert_eq!(slugify("Sonic 3 A.I.R."), "sonic-3-a-i-r");
        assert_eq!(slugify("  spaced  "), "spaced");
    }

    #[test]
    fn unique_id_suffixes_on_collision() {
        let taken = HashSet::from(["game".to_string(), "game-2".to_string()]);
        assert_eq!(unique_id("game", &taken), "game-3");
        assert_eq!(unique_id("fresh", &taken), "fresh");
    }

    #[test]
    fn parses_categories_from_cli_strings() {
        assert_eq!(parse_category("wine").unwrap(), Category::Wine);
        assert!(parse_category("nope").is_err());
    }

    #[test]
    fn bundled_emulators_have_artwork_queries() {
        let catalog = parse_catalog(CATALOG_TOML).unwrap();
        let emulators: Vec<_> = catalog
            .iter()
            .filter(|entry| entry.category == Category::Emulator)
            .collect();

        assert!(!emulators.is_empty());
        assert!(
            emulators.iter().all(|entry| entry.sgdb_query.is_some()),
            "every bundled emulator should resolve to SteamGridDB artwork"
        );
    }

    #[test]
    fn bundled_installed_tools_have_artwork_queries() {
        let catalog = parse_catalog(CATALOG_TOML).unwrap();
        for id in [
            "7th-heaven",
            "eden-cheats-manager",
            "es-de",
            "xenia-manager",
        ] {
            let entry = catalog.iter().find(|entry| entry.id == id).unwrap();
            assert!(
                entry.sgdb_query.is_some(),
                "bundled tool {id} should resolve to SteamGridDB artwork"
            );
        }
    }

    fn marked(stem: &str, content: &str) -> DiscoveredEntry {
        DiscoveredEntry {
            entry: desktop::parse_desktop(content),
            stem: stem.into(),
            via_marker: true,
        }
    }

    fn catalog_fixture() -> Vec<CatalogEntry> {
        vec![CatalogEntry {
            id: "soh".into(),
            desktop_id: Some("gaming-soh".into()),
            name: Some("Ship of Harkinian".into()),
            category: Category::Port,
            github: Some("HarbourMasters/Shipwright".into()),
            sgdb_query: Some("Ship of Harkinian".into()),
            web_url: None,
            update_url: None,
            update_regex: None,
            version_file: None,
            hidden_default: false,
            includes: Vec::new(),
            recomp: false,
        }]
    }

    #[test]
    fn marker_category_overrides_catalog_category() {
        let d = marked(
            "gaming-soh",
            "[Desktop Entry]\nName=SoH\nX-OGM-Managed=true\nX-OGM-Category=wine\n",
        );
        let overlay = synthesize_marker_overlay(&[d], &catalog_fixture());
        assert_eq!(overlay.len(), 1);
        assert_eq!(overlay[0].id, "soh", "catalog id carries over");
        assert_eq!(overlay[0].category, Category::Wine);
        assert_eq!(
            overlay[0].github.as_deref(),
            Some("HarbourMasters/Shipwright"),
            "github falls through from catalog"
        );
        assert_eq!(overlay[0].name.as_deref(), Some("Ship of Harkinian"));
    }

    #[test]
    fn marker_declares_a_launcher_with_its_titles() {
        let d = marked(
            "gaming-sega-racing",
            "[Desktop Entry]\nName=Sega Arcade Racing\nX-OGM-Managed=true\n\
             X-OGM-Category=launcher\nX-OGM-Includes=Daytona USA;SEGA Rally 3\n",
        );
        let overlay = synthesize_marker_overlay(&[d], &catalog_fixture());
        assert_eq!(overlay[0].category, Category::Launcher);
        assert_eq!(overlay[0].includes, vec!["Daytona USA", "SEGA Rally 3"]);
    }

    #[test]
    fn marker_recomp_flag_reaches_the_overlay() {
        let d = marked(
            "gaming-fm4",
            "[Desktop Entry]\nName=FM4\nX-OGM-Managed=true\n\
             X-OGM-Category=wine\nX-OGM-Recomp=true\n",
        );
        let overlay = synthesize_marker_overlay(&[d], &catalog_fixture());
        assert_eq!(overlay[0].category, Category::Wine);
        assert!(
            overlay[0].recomp,
            "a wine-categorised recomp is still a recomp"
        );
    }

    #[test]
    fn marker_github_and_sgdb_override_catalog() {
        let d = marked(
            "gaming-soh",
            "[Desktop Entry]\nName=SoH\nX-OGM-Managed=true\nX-OGM-GitHub=fork/soh\nX-OGM-SGDBQuery=SoH\n",
        );
        let overlay = synthesize_marker_overlay(&[d], &catalog_fixture());
        assert_eq!(overlay[0].github.as_deref(), Some("fork/soh"));
        assert_eq!(overlay[0].sgdb_query.as_deref(), Some("SoH"));
        assert_eq!(overlay[0].category, Category::Port, "catalog category kept");
    }

    #[test]
    fn marker_without_category_or_catalog_defaults_custom() {
        let d = marked("zz-new", "[Desktop Entry]\nName=New\nX-OGM-Managed=true\n");
        let overlay = synthesize_marker_overlay(&[d], &catalog_fixture());
        assert_eq!(overlay[0].id, "zz-new");
        assert_eq!(overlay[0].category, Category::Custom);
        assert!(overlay[0].github.is_none());
    }

    #[test]
    fn unmarked_entries_produce_no_overlay() {
        let content = "[Desktop Entry]\nName=X\nX-OGM-Managed=yes\n";
        let d = DiscoveredEntry {
            entry: desktop::parse_desktop(content),
            stem: "gaming-soh".into(),
            via_marker: false,
        };
        assert!(synthesize_marker_overlay(&[d], &catalog_fixture()).is_empty());
    }

    fn sgdb_info(cover: Option<String>) -> ogm_core::SgdbInfo {
        ogm_core::SgdbInfo {
            id: 1,
            release_date: None,
            cover,
            hero: None,
        }
    }

    #[test]
    fn orphan_cover_file_is_not_considered_linked() {
        let tmp = tempfile::tempdir().unwrap();
        let cover = tmp.path().join("game.jpg");
        std::fs::write(&cover, b"orphan").unwrap();

        assert!(!has_linked_cover(&cover, None));
        assert!(!has_linked_cover(&cover, Some(&sgdb_info(None))));
        assert!(!has_linked_cover(
            &cover,
            Some(&sgdb_info(Some(
                tmp.path().join("other.jpg").display().to_string()
            )))
        ));
    }

    #[test]
    fn existing_cover_linked_from_sgdb_is_considered_complete() {
        let tmp = tempfile::tempdir().unwrap();
        let cover = tmp.path().join("game.jpg");
        std::fs::write(&cover, b"linked").unwrap();
        let info = sgdb_info(Some(cover.display().to_string()));

        assert!(has_linked_cover(&cover, Some(&info)));
        std::fs::remove_file(&cover).unwrap();
        assert!(!has_linked_cover(&cover, Some(&info)));
    }

    struct MockArtwork {
        games: Vec<ogm_net::SgdbGame>,
        grids: HashMap<u64, Option<String>>,
    }

    #[async_trait::async_trait]
    impl ArtworkSource for MockArtwork {
        async fn search_games(
            &self,
            _query: &str,
        ) -> Result<Vec<ogm_net::SgdbGame>, ogm_net::NetError> {
            Ok(self.games.clone())
        }
        async fn best_grid(&self, game_id: u64) -> Result<Option<String>, ogm_net::NetError> {
            Ok(self.grids.get(&game_id).cloned().flatten())
        }
        async fn best_hero(&self, _game_id: u64) -> Result<Option<String>, ogm_net::NetError> {
            Ok(None)
        }
        async fn download(&self, _url: &str, dest: &Path) -> Result<(), ogm_net::NetError> {
            std::fs::write(dest, b"img").unwrap();
            Ok(())
        }
    }

    fn sgdb_game(id: u64, name: &str) -> ogm_net::SgdbGame {
        ogm_net::SgdbGame {
            id,
            name: name.into(),
            release_date: Some("1995-09-29".into()),
            types: vec![],
        }
    }

    #[tokio::test]
    async fn refresh_uses_first_candidate_with_a_grid() {
        let tmp = tempfile::tempdir().unwrap();
        let cover = tmp.path().join("wipeout-pe.jpg");
        let mock = MockArtwork {
            games: vec![
                sgdb_game(15166, "Wipeout Omega Collection"),
                sgdb_game(5296247, "Wipeout"),
            ],
            grids: HashMap::from([(15166, None), (5296247, Some("https://cdn/x.jpg".into()))]),
        };
        let mut errors = Vec::new();
        let info = fetch_sgdb_info(&mock, "wipeout-pe", "Wipeout", &cover, &mut errors)
            .await
            .unwrap();
        assert_eq!(
            info.id, 5296247,
            "second candidate wins when first has no grid"
        );
        assert_eq!(
            info.cover.as_deref(),
            Some(cover.display().to_string().as_str())
        );
        assert!(cover.exists());
        assert!(errors.is_empty());
    }

    #[tokio::test]
    async fn refresh_falls_back_to_first_candidate_without_cover() {
        let tmp = tempfile::tempdir().unwrap();
        let cover = tmp.path().join("x.jpg");
        let mock = MockArtwork {
            games: vec![sgdb_game(1, "A"), sgdb_game(2, "B")],
            grids: HashMap::new(),
        };
        let mut errors = Vec::new();
        let info = fetch_sgdb_info(&mock, "x", "q", &cover, &mut errors)
            .await
            .unwrap();
        assert_eq!(info.id, 1);
        assert!(info.cover.is_none());
        assert!(!cover.exists());
    }

    #[tokio::test]
    async fn refresh_candidate_scan_is_capped_at_five() {
        let tmp = tempfile::tempdir().unwrap();
        let cover = tmp.path().join("x.jpg");
        let games: Vec<_> = (1..=7).map(|i| sgdb_game(i, "G")).collect();
        let mock = MockArtwork {
            games,
            grids: HashMap::from([(7, Some("https://cdn/late.jpg".into()))]),
        };
        let mut errors = Vec::new();
        let info = fetch_sgdb_info(&mock, "x", "q", &cover, &mut errors)
            .await
            .unwrap();
        assert_eq!(info.id, 1, "grid on candidate 6 is never reached");
        assert!(info.cover.is_none());
    }

    #[tokio::test]
    async fn refresh_no_match_records_error() {
        let tmp = tempfile::tempdir().unwrap();
        let mock = MockArtwork {
            games: vec![],
            grids: HashMap::new(),
        };
        let mut errors = Vec::new();
        assert!(
            fetch_sgdb_info(&mock, "x", "qq", &tmp.path().join("c.jpg"), &mut errors)
                .await
                .is_none()
        );
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("no match"));
    }

    struct MockPages {
        pages: HashMap<String, Result<ogm_net::Page, String>>,
    }

    #[async_trait::async_trait]
    impl PageSource for MockPages {
        async fn fetch(&self, url: &str) -> Result<ogm_net::Page, ogm_net::NetError> {
            match self.pages.get(url) {
                Some(Ok(p)) => Ok(p.clone()),
                Some(Err(e)) => Err(ogm_net::NetError::Parse(e.clone())),
                None => Err(ogm_net::NetError::Parse(format!("no mock for {url}"))),
            }
        }
    }

    fn web_fixture(regex: Option<&str>) -> WebInfo {
        WebInfo::new(
            Some("https://example.com/proj".into()),
            None,
            regex.map(|s| s.into()),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn web_check_fingerprints_body_and_flags_changes() {
        let url = "https://example.com/proj";
        let mut mock = MockPages {
            pages: HashMap::from([(
                url.to_string(),
                Ok(ogm_net::Page {
                    etag: None,
                    last_modified: None,
                    body: "v1".into(),
                }),
            )]),
        };
        let mut web = web_fixture(None);
        let mut errors = Vec::new();
        check_web_page(&mock, "g", &mut web, "T0", &mut errors).await;
        assert_eq!(web.checked_at.as_deref(), Some("T0"));
        assert!(!web.has_update && !web.latest_is_version);
        let baseline = web.latest.clone();

        // same body, new check: no update flagged
        check_web_page(&mock, "g", &mut web, "T1", &mut errors).await;
        assert!(!web.has_update);

        // changed body: update flagged
        mock.pages.insert(
            url.to_string(),
            Ok(ogm_net::Page {
                etag: None,
                last_modified: None,
                body: "v2".into(),
            }),
        );
        let mut web = web_fixture(None);
        web.latest = baseline;
        check_web_page(&mock, "g", &mut web, "T2", &mut errors).await;
        assert!(web.has_update);
        assert!(errors.is_empty());
    }

    #[tokio::test]
    async fn web_check_prefers_etag_over_body() {
        let url = "https://example.com/proj";
        let mock = MockPages {
            pages: HashMap::from([(
                url.to_string(),
                Ok(ogm_net::Page {
                    etag: Some("\"deadbeef\"".into()),
                    last_modified: None,
                    body: "anything".into(),
                }),
            )]),
        };
        let mut web = web_fixture(None);
        let mut errors = Vec::new();
        check_web_page(&mock, "g", &mut web, "T0", &mut errors).await;
        assert_eq!(web.latest.as_deref(), Some("\"deadbeef\""));
    }

    #[tokio::test]
    async fn web_check_extracts_version_with_regex() {
        let url = "https://example.com/proj";
        let mock = MockPages {
            pages: HashMap::from([(
                url.to_string(),
                Ok(ogm_net::Page {
                    etag: None,
                    last_modified: None,
                    body: "<h1>Download version 2.4.1 for Linux</h1>".into(),
                }),
            )]),
        };
        let mut web = web_fixture(Some("version ([0-9.]+)"));
        let mut errors = Vec::new();
        check_web_page(&mock, "g", &mut web, "T0", &mut errors).await;
        assert_eq!(web.latest.as_deref(), Some("2.4.1"));
        assert!(web.latest_is_version);
        assert!(!web.has_update);
    }

    #[tokio::test]
    async fn web_check_regex_no_match_is_error_and_keeps_prior() {
        let url = "https://example.com/proj";
        let mock = MockPages {
            pages: HashMap::from([(
                url.to_string(),
                Ok(ogm_net::Page {
                    etag: None,
                    last_modified: None,
                    body: "nothing here".into(),
                }),
            )]),
        };
        let mut web = web_fixture(Some("version ([0-9.]+)"));
        web.latest = Some("1.0.0".into());
        web.latest_is_version = true;
        let mut errors = Vec::new();
        check_web_page(&mock, "g", &mut web, "T0", &mut errors).await;
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("regex matched nothing"));
        assert_eq!(web.latest.as_deref(), Some("1.0.0"), "prior kept");
        assert!(
            web.checked_at.is_none(),
            "failed check does not touch checked_at"
        );
    }

    #[tokio::test]
    async fn web_check_fetch_error_keeps_prior_fields() {
        let url = "https://example.com/proj";
        let mock = MockPages {
            pages: HashMap::from([(url.to_string(), Err("boom".into()))]),
        };
        let mut web = web_fixture(None);
        web.latest = Some("fp".into());
        web.has_update = true;
        web.checked_at = Some("T-old".into());
        let mut errors = Vec::new();
        check_web_page(&mock, "g", &mut web, "T0", &mut errors).await;
        assert_eq!(errors.len(), 1);
        assert_eq!(web.latest.as_deref(), Some("fp"));
        assert!(web.has_update);
        assert_eq!(web.checked_at.as_deref(), Some("T-old"));
    }

    #[test]
    fn marker_web_keys_override_catalog() {
        let d = marked(
            "gaming-soh",
            "[Desktop Entry]\nName=SoH\nX-OGM-Managed=true\nX-OGM-WebURL=https://marker.example\nX-OGM-UpdateRegex=v([0-9.]+)\n",
        );
        let mut catalog = catalog_fixture();
        catalog[0].web_url = Some("https://catalog.example".into());
        catalog[0].update_url = Some("https://catalog.example/dl".into());
        let overlay = synthesize_marker_overlay(&[d], &catalog);
        assert_eq!(
            overlay[0].web_url.as_deref(),
            Some("https://marker.example")
        );
        assert_eq!(
            overlay[0].update_url.as_deref(),
            Some("https://catalog.example/dl"),
            "unset marker key falls back to catalog"
        );
        assert_eq!(overlay[0].update_regex.as_deref(), Some("v([0-9.]+)"));
    }
}
