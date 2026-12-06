use crate::model::{Category, Game};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameFilter {
    pub categories: Vec<Category>,
    pub query: String,
    /// Narrow to games built from their original source. Orthogonal to
    /// `categories`: both apply.
    pub recomp_only: bool,
}

impl GameFilter {
    pub fn matches(&self, game: &Game) -> bool {
        let recomp_ok = !self.recomp_only || game.recomp;
        let category_ok = self.categories.is_empty() || self.categories.contains(&game.category);
        let query = self.query.trim();
        // A launcher is found by what it runs as well as by its own name:
        // searching "Daytona" should surface the arcade hub that hosts it.
        let needle = query.to_lowercase();
        let query_ok = query.is_empty()
            || game.name.to_lowercase().contains(&needle)
            || game
                .includes
                .iter()
                .any(|t| t.to_lowercase().contains(&needle));
        recomp_ok && category_ok && query_ok
    }
}

pub fn filter_games<'a>(games: &'a [Game], filter: &GameFilter) -> Vec<&'a Game> {
    games.iter().filter(|g| filter.matches(g)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Game;

    fn game(id: &str, name: &str, category: Category) -> Game {
        Game {
            id: id.into(),
            name: name.into(),
            category,
            exec: "true".into(),
            icon: "i".into(),
            desktop_id: None,
            custom: false,
            added_at: "2026-01-01T00:00:00Z".into(),
            last_played: None,
            play_count: 0,
            installed_version: None,
            github: None,
            sgdb: None,
            web: None,
            includes: Vec::new(),
            recomp: false,
        }
    }

    fn fixture() -> Vec<Game> {
        vec![
            game("soh", "Ship of Harkinian", Category::Port),
            game("dkc", "Donkey Kong Country Recomp", Category::Recomp),
            game("sorr", "Streets of Rage Remake", Category::Wine),
        ]
    }

    #[test]
    fn query_matches_a_launchers_included_titles() {
        let mut hub = game("sega-racing", "Sega Arcade Racing", Category::Launcher);
        hub.includes = vec!["Daytona USA".into(), "SEGA Rally 3".into()];
        let games = vec![hub];
        let hit = GameFilter {
            query: "daytona".into(),
            ..Default::default()
        };
        assert_eq!(filter_games(&games, &hit).len(), 1);
        let miss = GameFilter {
            query: "outrun".into(),
            ..Default::default()
        };
        assert!(filter_games(&games, &miss).is_empty());
    }

    #[test]
    fn recomp_only_reads_the_flag_not_the_category() {
        // A Proton-shipped recompilation is categorised `wine` but is still a
        // recomp; a hand-written native port is not, whatever its category.
        let mut proton_recomp = game("fm4", "Forza Motorsport 4", Category::Wine);
        proton_recomp.recomp = true;
        let plain_port = game("soh", "Ship of Harkinian", Category::Port);
        let mut native_recomp = game("dk64", "DK64", Category::Recomp);
        native_recomp.recomp = true;
        let games = vec![proton_recomp, plain_port, native_recomp];

        let f = GameFilter {
            recomp_only: true,
            ..Default::default()
        };
        let out = filter_games(&games, &f);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|g| g.recomp));
        // Category `recomp` alone does not qualify an unflagged entry.
        assert!(!out.iter().any(|g| g.id == "soh"));
    }

    #[test]
    fn recomp_only_combines_with_category_and_query() {
        let mut a = game("fm4", "Forza Motorsport 4", Category::Wine);
        a.recomp = true;
        let mut b = game("pgr1", "Project Gotham Racing", Category::Wine);
        b.recomp = true;
        let games = vec![a, b];
        let f = GameFilter {
            categories: vec![Category::Wine],
            query: "forza".into(),
            recomp_only: true,
        };
        assert_eq!(filter_games(&games, &f).len(), 1);
    }

    #[test]
    fn empty_filter_matches_all() {
        let g = fixture();
        assert_eq!(filter_games(&g, &GameFilter::default()).len(), 3);
    }

    #[test]
    fn filters_by_category_subset() {
        let g = fixture();
        let f = GameFilter {
            categories: vec![Category::Port, Category::Wine],
            ..Default::default()
        };
        let out = filter_games(&g, &f);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|g| g.category != Category::Recomp));
    }

    #[test]
    fn filters_by_case_insensitive_substring() {
        let g = fixture();
        let f = GameFilter {
            query: "SHIP".into(),
            ..Default::default()
        };
        let out = filter_games(&g, &f);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "soh");
    }

    #[test]
    fn combines_category_and_query() {
        let g = fixture();
        let f = GameFilter {
            categories: vec![Category::Recomp],
            query: "donkey".into(),
            ..Default::default()
        };
        let out = filter_games(&g, &f);
        assert_eq!(out.len(), 1);
        let f2 = GameFilter {
            categories: vec![Category::Port],
            query: "donkey".into(),
            ..Default::default()
        };
        assert!(filter_games(&g, &f2).is_empty());
    }
}
