//! Search results keep a single keyboard focus even when several rows are selected.
use super::*;
use fastfind_app::{Column, Sort};
use std::collections::BTreeSet;

#[derive(Clone, Default)]
pub(super) struct Selection {
    pub extra: BTreeSet<usize>,
    anchor: Option<usize>,
}
impl Selection {
    pub fn select(&mut self, current: usize, next: usize, toggle: bool, extend: bool) -> usize {
        if extend {
            let start = *self.anchor.get_or_insert(current);
            if !toggle {
                self.extra.clear();
            }
            self.extra.extend(start.min(next)..=start.max(next));
            self.extra.remove(&next);
        } else if toggle {
            if self.extra.remove(&next) {
                return current;
            }
            if next == current {
                return self.extra.pop_first().unwrap_or(current);
            }
            self.extra.insert(current);
            self.anchor = Some(next);
        } else {
            self.extra.clear();
            self.anchor = Some(next);
        }
        next
    }
}

impl FastFind {
    pub(super) fn column_headers(
        &self,
        wide: bool,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut header = div()
            .flex()
            .items_center()
            .gap_2()
            .px_4()
            .h(px(28.))
            .flex_shrink_0()
            .bg(p.surface)
            .border_b_1()
            .border_color(p.border)
            .text_xs()
            .text_color(p.muted)
            .child(
                div()
                    .id("select-loaded")
                    .cursor_pointer()
                    .w(px(16.))
                    .child("☑")
                    .aria_label(t(Key::LoadedRows))
                    .tooltip(|window, cx| Tooltip::new(t(Key::LoadedRows)).build(window, cx))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.results_current() {
                            return;
                        }
                        if this.selection.extra.len() + 1 == this.results.len() {
                            this.selection = Selection::default();
                        } else {
                            this.selection.extra = (0..this.results.len())
                                .filter(|i| *i != this.selected)
                                .collect();
                        }
                        cx.notify();
                    })),
            );
        for (i, (column, label, width)) in [
            (Column::Name, Key::SortName, 0.),
            (Column::Path, Key::SortPath, 0.),
            (Column::Ext, Key::SortExt, 62.),
            (Column::Size, Key::SortSize, 104.),
            (Column::Modified, Key::SortTime, 124.),
        ]
        .into_iter()
        .enumerate()
        {
            if !wide && matches!(column, Column::Modified | Column::Ext) {
                continue;
            }
            let active = self.sort.filter(|s| s.column == column);
            let arrow = active
                .map(|s| if s.descending { " ↓" } else { " ↑" })
                .unwrap_or("");
            header = header.child(
                div()
                    .id(("sort", i))
                    .cursor_pointer()
                    .hover(|d| d.bg(p.hover))
                    .when(width == 0., |d| d.flex_1().min_w_0())
                    .when(width > 0., |d| d.w(px(width)).flex_shrink_0())
                    .when(matches!(column, Column::Size | Column::Modified), |d| {
                        d.text_right()
                    })
                    .when(active.is_some(), |d| d.text_color(p.accent))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(format!("{}{arrow}", t(label)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let first = matches!(column, Column::Size | Column::Modified);
                        this.sort = match this.sort.filter(|s| s.column == column) {
                            None => Some(Sort {
                                column,
                                descending: first,
                            }),
                            Some(s) if s.descending == first => Some(Sort {
                                column,
                                descending: !first,
                            }),
                            _ => None,
                        };
                        this.search(cx);
                        this.focus_input(window, cx);
                    })),
            );
        }
        header
    }

    fn chosen(&self, cx: &App) -> Vec<&SearchResult> {
        if self.actionable_result(cx).is_none() {
            return Vec::new();
        }
        self.results
            .iter()
            .enumerate()
            .filter_map(|(i, r)| {
                (i == self.selected || self.selection.extra.contains(&i)).then_some(r)
            })
            .collect()
    }
    pub(super) fn copy_paths(&self, cx: &mut Context<Self>) {
        let rows = self.chosen(cx);
        if rows.is_empty() {
            return;
        }
        let text = rows
            .iter()
            .map(|r| r.path.as_str())
            .collect::<Vec<_>>()
            .join(if cfg!(windows) { "\r\n" } else { "\n" });
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }
    pub(super) fn rename_file(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.actionable_result(cx).is_some()
            && self
                .results
                .iter()
                .any(|r| r.path == path && !r.is_dir && !r.volume_missing)
        {
            self.transfer(vec![PathBuf::from(path)], Transfer::Rename, cx);
        }
    }

    pub(super) fn transfer_selected(&mut self, moving: bool, cx: &mut Context<Self>) {
        let rows = self.chosen(cx);
        if rows.is_empty() || rows.iter().any(|r| r.is_dir || r.volume_missing) {
            return;
        }
        let sources = rows.iter().map(|r| PathBuf::from(&r.path)).collect();
        self.transfer(
            sources,
            if moving {
                Transfer::Move
            } else {
                Transfer::Copy
            },
            cx,
        );
    }

    fn transfer(&mut self, paths: Vec<PathBuf>, op: Transfer, cx: &mut Context<Self>) {
        use fastfind_app::file_ops::MoveSource;
        let revision = self.query_revision;
        self.file_notice = None;
        cx.spawn(async move |this, cx| {
            let prepared = cx
                .background_executor()
                .spawn(async move {
                    paths
                        .iter()
                        .map(|p| {
                            MoveSource::capture(p).map_err(|e| format!("{} · {e}", p.display()))
                        })
                        .collect::<Result<Vec<_>, _>>()
                })
                .await;
            let sources = match prepared {
                Ok(v) => v,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        this.file_notice = Some((error, true));
                        cx.notify();
                    });
                    return;
                }
            };
            if !matches!(
                this.update(cx, |this, cx| this.query_revision == revision
                    && this.actionable_result(cx).is_some()),
                Ok(true)
            ) {
                return;
            }
            let picked = if op == Transfer::Rename {
                let path = sources[0].path();
                let Some(parent) = path.parent() else { return };
                cx.update(|cx| {
                    cx.prompt_for_new_path(parent, path.file_name().and_then(|s| s.to_str()))
                })
                .await
            } else {
                cx.update(|cx| {
                    cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                        files: false,
                        directories: true,
                        multiple: false,
                        prompt: Some(
                            t(if op == Transfer::Copy {
                                Key::CopyFilesTo
                            } else {
                                Key::MoveFilesTo
                            })
                            .into(),
                        ),
                    })
                })
                .await
                .map(|result| result.map(|paths| paths.and_then(|v| v.into_iter().next())))
            };
            let target = match picked {
                Ok(Ok(Some(path))) => path,
                Ok(Err(e)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.file_notice = Some((e.to_string(), true));
                        cx.notify();
                    });
                    return;
                }
                _ => return,
            };
            let total = sources.len();
            let (done, error) = cx
                .background_executor()
                .spawn(async move {
                    for (i, source) in sources.iter().enumerate() {
                        let path = source.path();
                        let result = match op {
                            Transfer::Copy => copy_new(path, &target),
                            Transfer::Move => {
                                source.move_to(&target.join(path.file_name().unwrap()))
                            }
                            Transfer::Rename => source.move_to(&target),
                        };
                        if let Err(e) = result {
                            return (i, Some(format!("{} · {e}", path.display())));
                        }
                    }
                    (total, None)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let label = t(if op == Transfer::Copy {
                    Key::CopyDone
                } else {
                    Key::MoveDone
                });
                this.file_notice = Some((
                    format!("{label} {done}/{total} {}", error.as_deref().unwrap_or("")),
                    error.is_some(),
                ));
                if done > 0 && op != Transfer::Copy && this.query_revision == revision {
                    this.clear_results();
                }
                cx.notify();
            });
            if done > 0 {
                // Give the daemon one watcher debounce interval to reconcile.
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(550))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.query_revision == revision {
                        let notice = this.file_notice.take();
                        this.search(cx);
                        this.file_notice = notice;
                    }
                });
            }
        })
        .detach();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Transfer {
    Copy,
    Move,
    Rename,
}

/// Filename-mode preview is opt-in. Avoid devices, links and binary data,
/// and keep reads bounded even for very large logs.
pub(super) fn text_preview(path: &Path) -> Option<String> {
    use std::io::Read;
    let md = path.symlink_metadata().ok()?;
    if !md.is_file() {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if md.file_attributes() & (fastfind_core::ATTR_REPARSE_POINT | 0x1000) != 0 {
            return None;
        }
    }
    let mut data = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(8192)
        .read_to_end(&mut data)
        .ok()?;
    if data.contains(&0) {
        return None;
    }
    let text = match std::str::from_utf8(&data) {
        Ok(s) => s,
        Err(e) if e.error_len().is_none() && data.len() == 8192 => {
            std::str::from_utf8(&data[..e.valid_up_to()]).ok()?
        }
        _ => return None,
    };
    let text = text.trim_start_matches('\u{feff}').trim();
    if text.is_empty() || text.chars().any(|c| c.is_control() && !c.is_whitespace()) {
        return None;
    }
    Some(truncate(text, 1200))
}

/// Never replace an existing destination, including a link or the original file.
fn copy_new(source: &Path, folder: &Path) -> std::io::Result<()> {
    use std::{
        fs::File,
        io::{Error, ErrorKind},
    };
    if !source.symlink_metadata()?.is_file() {
        return Err(Error::from(ErrorKind::InvalidInput));
    }
    let mut src = File::open(source)?;
    let dest = folder.join(source.file_name().ok_or(ErrorKind::InvalidInput)?);
    let mut dst = tempfile::NamedTempFile::new_in(folder)?;
    std::io::copy(&mut src, &mut dst)?;
    dst.as_file().sync_all()?;
    dst.persist_noclobber(dest).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn range_shrinks_and_toggle_keeps_keyboard_focus() {
        let mut s = Selection::default();
        assert_eq!(s.select(2, 6, false, true), 6);
        assert_eq!(s.select(6, 4, false, true), 4);
        assert_eq!(s.extra, BTreeSet::from([2, 3]));
        assert_eq!(s.select(4, 2, true, false), 4);
        assert_eq!(s.extra, BTreeSet::from([3]));
        assert_eq!(s.select(4, 4, true, false), 3);
        assert!(s.extra.is_empty());
    }
    #[test]
    fn text_preview_is_bounded_and_does_not_follow_links() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("log.txt");
        assert!(text_preview(dir.path()).is_none());
        std::fs::write(&file, "日志".repeat(3000)).unwrap();
        let text = text_preview(&file).unwrap();
        assert!(text.starts_with("日志") && text.chars().count() <= 1201);
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert!(text_preview(&link).is_none());
        }
        std::fs::write(&file, b"abc\0def").unwrap();
        assert!(text_preview(&file).is_none());
    }

    #[test]
    fn copy_refuses_existing_target() {
        let dir = std::env::temp_dir().join(format!("xfind-copy-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let dest = dir.join("dest");
        std::fs::create_dir(&dest).unwrap();
        let src = dir.join("合同.txt");
        std::fs::write(&src, "one").unwrap();
        copy_new(&src, &dest).unwrap();
        std::fs::write(&src, "two").unwrap();
        assert!(copy_new(&src, &dest).is_err());
        assert_eq!(
            std::fs::read_to_string(dest.join("合同.txt")).unwrap(),
            "one"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
