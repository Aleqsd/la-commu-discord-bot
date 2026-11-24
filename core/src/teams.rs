//! Team classification (`utils.sanitize_team`, spec §9.4).

/// The canonical teams in configuration order, each with its aliases (after `lower()` and the
/// space-to-underscore replacement).
pub const TEAM_ALIASES: [(&str, &[&str]); 4] = [
    (
        "art",
        &["art", "aart", "visual_art", "artistic", "concept_art"],
    ),
    (
        "game_design",
        &[
            "game_design",
            "design",
            "gameplay_design",
            "level_design",
            "systems_design",
        ],
    ),
    (
        "dev",
        &[
            "dev",
            "development",
            "programming",
            "engineering",
            "code",
            "software",
        ],
    ),
    (
        "others",
        &[
            "others",
            "qa",
            "production",
            "producer",
            "biz",
            "marketing",
            "community",
            "support",
        ],
    ),
];

/// `sanitize_team(team)`: one of the four canonical teams; `others` for an empty or unknown team
/// (no strip: `"  art  "` gives `others`, Q4 keeps extra configured teams unreachable).
pub fn sanitize_team(team: &str) -> &'static str {
    if team.is_empty() {
        return "others";
    }
    let normalized = crate::pystr::lower(team).replace(' ', "_");
    for (canonical, aliases) in TEAM_ALIASES {
        if normalized == canonical || aliases.contains(&normalized.as_str()) {
            return canonical;
        }
    }
    "others"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utl_03() {
        assert_eq!(sanitize_team("Game Design"), "game_design");
        assert_eq!(sanitize_team(""), "others");
        assert_eq!(sanitize_team("AArt"), "art");
        assert_eq!(sanitize_team("game-design"), "others");
        assert_eq!(sanitize_team("  art  "), "others");
        assert_eq!(sanitize_team("3"), "others");
    }
}
