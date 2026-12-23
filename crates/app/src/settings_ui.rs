//! The settings page.

use crate::state::*;
use crate::*;
use dbm_core::DbKind;
use dbm_core::settings::{Settings, Theme};
use dbm_core::sql::format::*;

/// Shown next to the format settings.
const EXAMPLE: &str = "UPDATE table1 SET column1 = 'value-1', column2 = 'value-2' WHERE id = 5

INSERT INTO table1 (column1, column2) VALUES ('value-1', 'value-2'), ('value-3', 'value-4')

SELECT table1.id, table1.column1, coalesce(table2.column1, 'none') AS other, count(*) FROM table1 \
INNER JOIN table2 ON table2.id = table1.fkid AND table2.active = 1 \
WHERE table1.id IN (2, 4, 6) AND (table2.column2 = 'value' OR table2.column2 IS NULL) \
GROUP BY table1.id ORDER BY table1.column1 DESC LIMIT 10";

pub fn theme_index(t: Theme) -> i32 {
    match t {
        Theme::System => 0,
        Theme::Light => 1,
        Theme::Dark => 2,
    }
}

/// Fills the page from the settings.
pub fn show(a: &App) {
    let ui = a.ui();
    let s = ui.global::<SettingsState>();
    let x = &a.settings;
    s.set_theme(theme_index(x.theme));
    s.set_result_limit(x.result_limit.to_string().into());
    s.set_confirm_dangerous(x.confirm_dangerous);
    s.set_restore_tabs(x.restore_tabs);
    s.set_font_size(x.editor_font_size as i32);
    s.set_csv_semicolon(x.csv_semicolon);
    s.set_data_folder(a.paths.data_dir.display().to_string().into());
    let f = &x.format;
    s.set_indent(f.indent.index());
    s.set_clauses(f.clauses.index());
    s.set_set_own_line(f.set_own_line);
    s.set_columns(f.columns.index());
    s.set_insert_rows(f.insert_rows.index());
    s.set_commas(f.commas.index());
    s.set_joins(f.joins.index());
    s.set_on(f.on.index());
    s.set_on_brackets(f.on_brackets);
    s.set_logic(f.logic.index());
    s.set_arguments(f.arguments.index());
    s.set_max_width(f.max_width as i32);
    s.set_quotes(f.quotes.index());
    s.set_names(f.names.index());
    s.set_keywords(f.keywords.index());
    s.set_functions(f.functions.index());
    s.set_space_operators(f.space_operators);
    s.set_space_commas(f.space_commas);
    s.set_space_brackets(f.space_brackets);
    s.set_blank_lines(f.blank_lines as i32);
    s.set_add_semicolons(f.add_semicolons);
    apply(a);
}

/// Makes the window look like the settings.
fn apply(a: &App) {
    let ui = a.ui();
    ui.invoke_apply_theme(theme_index(a.settings.theme));
    ui.global::<EditorState>().set_font_size(a.settings.editor_font_size);
    let sql = format(EXAMPLE, DbKind::Sqlite, &a.settings.format).unwrap_or_else(|e| e.to_string());
    let (lines, columns) = code::view(&sql, DbKind::Sqlite);
    let s = ui.global::<SettingsState>();
    s.set_preview(lines);
    s.set_preview_columns(columns);
}

/// Takes over what was changed on the page.
pub fn changed(a: &mut App) {
    let ui = a.ui();
    let s = ui.global::<SettingsState>();
    let limit = s.get_result_limit().trim().parse().ok().filter(|n| *n > 0);
    a.settings = Settings {
        theme: match s.get_theme() {
            1 => Theme::Light,
            2 => Theme::Dark,
            _ => Theme::System,
        },
        // Not a number yet: keep the old one.
        result_limit: limit.unwrap_or(a.settings.result_limit),
        confirm_dangerous: s.get_confirm_dangerous(),
        restore_tabs: s.get_restore_tabs(),
        editor_font_size: s.get_font_size() as f32,
        csv_semicolon: s.get_csv_semicolon(),
        structure_visual: a.settings.structure_visual,
        format: FormatOptions {
            indent: Indent::from_index(s.get_indent()),
            clauses: Clause::from_index(s.get_clauses()),
            set_own_line: s.get_set_own_line(),
            columns: List::from_index(s.get_columns()),
            insert_rows: Rows::from_index(s.get_insert_rows()),
            commas: Commas::from_index(s.get_commas()),
            joins: Joins::from_index(s.get_joins()),
            on: On::from_index(s.get_on()),
            on_brackets: s.get_on_brackets(),
            logic: Logic::from_index(s.get_logic()),
            arguments: List::from_index(s.get_arguments()),
            max_width: s.get_max_width().max(20) as usize,
            quotes: Quotes::from_index(s.get_quotes()),
            names: Case::from_index(s.get_names()),
            keywords: Case::from_index(s.get_keywords()),
            functions: Case::from_index(s.get_functions()),
            space_operators: s.get_space_operators(),
            space_commas: s.get_space_commas(),
            space_brackets: s.get_space_brackets(),
            blank_lines: s.get_blank_lines().max(0) as usize,
            add_semicolons: s.get_add_semicolons(),
        },
    };
    apply(a);
    a.save_settings();
}

pub fn reset_format(a: &mut App) {
    a.settings.format = FormatOptions::default();
    show(a);
    a.save_settings();
}
