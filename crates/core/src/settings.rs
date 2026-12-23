use crate::sql::format::FormatOptions;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: Theme,
    /// Query results stop after this many rows.
    pub result_limit: usize,
    /// Ask before UPDATE or DELETE without WHERE, and before DROP.
    pub confirm_dangerous: bool,
    pub restore_tabs: bool,
    pub editor_font_size: f32,
    pub csv_semicolon: bool,
    /// The visual editor below the SQL of a table or view.
    pub structure_visual: bool,
    pub format: FormatOptions,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: Theme::System,
            result_limit: 10_000,
            confirm_dangerous: true,
            restore_tabs: true,
            editor_font_size: 14.0,
            csv_semicolon: false,
            structure_visual: true,
            format: FormatOptions::default(),
        }
    }
}

/// A missing or broken file gives the defaults; a broken one is kept next
/// to it as `.bak`.
pub fn load<T: DeserializeOwned + Default>(path: &Path) -> T {
    let Ok(text) = std::fs::read_to_string(path) else { return T::default() };
    toml::from_str(&text).unwrap_or_else(|e| {
        tracing::warn!("{} is invalid, using defaults: {e}", path.display());
        let _ = std::fs::copy(path, path.with_extension("toml.bak"));
        T::default()
    })
}

pub fn save<T: Serialize>(value: &T, path: &Path) -> anyhow::Result<()> {
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, toml::to_string_pretty(value)?)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// The window and its tabs, as they were when DB Manager was closed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedWindow {
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
    pub sidebar: f32,
    pub active: usize,
    pub open_connections: Vec<String>,
    pub tabs: Vec<SavedTab>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SavedTab {
    Rows {
        connection: String,
        table: String,
    },
    Structure {
        connection: String,
        table: String,
    },
    /// An index or a trigger (`trigger`) of a table.
    Part {
        connection: String,
        table: String,
        trigger: bool,
        name: String,
    },
    Query {
        connection: String,
        title: String,
        sql: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::format::Quotes;

    #[test]
    fn roundtrip_and_partial_file() {
        let dir = std::env::temp_dir().join(format!("dbm-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.toml");
        let mut s = Settings { theme: Theme::Dark, ..Default::default() };
        s.format.quotes = Quotes::Keep;
        save(&s, &file).unwrap();
        assert_eq!(load::<Settings>(&file), s);
        std::fs::write(&file, "theme = \"Light\"\n[format]\nmax_width = 80\n").unwrap();
        let s: Settings = load(&file);
        assert_eq!((s.theme, s.format.max_width, s.format.on_brackets), (Theme::Light, 80, true));
        std::fs::write(&file, "theme = 42").unwrap();
        assert_eq!(load::<Settings>(&file), Settings::default());
        let w = SavedWindow {
            tabs: vec![SavedTab::Query { connection: "a".into(), title: "Q".into(), sql: "SELECT '\n\t\"'".into() }],
            ..Default::default()
        };
        save(&w, &file).unwrap();
        assert_eq!(load::<SavedWindow>(&file), w);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
