//! Only explicit bookmarks go to disk. Recent filename searches are kept
//! for this session, and only after opening a result.
use super::*;
use fastfind_app::Sort;
use gpui_kit::component::menu::DropdownMenu;
use std::{fs, io};

const FILE: &str = "filename-bookmarks.json";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Search {
    query: String,
    filters: Vec<String>,
    folder: Option<PathBuf>,
    sort: Option<Sort>,
}

impl Search {
    fn label(&self) -> String {
        let mut parts = vec![self.query.clone()];
        parts.extend(self.filters.clone());
        if let Some(s) = self.sort {
            use fastfind_app::Column::*;
            let key = match s.column {
                Name => Key::SortName,
                Path => Key::SortPath,
                Size => Key::SortSize,
                Modified => Key::SortTime,
                Ext => Key::SortExt,
            };
            parts.push(format!(
                "{}{}",
                t(key),
                if s.descending { "↓" } else { "↑" }
            ));
        }
        truncate(parts.join(" ").trim(), 72)
    }
}

#[derive(Default)]
pub(super) struct Searches {
    saved: Vec<Search>,
    recent: Vec<Search>,
    load_error: Option<String>,
}

impl Searches {
    pub fn load(db: &Path) -> Self {
        match fs::read(db.join(FILE)).and_then(|bytes| Ok(serde_json::from_slice(&bytes)?)) {
            Ok(saved) => Self {
                saved,
                ..Default::default()
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(e) => Self {
                load_error: Some(e.to_string()),
                ..Default::default()
            },
        }
    }

    fn toggle(&mut self, db: &Path, search: Search) -> io::Result<()> {
        if let Some(error) = &self.load_error {
            return Err(io::Error::other(error.clone()));
        }
        let mut saved = self.saved.clone();
        if let Some(i) = saved.iter().position(|s| s == &search) {
            saved.remove(i);
        } else {
            saved.insert(0, search);
        }
        fs::create_dir_all(db)?;
        let mut tmp = tempfile::NamedTempFile::new_in(db)?;
        serde_json::to_writer_pretty(&mut tmp, &saved)?;
        tmp.as_file().sync_all()?;
        tmp.persist(db.join(FILE)).map_err(|e| e.error)?;
        self.saved = saved;
        Ok(())
    }

    fn remember(&mut self, s: Search) {
        self.recent.retain(|old| old != &s);
        self.recent.insert(0, s);
        self.recent.truncate(12);
    }
}

#[derive(Clone, PartialEq, Debug, serde::Deserialize, schemars::JsonSchema, gpui_kit::Action)]
#[action(namespace=fastfind)]
pub(super) enum SearchAction {
    Bookmark,
    Clear,
    Browse,
    Saved(usize),
    Recent(usize),
}

impl WingFind {
    fn current_filename_search(&self, cx: &App) -> Option<Search> {
        if self.mode != SearchMode::Filename {
            return None;
        }
        let query = self.input.read(cx).value().to_string();
        if query.trim().is_empty() && !self.filters.active() {
            return None;
        }
        Some(Search {
            query,
            filters: self.filters.wire(),
            folder: self.filters.folder.clone(),
            sort: self.sort,
        })
    }
    pub(super) fn remember_search(&mut self, cx: &App) {
        if let Some(search) = self.current_filename_search(cx) {
            self.searches.remember(search);
        }
    }
    pub(super) fn search_menu(&self, p: Palette, cx: &App) -> impl IntoElement {
        let search = self.current_filename_search(cx);
        let bookmarked = search
            .as_ref()
            .is_some_and(|s| self.searches.saved.contains(s));
        let saved: Vec<_> = self.searches.saved.iter().map(Search::label).collect();
        let recent: Vec<_> = self.searches.recent.iter().map(Search::label).collect();
        control("filename-searches", t(Key::Searches), false, p)
            .when(bookmarked, |d| d.text_color(p.accent))
            .dropdown_menu(move |mut menu, _, _| {
                use SearchAction::*;
                menu = menu
                    .menu(t(Key::BrowseFiles), Box::new(Browse))
                    .menu_with_disabled(
                        t(if bookmarked {
                            Key::Unbookmark
                        } else {
                            Key::BookmarkSearch
                        }),
                        Box::new(Bookmark),
                        search.is_none(),
                    );
                if !saved.is_empty() {
                    menu = menu.separator();
                }
                for (i, label) in saved.iter().enumerate() {
                    menu = menu.menu(format!("★  {label}"), Box::new(Saved(i)));
                }
                if !recent.is_empty() {
                    menu = menu.separator();
                    for (i, label) in recent.iter().enumerate() {
                        menu = menu.menu(format!("↺  {label}"), Box::new(Recent(i)));
                    }
                    menu = menu.menu(t(Key::ClearRecent), Box::new(Clear));
                }
                menu
            })
    }
    pub(super) fn search_action(
        &mut self,
        a: &SearchAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use SearchAction::*;
        if self.mode != SearchMode::Filename
            || self.settings.is_some()
            || self.preserve_composition(cx)
        {
            return;
        }
        let entry = match *a {
            Bookmark => {
                if let Some(search) = self.current_filename_search(cx) {
                    if let Err(e) = self.searches.toggle(&self.db, search) {
                        self.query_notice = Some(format!("{FILE} · {e}"));
                    }
                }
                None
            }
            Clear => {
                self.searches.recent.clear();
                None
            }
            Browse => Some(Search {
                query: "file:".into(),
                filters: vec![],
                folder: None,
                sort: None,
            }),
            Saved(i) => self.searches.saved.get(i).cloned(),
            Recent(i) => self.searches.recent.get(i).cloned(),
        };
        if let Some(s) = entry {
            self.sort = s.sort;
            self.filters = filters::Filters::from_wire(&s.filters, s.folder);
            self.input
                .update(cx, |input, cx| input.set_value(s.query, window, cx));
            self.search(cx);
        }
        self.focus_input(window, cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_bookmarks_persist_and_corrupt_data_is_preserved() {
        let db = tempfile::tempdir().unwrap();
        let mut library = Searches::load(db.path());
        let s = Search {
            query: "合同".into(),
            filters: vec!["ext:pdf;docx".into()],
            folder: Some("My Docs".into()),
            sort: Sort::parse("modified:desc"),
        };
        library.remember(s.clone());
        library.remember(s.clone());
        assert_eq!(library.recent.len(), 1);
        library.toggle(db.path(), s.clone()).unwrap();
        let mut reopened = Searches::load(db.path());
        assert_eq!(reopened.saved, vec![s.clone()]);
        assert!(reopened.recent.is_empty());
        reopened.toggle(db.path(), s.clone()).unwrap();
        assert!(Searches::load(db.path()).saved.is_empty());
        fs::write(db.path().join(FILE), "{").unwrap();
        assert!(Searches::load(db.path()).toggle(db.path(), s).is_err());
        assert_eq!(fs::read_to_string(db.path().join(FILE)).unwrap(), "{");
    }
}
