//! Keyboard-accessible controls that reveal their focus in scrollable panels.
use super::appearance::Palette;
use gpui_kit::base::ElementExt;
use gpui_kit::component::{button::Button, menu::DropdownMenu, Disableable, Selectable, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::{App, ClickEvent, ElementId, FocusHandle, Interactivity, StyleRefinement, Window};

#[derive(gpui_kit::IntoElement)]
pub struct Control {
    button: Button,
    id: ElementId,
    focus: Option<FocusHandle>,
}
impl Control {
    pub fn new(id: impl Into<ElementId>, label: &str, disabled: bool, palette: Palette) -> Self {
        let id = id.into();
        Self {
            button: Button::new(id.clone())
                .label(label.to_string())
                .small()
                .outline()
                .disabled(disabled)
                .border_color(palette.border)
                .text_color(palette.text),
            id,
            focus: None,
        }
    }
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.button = self.button.on_click(handler);
        self
    }
    pub fn track_focus(mut self, focus: &FocusHandle) -> Self {
        self.focus = Some(focus.clone());
        self
    }
}
impl Styled for Control {
    fn style(&mut self) -> &mut StyleRefinement {
        self.button.style()
    }
}
impl ParentElement for Control {
    fn extend(&mut self, elements: impl IntoIterator<Item = gpui_kit::AnyElement>) {
        self.button.extend(elements);
    }
}
impl InteractiveElement for Control {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.button.interactivity()
    }
}
impl Selectable for Control {
    fn selected(mut self, selected: bool) -> Self {
        self.button = self.button.selected(selected);
        self
    }
    fn is_selected(&self) -> bool {
        self.button.is_selected()
    }
}
impl DropdownMenu for Control {}
impl RenderOnce for Control {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let focus = self.focus.unwrap_or_else(|| {
            window
                .use_keyed_state(format!("control-focus:{:?}", self.id), cx, |_, cx| {
                    cx.focus_handle()
                })
                .read(cx)
                .clone()
        });
        self.button
            .track_focus(&focus)
            .on_prepaint(move |bounds, window, _| {
                if focus.is_focused(window) {
                    window.request_autoscroll(bounds.dilate(gpui_kit::px(4.)));
                }
            })
    }
}

/// GPUI's plain overflow div does not consume autoscroll requests. A scroll
/// panel calls this after prepainting children and redraws at the new offset.
pub fn reveal_requested(handle: &gpui_kit::ScrollHandle, window: &mut Window) {
    let Some(target) = window.take_autoscroll() else {
        return;
    };
    let viewport = handle.bounds();
    let mut offset = handle.offset();
    let previous = offset;
    if target.top() < viewport.top() {
        offset.y += viewport.top() - target.top();
    } else if target.bottom() > viewport.bottom() {
        offset.y -= target.bottom() - viewport.bottom();
    }
    offset.y = offset.y.clamp(-handle.max_offset().y, gpui_kit::px(0.));
    if offset != previous {
        handle.set_offset(offset);
        window.refresh();
    }
}

/// A controlled checkbox with the same explicit focus/reveal path as buttons.
#[derive(gpui_kit::IntoElement)]
pub struct CheckControl {
    pub id: &'static str,
    pub label: &'static str,
    pub checked: bool,
    pub disabled: bool,
    pub palette: Palette,
    pub on_toggle: std::rc::Rc<dyn Fn(&mut Window, &mut App)>,
}
impl RenderOnce for CheckControl {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let focus = window
            .use_keyed_state(format!("checkbox-focus:{}", self.id), cx, |_, cx| {
                cx.focus_handle()
            })
            .read(cx)
            .clone();
        let p = self.palette;
        gpui_kit::base::Checkbox::new(self.id)
            .checked(self.checked)
            .disabled(self.disabled)
            .accessibility_label(self.label)
            .track_focus(&focus)
            .flex()
            .items_center()
            .gap_2()
            .p_1()
            .rounded_sm()
            .border_1()
            .border_color(if focus.is_focused(window) {
                p.accent
            } else {
                p.background
            })
            .child(
                gpui_kit::div()
                    .size_4()
                    .flex_shrink_0()
                    .border_1()
                    .rounded_sm()
                    .border_color(p.accent)
                    .bg(if self.checked { p.selected } else { p.surface })
                    .text_xs()
                    .text_color(p.accent)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(if self.checked { "✓" } else { "" }),
            )
            .child(
                gpui_kit::div()
                    .text_sm()
                    .text_color(if self.disabled { p.subtle } else { p.text })
                    .child(self.label),
            )
            .on_change(move |_, _, window, cx| (self.on_toggle)(window, cx))
            .on_prepaint(move |bounds, window, _| {
                if focus.is_focused(window) {
                    window.request_autoscroll(bounds.dilate(gpui_kit::px(4.)));
                }
            })
    }
}
