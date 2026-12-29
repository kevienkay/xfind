//! Keep the displayed page stable until an explicit reload or acknowledgement.
//! Only a token from that page can acknowledge its versions.
use super::*;
use fastfind_content::documents::{Format, Preview, SearchPage};
use gpui_kit::component::Selectable;

const PAGE_SIZE: usize = 20;

pub(super) struct Changes {
    pub(super) id: i64,
    query: String,
    page: Result<Option<SearchPage>, Key>,
    selected: usize,
    preview: Option<Result<Preview, Key>>,
    open_error: Option<String>,
}

impl Documents {
    pub(crate) fn close_changes(&mut self, cx: &mut Context<Self>) {
        self.changes = None;
        self.revision += 1;
        cx.notify();
    }

    fn current_page(&self) -> Option<&SearchPage> {
        self.changes.as_ref()?.page.as_ref().ok()?.as_ref()
    }

    pub(super) fn load_changes(&mut self, id: i64, token: Option<String>, cx: &mut Context<Self>) {
        let Some(rule) = self.settings.rules.iter().find(|rule| rule.id == id) else {
            return;
        };
        if token.is_some()
            && (self.changes.as_ref().map(|view| view.id) != Some(id)
                || self.current_page().and_then(|p| p.review_token.as_ref()) != token.as_ref())
        {
            return;
        }
        let criteria = rule.criteria.clone();
        self.revision += 1;
        let revision = self.revision;
        self.changes = Some(Changes {
            id,
            query: criteria.query.clone(),
            page: Ok(None),
            selected: 0,
            preview: None,
            open_error: None,
        });
        let db = self.db.clone();
        let job = cx.background_executor().spawn(async move {
            let library = library(&db);
            if let Some(token) = token {
                library.review(id, &token).map_err(|_| Key::ReviewFailed)?;
            }
            // The final acknowledgement advances the watermark. Read it again,
            // including changes made in another process since Settings opened.
            let rule = library
                .rules()
                .map_err(|_| Key::ChangesFailed)?
                .into_iter()
                .find(|r| r.id == id && r.criteria == criteria)
                .ok_or(Key::ChangesFailed)?;
            fastfind_app::content_search::changes(&library, &rule, PAGE_SIZE)
                .map(Some)
                .map_err(|_| Key::ChangesFailed)
        });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |view, cx| {
                if view.revision != revision {
                    return;
                }
                if let Some(changes) = &mut view.changes {
                    changes.page = result;
                    view.select_change(0, cx);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn select_change(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(hit) = self.current_page().and_then(|p| p.hits.get(index)).cloned() else {
            return;
        };
        let changes = self.changes.as_mut().unwrap();
        changes.selected = index;
        changes.preview = None;
        changes.open_error = None;
        let query = changes.query.clone();
        self.revision += 1;
        let revision = self.revision;
        let db = self.db.clone();
        let job = cx
            .background_executor()
            .spawn(async move { library(&db).preview(&hit, &query).ok().flatten() });
        cx.spawn(async move |this, cx| {
            let preview = job.await;
            let _ = this.update(cx, |view, cx| {
                if view.revision == revision {
                    if let Some(changes) = &mut view.changes {
                        changes.preview = Some(preview.ok_or(Key::PreviewMissing));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn open_change(&mut self, cx: &mut Context<Self>) {
        let Some(changes) = &self.changes else { return };
        let Some(hit) = self
            .current_page()
            .and_then(|p| p.hits.get(changes.selected))
            .cloned()
        else {
            return;
        };
        let revision = self.revision;
        let query = changes.query.clone();
        let db = self.db.clone();
        let job = cx.background_executor().spawn(async move {
            // Do not open a replacement file under a stale preview.
            if library(&db).preview(&hit, &query).ok().flatten().is_none() {
                return Err(t(Key::PreviewMissing).to_string());
            }
            #[cfg(not(test))]
            return crate::open_path(&hit.path.to_string_lossy());
            #[cfg(test)]
            Ok(())
        });
        cx.spawn(async move |this, cx| {
            let error = job.await.err();
            let _ = this.update(cx, |view, cx| {
                if view.revision == revision {
                    if let Some(changes) = &mut view.changes {
                        changes.open_error = error;
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn render_changes(
        &self,
        palette: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let changes = self.changes.as_ref().unwrap();
        let id = changes.id;
        let mut panel = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded_md()
            .bg(palette.surface)
            .text_sm()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(format!("{} · {}", t(Key::ViewChanges), changes.query)),
                    )
                    .child(
                        control(
                            "reload-changes",
                            t(Key::ReloadChanges),
                            matches!(changes.page, Ok(None)),
                            palette,
                        )
                        .on_click(
                            cx.listener(move |view, _, _, cx| view.load_changes(id, None, cx)),
                        ),
                    )
                    .child(
                        control("close-changes", t(Key::HideChanges), false, palette)
                            .on_click(cx.listener(|view, _, _, cx| view.close_changes(cx))),
                    ),
            );
        let page = match &changes.page {
            Err(key) => return panel.child(div().text_color(palette.danger).child(t(*key))),
            Ok(None) => return panel.child(t(Key::LoadingChanges)),
            Ok(Some(page)) if page.hits.is_empty() => return panel.child(t(Key::NoChanges)),
            Ok(Some(page)) => page,
        };
        let mut rows = div()
            .id("changed-documents")
            .max_h(px(156.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1();
        for (i, hit) in page.hits.iter().enumerate() {
            let name = hit.path.file_name().unwrap_or_default().to_string_lossy();
            let folder = crate::display_path(hit.path.parent().unwrap_or(&hit.path));
            let label = format!("{}. {name} · {folder}", i + 1);
            rows = rows.child(
                control(("change-hit", i), &label, false, palette)
                    .selected(i == changes.selected)
                    .w_full()
                    .overflow_hidden()
                    .text_ellipsis()
                    .on_click(cx.listener(move |view, _, _, cx| view.select_change(i, cx))),
            );
        }
        let hit = &page.hits[changes.selected];
        let preview = match &changes.preview {
            None => t(Key::PreviewLoading).to_owned(),
            Some(Err(key)) => t(*key).to_owned(),
            Some(Ok(preview)) => {
                let unit = t(if hit.format == Format::Pdf {
                    Key::DocPage
                } else {
                    Key::DocParagraph
                });
                format!("{unit} {} · {}", preview.position, preview.excerpt)
            }
        };
        panel = panel
            .child(rows)
            .child(
                div()
                    .text_color(palette.muted)
                    .child(crate::display_path(&hit.path)),
            )
            .child(div().text_color(palette.snippet).child(preview));
        if let Some(error) = &changes.open_error {
            panel = panel.child(div().text_color(palette.danger).child(error.clone()));
        }
        let token = page.review_token.clone();
        let label = if page.more {
            Key::ReviewNext
        } else {
            Key::ReviewPage
        };
        panel.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    control(
                        "open-change",
                        t(Key::MenuOpen),
                        !matches!(changes.preview, Some(Ok(_))),
                        palette,
                    )
                    .on_click(cx.listener(|view, _, _, cx| view.open_change(cx))),
                )
                .child(
                    control("confirm-changes", t(label), token.is_none(), palette).on_click(
                        cx.listener(move |view, _, _, cx| view.load_changes(id, token.clone(), cx)),
                    ),
                )
                .child(format!(
                    "{} / {}{}",
                    changes.selected + 1,
                    page.hits.len(),
                    if page.more { "+" } else { "" }
                )),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};

    #[gpui_kit::test]
    fn saves_survive_busy_document_work(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let db = std::env::temp_dir().join(format!("ff-save-busy-{}", std::process::id()));
        let (panel, vx) = cx.add_window_view(|window, cx| Documents::new(db.clone(), window, cx));
        vx.update(|_, cx| {
            panel.update(cx, |view, cx| {
                view.refresh(false, cx);
                for query in ["alpha", " ", "beta", "alpha"] {
                    view.save(
                        Criteria {
                            query: query.into(),
                            ..Default::default()
                        },
                        cx,
                    );
                }
            })
        });
        vx.run_until_parked();
        vx.update(|_, cx| assert_eq!(panel.read(cx).settings.rules.len(), 2));
        std::fs::remove_dir_all(db).unwrap();
    }

    #[gpui_kit::test]
    fn changing_the_rule_or_closing_discards_pending_work(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        let db = std::env::temp_dir().join(format!("ff-changes-switch-{}", std::process::id()));
        let (panel, vx) = cx.add_window_view(|window, cx| Documents::new(db.clone(), window, cx));
        let lib = library(&db);
        for query in ["alpha", "beta"] {
            lib.save_rule(Criteria {
                query: query.into(),
                ..Default::default()
            })
            .unwrap();
        }
        let rules = lib.rules().unwrap();
        let (first, second) = (rules[0].id, rules[1].id);
        vx.update(|_, cx| {
            panel.update(cx, |view, cx| {
                view.settings.rules = rules;
                view.load_changes(first, None, cx);
                view.load_changes(second, None, cx);
            })
        });
        vx.run_until_parked();
        vx.update(|window, cx| {
            window.render_frame(cx);
            let view = panel.read(cx);
            assert_eq!(view.changes.as_ref().unwrap().id, second);
            assert!(view.current_page().unwrap().hits.is_empty());
            assert!(window.try_find_by_label(t(Key::ReloadChanges)).is_some());
            assert!(window.try_find_by_label(t(Key::ReviewPage)).is_none());
            panel.update(cx, |view, cx| {
                view.load_changes(first, None, cx);
                view.close_changes(cx);
            });
        });
        vx.run_until_parked();
        vx.update(|_, cx| assert!(panel.read(cx).changes.is_none()));
        std::fs::remove_dir_all(db).unwrap();
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn saved_filters_preview_stale_page_and_twenty_plus_one(cx: &mut gpui_kit::TestAppContext) {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        cx.update(gpui_kit::init);
        let root = std::env::temp_dir().join(format!("ff-changes-pages-{}", std::process::id()));
        let db = root.join("db");
        let docs = root.join("docs");
        fs::create_dir_all(&docs).unwrap();
        let (panel, vx) = cx.add_window_view(|window, cx| Documents::new(db.clone(), window, cx));
        let lib = library(&db);
        lib.add_folder(&docs).unwrap();
        lib.save_rule(Criteria {
            filters: vec!["size:<1MB".into()],
            query: "invoice".into(),
            ..Default::default()
        })
        .unwrap();
        let rules = lib.rules().unwrap();
        let id = rules[0].id;
        // Exercise real indexing and SQLite with a deterministic parser stub.
        let parser = root.join("extract");
        fs::write(
            &parser,
            r#"#!/bin/sh
echo '{"outcome":"Indexed","blocks":[{"position":3,"text":"invoice"}]}'
"#,
        )
        .unwrap();
        fs::set_permissions(&parser, fs::Permissions::from_mode(0o700)).unwrap();
        for i in 0..21 {
            fs::write(docs.join(format!("{i}.docx")), "test").unwrap();
        }
        fs::File::create(docs.join("excluded.docx"))
            .unwrap()
            .set_len(2 << 20)
            .unwrap();
        lib.refresh(&parser, false, &AtomicBool::new(false))
            .unwrap();
        let at = vx.update(|window, cx| {
            panel.update(cx, |view, cx| {
                view.settings.rules = rules.clone();
                cx.notify();
            });
            window.render_frame(cx);
            window.find_by_label(t(Key::ViewChanges)).bounds().center()
        });
        use gpui_kit::{Modifiers, MouseButton};
        vx.simulate_mouse_move(at, None, Modifiers::default());
        vx.simulate_mouse_down(at, MouseButton::Left, Modifiers::default());
        vx.simulate_mouse_up(at, MouseButton::Left, Modifiers::default());
        vx.run_until_parked();
        let token = vx.update(|window, cx| {
            window.render_frame(cx);
            let view = panel.read(cx);
            let page = view.current_page().unwrap();
            assert!(page.more);
            assert_eq!(page.hits.len(), 20);
            assert!(window.try_find_by_label(t(Key::ReviewNext)).is_some());
            assert!(matches!(
                &view.changes.as_ref().unwrap().preview,
                Some(Ok(Preview { position: 3, .. }))
            ));
            page.review_token.clone().unwrap()
        });
        // A CLI client has replaced the page with a shorter one.
        fastfind_app::content_search::changes(&lib, &rules[0], 1).unwrap();
        vx.update(|_, cx| panel.update(cx, |view, cx| view.load_changes(id, Some(token), cx)));
        vx.run_until_parked();
        vx.update(|_, cx| {
            panel.update(cx, |view, cx| {
                assert!(matches!(
                    view.changes.as_ref().unwrap().page,
                    Err(Key::ReviewFailed)
                ));
                view.load_changes(id, None, cx);
            })
        });
        vx.run_until_parked();
        for count in [20, 1] {
            vx.update(|_, cx| {
                panel.update(cx, |view, cx| {
                    let page = view.current_page().unwrap();
                    assert_eq!(page.hits.len(), count);
                    assert!(page
                        .hits
                        .iter()
                        .all(|hit| !hit.path.ends_with("excluded.docx")));
                    let token = page.review_token.clone().unwrap();
                    view.load_changes(id, Some(token.clone()), cx);
                    view.load_changes(id, Some(token), cx);
                })
            });
            vx.run_until_parked();
        }
        vx.update(|_, cx| assert!(panel.read(cx).current_page().unwrap().hits.is_empty()));

        // A same-name replacement between reading and confirming is still due.
        let path = docs.join("0.docx");
        fs::write(&path, "new version").unwrap();
        lib.refresh(&parser, false, &AtomicBool::new(false))
            .unwrap();
        vx.update(|_, cx| panel.update(cx, |view, cx| view.load_changes(id, None, cx)));
        vx.run_until_parked();
        let (hit, token) = vx.update(|_, cx| {
            let page = panel.read(cx).current_page().unwrap();
            (page.hits[0].clone(), page.review_token.clone().unwrap())
        });
        fs::write(&path, "another new version").unwrap();
        lib.refresh(&parser, false, &AtomicBool::new(false))
            .unwrap();
        assert!(lib.preview(&hit, "invoice").unwrap().is_none());
        // The original preview was valid, but the file changed before Open.
        vx.update(|_, cx| panel.update(cx, |view, cx| view.open_change(cx)));
        vx.run_until_parked();
        vx.update(|_, cx| {
            let changes = panel.read(cx).changes.as_ref().unwrap();
            assert_eq!(changes.open_error.as_deref(), Some(t(Key::PreviewMissing)));
        });
        vx.update(|_, cx| panel.update(cx, |view, cx| view.load_changes(id, Some(token), cx)));
        vx.run_until_parked();
        vx.update(|_, cx| {
            let page = panel.read(cx).current_page().unwrap();
            assert_eq!(page.hits.len(), 1);
            assert_eq!(page.hits[0].path, hit.path);
            assert!(page.hits[0].generation > hit.generation);
        });
        fs::remove_dir_all(root).unwrap();
    }
}
