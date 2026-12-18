use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::{
    appearance::{self, Palette},
    cli_binary, control, i18n,
};
use fastfind_content::documents::{Coverage, Criteria, Library, Rule, REFRESH_INTERVAL};
use gpui_kit::prelude::*;
use gpui_kit::{div, px, Context, Window};

pub fn text<'a>(english: &'a str, chinese: &'a str) -> &'a str {
    match i18n::current() {
        i18n::Language::Zh | i18n::Language::ZhTw => chinese,
        _ => english,
    }
}
fn library(db: &std::path::Path) -> Library {
    fastfind_app::content_search::library(db)
}
type WorkResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

pub struct Changed;
impl gpui_kit::EventEmitter<Changed> for Documents {}

#[derive(Clone, PartialEq, Debug, serde::Deserialize, schemars::JsonSchema, gpui_kit::Action)]
#[action(namespace = fastfind)]
pub struct ApplySavedSearch {
    pub query: String,
    pub filters: Vec<String>,
    pub folder: Option<String>,
    pub format: Option<String>,
}

#[derive(Default)]
struct Settings {
    folders: Vec<PathBuf>,
    rules: Vec<Rule>,
    coverage: Coverage,
    paused: bool,
    generation: u64,
}

pub struct Documents {
    db: PathBuf,
    settings: Settings,
    busy: bool,
    error: Option<String>,
    cancel: Option<Arc<AtomicBool>>,
}

impl Documents {
    pub fn configured(db: &std::path::Path) -> bool {
        library(db).exists()
    }

    pub fn new(db: PathBuf, _: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(REFRESH_INTERVAL).await;
            if this.update(cx, |view, cx| view.refresh(false, cx)).is_err() {
                break;
            }
        })
        .detach();
        let mut view = Self {
            db,
            settings: Settings::default(),
            busy: false,
            error: None,
            cancel: None,
        };
        view.refresh(false, cx);
        view
    }

    pub fn save(&mut self, criteria: Criteria, cx: &mut Context<Self>) {
        self.work(None, move |library| library.save_rule(criteria), cx);
    }
    fn work(
        &mut self,
        cancel: Option<Arc<AtomicBool>>,
        action: impl FnOnce(&Library) -> WorkResult + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        self.cancel = cancel;
        let db = self.db.clone();
        let job = cx.background_executor().spawn(async move {
            let library = library(&db);
            let result = action(&library).map_err(|err| err.to_string());
            let settings = (|| -> Result<Settings, Box<dyn std::error::Error + Send + Sync>> {
                Ok(Settings {
                    folders: library.folders()?,
                    rules: library.rules()?,
                    coverage: library.coverage()?,
                    paused: library.paused()?,
                    generation: library.generation()?,
                })
            })()
            .map_err(|err| err.to_string());
            (result, settings)
        });
        cx.spawn(async move |this, cx| {
            let (result, settings) = job.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.cancel = None;
                this.error = result.err();
                let mut changed = this.error.is_some();
                match settings {
                    Ok(settings) => {
                        changed |= this.settings.generation != settings.generation
                            || this.settings.paused != settings.paused
                            || this.settings.folders != settings.folders
                            || this.settings.rules != settings.rules;
                        this.settings = settings;
                    }
                    Err(error) => {
                        this.error.get_or_insert(error);
                    }
                }
                if changed {
                    cx.emit(Changed);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn refresh(&mut self, manual: bool, cx: &mut Context<Self>) {
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        self.work(
            Some(cancel),
            move |library| {
                if !library.exists() {
                    return Ok(());
                }
                if manual {
                    library.resume()?;
                }
                if !library.paused()? {
                    library.refresh(&cli_binary()?, manual, &worker_cancel)?;
                }
                Ok(())
            },
            cx,
        );
    }

    fn add_folder(&mut self, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(text("Choose a folder to search", "选择要搜索的文档目录").into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picker.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update(cx, |view, cx| {
                let cancel = Arc::new(AtomicBool::new(false));
                let worker_cancel = cancel.clone();
                view.work(
                    Some(cancel),
                    move |library| {
                        library.add_folder(&path)?;
                        library.resume()?;
                        library.refresh(&cli_binary()?, false, &worker_cancel)
                    },
                    cx,
                );
            });
        })
        .detach();
    }

    fn render_scopes(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let mut panel = div()
            .id("document-folders")
            .max_h(px(220.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2();
        for (i, path) in self.settings.folders.iter().enumerate() {
            let path = path.clone();
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(path.to_string_lossy().into_owned()),
                    )
                    .child(
                        control(
                            ("remove-doc-folder", i),
                            text("Remove", "移除"),
                            self.busy,
                            palette,
                        )
                        .on_click(cx.listener(move |view, _, _, cx| {
                            let path = path.clone();
                            view.work(
                                None,
                                move |library| {
                                    library.remove_folder(&path)?;
                                    library.refresh(&cli_binary()?, false, &AtomicBool::new(false))
                                },
                                cx,
                            );
                        })),
                    ),
            );
        }
        panel.child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    control(
                        "clear-doc-cache",
                        text("Clear cache and pause", "清除索引并暂停"),
                        self.busy || self.settings.paused,
                        palette,
                    )
                    .on_click(
                        cx.listener(|view, _, _, cx| view.work(None, Library::clear_cache, cx)),
                    ),
                )
                .child(div().text_sm().text_color(palette.muted).child(text(
                    "Indexed text is stored on this device.",
                    "提取的正文仅存储在本机。",
                ))),
        )
    }

    fn render_rules(&self, palette: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let mut panel = div()
            .id("document-rules")
            .max_h(px(108.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1();
        for rule in &self.settings.rules {
            let rule = rule.clone();
            let id = rule.id;
            let mut label = rule.criteria.query.clone();
            if let Some(format) = rule.criteria.format {
                label.push_str(&format!(" · {}", format.label()));
            }
            if let Some(folder) = &rule.criteria.folder {
                label.push_str(&format!(" · {}", folder.display()));
            }
            panel = panel.child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(
                        control(("document-rule", id as usize), &label, false, palette)
                            .flex_1()
                            .overflow_hidden()
                            .text_ellipsis()
                            .on_click(cx.listener(move |_view, _, window, cx| {
                                window.dispatch_action(
                                    Box::new(ApplySavedSearch {
                                        query: rule.criteria.query.clone(),
                                        filters: rule.criteria.filters.clone(),
                                        folder: rule
                                            .criteria
                                            .folder
                                            .as_ref()
                                            .map(|path| path.to_string_lossy().into_owned()),
                                        format: rule
                                            .criteria
                                            .format
                                            .map(|format| format.label().to_ascii_lowercase()),
                                    }),
                                    cx,
                                )
                            })),
                    )
                    .child(
                        control(
                            ("delete-document-rule", id as usize),
                            text("Remove", "移除"),
                            self.busy,
                            palette,
                        )
                        .on_click(cx.listener(move |view, _, _, cx| {
                            if view.busy {
                                return;
                            }
                            view.work(None, move |library| library.delete_rule(id), cx);
                        })),
                    ),
            );
        }
        panel
    }
}

impl Drop for Documents {
    fn drop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

impl Render for Documents {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = appearance::palette(cx);
        let status = self.error.clone().unwrap_or_else(|| {
            if self.busy {
                return text("Updating document index…", "正在更新文档索引…").into();
            }
            if self.settings.paused {
                return text("Document indexing paused", "文档索引已暂停").into();
            }
            let mut summaries = self
                .settings
                .coverage
                .outcomes
                .iter()
                .map(|(label, count)| format!("{label} {count}"))
                .collect::<Vec<_>>();
            if self.settings.coverage.unavailable_folders > 0 {
                summaries.push(format!(
                    "{} {}",
                    self.settings.coverage.unavailable_folders,
                    text("unavailable folders", "个目录无法访问")
                ));
            }
            summaries.join(" · ")
        });
        div()
            .flex()
            .flex_col()
            .gap_2()
            .text_color(palette.text)
            .child(
                div()
                    .text_sm()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child(text("PDF and Word contents", "PDF 和 Word 正文")),
            )
            .child(div().text_sm().text_color(palette.muted).child(text(
                "Choose folders to include in Contents search.",
                "选择要纳入「搜索内容」的目录。",
            )))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        control(
                            "add-doc-folder",
                            text("Add folder…", "添加目录…"),
                            self.busy,
                            palette,
                        )
                        .on_click(cx.listener(|view, _, _, cx| view.add_folder(cx))),
                    )
                    .child(
                        control(
                            "refresh-docs",
                            text("Refresh", "刷新"),
                            self.busy || self.settings.folders.is_empty(),
                            palette,
                        )
                        .on_click(cx.listener(|view, _, _, cx| view.refresh(true, cx))),
                    )
                    .when_some(self.cancel.clone(), |row, cancel| {
                        row.child(
                            control(
                                "stop-doc-refresh",
                                text("Stop", "停止"),
                                cancel.load(Ordering::Relaxed),
                                palette,
                            )
                            .on_click(cx.listener(
                                move |_, _, _, cx| {
                                    cancel.store(true, Ordering::Relaxed);
                                    cx.notify();
                                },
                            )),
                        )
                    }),
            )
            .child(self.render_scopes(palette, cx))
            .when(!self.settings.rules.is_empty(), |root| {
                root.child(self.render_rules(palette, cx))
            })
            .when(!status.is_empty(), |root| {
                root.child(div().text_sm().text_color(palette.muted).child(status))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    use gpui_kit::Focusable;

    #[gpui_kit::test]
    fn document_controls_live_in_settings_and_saved_queries_return_to_contents(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::bind_search_keys(cx);
        });
        let (view, vx) = cx.add_window_view(crate::scroll_pages::one_page);
        vx.update(|window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("Search documents").is_none());
            view.update(cx, |view, cx| view.open_settings(window, cx));
        });
        vx.run_until_parked();
        vx.update(|window, cx| {
            window.render_frame(cx);
            assert!(view.read(cx).documents.is_some());
            window.dispatch_action(
                Box::new(ApplySavedSearch {
                    query: "验收".into(),
                    folder: Some("/projects".into()),
                    format: Some("docx".into()),
                    filters: vec!["size:<1MB".into()],
                }),
                cx,
            );
        });
        vx.run_until_parked();
        vx.update(|window, cx| {
            let view = view.read(cx);
            assert!(view.settings.is_none());
            assert_eq!(view.mode, fastfind_app::SearchMode::FullText);
            assert_eq!(view.input.read(cx).value(), "验收");
            assert!(view.filters.wire().contains(&"ext:docx".into()));
            assert!(view.filters.wire().contains(&"size:<1MB".into()));
            assert!(view.input.read(cx).focus_handle(cx).is_focused(window));
        });
    }
}
