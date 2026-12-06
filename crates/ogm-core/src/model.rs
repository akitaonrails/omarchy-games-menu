use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    Port,
    Decomp,
    Recomp,
    Fangame,
    Wine,
    Arcade,
    /// A single game that runs through an emulator or an emulator-derived
    /// runtime. The game, not the emulator — `Emulator` is the application.
    Emulated,
    /// A hub that fronts several games behind one entry (an arcade series,
    /// a multi-title Proton launcher). `includes` lists what it covers.
    Launcher,
    Emulator,
    Tool,
    Custom,
}

impl Category {
    pub fn as_str(&self) -> &'static str {
        match self {
            Category::Port => "port",
            Category::Decomp => "decomp",
            Category::Recomp => "recomp",
            Category::Fangame => "fangame",
            Category::Wine => "wine",
            Category::Arcade => "arcade",
            Category::Emulated => "emulated",
            Category::Launcher => "launcher",
            Category::Emulator => "emulator",
            Category::Tool => "tool",
            Category::Custom => "custom",
        }
    }

    pub fn from_name(s: &str) -> Option<Category> {
        Some(match s.trim().to_lowercase().as_str() {
            "port" => Category::Port,
            "decomp" => Category::Decomp,
            "recomp" => Category::Recomp,
            "fangame" => Category::Fangame,
            "wine" => Category::Wine,
            "arcade" => Category::Arcade,
            "emulated" => Category::Emulated,
            "launcher" => Category::Launcher,
            "emulator" => Category::Emulator,
            "tool" => Category::Tool,
            "custom" => Category::Custom,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GithubInfo {
    pub repo: String,
    #[serde(default)]
    pub latest_tag: Option<String>,
    #[serde(default)]
    pub latest_url: Option<String>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub checked_at: Option<String>,
    #[serde(default)]
    pub has_update: bool,
}

impl GithubInfo {
    pub fn unchecked(repo: impl Into<String>) -> Self {
        GithubInfo {
            repo: repo.into(),
            latest_tag: None,
            latest_url: None,
            published_at: None,
            checked_at: None,
            has_update: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SgdbInfo {
    pub id: u64,
    #[serde(default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub cover: Option<String>,
    #[serde(default)]
    pub hero: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebInfo {
    #[serde(default)]
    pub url: Option<String>,
    pub update_url: String,
    #[serde(default)]
    pub regex: Option<String>,
    #[serde(default)]
    pub latest: Option<String>,
    #[serde(default)]
    pub latest_is_version: bool,
    #[serde(default)]
    pub checked_at: Option<String>,
    #[serde(default)]
    pub has_update: bool,
}

impl WebInfo {
    /// Skeleton from catalog/marker metadata; `update_url` falls back to
    /// `url`. None when no pollable URL is known.
    pub fn new(
        url: Option<String>,
        update_url: Option<String>,
        regex: Option<String>,
    ) -> Option<Self> {
        let effective = update_url.or_else(|| url.clone())?;
        Some(WebInfo {
            url,
            update_url: effective,
            regex,
            latest: None,
            latest_is_version: false,
            checked_at: None,
            has_update: false,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Game {
    pub id: String,
    pub name: String,
    pub category: Category,
    pub exec: String,
    pub icon: String,
    pub desktop_id: Option<String>,
    pub custom: bool,
    pub added_at: String,
    #[serde(default)]
    pub last_played: Option<String>,
    #[serde(default)]
    pub play_count: u64,
    #[serde(default)]
    pub installed_version: Option<String>,
    #[serde(default)]
    pub github: Option<GithubInfo>,
    #[serde(default)]
    pub sgdb: Option<SgdbInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web: Option<WebInfo>,
    /// Titles a `Launcher` entry fronts; empty for everything else. Search
    /// matches these, so "Daytona" finds the arcade hub that runs it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub includes: Vec<String>,
    /// Built from the original game's own code — a recompilation or a
    /// decompilation. Deliberately not the same as `category == Recomp`:
    /// a recomp shipped behind Proton is categorised `wine` but still flagged
    /// here, so the filter reads the flag and never infers from the category.
    #[serde(default, skip_serializing_if = "is_false")]
    pub recomp: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomGame {
    pub id: String,
    pub name: String,
    pub exec: String,
    #[serde(default = "default_custom_category")]
    pub category: Category,
    #[serde(default)]
    pub github: Option<String>,
    #[serde(default)]
    pub sgdb_query: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub web_url: Option<String>,
    #[serde(default)]
    pub update_url: Option<String>,
    #[serde(default)]
    pub update_regex: Option<String>,
}

fn default_custom_category() -> Category {
    Category::Custom
}

pub const DEFAULT_ICON: &str = "applications-games";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_and_emulated_round_trip() {
        for c in [Category::Launcher, Category::Emulated] {
            assert_eq!(Category::from_name(c.as_str()), Some(c));
        }
        assert_eq!(Category::from_name("LAUNCHER"), Some(Category::Launcher));
        // The emulator application and an emulated game stay distinct.
        assert_ne!(
            Category::from_name("emulated"),
            Category::from_name("emulator")
        );
    }

    #[test]
    fn category_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&Category::Fangame).unwrap(),
            "\"fangame\""
        );
        let c: Category = serde_json::from_str("\"recomp\"").unwrap();
        assert_eq!(c, Category::Recomp);
    }

    #[test]
    fn game_schema_matches_contract() {
        let game = Game {
            id: "ship-of-harkinian".into(),
            name: "Zelda: Ocarina of Time - Ship of Harkinian".into(),
            category: Category::Port,
            exec: "/usr/bin/distrobox-enter -n gaming -- soh".into(),
            icon: "applications-games".into(),
            desktop_id: Some("gaming-ship-of-harkinian".into()),
            custom: false,
            added_at: "2026-09-13T12:00:00Z".into(),
            last_played: None,
            play_count: 0,
            installed_version: None,
            github: Some(GithubInfo {
                repo: "HarbourMasters/Shipwright".into(),
                latest_tag: Some("9.1.2".into()),
                latest_url: Some("https://github.com/x/releases/tag/9.1.2".into()),
                published_at: Some("2026-09-01T00:00:00Z".into()),
                checked_at: Some("2026-09-13T12:00:00Z".into()),
                has_update: false,
            }),
            sgdb: Some(SgdbInfo {
                id: 5234567,
                release_date: Some("1998-11-23".into()),
                cover: Some("/home/u/.cache/ogm/covers/ship-of-harkinian.jpg".into()),
                hero: None,
            }),
            web: Some(WebInfo {
                url: Some("https://example.com/soh".into()),
                update_url: "https://example.com/soh/releases".into(),
                regex: Some("version ([0-9.]+)".into()),
                latest: Some("9.1.2".into()),
                latest_is_version: true,
                checked_at: Some("2026-09-13T12:00:00Z".into()),
                has_update: false,
            }),
            includes: Vec::new(),
            recomp: false,
        };
        let v: serde_json::Value = serde_json::to_value(&game).unwrap();
        assert_eq!(v["category"], "port");
        // Absent, not an empty array: QML reads this as a missing key and
        // every pre-launcher entry keeps the exact shape it had before.
        assert!(v.get("includes").is_none());
        assert!(v.get("recomp").is_none(), "false is omitted, not written");
        assert_eq!(v["custom"], false);
        assert_eq!(v["play_count"], 0);
        assert_eq!(v["last_played"], serde_json::Value::Null);
        assert_eq!(v["github"]["repo"], "HarbourMasters/Shipwright");
        assert_eq!(v["github"]["has_update"], false);
        assert_eq!(v["sgdb"]["id"], 5234567);
        assert_eq!(v["sgdb"]["hero"], serde_json::Value::Null);
        assert_eq!(v["web"]["update_url"], "https://example.com/soh/releases");
        assert_eq!(v["web"]["latest_is_version"], true);
        let back: Game = serde_json::from_value(v).unwrap();
        assert_eq!(back, game);
    }

    #[test]
    fn absent_web_is_omitted_from_json() {
        let json = r#"{
            "id":"x","name":"X","category":"custom","exec":"true",
            "icon":"applications-games","desktop_id":null,"custom":true,
            "added_at":"2026-01-01T00:00:00Z","last_played":null,
            "installed_version":null,"github":null,"sgdb":null
        }"#;
        let g: Game = serde_json::from_str(json).unwrap();
        assert!(g.web.is_none());
        let out = serde_json::to_value(&g).unwrap();
        assert!(out.get("web").is_none(), "web omitted when None: {out}");
    }

    #[test]
    fn optional_blocks_round_trip_as_null() {
        let json = r#"{
            "id":"x","name":"X","category":"custom","exec":"true",
            "icon":"applications-games","desktop_id":null,"custom":true,
            "added_at":"2026-01-01T00:00:00Z","last_played":null,
            "installed_version":null,"github":null,"sgdb":null
        }"#;
        let g: Game = serde_json::from_str(json).unwrap();
        assert!(g.github.is_none() && g.sgdb.is_none() && g.desktop_id.is_none());
        assert_eq!(g.play_count, 0, "old state files default play_count to 0");
        let round: Game = serde_json::from_str(&serde_json::to_string(&g).unwrap()).unwrap();
        assert_eq!(round, g);
    }
}
