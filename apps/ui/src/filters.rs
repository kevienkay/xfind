//! Visible filters compile to the daemon's existing structured-filter contract.
use super::{appearance, control, FastFind};
use crate::i18n::{t, tf, Key};
use gpui_kit::component::menu::DropdownMenu;
use gpui_kit::prelude::*;
use gpui_kit::{div, Context};
use std::path::PathBuf;

/// Label and wire value per filter choice. Built at call time rather than kept
/// as constants because the label is in the current language and the wire
/// value — the `type:image` half — is never translated.
fn choices(group: usize) -> Vec<(&'static str, &'static str)> {
    match group {
        0 => vec![
            (t(Key::FilterAnyType), ""),
            (t(Key::FilterDocuments), "type:document"),
            (t(Key::FilterImages), "type:image"),
            (t(Key::FilterVideo), "type:video"),
            (t(Key::FilterAudio), "type:audio"),
            (t(Key::FilterCode), "type:code"),
            (t(Key::FilterFolders), "is:dir"),
        ],
        1 => vec![
            (t(Key::FilterAnySize), ""),
            (t(Key::FilterOver1MB), "size:>1MB"),
            (t(Key::FilterOver100MB), "size:>100MB"),
            (t(Key::FilterOver1GB), "size:>1GB"),
            (t(Key::FilterUnder1MB), "size:<1MB"),
        ],
        _ => vec![
            (t(Key::FilterAnyTime), ""),
            (t(Key::FilterLastDay), "modified:<1d"),
            (t(Key::FilterLast7Days), "modified:<7d"),
            (t(Key::FilterLast30Days), "modified:<30d"),
        ],
    }
}

#[derive(Default, Clone, Debug)]
pub struct Filters {
    pub values: [usize; 3],
    pub folder: Option<PathBuf>,
}
impl Filters {
    pub fn active(&self) -> bool {
        self.values.iter().any(|v| *v != 0) || self.folder.is_some()
    }
    pub fn wire(&self) -> Vec<String> {
        let mut filters = self
            .values
            .iter()
            .enumerate()
            .filter_map(|(g, v)| choices(g).get(*v).copied().map(|p| p.1))
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>();
        if let Some(path) = &self.folder {
            let mut prefix = path.to_string_lossy().into_owned();
            if !prefix.ends_with(std::path::MAIN_SEPARATOR) {
                prefix.push(std::path::MAIN_SEPARATOR);
            }
            filters.push(format!("path:{prefix}"));
        }
        filters
    }
}

#[derive(Clone, PartialEq, Debug, serde::Deserialize, schemars::JsonSchema, gpui_kit::Action)]
#[action(namespace = fastfind)]
pub struct SetFilter {
    pub group: usize,
    pub value: usize,
}

impl FastFind {
    pub(super) fn set_filter(&mut self, action: &SetFilter, cx: &mut Context<Self>) {
        if action.group >= 3 || action.value >= choices(action.group).len() {
            return;
        }
        self.filters.values[action.group] = action.value;
        self.search(cx);
    }
    fn choose_search_folder(&mut self, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t(Key::PickSearchFolder).into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picker.await {
                if let Some(path) = paths.into_iter().next() {
                    let _ = this.update(cx, |this, cx| {
                        this.filters.folder = Some(path);
                        this.search(cx);
                    });
                }
            }
        })
        .detach();
    }
    pub(super) fn render_filters(&self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let palette = appearance::palette(cx);
        let mut bar = div().flex().flex_wrap().items_center().gap_2();
        for group in 0..3 {
            let selected = self.filters.values[group];
            let group_choices = choices(group);
            bar = bar.child(
                control(("filter", group), group_choices[selected].0, false, palette)
                    .when(selected != 0, |b| {
                        b.bg(palette.selected).text_color(palette.accent)
                    })
                    .dropdown_menu(move |mut menu, _, _| {
                        for (value, (label, _)) in group_choices.iter().enumerate() {
                            menu = menu.menu_with_check(
                                *label,
                                value == selected,
                                Box::new(SetFilter { group, value }),
                            );
                        }
                        menu
                    }),
            );
        }
        let folder_label = self.filters.folder.as_ref().map(|p| {
            tf(
                Key::FilterFolder,
                &[&p.file_name().unwrap_or(p.as_os_str()).to_string_lossy()],
            )
        });
        bar.child(
            control(
                "filter-folder",
                folder_label.as_deref().unwrap_or(t(Key::FilterInFolder)),
                false,
                palette,
            )
            .max_w(gpui_kit::px(180.))
            .overflow_hidden()
            .on_click(cx.listener(|this, _, _, cx| this.choose_search_folder(cx))),
        )
        .when(self.filters.active(), |bar| {
            bar.child(
                control("clear-filters", t(Key::ClearFilters), false, palette).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.filters = Filters::default();
                        this.search(cx);
                    }),
                ),
            )
        })
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filters_use_the_real_parser_and_preserve_folder_boundaries() {
        let mut f = Filters::default();
        f.values = [1, 2, 2];
        f.folder = Some(PathBuf::from("/work/my project"));
        let wire = f.wire();
        assert_eq!(&wire[..3], ["type:document", "size:>100MB", "modified:<7d"]);
        assert!(wire[3].ends_with(std::path::MAIN_SEPARATOR));
        for filter in wire {
            assert!(
                fastfind_app::SearchFilter::parse(&filter, 1_800_000_000).is_some(),
                "{filter}"
            );
        }
        assert!(f.active());
        assert!(!Filters::default().active());
        assert!(Filters::default().wire().is_empty());
    }
}
