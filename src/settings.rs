// User settings, kept in a small GLib key file:
// ~/.config/kommander/settings.ini (follows $XDG_CONFIG_HOME).
// SPDX-License-Identifier: GPL-3.0-or-later
//
// To add a setting: add a field to `Settings` and its default, then one line
// each in `from_key_file` and `to_key_file`. A missing, unreadable or broken
// file (or an unknown value) silently falls back to the defaults.

use std::path::PathBuf;

use gtk::glib;

const GROUP: &str = "Kommander";

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum IconSize {
    #[default]
    Normal,
    Small,
}

impl IconSize {
    pub fn as_str(self) -> &'static str {
        match self {
            IconSize::Normal => "normal",
            IconSize::Small => "small",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "normal" => Some(IconSize::Normal),
            "small" => Some(IconSize::Small),
            _ => None,
        }
    }
}

/// The column a panel is sorted by.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SortColumn {
    #[default]
    Name,
    Size,
    Modified,
}

impl SortColumn {
    pub fn as_str(self) -> &'static str {
        match self {
            SortColumn::Name => "name",
            SortColumn::Size => "size",
            SortColumn::Modified => "modified",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "name" => Some(SortColumn::Name),
            "size" => Some(SortColumn::Size),
            "modified" => Some(SortColumn::Modified),
            _ => None,
        }
    }
}

/// How one panel is sorted.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Sort {
    pub column: SortColumn,
    pub descending: bool,
}

/// The app's look (Preferences): plain GNOME, GNOME shapes in the Omarchy
/// theme's colours, or Omarchy's own app style (square, monospace, no top
/// bar; theme.rs and data/omarchy.css), or "Commander": the Omarchy shapes
/// in Norton Commander's colours (data/commander.css). Both Omarchy looks
/// follow the desktop theme live; without one they fall back to GNOME
/// (theme.rs). Commander has fixed colours and needs no theme.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Look {
    Gnome,
    #[default]
    OmarchyColours,
    Omarchy,
    Commander,
}

impl Look {
    pub fn as_str(self) -> &'static str {
        match self {
            Look::Gnome => "gnome",
            Look::OmarchyColours => "omarchy-colours",
            Look::Omarchy => "omarchy",
            Look::Commander => "commander",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "gnome" => Some(Look::Gnome),
            "omarchy-colours" => Some(Look::OmarchyColours),
            "omarchy" => Some(Look::Omarchy),
            "commander" => Some(Look::Commander),
            _ => None,
        }
    }

    /// The old `colours=` key (before there were three looks):
    /// "omarchy" meant the theme's colours on GNOME shapes.
    fn parse_old_colours(value: &str) -> Option<Self> {
        match value {
            "omarchy" => Some(Look::OmarchyColours),
            "gnome" => Some(Look::Gnome),
            _ => None,
        }
    }
}

/// The window's size when not maximised, and whether it was maximised.
/// (Not its position: Wayland does not let apps place their windows.)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WindowSize {
    pub width: i32,
    pub height: i32,
    pub maximized: bool,
}

impl Default for WindowSize {
    fn default() -> Self {
        WindowSize { width: 1200, height: 760, maximized: false }
    }
}

impl WindowSize {
    /// Sizes outside these are taken for mistakes (a hand-edited file, a
    /// window squeezed to nothing) and replaced by the default.
    const WIDTHS: std::ops::RangeInclusive<i32> = 480..=16384;
    const HEIGHTS: std::ops::RangeInclusive<i32> = 320..=16384;

    /// `width` and `height` if they are sensible, each otherwise the default.
    pub fn checked(width: i32, height: i32, maximized: bool) -> Self {
        let defaults = WindowSize::default();
        WindowSize {
            width: if Self::WIDTHS.contains(&width) { width } else { defaults.width },
            height: if Self::HEIGHTS.contains(&height) { height } else { defaults.height },
            maximized,
        }
    }
}

/// Key prefixes of the two panels' own settings ("left-folder" and so on).
const PANEL_KEYS: [&str; 2] = ["left", "right"];

/// The left panel's share of the width both panels have (split.rs), when
/// the divider between them has been dragged. Outside these, a mistake:
/// half and half.
fn checked_split(split: f64) -> f64 {
    if (0.05..=0.95).contains(&split) { split } else { 0.5 }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub icon_size: IconSize,
    pub show_hidden: bool,
    pub sort: [Sort; 2],
    /// The folder (as a URI) each panel showed last; None means home.
    pub folders: [Option<String>; 2],
    /// F3 opens GNOME's previewer window instead of the opposite panel.
    pub preview_in_window: bool,
    /// The favourites sidebar (F1) is shown.
    pub show_favourites: bool,
    pub look: Look,
    /// The window's backgrounds are slightly see-through.
    pub translucent: bool,
    pub window: WindowSize,
    /// Server addresses recently connected to with Connect to Server,
    /// newest first (see network.rs).
    pub recent_servers: Vec<String>,
    /// Where the divider between the panels is, as the left panel's share.
    pub panel_split: f64,
    /// Only the active panel is shown (Ctrl+1; Ctrl+2 shows both).
    pub single_panel: bool,
    /// The panel that was active last (0 left, 1 right).
    pub active_panel: usize,
    /// The command F4 opens files with ("subl --new-window"); empty means
    /// the system's text editor (see editor.rs).
    pub editor_command: String,
    /// On Hyprland, the editor's new window floats in the middle.
    pub editor_floats: bool,
    /// The quick folder as a URI, whose latest files the stack shows (see
    /// stack.rs); None means the Downloads folder.
    pub quick_folder: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            icon_size: IconSize::default(),
            show_hidden: false,
            sort: Default::default(),
            folders: Default::default(),
            preview_in_window: false,
            show_favourites: false,
            look: Look::default(),
            translucent: false,
            window: WindowSize::default(),
            recent_servers: Vec::new(),
            panel_split: 0.5,
            single_panel: false,
            active_panel: 0,
            editor_command: String::new(),
            editor_floats: true,
            quick_folder: None,
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        let file = glib::KeyFile::new();
        if file
            .load_from_file(path(), glib::KeyFileFlags::NONE)
            .is_err()
        {
            return Settings::default();
        }
        Settings::from_key_file(&file)
    }

    /// Writes the settings; failures only go to the error log (and stderr).
    pub fn save(&self) {
        let file = self.to_key_file();
        let path = path();
        let result = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .map_err(|e| e.to_string())
            .and_then(|_| file.save_to_file(&path).map_err(|e| e.to_string()));
        if let Err(error) = result {
            use crate::dialogs::{self, label};
            use crate::report::{self, ErrorText, Problem};
            report::record(
                &Problem::new(dialogs::SETTINGS_NOT_SAVED, dialogs::attempt::SAVE_SETTINGS)
                    .fact(label::FILE, &path.display().to_string())
                    .error_text(ErrorText::plain(&error)),
            );
        }
    }

    fn from_key_file(file: &glib::KeyFile) -> Self {
        let defaults = Settings::default();
        let string = |key: &str| file.string(GROUP, key).ok().map(String::from);
        let boolean = |key: &str| file.boolean(GROUP, key).ok();
        let integer = |key: &str| file.integer(GROUP, key).ok();

        let sort = PANEL_KEYS.map(|panel| Sort {
            column: string(&format!("{panel}-sort"))
                .and_then(|v| SortColumn::parse(&v))
                .unwrap_or_default(),
            descending: boolean(&format!("{panel}-sort-descending")).unwrap_or(false),
        });
        let folders = PANEL_KEYS
            .map(|panel| string(&format!("{panel}-folder")).filter(|uri| !uri.is_empty()));

        Settings {
            icon_size: string("icon-size")
                .and_then(|v| IconSize::parse(&v))
                .unwrap_or(defaults.icon_size),
            show_hidden: boolean("show-hidden").unwrap_or(defaults.show_hidden),
            sort,
            folders,
            preview_in_window: boolean("preview-in-window")
                .unwrap_or(defaults.preview_in_window),
            show_favourites: boolean("show-favourites").unwrap_or(defaults.show_favourites),
            // Files from before the three looks only have `colours=`.
            look: string("look")
                .and_then(|v| Look::parse(&v))
                .or_else(|| string("colours").and_then(|v| Look::parse_old_colours(&v)))
                .unwrap_or(defaults.look),
            translucent: boolean("translucent-window").unwrap_or(defaults.translucent),
            window: WindowSize::checked(
                integer("window-width").unwrap_or(0),
                integer("window-height").unwrap_or(0),
                boolean("window-maximized").unwrap_or(false),
            ),
            recent_servers: file
                .string_list(GROUP, "recent-servers")
                .map(|list| {
                    list.iter().map(|uri| uri.to_gstr().to_string()).filter(|uri| !uri.is_empty()).collect()
                })
                .unwrap_or_default(),
            panel_split: checked_split(file.double(GROUP, "panel-split").unwrap_or(defaults.panel_split)),
            single_panel: boolean("single-panel").unwrap_or(defaults.single_panel),
            active_panel: string("active-panel")
                .and_then(|v| PANEL_KEYS.iter().position(|panel| *panel == v))
                .unwrap_or(defaults.active_panel),
            editor_command: string("editor-command").map(|v| v.trim().to_string()).unwrap_or_default(),
            editor_floats: boolean("editor-floats").unwrap_or(defaults.editor_floats),
            quick_folder: string("quick-folder").filter(|uri| !uri.is_empty()),
        }
    }

    fn to_key_file(&self) -> glib::KeyFile {
        let file = glib::KeyFile::new();
        file.set_string(GROUP, "icon-size", self.icon_size.as_str());
        file.set_boolean(GROUP, "show-hidden", self.show_hidden);
        file.set_boolean(GROUP, "preview-in-window", self.preview_in_window);
        file.set_boolean(GROUP, "show-favourites", self.show_favourites);
        file.set_string(GROUP, "look", self.look.as_str());
        file.set_boolean(GROUP, "translucent-window", self.translucent);
        file.set_integer(GROUP, "window-width", self.window.width);
        file.set_integer(GROUP, "window-height", self.window.height);
        file.set_boolean(GROUP, "window-maximized", self.window.maximized);
        // Three decimals are plenty (set_double would write 0.29999999999999999).
        file.set_string(GROUP, "panel-split", &format!("{:.3}", self.panel_split));
        file.set_boolean(GROUP, "single-panel", self.single_panel);
        file.set_string(GROUP, "active-panel", PANEL_KEYS[self.active_panel.min(1)]);
        file.set_string(GROUP, "editor-command", &self.editor_command);
        file.set_boolean(GROUP, "editor-floats", self.editor_floats);
        if let Some(uri) = &self.quick_folder {
            file.set_string(GROUP, "quick-folder", uri);
        }
        if !self.recent_servers.is_empty() {
            file.set_value(GROUP, "recent-servers", &string_list_value(&self.recent_servers));
        }
        for (i, panel) in PANEL_KEYS.iter().enumerate() {
            let sort = self.sort[i];
            file.set_string(GROUP, &format!("{panel}-sort"), sort.column.as_str());
            file.set_boolean(GROUP, &format!("{panel}-sort-descending"), sort.descending);
            if let Some(uri) = &self.folders[i] {
                file.set_string(GROUP, &format!("{panel}-folder"), uri);
            }
        }
        file
    }
}

/// `items` as a key file list value ("a;b;"), escaped as GLib's own
/// g_key_file_set_string_list does (its Rust binding is missing), so that
/// `KeyFile::string_list` reads them back unchanged.
fn string_list_value(items: &[String]) -> String {
    let mut value = String::new();
    for item in items {
        for (i, c) in item.chars().enumerate() {
            match c {
                ' ' if i == 0 => value.push_str("\\s"),
                '\\' => value.push_str("\\\\"),
                ';' => value.push_str("\\;"),
                '\n' => value.push_str("\\n"),
                '\t' => value.push_str("\\t"),
                '\r' => value.push_str("\\r"),
                c => value.push(c),
            }
        }
        value.push(';');
    }
    value
}

fn path() -> PathBuf {
    glib::user_config_dir().join("kommander").join("settings.ini")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let settings = Settings {
            icon_size: IconSize::Small,
            show_hidden: true,
            sort: [
                Sort {
                    column: SortColumn::Size,
                    descending: true,
                },
                Sort {
                    column: SortColumn::Modified,
                    descending: false,
                },
            ],
            folders: [Some("file:///tmp/a%20b".into()), None],
            preview_in_window: true,
            show_favourites: true,
            look: Look::Omarchy,
            translucent: true,
            window: WindowSize { width: 1600, height: 900, maximized: true },
            // A ";" (the list separator), "\", spaces and accents must survive too.
            recent_servers: vec![
                "smb://nas/music".into(),
                "sftp://user@pi/home/a;b c".into(),
                r"smb://nas/a\b".into(),
                " ftp://ö/".into(),
                "dav://server/".into(),
            ],
            panel_split: 0.3,
            single_panel: true,
            active_panel: 1,
            // Quotes, a "%f" and a ";" must survive.
            editor_command: r#"'/opt/My Editor/run' --new-window "%f"; x"#.into(),
            editor_floats: false,
            quick_folder: Some("file:///home/a/My%20Downloads".into()),
        };
        let text = settings.to_key_file().to_data();
        let file = glib::KeyFile::new();
        file.load_from_data(&text, glib::KeyFileFlags::NONE).unwrap();
        assert_eq!(Settings::from_key_file(&file), settings);
    }

    #[test]
    fn broken_values_fall_back_to_defaults() {
        let file = glib::KeyFile::new();
        file.load_from_data(
            "[Kommander]\nicon-size=huge\nshow-hidden=maybe\nleft-sort=colour\nshow-favourites=2\n\
             look=purple\ncolours=pink\ntranslucent-window=yes\nwindow-width=wide\nwindow-height=-5\n\
             window-maximized=very\npanel-split=wide\nsingle-panel=one\nactive-panel=middle\n\
             editor-floats=sometimes\nquick-folder=\n",
            glib::KeyFileFlags::NONE,
        )
        .unwrap();
        assert_eq!(Settings::from_key_file(&file), Settings::default());
    }

    #[test]
    fn every_look_survives_a_round_trip() {
        for look in [Look::Gnome, Look::OmarchyColours, Look::Omarchy, Look::Commander] {
            let settings = Settings { look, ..Settings::default() };
            let file = glib::KeyFile::new();
            file.load_from_data(&settings.to_key_file().to_data(), glib::KeyFileFlags::NONE).unwrap();
            assert_eq!(Settings::from_key_file(&file).look, look);
        }
        assert_eq!(Settings::default().look, Look::OmarchyColours);
        assert_eq!(Look::Commander.as_str(), "commander");
    }

    #[test]
    fn old_colours_key_still_counts() {
        let look = |text: &str| {
            let file = glib::KeyFile::new();
            file.load_from_data(text, glib::KeyFileFlags::NONE).unwrap();
            Settings::from_key_file(&file).look
        };
        assert_eq!(look("[Kommander]\ncolours=gnome\n"), Look::Gnome);
        assert_eq!(look("[Kommander]\ncolours=omarchy\n"), Look::OmarchyColours);
        // The new key wins; a broken new value falls back to the old key.
        assert_eq!(look("[Kommander]\ncolours=gnome\nlook=omarchy\n"), Look::Omarchy);
        assert_eq!(look("[Kommander]\ncolours=gnome\nlook=shiny\n"), Look::Gnome);
    }

    #[test]
    fn absurd_window_sizes_fall_back_one_by_one() {
        assert_eq!(WindowSize::checked(0, 0, false), WindowSize::default());
        assert_eq!(WindowSize::checked(100_000, 600, true), WindowSize { width: 1200, height: 600, maximized: true });
        assert_eq!(WindowSize::checked(800, 10, false), WindowSize { width: 800, height: 760, maximized: false });
        let file = glib::KeyFile::new();
        file.load_from_data("[Kommander]\nwindow-width=900\n", glib::KeyFileFlags::NONE).unwrap();
        let window = Settings::from_key_file(&file).window;
        assert_eq!((window.width, window.height, window.maximized), (900, 760, false));
    }

    #[test]
    fn panel_split_out_of_range_is_half_and_half() {
        let split = |text: &str| {
            let file = glib::KeyFile::new();
            file.load_from_data(text, glib::KeyFileFlags::NONE).unwrap();
            Settings::from_key_file(&file).panel_split
        };
        assert_eq!(split("[Kommander]\n"), 0.5);
        assert_eq!(split("[Kommander]\npanel-split=0.7\n"), 0.7);
        assert_eq!(split("[Kommander]\npanel-split=1.5\n"), 0.5);
        assert_eq!(split("[Kommander]\npanel-split=-0.2\n"), 0.5);
        assert_eq!(split("[Kommander]\npanel-split=nan\n"), 0.5);
    }
}
