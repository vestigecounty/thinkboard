//! Where themes come from: the ones compiled in, and the ones on disk.
//!
//! A theme is named, not pathed. `config.theme` holds a name, and it resolves
//! against the user's own directory first so a bundled theme can be replaced by
//! editing a copy of it rather than by forking the app.

use std::path::PathBuf;

use thinkboard_core::theme::ThemeFile;

/// The themes compiled into the binary, as `(name, json)`.
///
/// These are base16 palettes reimplemented in our own format — sixteen colours
/// each, which is how their authors publish them. They cost about 600 bytes
/// apiece, so the whole set is smaller than one icon. Attribution lives in each
/// file's `author` and `license`.
const BUILT_IN: &[(&str, &str)] = &[
    ("ThinkBoard Dark", include_str!("../themes/thinkboard-dark.json")),
    ("Solarized Dark", include_str!("../themes/solarized-dark.json")),
    ("Nord", include_str!("../themes/nord.json")),
    ("Dracula", include_str!("../themes/dracula.json")),
    ("Gruvbox Dark", include_str!("../themes/gruvbox-dark.json")),
    ("Tokyo Night", include_str!("../themes/tokyo-night.json")),
    ("Catppuccin Mocha", include_str!("../themes/catppuccin-mocha.json")),
    ("One Dark", include_str!("../themes/one-dark.json")),
    ("Rosé Pine", include_str!("../themes/rose-pine.json")),
    ("Monokai", include_str!("../themes/monokai.json")),
];

/// What a theme installed in the vault is called in `config.theme`: its
/// folder's name, after this — `vault:Minimal` — so one can't be taken for a
/// theme of ours of the same name. Kept by name like ours, and not as
/// `theme_css`: that's where the vault's *active* theme is adopted
/// (`Config::adopt_vault_theme`), which would take a stylesheet from
/// `.obsidian/themes` for its own and put Obsidian's back on the next launch.
pub(super) const VAULT_PREFIX: &str = "vault:";

/// The vault theme `name` names, if it names one.
pub(super) fn vault_theme(name: &str) -> Option<&str> {
    name.trim().strip_prefix(VAULT_PREFIX)
}

/// A theme's name as a person reads it: a vault theme's, less the prefix.
pub(super) fn display_name(name: &str) -> &str {
    vault_theme(name).unwrap_or(name.trim())
}

/// Where a user's own themes live, beside their config.
pub(super) fn user_dir() -> Option<PathBuf> {
    crate::config::config_dir().map(|dir| dir.join("themes"))
}

/// Every theme available, user files first so one of theirs shadows a bundled
/// theme of the same name.
///
/// Unreadable or malformed files are skipped with a warning rather than
/// failing the list — one bad file in the directory shouldn't cost you the
/// other nine.
pub(super) fn all() -> Vec<ThemeFile> {
    let mut themes: Vec<ThemeFile> = Vec::new();
    let mut seen: Vec<String> = Vec::new();

    if let Some(dir) = user_dir()
        && let Ok(entries) = std::fs::read_dir(&dir)
    {
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        // Directory order is arbitrary; the picker should be stable.
        files.sort();
        for path in files {
            match std::fs::read_to_string(&path).map_err(|e| e.to_string()).and_then(|json| ThemeFile::parse(&json)) {
                Ok(theme) => {
                    seen.push(theme.name.clone());
                    themes.push(theme);
                }
                Err(error) => eprintln!("theme: skipping {} ({error})", path.display()),
            }
        }
    }

    for (name, json) in BUILT_IN {
        if seen.iter().any(|s| s == name) {
            continue;
        }
        match ThemeFile::parse(json) {
            Ok(theme) => themes.push(theme),
            // A bundled theme that doesn't parse is a build-time mistake, and
            // there's a test below that catches it.
            Err(error) => eprintln!("theme: built-in {name} is broken ({error})"),
        }
    }
    themes
}

/// The theme called `name`, or `None` if there isn't one.
pub(super) fn find(name: &str) -> Option<ThemeFile> {
    all().into_iter().find(|theme| theme.name == name)
}

/// The colours to draw with, given the config.
///
/// A named theme wins; failing that the Obsidian stylesheet, which is what a
/// vault's own theme still feeds. `None` means neither applied and the built-in
/// default stands.
pub(super) fn resolve(config: &crate::config::Config) -> Option<crate::theme::Theme> {
    let name = config.theme.trim();
    // A vault's is a stylesheet, which `resolve_base` reads.
    if name.is_empty() || vault_theme(name).is_some() {
        return None;
    }
    let Some(file) = find(name) else {
        eprintln!("theme: no theme called \"{name}\" — using the default");
        return None;
    };
    let mut theme = crate::theme::Theme::default();
    theme.apply_resolved(&file.resolve());
    Some(theme)
}

/// The theme the config asks for, with the faces a stylesheet embeds — and
/// *before* [`crate::theme::Theme::use_font`], so this is also the theme's own
/// idea of its font, which is what lets the font picker offer a way back to it.
///
/// **The one place that resolution order lives.** It was written out three
/// times — the startup font pass, `App::new`, and the live swap — and those
/// have to agree, or a theme looks one way when you pick it and another after
/// a relaunch. Callers pair it with `use_font`, which is the only step this
/// deliberately leaves out.
pub(super) fn resolve_base(
    config: &crate::config::Config,
) -> (crate::theme::Theme, Vec<Vec<u8>>) {
    // A theme installed in the vault, named: its stylesheet, as the vault's
    // active one is read. One no longer there falls back as a name we have
    // no theme for does.
    if let Some(name) = vault_theme(&config.theme) {
        let css = vault_theme_css(config, name).and_then(|path| std::fs::read_to_string(path).ok());
        match css {
            Some(css) => return from_stylesheet(&css),
            None => eprintln!("theme: no theme called \"{name}\" in the vault — using the next one"),
        }
    }
    if let Some(theme) = resolve(config) {
        // A named theme has no embedded faces — it names families, and finding
        // them is the font database's job.
        return (theme, Vec::new());
    }
    let css = config
        .theme_css
        .as_deref()
        .and_then(|path| match std::fs::read_to_string(path) {
            Ok(css) => Some(css),
            Err(error) => {
                eprintln!("theme: could not read {path} ({error})");
                None
            }
        });
    // No theme (or an unreadable one): the built-in palette.
    let Some(css) = css else {
        return (crate::theme::Theme::default(), Vec::new());
    };
    from_stylesheet(&css)
}

/// The stylesheet of the theme `name` installed in the configured vault.
pub(super) fn vault_theme_css(config: &crate::config::Config, name: &str) -> Option<PathBuf> {
    let vault = config.vault.trim();
    (!vault.is_empty()).then(|| thinkboard_core::vault::installed_theme(std::path::Path::new(vault), name)).flatten()
}

/// An Obsidian stylesheet as a theme, with the faces it embeds — the vault's
/// active theme, one picked by hand, one installed in the vault and named.
/// Before [`crate::theme::Theme::use_font`], which reads the font database
/// and so waits until the faces are in it; with no other state, so it can be
/// done off the main thread, as the theme picker reads the vault's.
pub(super) fn from_stylesheet(css: &str) -> (crate::theme::Theme, Vec<Vec<u8>>) {
    let mut theme = crate::theme::Theme::from_css(css);
    let mut fonts = crate::theme::embedded_fonts(css);
    fonts.extend(crate::theme::synth_weight_faces(
        &fonts,
        &[theme.weight_normal, theme.weight_bold],
    ));
    // Point the theme's font names at the embedded files' real family names.
    crate::theme::resolve_embedded_names(&mut theme, &fonts);
    (theme, fonts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_built_in_theme_parses_and_resolves() {
        for (name, json) in BUILT_IN {
            let theme = ThemeFile::parse(json)
                .unwrap_or_else(|error| panic!("built-in {name}: {error}"));
            assert_eq!(&theme.name, name, "the registry name must match the file's");

            // A palette is the whole point of bundling these: sixteen colours
            // in, every role out. If one didn't resolve, the theme would be
            // silently half the built-in default.
            let resolved = theme.resolve();
            for (role, value) in [
                ("background", resolved.background),
                ("card_fill", resolved.card_fill),
                ("text", resolved.text),
                ("text_muted", resolved.text_muted),
                ("accent", resolved.accent),
                ("code", resolved.code),
            ] {
                assert!(value.is_some(), "{name} left {role} unresolved");
            }
            assert!(resolved.headings.is_some(), "{name} has no heading scale");
        }
    }

    #[test]
    fn built_in_themes_are_readable() {
        // The mapping is shared, so a scheme can still land text somewhere hard
        // to read on a card. Better to find that here than on someone's board —
        // and it has already earned its keep: it caught Solarized's inline code
        // at 2.8:1, which is what made the mapping check the slot it picks.
        for (name, json) in BUILT_IN {
            let warnings = ThemeFile::parse(json).unwrap().resolve().contrast_warnings();
            assert!(warnings.is_empty(), "{name} is hard to read: {warnings:?}");
        }
    }

    #[test]
    fn a_tasks_box_reads_in_every_built_in_theme() {
        // Its outline and its fill against the card, as a control's edge
        // should; the tick against the fill, as text.
        use thinkboard_core::theme::{ACCENT_CONTRAST, BODY_CONTRAST, contrast};
        let rgba = |c: iced::Color| thinkboard_core::color::Rgba { r: c.r, g: c.g, b: c.b, a: 1.0 };
        let mut themes = vec![("default".to_owned(), crate::theme::Theme::default())];
        for (name, json) in BUILT_IN {
            let mut theme = crate::theme::Theme::default();
            theme.apply_resolved(&ThemeFile::parse(json).unwrap().resolve());
            themes.push(((*name).to_owned(), theme));
        }
        for (name, theme) in themes {
            let colors = crate::text_raster::task_box_colors(&theme);
            let card = rgba(theme.card_fill);
            assert!(contrast(rgba(colors.border), card) >= ACCENT_CONTRAST, "{name}: the outline");
            assert!(contrast(rgba(colors.fill), card) >= ACCENT_CONTRAST, "{name}: the fill");
            assert!(contrast(rgba(colors.tick), rgba(colors.fill)) >= BODY_CONTRAST, "{name}: the tick");
        }
    }

    #[test]
    fn the_list_is_stable_and_has_no_duplicates() {
        let names: Vec<String> = all().into_iter().map(|t| t.name).collect();
        let mut sorted = names.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len(), "two themes share a name: {names:?}");
        assert!(names.iter().any(|n| n == "ThinkBoard Dark"));
    }
}
