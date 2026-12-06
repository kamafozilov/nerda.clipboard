//! Settings, read once at launch from `config.json` in the app's data folder.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// The global shortcut that opens the shelf, as a Rune chord ("cmd+shift+v").
    pub shortcut: String,
    /// How many unpinned entries the history keeps.
    pub max_items: usize,
    /// How many megabytes of copied images the history keeps; the oldest unpinned go first.
    pub max_image_mb: u64,
    /// Bundle ids whose copies are never recorded.
    pub ignored_apps: Vec<String>,
    /// "glass" (Liquid Glass on macOS 26 and later) or "popover" (frosted vibrancy).
    pub material: String,
    /// Whether the icon shows in the menu bar. Hidden, the shelf's ⋯ menu shows it again.
    pub show_menu_bar_icon: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            shortcut: "cmd+shift+v".to_owned(),
            max_items: 200,
            max_image_mb: 256,
            ignored_apps: vec![
                "com.apple.keychainaccess".to_owned(),
                "com.apple.Passwords".to_owned(),
                "com.1password.1password".to_owned(),
                "com.bitwarden.desktop".to_owned(),
            ],
            material: "glass".to_owned(),
            show_menu_bar_icon: true,
        }
    }
}

/// `~/Library/Application Support/nerda.clipboard`, or `NERDA_CLIPBOARD_DIR` when set: a
/// second history for trying things without touching the real one.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("NERDA_CLIPBOARD_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join("Library/Application Support/nerda.clipboard")
}

/// Reads `dir/config.json`, writing the defaults there when it's missing. A file that doesn't
/// parse is left alone and the defaults are used.
pub fn load(dir: &Path) -> Config {
    let path = dir.join("config.json");
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            eprintln!("nerda-clipboard: {} is not valid, using defaults: {e}", path.display());
            Config::default()
        }),
        Err(_) => {
            let config = Config::default();
            save(dir, &config);
            config
        }
    }
}

/// Changes settings in `dir/config.json` while the app runs. The rest stay as the file has them
/// now, since it may have been edited after launch. A file that doesn't parse is left alone.
pub fn update(dir: &Path, change: impl FnOnce(&mut Config)) -> Result<(), String> {
    let path = dir.join("config.json");
    let mut config = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{} is not valid, so it was left as it is: {e}", path.display()))?,
        Err(_) => Config::default(),
    };
    change(&mut config);
    save(dir, &config);
    Ok(())
}

/// Writes `dir/config.json`.
fn save(dir: &Path, config: &Config) {
    if std::fs::create_dir_all(dir).is_ok()
        && let Ok(text) = serde_json::to_string_pretty(config)
        && let Err(e) = std::fs::write(dir.join("config.json"), text + "\n")
    {
        eprintln!("nerda-clipboard: can't save settings: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::TempDir;

    #[test]
    fn missing_fields_take_their_defaults() {
        let config: Config = serde_json::from_str(r#"{"shortcut": "alt+space"}"#).unwrap();
        assert_eq!(config.shortcut, "alt+space");
        assert_eq!(config.max_items, 200);
        assert_eq!(config.max_image_mb, 256);
        assert_eq!(config.material, "glass");
        assert!(config.show_menu_bar_icon);
    }

    #[test]
    fn settings_files_from_older_versions_still_load() {
        // `menu_bar_icon` was a setting until the icon became fixed.
        let config: Config = serde_json::from_str(r#"{"shortcut": "alt+space", "menu_bar_icon": "scissors"}"#).unwrap();
        assert_eq!(config.shortcut, "alt+space");
    }

    #[test]
    fn hiding_the_menu_bar_icon_keeps_the_settings_edited_since_launch() {
        let dir = TempDir::new("config-update");
        std::fs::create_dir_all(&*dir).unwrap();
        std::fs::write(dir.join("config.json"), r#"{"shortcut": "alt+space", "ignored_apps": ["com.example.vault"]}"#).unwrap();

        update(&dir, |config| config.show_menu_bar_icon = false).unwrap();

        let config = load(&dir);
        assert!(!config.show_menu_bar_icon);
        assert_eq!(config.shortcut, "alt+space");
        assert_eq!(config.ignored_apps, vec!["com.example.vault".to_owned()]);
    }

    #[test]
    fn hiding_the_menu_bar_icon_leaves_a_settings_file_that_does_not_parse_as_it_is() {
        let dir = TempDir::new("config-broken");
        std::fs::create_dir_all(&*dir).unwrap();
        let broken = r#"{"ignored_apps": ["com.example.vault"],"#;
        std::fs::write(dir.join("config.json"), broken).unwrap();

        assert!(update(&dir, |config| config.show_menu_bar_icon = false).is_err());

        assert_eq!(std::fs::read_to_string(dir.join("config.json")).unwrap(), broken);
    }
}
